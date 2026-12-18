//! HLASM: a line scanner for IBM High Level Assembler (`.hlasm`, `.mlc`, `.hlasm390`, and
//! mainframe-marked `.asm`/`.s`) (#301).
//!
//! Reads `CSECT`, `RSECT`, `ENTRY`, `COPY`, `CALL`, and z/OS supervisor call macros (`LINK`,
//! `XCTL`, `ATTACH`, `LOAD` with `EP=`), ignoring `*` column-1 comments and `.*` macro comments
//! and handling column-72 continuation lines.
use super::mainframe::{
    make_line_call as make_call, make_line_def as make_def, operand_slice,
    operand_slice_with_quote, split_operands, strip_80col_seq, unquote_single as unquote_hlasm,
};
use super::{Call, Def, FileFacts, cobol};
use std::collections::HashMap;

/// Call qualifier for `CALL SUBPROG,(...)`.
const HLASM_CALL: &str = "HLASM_CALL";
/// Call qualifier for `LINK|XCTL|ATTACH|LOAD EP=SUBPROG`.
const HLASM_LINK: &str = "HLASM_LINK";
/// Call qualifier for `COPY MEMBER`.
const HLASM_COPY: &str = "HLASM_COPY";
/// Call qualifier for `USING SYMBOL,reg`.
const HLASM_USING: &str = "HLASM_USING";

/// Definition signature prefixes.
const CSECT_SIG: &str = "CSECT ";
const RSECT_SIG: &str = "RSECT ";
const DSECT_SIG: &str = "DSECT ";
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

