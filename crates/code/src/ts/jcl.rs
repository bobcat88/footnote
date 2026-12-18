//! JCL: a line scanner for IBM z/OS JCL (`.jcl`, `.proc`, `.prc`) (#293).
//!
//! Reads `JOB`, `PROC`/`PEND` (inline and cataloged), `EXEC PGM=<prog>`, `EXEC [PROC=]<proc>`,
//! and `DD` datasets (`DSN=`/`DSNAME=`), handling `//*` comments, JCL continuations, and `DD *` /
//! `DD DATA` inline data blocks.
use super::mainframe::{
    make_line_call as make_call, make_line_def as make_def, operand_slice, split_operands,
    strip_80col_seq, unquote_single as unquote_jcl,
};
use super::{Call, Def, FileFacts, cobol};
use std::collections::HashMap;

/// Call qualifier for `EXEC PGM=<prog>`.
const JCL_PGM: &str = "JCL_PGM";
/// Call qualifier for `EXEC <proc>` or `EXEC PROC=<proc>`.
const JCL_PROC: &str = "JCL_PROC";
/// Call qualifier for `DD DSN=<dsn>` / `DSNAME=<dsn>`.
const JCL_DD: &str = "JCL_DD";

/// Definition signature prefixes so `index` can tell jobs, procs, steps, and datasets apart.
const JOB_SIG: &str = "JOB ";
const PROC_SIG: &str = "PROC ";
const DATASET_SIG: &str = "DD DSN=";

/// A parsed `DD` dataset reference, shared with `io_map` so JCL I/O uses the same scanner.
pub(crate) struct DdDataset {
    pub dsn: String,
    pub dd_name: String,
    pub disp: Option<String>,
    pub line: usize,
}

struct Stmt {
    name: String,
    op: String,
    operands: String,
    start_row: i32,
    last_row: i32,
    name_col: i32,
    name_end: i32,
    op_col: i32,
    op_end: i32,
    /// `(row, col, end)` of the first line's operands start, for locating tokens.
    dsn_loc: Option<(i32, i32, i32)>,
}

fn strip_seq(line: &str) -> (&str, bool) {
    strip_80col_seq(line, false)
}

