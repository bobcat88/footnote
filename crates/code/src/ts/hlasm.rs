//! HLASM: a line scanner for IBM High Level Assembler (`.hlasm`, `.mlc`, `.hlasm390`, and
//! mainframe-marked `.asm`/`.s`) (#301).
//!
//! Reads `CSECT`, `RSECT`, `ENTRY`, `COPY`, `CALL`, and z/OS supervisor call macros (`LINK`,
//! `XCTL`, `ATTACH`, `LOAD` with `EP=`), ignoring `*` column-1 comments and `.*` macro comments
//! and handling column-72 continuation lines.
use super::{Call, Def, FileFacts, cobol};
use std::collections::HashMap;

/// Call qualifier for `CALL SUBPROG,(...)`.
const HLASM_CALL: &str = "HLASM_CALL";
/// Call qualifier for `LINK|XCTL|ATTACH|LOAD EP=SUBPROG`.
const HLASM_LINK: &str = "HLASM_LINK";
/// Call qualifier for `COPY MEMBER`.
const HLASM_COPY: &str = "HLASM_COPY";

/// Definition signature prefixes.
const CSECT_SIG: &str = "CSECT ";
const RSECT_SIG: &str = "RSECT ";
const ENTRY_SIG: &str = "ENTRY ";
const COPYBOOK_SIG: &str = "COPYBOOK ";

struct Stmt {
    label: String,
    op: String,
    operands: String,
    start_row: i32,
    last_row: i32,
    label_col: i32,
    label_end: i32,
    op_col: i32,
    op_end: i32,
    ops_col: i32,
}

/// Strip 80-column sequence numbers (cols 73-80) and detect a column-72 continuation flag.
fn strip_seq(line: &str) -> (&str, bool) {
    let bytes = line.as_bytes();
    if bytes.len() > 72
        && bytes.len() <= 80
        && line.is_char_boundary(71)
        && bytes[72..]
            .iter()
            .all(|b| b.is_ascii_digit() || b.is_ascii_whitespace())
    {
        let cont = !bytes[71].is_ascii_whitespace();
        (&line[..71], cont)
    } else if bytes.len() == 72
        && line.is_char_boundary(71)
        && !bytes[71].is_ascii_whitespace()
        && bytes[70].is_ascii_whitespace()
    {
        (&line[..71], true)
    } else {
        (line, false)
    }
}

/// Return the operand slice up to the first unquoted whitespace (where inline remarks start).
fn operand_slice(s: &str) -> &str {
    let mut in_quotes = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            if in_quotes && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            in_quotes = !in_quotes;
        } else if !in_quotes && b.is_ascii_whitespace() {
            return &s[..i];
        }
        i += 1;
    }
    s
}

/// Split operands at top-level commas (outside parentheses and single quotes).
fn split_operands(ops: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut in_quotes = false;
    let mut start = 0usize;
    let bytes = ops.as_bytes();
    let mut i = 0;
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
                    let part = ops[start..i].trim();
                    if !part.is_empty() {
                        out.push(part);
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    let tail = ops[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn unquote_hlasm(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        t[1..t.len() - 1].replace("''", "'")
    } else {
        t.to_string()
    }
}

fn is_valid_symbol(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || matches!(first, '@' | '#' | '$' | '_')) {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '#' | '$' | '_'))
}