fn strip_seq(line: &str) -> (&str, bool) {
    strip_80col_seq(line, true)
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
    let mut in_quotes = false;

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
            in_quotes = false;
            continue;
        }

        if continuing && content.starts_with(|c: char| c.is_ascii_whitespace()) {
            let ops = operand_slice_with_quote(trimmed_start, &mut in_quotes);
            if let Some(ref mut s) = cur {
                s.operands.push_str(ops);
                s.last_row = row;
            }
            continuing = col72_cont;
            continue;
        }

        flush(&mut cur, &mut stmts);
        continuing = false;
        in_quotes = false;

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
        let ops = operand_slice_with_quote(rest_after_op, &mut in_quotes);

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
    let mut in_block_comment = false;
    for raw_line in text.lines().take(2000) {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let (content, _) = strip_seq(line);
        let trimmed = content.trim_start();
        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("/*") {
            if !trimmed.contains("*/") {
                in_block_comment = true;
            }
            continue;
        }
        if trimmed.is_empty()
            || content.starts_with('*')
            || trimmed.starts_with(".*")
            || trimmed.starts_with(';')
            || trimmed.starts_with('#')
            || trimmed.starts_with("//")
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

/// Extract HLASM `CSECT`/`RSECT` definitions, `ENTRY` symbols, `COPY` directives, and
/// `CALL`/`LINK`/`XCTL`/`ATTACH`/`LOAD` call edges into `out`.
pub(super) fn extract(src: &[u8], path: &str, out: &mut FileFacts) {
    let text = String::from_utf8_lossy(src);
    let stmts = parse_statements(&text);
    let stem = stem_of(path);

    let mut has_csect_or_entry = false;
    let mut current_csect: Option<(String, usize)> = None;
    let mut seen_csects: HashMap<String, usize> = HashMap::new();
    let mut dsect_defs: Vec<Def> = Vec::new();
    let mut macro_depth = 0usize;

    let close_csect = |defs: &mut Vec<Def>, cur: &mut Option<(String, usize)>, end_row: i32| {
        if let Some((_, idx)) = cur.take() {
            let s = defs[idx].span;
            defs[idx].span = [s[0], s[1], end_row.max(s[0]), 1000];
        }
    };

    for stmt in &stmts {
        if stmt.op == "MACRO" {
            macro_depth += 1;
            continue;
        }
        if stmt.op == "MEND" {
            macro_depth = macro_depth.saturating_sub(1);
            continue;
        }
        if macro_depth > 0 {
            continue;
        }
        match stmt.op.as_str() {
            "CSECT" | "RSECT" => {
                close_csect(&mut out.defs, &mut current_csect, stmt.start_row - 1);
                if !stmt.label.is_empty() && is_valid_symbol(&stmt.label) {
                    has_csect_or_entry = true;
                    let name = stmt.label.clone();
                    if let Some(&idx) = seen_csects.get(&name) {
                        current_csect = Some((name, idx));
                    } else {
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
                        let idx = out.defs.len() - 1;
                        seen_csects.insert(name.clone(), idx);
                        current_csect = Some((name, idx));
                    }
                }
            }
            "DSECT" => {
                close_csect(&mut out.defs, &mut current_csect, stmt.start_row - 1);
                if !stmt.label.is_empty() && is_valid_symbol(&stmt.label) {
                    let name = stmt.label.clone();
                    dsect_defs.push(make_def(
                        name.clone(),
                        "type",
                        stmt.start_row,
                        stmt.label_col,
                        stmt.label_end,
                        format!("{DSECT_SIG}{name}"),
                        None,
                    ));
                }
            }
            "USING" => {
                if let Some(first) = split_operands(&stmt.operands).into_iter().next() {
                    let base = first.trim().split(['+', '-']).next().unwrap_or("").trim();
                    if base != "*" && !base.starts_with('(') {
                        let sym = base.to_ascii_uppercase();
                        if is_valid_symbol(&sym) {
                            out.calls.push(make_call(
                                sym,
                                HLASM_USING,
                                [
                                    stmt.start_row,
                                    stmt.ops_col,
                                    stmt.start_row,
                                    stmt.ops_col + base.len() as i32,
                                ],
                            ));
                        }
                    }
                }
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
    // When a file has a CSECT/RSECT/ENTRY, also expose any `DSECT` definitions it declares.
    if has_csect_or_entry {
        out.defs.extend(dsect_defs);
    } else if !stem.is_empty() {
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

impl Index {
    /// Look up a unique HLASM `CSECT`/`RSECT`/`ENTRY` definition by upper-case name.
    pub(super) fn entry(&self, name: &str) -> Option<usize> {
        match self.entries.get(&name.to_ascii_uppercase())?.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    }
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
                ("WORKAREA", "type", "DSECT WORKAREA"),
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

    #[test]
    fn regression_759_macro_dsect_resumed_csect_using_utf8_and_quotes() {
        let src = concat!(
            "         MACRO\n",
            "         MYMAC\n",
            "         CALL  INMACRO\n",
            "         MEND\n",
            "MAIN     CSECT\n",
            "         USING MYBASE,12\n",
            "         DC    C'HELLO                                                 X\n",
            "               WORLD '  remark after quote\n",
            "WORK     DSECT\n",
            "FLD      DS    CL4\n",
            "MAIN     CSECT\n",
            "         CALL  AFTER\n",
        );
        let f = scan(src, "asm/MAIN.hlasm");
        let defs: Vec<(&str, &str, &str)> = f
            .defs
            .iter()
            .map(|d| (d.name.as_str(), d.kind, d.signature.as_str()))
            .collect();
        assert_eq!(
            defs,
            [
                ("MAIN", "function", "CSECT MAIN"),
                ("WORK", "type", "DSECT WORK"),
            ]
        );
        let calls: Vec<(&str, &str)> = f
            .calls
            .iter()
            .map(|c| (c.qualifier.as_str(), c.name.as_str()))
            .collect();
        assert_eq!(calls, [("HLASM_USING", "MYBASE"), ("HLASM_CALL", "AFTER")]);

        // UTF-8 in cols 1-72 + alphanumeric ID in cols 73-80
        let mut utf8_line = String::from("         DC    C'é");
        while utf8_line.chars().count() < 71 {
            utf8_line.push(' ');
        }
        utf8_line.push('X');
        utf8_line.push_str("ID000010");
        assert_eq!(utf8_line.chars().count(), 80);
        let (stripped, cont) = strip_80col_seq(&utf8_line, true);
        assert!(cont, "UTF-8 line should detect col-72 continuation");
        assert_eq!(stripped.chars().count(), 71);

        // Multi-line /* ... */ comment in .s file must not sniff as HLASM
        let c_comment =
            b"/*\n * CSECT mentioned in block comment\n */\n.global main\nmain:\n    ret\n";
        assert!(!looks_like_hlasm(c_comment));
    }
}