/// Find the `(row, col, col)` of a top-level `DSN=` or `DSNAME=` operand value (ignoring
/// substrings inside quoted operands such as `PARM='DSN=...'` or keys like `DUMMYDSN=`).
fn find_dsn_value_col(ops: &str, col_start: i32, row: i32) -> Option<(i32, i32, i32)> {
    let mut depth = 0usize;
    let mut in_quotes = false;
    let mut start = 0usize;
    let bytes = ops.as_bytes();
    let mut i = 0;
    let check_part = |part_start: usize, part_end: usize| -> Option<(i32, i32, i32)> {
        let part = &ops[part_start..part_end];
        let (k, _) = part.split_once('=')?;
        let key = k.trim();
        if key.eq_ignore_ascii_case("DSN") || key.eq_ignore_ascii_case("DSNAME") {
            let eq_off = part.find('=')?;
            let col = col_start + (part_start + eq_off + 1) as i32;
            return Some((row, col, col));
        }
        None
    };
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            if in_quotes && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            in_quotes = !in_quotes;
        } else if !in_quotes {
            match b {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    if let Some(loc) = check_part(start, i) {
                        return Some(loc);
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    check_part(start, ops.len())
}
/// Whether an operand slice ends with an unquoted comma (continuation).
fn ends_with_comma(ops: &str) -> bool {
    let trimmed = ops.trim_end();
    if !trimmed.ends_with(',') {
        return false;
    }
    let mut in_quotes = false;
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\'' {
            if in_quotes && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            in_quotes = !in_quotes;
        }
        i += 1;
    }
    !in_quotes
}

/// Collect logical JCL statements, resolving continuations and skipping `//*` comments and `DD *`/`DD DATA` blocks.
fn parse_statements(text: &str) -> Vec<Stmt> {
    let mut stmts: Vec<Stmt> = Vec::new();
    let mut cur: Option<Stmt> = None;
    let mut continuing = false;
    // Inline data mode: `(is_data, delimiter)`. For `DD *`, `//` also terminates; for `DD DATA`, only `dlm` terminates.
    let mut inline_data: Option<(bool, String)> = None;

    let flush = |cur: &mut Option<Stmt>, stmts: &mut Vec<Stmt>| {
        if let Some(s) = cur.take() {
            stmts.push(s);
        }
    };

    for (idx, raw_line) in text.lines().enumerate() {
        let row = idx as i32;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let (content, col72_cont) = strip_seq(line);

        if let Some((is_data, ref dlm)) = inline_data {
            if content.starts_with(dlm.as_str()) {
                inline_data = None;
                continue;
            }
            if !is_data && content.starts_with("//") {
                inline_data = None;
            } else {
                continue;
            }
        }

        if content.starts_with("//*") {
            continue;
        }
        if !content.starts_with("//") {
            flush(&mut cur, &mut stmts);
            continuing = false;
            continue;
        }

        let after = &content[2..];
        if after.trim().is_empty() {
            // Null statement (`//`)
            flush(&mut cur, &mut stmts);
            continuing = false;
            continue;
        }

        if continuing && after.starts_with(|c: char| c.is_ascii_whitespace()) {
            let trimmed = after.trim_start();
            let col_start = 2 + (after.len() - trimmed.len()) as i32;
            let ops = operand_slice(trimmed);
            if let Some(ref mut s) = cur {
                if let Some(loc) = find_dsn_value_col(ops, col_start, row) {
                    s.dsn_loc.get_or_insert(loc);
                }
                s.operands.push_str(ops);
                s.last_row = row;
            }
            continuing = col72_cont || ends_with_comma(ops);
            if !continuing
                && let Some(ref s) = cur
                && s.op == "DD"
            {
                inline_data = check_inline_data(&s.operands);
            }
            continue;
        }

        flush(&mut cur, &mut stmts);
        continuing = false;

        // Parse `//<name?> <op> <operands?>`
        let (name, name_col, name_end, rest_after_name) =
            if after.starts_with(|c: char| c.is_ascii_whitespace()) {
                (String::new(), 2, 2, after)
            } else {
                let end = after
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(after.len());
                (
                    after[..end].to_ascii_uppercase(),
                    2,
                    2 + end as i32,
                    &after[end..],
                )
            };

        let after_name_ws = rest_after_name.trim_start();
        let op_col = (content.len() - after_name_ws.len()) as i32;
        if after_name_ws.is_empty() {
            continue;
        }
        let op_len = after_name_ws
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(after_name_ws.len());
        let op = after_name_ws[..op_len].to_ascii_uppercase();
        let op_end = op_col + op_len as i32;
        let rest_after_op = after_name_ws[op_len..].trim_start();
        let ops_col = (content.len() - rest_after_op.len()) as i32;
        let ops = operand_slice(rest_after_op);

        let dsn_loc = find_dsn_value_col(ops, ops_col, row);

        continuing = col72_cont || ends_with_comma(ops);
        cur = Some(Stmt {
            name,
            op,
            operands: ops.to_string(),
            start_row: row,
            last_row: row,
            name_col,
            name_end,
            op_col,
            op_end,
            dsn_loc,
        });

        // Check if this statement starts `DD *` or `DD DATA` (only when not continuing, or once flushed)
        if let Some(ref s) = cur
            && s.op == "DD"
            && !continuing
        {
            inline_data = check_inline_data(&s.operands);
        }
    }

    flush(&mut cur, &mut stmts);
    // Also handle `DD *` / `DD DATA` if a continued DD ended with `*` or `DATA`:
    // (handled inline on single-line DD; multi-line DD DATA has DLM on a continuation line,
    // which would have been skipped only if we check after flush, rare in practice).
    let _ = inline_data;
    stmts
}

fn check_inline_data(operands: &str) -> Option<(bool, String)> {
    let parts = split_operands(operands);
    let first = parts.first()?.trim().to_ascii_uppercase();
    if first != "*" && first != "DATA" {
        return None;
    }
    let is_data = first == "DATA";
    let mut dlm = "/*".to_string();
    for p in parts.iter().skip(1) {
        if let Some((k, v)) = p.split_once('=')
            && k.trim().eq_ignore_ascii_case("DLM")
        {
            let val = unquote_jcl(v);
            if !val.is_empty() {
                dlm = val;
            }
        }
    }
    Some((is_data, dlm))
}

fn stem_ext(path: &str) -> (&str, String) {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, ext.to_ascii_lowercase()),
        _ => (name, String::new()),
    }
}