/// Collect logical HLASM statements, resolving column-72 continuations and skipping comments.
fn parse_statements(text: &str) -> Vec<Stmt> {
    let mut stmts: Vec<Stmt> = Vec::new();
    let mut cur: Option<Stmt> = None;
    let mut continuing = false;

    let flush = |cur: &mut Option<Stmt>, stmts: &mut Vec<Stmt>| {
        if let Some(s) = cur.take() {
            stmts.push(s);
        }
    };

    for (idx, raw_line) in text.lines().enumerate() {
        let row = idx as i32;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let (content, col72_cont) = strip_seq(line);

        if content.starts_with('*') || content.trim_start().starts_with(".*") {
            continue;
        }
        let trimmed_start = content.trim_start();
        if trimmed_start.is_empty() {
            flush(&mut cur, &mut stmts);
            continuing = false;
            continue;
        }

        if continuing && content.starts_with(|c: char| c.is_ascii_whitespace()) {
            let ops = operand_slice(trimmed_start);
            if let Some(ref mut s) = cur {
                s.operands.push_str(ops);
                s.last_row = row;
            }
            continuing = col72_cont;
            continue;
        }

        flush(&mut cur, &mut stmts);
        continuing = false;

        let (label, label_col, label_end, rest_after_label) =
            if content.starts_with(|c: char| c.is_ascii_whitespace()) {
                (String::new(), 0, 0, content)
            } else {
                let end = content
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(content.len());
                (
                    content[..end].to_ascii_uppercase(),
                    0,
                    end as i32,
                    &content[end..],
                )
            };

        let after_label_ws = rest_after_label.trim_start();
        if after_label_ws.is_empty() {
            continue;
        }
        let op_col = (content.len() - after_label_ws.len()) as i32;
        let op_len = after_label_ws
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(after_label_ws.len());
        let op = after_label_ws[..op_len].to_ascii_uppercase();
        let op_end = op_col + op_len as i32;
        let rest_after_op = after_label_ws[op_len..].trim_start();
        let ops_col = (content.len() - rest_after_op.len()) as i32;
        let ops = operand_slice(rest_after_op);

        continuing = col72_cont;
        cur = Some(Stmt {
            label,
            op,
            operands: ops.to_string(),
            start_row: row,
            last_row: row,
            label_col,
            label_end,
            op_col,
            op_end,
            ops_col,
        });
    }

    flush(&mut cur, &mut stmts);
    stmts
}

/// Whether a file extension requires content sniffing before classifying as HLASM.
pub(super) fn needs_marker_sniff(path: &str) -> bool {
    matches!(
        path.rsplit('.')
            .next()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("asm" | "s")
    )
}

/// Return true when `.asm`/`.s` bytes look like IBM mainframe HLASM rather than x86/ARM assembly.
pub(super) fn looks_like_hlasm(src: &[u8]) -> bool {
    let text = String::from_utf8_lossy(src);
    for raw_line in text.lines().take(2000) {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let (content, _) = strip_seq(line);
        let trimmed = content.trim_start();
        if trimmed.is_empty()
            || content.starts_with('*')
            || trimmed.starts_with(".*")
            || trimmed.starts_with(';')
            || trimmed.starts_with('#')
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
        {
            continue;
        }
        let rest_after_label = if content.starts_with(|c: char| c.is_ascii_whitespace()) {
            content
        } else {
            let end = content
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(content.len());
            if content[..end].ends_with(':') {
                continue;
            }
            &content[end..]
        };
        let after_label_ws = rest_after_label.trim_start();
        if after_label_ws.is_empty() {
            continue;
        }
        let op_len = after_label_ws
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(after_label_ws.len());
        let op = &after_label_ws[..op_len];
        if op.eq_ignore_ascii_case("CSECT")
            || op.eq_ignore_ascii_case("RSECT")
            || op.eq_ignore_ascii_case("DSECT")
            || op.eq_ignore_ascii_case("ENTRY")
            || op.eq_ignore_ascii_case("USING")
            || op.eq_ignore_ascii_case("BALR")
            || op.eq_ignore_ascii_case("BASSM")
            || op.eq_ignore_ascii_case("BASR")
        {
            return true;
        }
        if op.eq_ignore_ascii_case("LINK")
            || op.eq_ignore_ascii_case("XCTL")
            || op.eq_ignore_ascii_case("ATTACH")
            || op.eq_ignore_ascii_case("LOAD")
        {
            let ops = operand_slice(after_label_ws[op_len..].trim_start()).to_ascii_uppercase();
            if ops.contains("EP=") || ops.contains("EPLOC=") {
                return true;
            }
        }
    }
    false
}

fn stem_of(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    }
}

fn make_def(
    name: String,
    kind: &'static str,
    row: i32,
    col: i32,
    end: i32,
    signature: String,
    owner: Option<String>,
) -> Def {
    Def {
        name,
        kind,
        file: 0,
        range: [row, col, row, end],
        span: [row, 0, row, 1000],
        signature,
        owner,
        ret: None,
        arity: None,
        is_test: false,
        ctor: false,
        class: false,
        qualified_owner: false,
        variant: false,
        link: super::Link::default(),
        decl: false,
        min_args: None,
        overload: String::new(),
        ns: String::new(),
    }
}

fn make_call(name: String, qualifier: &'static str, range: [i32; 4]) -> Call {
    Call {
        name,
        qualifier: qualifier.to_string(),
        member: false,
        recv: None,
        args: None,
        within: Vec::new(),
        file: 0,
        range,
        in_macro: false,
        is_new: false,
        module_alias: None,
        decl: false,
        ns: String::new(),
    }
}

/// Extract HLASM `CSECT`/`RSECT` definitions, `ENTRY` symbols, `COPY` directives, and
/// `CALL`/`LINK`/`XCTL`/`ATTACH`/`LOAD` call edges into `out`.
pub(super) fn extract(src: &[u8], path: &str, out: &mut FileFacts) {
    let text = String::from_utf8_lossy(src);
    let stmts = parse_statements(&text);
    let stem = stem_of(path);

    let mut has_csect_or_entry = false;
    let mut current_csect: Option<(String, usize)> = None;

    let close_csect = |defs: &mut Vec<Def>, cur: &mut Option<(String, usize)>, end_row: i32| {
        if let Some((_, idx)) = cur.take() {
            let s = defs[idx].span;
            defs[idx].span = [s[0], s[1], end_row.max(s[0]), 1000];
        }
    };

    for stmt in &stmts {
        match stmt.op.as_str() {
            "CSECT" | "RSECT" => {
                close_csect(&mut out.defs, &mut current_csect, stmt.start_row - 1);
                if !stmt.label.is_empty() && is_valid_symbol(&stmt.label) {
                    has_csect_or_entry = true;
                    let name = stmt.label.clone();
                    let sig_prefix = if stmt.op == "RSECT" {
                        RSECT_SIG
                    } else {
                        CSECT_SIG
                    };
                    out.defs.push(make_def(
                        name.clone(),
                        "function",
                        stmt.start_row,
                        stmt.label_col,
                        stmt.label_end,
                        format!("{sig_prefix}{name}"),
                        None,
                    ));
                    current_csect = Some((name, out.defs.len() - 1));
                }
            }
            "DSECT" => {
                close_csect(&mut out.defs, &mut current_csect, stmt.start_row - 1);
            }
            "ENTRY" => {
                let owner = current_csect.as_ref().map(|(n, _)| n.clone());
                for part in stmt.operands.split(',') {
                    let sym = unquote_hlasm(part).to_ascii_uppercase();
                    if is_valid_symbol(&sym) {
                        has_csect_or_entry = true;
                        let mut def = make_def(
                            sym.clone(),
                            "function",
                            stmt.start_row,
                            stmt.op_col,
                            stmt.op_end,
                            format!("{ENTRY_SIG}{sym}"),
                            owner.clone(),
                        );
                        def.span = [stmt.start_row, stmt.op_col, stmt.start_row, stmt.op_end];
                        out.defs.push(def);
                    }
                }
            }
            "COPY" => {
                if let Some(first) = split_operands(&stmt.operands).into_iter().next() {
                    let mem = unquote_hlasm(first).to_ascii_uppercase();
                    if is_valid_symbol(&mem) {
                        out.calls.push(make_call(
                            mem,
                            HLASM_COPY,
                            [
                                stmt.start_row,
                                stmt.ops_col,
                                stmt.start_row,
                                stmt.ops_col + first.len() as i32,
                            ],
                        ));
                    }
                }
            }
            "CALL" => {
                if let Some(first) = split_operands(&stmt.operands).into_iter().next() {
                    let trimmed = first.trim();
                    // Register-indirect `CALL (15),(...)` or `CALL (R15)` is dynamic, not a symbol.
                    if !trimmed.starts_with('(') {
                        let target = unquote_hlasm(trimmed).to_ascii_uppercase();
                        if is_valid_symbol(&target) {
                            out.calls.push(make_call(
                                target,
                                HLASM_CALL,
                                [
                                    stmt.start_row,
                                    stmt.ops_col,
                                    stmt.start_row,
                                    stmt.ops_col + trimmed.len() as i32,
                                ],
                            ));
                        }
                    }
                }
            }
            "LINK" | "XCTL" | "ATTACH" | "LOAD" => {
                for part in split_operands(&stmt.operands) {
                    if let Some((k, v)) = part.split_once('=')
                        && k.trim().eq_ignore_ascii_case("EP")
                    {
                        let target = unquote_hlasm(v).to_ascii_uppercase();
                        if is_valid_symbol(&target) {
                            out.calls.push(make_call(
                                target,
                                HLASM_LINK,
                                [stmt.start_row, stmt.op_col, stmt.start_row, stmt.op_end],
                            ));
                        }
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(last) = stmts.last() {
        close_csect(&mut out.defs, &mut current_csect, last.last_row);
    }

    // Macro/copybook HLASM file without any CSECT/RSECT/ENTRY: expose its stem for `COPY`.
    if !has_csect_or_entry && !stem.is_empty() {
        let up = stem.to_ascii_uppercase();
        let last_row = stmts.last().map_or(0, |s| s.last_row);
        let mut def = make_def(
            up.clone(),
            "type",
            0,
            0,
            0,
            format!("{COPYBOOK_SIG}{up}"),
            None,
        );
        def.span = [0, 0, last_row, 1000];
        out.defs.push(def);
    }
}

/// All HLASM entry points (`CSECT`, `RSECT`, `ENTRY`) and macro/copybook files by upper-case name.
pub(super) struct Index {
    entries: HashMap<String, Vec<usize>>,
    copybooks: HashMap<String, Vec<usize>>,
}

pub(super) fn index(defs: &[Def], is_hlasm: impl Fn(usize) -> bool) -> Index {
    let mut ix = Index {
        entries: HashMap::new(),
        copybooks: HashMap::new(),
    };
    for (i, d) in defs.iter().enumerate() {
        if !is_hlasm(d.file) {
            continue;
        }
        if d.signature.starts_with(CSECT_SIG)
            || d.signature.starts_with(RSECT_SIG)
            || d.signature.starts_with(ENTRY_SIG)
        {
            ix.entries
                .entry(d.name.to_ascii_uppercase())
                .or_default()
                .push(i);
        } else if d.signature.starts_with(COPYBOOK_SIG) {
            ix.copybooks
                .entry(d.name.to_ascii_uppercase())
                .or_default()
                .push(i);
        }
    }
    ix
}

/// Resolve an HLASM call (`CALL`, `LINK`/`XCTL`/`ATTACH`/`LOAD EP=`, or `COPY`).
pub(super) fn target(
    c: &Call,
    ix: &Index,
    cobol_ix: &cobol::Index,
) -> Option<(usize, &'static str)> {
    let name = c.name.to_ascii_uppercase();
    match c.qualifier.as_str() {
        HLASM_CALL | HLASM_LINK => {
            let rule = if c.qualifier == HLASM_LINK {
                "hlasm_link"
            } else {
                "hlasm_call"
            };
            if let Some(cands) = ix.entries.get(&name) {
                return match cands.as_slice() {
                    [one] => Some((*one, rule)),
                    _ => None,
                };
            }
            cobol_ix.program(&name).map(|d| (d, rule))
        }
        HLASM_COPY => {
            if let Some(cands) = ix.copybooks.get(&name) {
                return match cands.as_slice() {
                    [one] => Some((*one, "hlasm_copy")),
                    _ => None,
                };
            }
            cobol_ix.copybook(&name).map(|d| (d, "hlasm_copy"))
        }
        _ => None,
    }
}

/// Resolve a COBOL `CALL 'ASMSUB'` (or CICS/propagated call) to a unique HLASM `CSECT`/`RSECT`/`ENTRY`.
pub(super) fn target_from_cobol(c: &Call, ix: &Index) -> Option<(usize, &'static str)> {
    if !matches!(
        c.qualifier.as_str(),
        "CALL" | "CICS_CALL" | "PROPAGATED_CALL"
    ) {
        return None;
    }
    let name = c.name.to_ascii_uppercase();
    match ix.entries.get(&name)?.as_slice() {
        [one] => Some((*one, "hlasm_entry")),
        _ => None,
    }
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
    fn extracts_csect_rsect_entry_copy_call_and_link_with_continuations() {
        let src = concat!(
            "* Column-1 comment should be ignored\n",
            " .* Macro comment should be ignored\n",
            "MAINASM  CSECT\n",
            "         ENTRY ALTENT1,ALTENT2\n",
            "         COPY  MYMAC\n",
            "         CALL  SUBASM,(PARM1,                                          X\n",
            "               PARM2),VL  Call assembler subprogram\n",
            "         CALL  (15),(PARM1)  Register call ignored\n",
            "         LINK  EP=COBPROG,                                             X\n",
            "               PARAM=(PARM1)\n",
            "         XCTL  EP=XCTLPGM\n",
            "         ATTACH EP=ATTCHPGM\n",
            "         LOAD  EP=LOADPGM\n",
            "         LINK  EPLOC=DYNADDR\n",
            "ROASM    RSECT\n",
            "         BR    14\n",
            "WORKAREA DSECT\n",
            "FIELD1   DS    CL8\n",
        );
        let f = scan(src, "asm/MAINASM.hlasm");
        let defs: Vec<(&str, &str, &str)> = f
            .defs
            .iter()
            .map(|d| (d.name.as_str(), d.kind, d.signature.as_str()))
            .collect();
        assert_eq!(
            defs,
            [
                ("MAINASM", "function", "CSECT MAINASM"),
                ("ALTENT1", "function", "ENTRY ALTENT1"),
                ("ALTENT2", "function", "ENTRY ALTENT2"),
                ("ROASM", "function", "RSECT ROASM"),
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
                ("HLASM_COPY", "MYMAC"),
                ("HLASM_CALL", "SUBASM"),
                ("HLASM_LINK", "COBPROG"),
                ("HLASM_LINK", "XCTLPGM"),
                ("HLASM_LINK", "ATTCHPGM"),
                ("HLASM_LINK", "LOADPGM"),
            ]
        );
    }

    #[test]
    fn marker_sniffing_accepts_hlasm_and_rejects_x86_and_arm() {
        let hlasm_asm = b"MYPROG   CSECT\n         USING *,12\n         BALR  12,0\n";
        let hlasm_link = b"         LINK  EP=SUBPGM\n         BR    14\n";
        let x86_asm =
            b"; x86_64 NASM\nsection .text\nglobal _start\n_start:\n    mov rax, 60\n    syscall\n";
        let arm_s = b"// ARM64 assembly\n.global main\nmain:\n    mov x0, #0\n    ret\n";
        let x86_with_comment = b"; CSECT is mentioned in a comment\nentry:\n    ret\n";

        assert!(needs_marker_sniff("foo.asm"));
        assert!(needs_marker_sniff("bar.S"));
        assert!(!needs_marker_sniff("baz.hlasm"));
        assert!(looks_like_hlasm(hlasm_asm));
        assert!(looks_like_hlasm(hlasm_link));
        assert!(!looks_like_hlasm(x86_asm));
        assert!(!looks_like_hlasm(arm_s));
        assert!(!looks_like_hlasm(x86_with_comment));
    }

    #[test]
    fn copybook_only_hlasm_exposes_stem_definition() {
        let dsect = "MYMAC    DSECT\nFLD1     DS    CL4\n";
        let f = scan(dsect, "mac/MYMAC.mlc");
        assert_eq!(f.defs.len(), 1);
        assert_eq!(f.defs[0].name, "MYMAC");
        assert_eq!(f.defs[0].kind, "type");
        assert_eq!(f.defs[0].signature, "COPYBOOK MYMAC");
    }
}