/// Extract `DD` datasets for `io_map` (#293).
pub(crate) fn jcl_dd_datasets(text: &str) -> Vec<DdDataset> {
    let mut out = Vec::new();
    for stmt in parse_statements(text) {
        if stmt.op != "DD" {
            continue;
        }
        let mut dsn: Option<String> = None;
        let mut disp: Option<String> = None;
        for part in split_operands(&stmt.operands) {
            if let Some((k, v)) = part.split_once('=') {
                let key = k.trim().to_ascii_uppercase();
                match key.as_str() {
                    "DSN" | "DSNAME" => {
                        let val = unquote_jcl(v).to_ascii_uppercase();
                        if !val.is_empty() {
                            dsn = Some(val);
                        }
                    }
                    "DISP" => {
                        let trimmed = v.trim();
                        let inner = trimmed.trim_start_matches('(').trim_end_matches(')');
                        let first = inner.split(',').next().unwrap_or("").trim();
                        if !first.is_empty() {
                            disp = Some(first.to_ascii_uppercase());
                        } else if trimmed.starts_with('(') && inner.contains(',') {
                            disp = Some("NEW".to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some(dsn) = dsn {
            let line = stmt
                .dsn_loc
                .map_or(stmt.start_row as usize + 1, |(r, _, _)| r as usize + 1);
            out.push(DdDataset {
                dsn,
                dd_name: stmt.name,
                disp,
                line,
            });
        }
    }
    out
}

/// Extract JCL jobs, procs, steps, `EXEC` calls, and `DD` datasets into `out`.
pub(super) fn extract(src: &[u8], path: &str, out: &mut FileFacts) {
    let text = String::from_utf8_lossy(src);
    let stmts = parse_statements(&text);
    let (stem, ext) = stem_ext(path);

    let mut has_explicit_proc = false;
    let mut current_job: Option<String> = None;
    let mut current_proc: Option<(String, usize)> = None;
    let mut current_step: Option<usize> = None;
    let mut current_step_target: Option<String> = None;
    let mut seen_datasets: HashMap<String, usize> = HashMap::new();

    let close_step = |defs: &mut Vec<Def>, step: &mut Option<usize>, end_row: i32| {
        if let Some(idx) = step.take() {
            let s = defs[idx].span;
            defs[idx].span = [s[0], s[1], end_row.max(s[0]), 1000];
        }
    };

    for stmt in &stmts {
        match stmt.op.as_str() {
            "JOB" => {
                close_step(&mut out.defs, &mut current_step, stmt.start_row - 1);
                current_step_target = None;
                let name = if stmt.name.is_empty() {
                    stem.to_ascii_uppercase()
                } else {
                    stmt.name.clone()
                };
                out.defs.push(make_def(
                    name.clone(),
                    "module",
                    stmt.start_row,
                    stmt.name_col,
                    stmt.name_end,
                    format!("{JOB_SIG}{name}"),
                    None,
                ));
                current_job = Some(name);
            }
            "PROC" => {
                has_explicit_proc = true;
                close_step(&mut out.defs, &mut current_step, stmt.start_row - 1);
                current_step_target = None;
                let name = if stmt.name.is_empty() {
                    stem.to_ascii_uppercase()
                } else {
                    stmt.name.clone()
                };
                out.defs.push(make_def(
                    name.clone(),
                    "function",
                    stmt.start_row,
                    stmt.name_col,
                    stmt.name_end,
                    format!("{PROC_SIG}{name}"),
                    current_job.clone(),
                ));
                current_proc = Some((name, out.defs.len() - 1));
            }
            "PEND" => {
                close_step(&mut out.defs, &mut current_step, stmt.start_row - 1);
                current_step_target = None;
                if let Some((_, pidx)) = current_proc.take() {
                    let s = out.defs[pidx].span;
                    out.defs[pidx].span = [s[0], s[1], stmt.last_row.max(s[0]), 1000];
                }
            }
            "EXEC" => {
                close_step(&mut out.defs, &mut current_step, stmt.start_row - 1);
                let mut pgm: Option<String> = None;
                let mut proc: Option<String> = None;
                for part in split_operands(&stmt.operands) {
                    if let Some((k, v)) = part.split_once('=') {
                        let key = k.trim().to_ascii_uppercase();
                        if key == "PGM" {
                            let val = unquote_jcl(v).to_ascii_uppercase();
                            if !val.is_empty() {
                                pgm = Some(val);
                            }
                            break;
                        } else if key == "PROC" {
                            let val = unquote_jcl(v).to_ascii_uppercase();
                            if !val.is_empty() {
                                proc = Some(val);
                            }
                            break;
                        }
                    } else if pgm.is_none() && proc.is_none() {
                        let val = unquote_jcl(part).to_ascii_uppercase();
                        if !val.is_empty() {
                            proc = Some(val);
                        }
                        break;
                    }
                }
                let Some((is_pgm, target)) = pgm.map(|p| (true, p)).or(proc.map(|p| (false, p)))
                else {
                    continue;
                };
                let step_name = if stmt.name.is_empty() {
                    format!("STEP_{}", stmt.start_row + 1)
                } else {
                    stmt.name.clone()
                };
                let owner = current_proc
                    .as_ref()
                    .map(|(n, _)| n.clone())
                    .or_else(|| current_job.clone());
                let sig = if is_pgm {
                    format!("EXEC PGM={target}")
                } else {
                    format!("EXEC PROC={target}")
                };
                out.defs.push(make_def(
                    step_name,
                    "function",
                    stmt.start_row,
                    stmt.name_col,
                    stmt.name_end.max(stmt.op_end),
                    sig,
                    owner,
                ));
                current_step = Some(out.defs.len() - 1);
                current_step_target = Some(target.clone());
                out.calls.push(make_call(
                    target,
                    if is_pgm { JCL_PGM } else { JCL_PROC },
                    [stmt.start_row, stmt.op_col, stmt.start_row, stmt.op_end],
                ));
            }
            "INCLUDE" => {
                for part in split_operands(&stmt.operands) {
                    if let Some((k, v)) = part.split_once('=')
                        && k.trim().eq_ignore_ascii_case("MEMBER")
                    {
                        let member = unquote_jcl(v).to_ascii_uppercase();
                        if !member.is_empty() {
                            out.calls.push(make_call(
                                member,
                                JCL_PROC,
                                [stmt.start_row, stmt.op_col, stmt.start_row, stmt.op_end],
                            ));
                        }
                        break;
                    }
                }
            }
            "DD" => {
                if let Some(sidx) = current_step {
                    let s = out.defs[sidx].span;
                    out.defs[sidx].span = [s[0], s[1], stmt.last_row.max(s[0]), 1000];
                }
                let mut dsn: Option<String> = None;
                for part in split_operands(&stmt.operands) {
                    if let Some((k, v)) = part.split_once('=')
                        && matches!(k.trim().to_ascii_uppercase().as_str(), "DSN" | "DSNAME")
                    {
                        let val = unquote_jcl(v).to_ascii_uppercase();
                        if !val.is_empty() {
                            dsn = Some(val);
                        }
                        break;
                    }
                }
                if let Some(dsn) = dsn {
                    let (drow, dcol, _) = stmt.dsn_loc.unwrap_or((stmt.start_row, stmt.op_col, 0));
                    let dend = dcol + dsn.len() as i32;
                    if !seen_datasets.contains_key(&dsn) {
                        let mut def = make_def(
                            dsn.clone(),
                            "type",
                            drow,
                            dcol,
                            dend,
                            format!("{DATASET_SIG}{dsn}"),
                            current_step_target.clone(),
                        );
                        // Keep dataset Def span tight on the DSN token so the enclosing step Def
                        // remains the caller for the DD Call below.
                        def.span = [drow, dcol, drow, dend];
                        seen_datasets.insert(dsn.clone(), out.defs.len());
                        out.defs.push(def);
                    }
                    // Place the Call on the DD statement's op/name so it is strictly inside the step span.
                    out.calls.push(make_call(
                        dsn,
                        JCL_DD,
                        [stmt.start_row, stmt.op_col, stmt.start_row, stmt.op_end],
                    ));
                }
            }
            _ => {}
        }
    }

    if let Some(last) = stmts.last() {
        close_step(&mut out.defs, &mut current_step, last.last_row);
        if let Some((_, pidx)) = current_proc.take() {
            let s = out.defs[pidx].span;
            out.defs[pidx].span = [s[0], s[1], last.last_row.max(s[0]), 1000];
        }
    }

    // Cataloged procedure file (`.proc` / `.prc`) without an explicit `PROC` statement:
    // its file stem is the proc name.
    if !has_explicit_proc && matches!(ext.as_str(), "proc" | "prc") {
        let proc_name = stem.to_ascii_uppercase();
        let last_row = stmts.last().map_or(0, |s| s.last_row);
        let mut def = make_def(
            proc_name.clone(),
            "function",
            0,
            0,
            0,
            format!("{PROC_SIG}{proc_name}"),
            None,
        );
        def.span = [0, 0, last_row, 1000];
        out.defs.push(def);
    }
}

/// All JCL procs and datasets in the project, indexed by upper-case name.
pub(super) struct Index {
    /// Inline procs: `(file, upper_name) -> def_indices`.
    inline_procs: HashMap<(usize, String), Vec<usize>>,
    /// Cataloged procs across all JCL files: `upper_name -> def_indices`.
    procs: HashMap<String, Vec<usize>>,
    /// Datasets: `upper_dsn -> canonical def_index`.
    datasets: HashMap<String, usize>,
}

pub(super) fn index(defs: &[Def], is_jcl: impl Fn(usize) -> bool) -> Index {
    let mut ix = Index {
        inline_procs: HashMap::new(),
        procs: HashMap::new(),
        datasets: HashMap::new(),
    };
    for (i, d) in defs.iter().enumerate() {
        if !is_jcl(d.file) {
            continue;
        }
        if d.signature.starts_with(PROC_SIG) {
            let up = d.name.to_ascii_uppercase();
            ix.inline_procs
                .entry((d.file, up.clone()))
                .or_default()
                .push(i);
            ix.procs.entry(up).or_default().push(i);
        } else if d.signature.starts_with(DATASET_SIG) {
            ix.datasets.entry(d.name.to_ascii_uppercase()).or_insert(i);
        }
    }
    ix
}

/// Resolve a JCL call (`EXEC PGM=`, `EXEC [PROC=]`, or `DD DSN=`).
pub(super) fn target(
    c: &Call,
    ix: &Index,
    cobol_ix: &cobol::Index,
) -> Option<(usize, &'static str)> {
    let name = c.name.to_ascii_uppercase();
    match c.qualifier.as_str() {
        JCL_PGM => cobol_ix.program(&name).map(|d| (d, "jcl_program")),
        JCL_PROC => {
            if let Some(local) = ix.inline_procs.get(&(c.file, name.clone()))
                && let [one] = local.as_slice()
            {
                return Some((*one, "jcl_proc"));
            }
            match ix.procs.get(&name)?.as_slice() {
                [one] => Some((*one, "jcl_proc")),
                _ => None,
            }
        }
        JCL_DD => ix.datasets.get(&name).map(|&d| (d, "jcl_dataset")),
        _ => None,
    }
}

/// Resolve a JCL call against JCL procs/datasets, COBOL programs, and HLASM entry points.
pub(super) fn target_with_hlasm(
    c: &Call,
    ix: &Index,
    cobol_ix: &cobol::Index,
    hlasm_ix: &super::hlasm::Index,
) -> Option<(usize, &'static str)> {
    if c.qualifier == JCL_PGM {
        let name = c.name.to_ascii_uppercase();
        if let Some(d) = cobol_ix.program(&name) {
            return Some((d, "jcl_program"));
        }
        return hlasm_ix.entry(&name).map(|d| (d, "jcl_program"));
    }
    target(c, ix, cobol_ix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(src: &str, path: &str) -> FileFacts {
        let mut f = FileFacts::default();
        extract(src.as_bytes(), path, &mut f);
        f
    }

    #[test]
    fn extracts_exec_pgm_proc_continuations_comments_and_dd_datasets() {
        let jcl = "\
//POSTTRAN JOB 'POSTTRAN',CLASS=A,MSGCLASS=0,
//* comment between continued lines
// NOTIFY=&SYSUID
//* Regular comment line
//INLINE   PROC
//PSTEP1   EXEC PGM=CBTRN01C,
//             PARM='ARG1,ARG2'
//INFILE   DD  DISP=SHR,
//             DSNAME='AWS.M2.ACCT.DATA'
//         PEND
//STEP10   EXEC INLINE
//STEP20   EXEC PROC=REPROC,
//             CNTLLIB=AWS.M2.CNTL
//PRC1.OUT DD  DISP=(NEW,CATLG,DELETE),
//             DSN=AWS.M2.DALYREJS(+1)
//SYSIN    DD  *
  SORT FIELDS=COPY
/*
//SYSDATA  DD  DATA,DLM=@@
//FAKE     EXEC PGM=NOTASTEP
//ALSOFAKE EXEC PGM=IGNORED
@@
//STEP30   EXEC PGM=CBTRN02C
//SORTIN   DD  DSN=&&TEMPDS,DISP=(OLD,DELETE)
//SYSPRINT DD  SYSOUT=*
//
";
        let f = scan(jcl, "app/jcl/POSTTRAN.jcl");
        let defs: Vec<(&str, &str, &str)> = f
            .defs
            .iter()
            .map(|d| (d.name.as_str(), d.kind, d.signature.as_str()))
            .collect();
        assert_eq!(
            defs,
            [
                ("POSTTRAN", "module", "JOB POSTTRAN"),
                ("INLINE", "function", "PROC INLINE"),
                ("PSTEP1", "function", "EXEC PGM=CBTRN01C"),
                ("AWS.M2.ACCT.DATA", "type", "DD DSN=AWS.M2.ACCT.DATA"),
                ("STEP10", "function", "EXEC PROC=INLINE"),
                ("STEP20", "function", "EXEC PROC=REPROC"),
                ("AWS.M2.DALYREJS(+1)", "type", "DD DSN=AWS.M2.DALYREJS(+1)"),
                ("STEP30", "function", "EXEC PGM=CBTRN02C"),
                ("&&TEMPDS", "type", "DD DSN=&&TEMPDS"),
            ]
        );
        let calls: Vec<(&str, &str)> = f
            .calls
            .iter()
            .map(|c| (c.qualifier.as_str(), c.name.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("JCL_PGM", "CBTRN01C"),
                ("JCL_DD", "AWS.M2.ACCT.DATA"),
                ("JCL_PROC", "INLINE"),
                ("JCL_PROC", "REPROC"),
                ("JCL_DD", "AWS.M2.DALYREJS(+1)"),
                ("JCL_PGM", "CBTRN02C"),
                ("JCL_DD", "&&TEMPDS"),
            ]
        );
    }

    #[test]
    fn handles_80_col_sequence_numbers_and_cataloged_proc_without_proc_stmt() {
        let prc = concat!(
            "//STEP01   EXEC PGM=MYPROG                                              00010000\n",
            "//IN1      DD   DISP=SHR,DSN=MY.INPUT.FILE                              00020000\n",
        );
        let f = scan(prc, "app/proc/MYPROC.prc");
        assert!(
            f.defs
                .iter()
                .any(|d| d.name == "MYPROC" && d.signature == "PROC MYPROC")
        );
        assert!(
            f.defs
                .iter()
                .any(|d| d.name == "STEP01" && d.signature == "EXEC PGM=MYPROG")
        );
        assert!(
            f.calls
                .iter()
                .any(|c| c.qualifier == "JCL_PGM" && c.name == "MYPROG")
        );
        assert!(
            f.calls
                .iter()
                .any(|c| c.qualifier == "JCL_DD" && c.name == "MY.INPUT.FILE")
        );
    }

    #[test]
    fn jcl_dd_datasets_extracts_disp_and_dd_name() {
        let jcl = "\
//STEP1 EXEC PGM=PROG1
//INDD  DD DISP=SHR,DSN=MY.IN.DS
//OUTDD DD DISP=(NEW,CATLG),DSNAME=MY.OUT.DS
";
        let items = jcl_dd_datasets(jcl);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].dsn, "MY.IN.DS");
        assert_eq!(items[0].dd_name, "INDD");
        assert_eq!(items[0].disp.as_deref(), Some("SHR"));
        assert_eq!(items[1].dsn, "MY.OUT.DS");
        assert_eq!(items[1].dd_name, "OUTDD");
        assert_eq!(items[1].disp.as_deref(), Some("NEW"));
    }

    #[test]
    fn regression_759_multiline_dd_dlm_include_disp_dsn_key_and_hlasm_target() {
        let jcl = "\
//STEP1 EXEC PGM=MYASM,
//           PARM='DSN=NOT.A.DATASET'
//DUMMY DD DUMMYDSN=ALSO.NOT.A.DATASET,DSN=REAL.DS,
//         DISP=(,CATLG)
//INDATA DD DATA,
//          DLM=@@
//FAKE EXEC PGM=IGNORED
@@
//INC1 INCLUDE MEMBER=COMMONJ
";
        let f = scan(jcl, "app/jcl/TEST759.jcl");
        let calls: Vec<(&str, &str)> = f
            .calls
            .iter()
            .map(|c| (c.qualifier.as_str(), c.name.as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("JCL_PGM", "MYASM"),
                ("JCL_DD", "REAL.DS"),
                ("JCL_PROC", "COMMONJ"),
            ]
        );

        let dds = jcl_dd_datasets(jcl);
        assert_eq!(dds.len(), 1);
        assert_eq!(dds[0].dsn, "REAL.DS");
        assert_eq!(dds[0].disp.as_deref(), Some("NEW"));
        assert_eq!(dds[0].line, 3);

        // HLASM target resolution for EXEC PGM=
        let hlasm_src = "MYASM    CSECT\n         BR    14\n";
        let mut hf = FileFacts::default();
        super::super::hlasm::extract(hlasm_src.as_bytes(), "asm/MYASM.hlasm", &mut hf);
        let mut hdef = hf.defs.into_iter().next().unwrap();
        hdef.file = 1;
        let defs = vec![hdef];
        let cobol_ix = cobol::index(&[], &[], |_| false, |_| "");
        let jcl_ix = index(&defs, |_| false);
        let hlasm_ix = super::super::hlasm::index(&defs, |file| file == 1);
        let call = Call::new("MYASM".into(), JCL_PGM.into(), [0, 0, 0, 4]);
        assert_eq!(
            target_with_hlasm(&call, &jcl_ix, &cobol_ix, &hlasm_ix),
            Some((0, "jcl_program"))
        );
    }
}
