//! Shared line-scanner helpers for mainframe languages (COBOL, JCL, and HLASM).

use super::{Call, Def};

/// Signature prefix marking a definition that stands for a copybook or macro file.
pub(super) const COPYBOOK_SIG: &str = "COPYBOOK ";

/// A file name's stem and its extension in lower case, from a path with `/` or `\`.
pub(super) fn stem_ext(path: &str) -> (&str, String) {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, ext.to_ascii_lowercase()),
        _ => (name, String::new()),
    }
}

/// Return the single index when `items` has length 1 (precision over recall).
pub(super) fn unique_idx(items: Option<&Vec<usize>>) -> Option<usize> {
    match items?.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

/// Build a file-spanning `type` [`Def`] representing a mainframe copybook or macro file.
pub(super) fn make_copybook_def(name: String, last_row: i32) -> Def {
    let end = name.chars().count() as i32;
    let mut def = Def::new(
        name.clone(),
        "type",
        [0, 0, 0, end],
        [0, 0, last_row, 1000],
        format!("{COPYBOOK_SIG}{name}"),
    );
    def.owner = None;
    def
}

/// Strip a trailing `\r` and 80-column sequence numbers for one mainframe card line.
pub(super) fn card_line(raw_line: &str, require_col71_space_for_72_len: bool) -> (&str, bool) {
    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    strip_80col_seq(line, require_col71_space_for_72_len)
}

/// Push `cur` onto `stmts` if present, clearing `cur`.
pub(super) fn flush_stmt<T>(cur: &mut Option<T>, stmts: &mut Vec<T>) {
    if let Some(s) = cur.take() {
        stmts.push(s);
    }
}

/// Strip 80-column sequence numbers (cols 73-80) when present, returning `(content, col72_cont)`.
///
/// Counts Unicode characters (columns) rather than raw byte indices so multi-byte UTF-8 in
/// columns 1-72 never misaligns column 72. When `require_col71_space_for_72_len` is `true`
/// (HLASM), a 72-column line only triggers continuation if column 71 is whitespace and column 72
/// is non-whitespace, and the returned slice excludes column 72. Otherwise (JCL), columns 1-72
/// are returned for 73..=80-column lines with trailing sequence/ID fields.
pub(super) fn strip_80col_seq(line: &str, require_col71_space_for_72_len: bool) -> (&str, bool) {
    let mut char_count = 0usize;
    let mut c70 = None;
    let mut c71 = None;
    let mut b71 = 0usize;
    let mut b72 = 0usize;
    for (byte_idx, ch) in line.char_indices() {
        match char_count {
            70 => c70 = Some(ch),
            71 => {
                c71 = Some(ch);
                b71 = byte_idx;
            }
            72 => b72 = byte_idx,
            _ => {}
        }
        char_count += 1;
    }
    let keep = if require_col71_space_for_72_len {
        b71
    } else {
        b72
    };
    if char_count > 72
        && char_count <= 80
        && line[b72..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c.is_ascii_whitespace())
    {
        let cont = c71.is_some_and(|c| !c.is_ascii_whitespace());
        (&line[..keep], cont)
    } else if require_col71_space_for_72_len
        && char_count == 72
        && c71.is_some_and(|c| !c.is_ascii_whitespace())
        && c70.is_some_and(|c| c.is_ascii_whitespace())
    {
        (&line[..b71], true)
    } else {
        (line, false)
    }
}

/// Return the operand slice up to the first unquoted whitespace, preserving `in_quotes` across continuations.
pub(super) fn operand_slice_with_quote<'a>(s: &'a str, in_quotes: &mut bool) -> &'a str {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            if *in_quotes && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            *in_quotes = !*in_quotes;
        } else if !*in_quotes && b.is_ascii_whitespace() {
            return &s[..i];
        }
        i += 1;
    }
    s
}

/// Return the operand slice up to the first unquoted whitespace (where inline comments/remarks start).
pub(super) fn operand_slice(s: &str) -> &str {
    let mut in_quotes = false;
    operand_slice_with_quote(s, &mut in_quotes)
}

/// Byte-offset spans of top-level comma-separated operands (outside parentheses and single quotes).
pub(super) fn split_operand_spans(ops: &str) -> Vec<(usize, usize)> {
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
                    out.push((start, i));
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    out.push((start, ops.len()));
    out
}

/// Split operands at top-level commas (outside parentheses and single quotes).
pub(super) fn split_operands(ops: &str) -> Vec<&str> {
    split_operand_spans(ops)
        .into_iter()
        .filter_map(|(s, e)| {
            let part = ops[s..e].trim();
            (!part.is_empty()).then_some(part)
        })
        .collect()
}

/// Unquote a single-quoted mainframe literal, unescaping doubled `''` quotes.
pub(super) fn unquote_single(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        t[1..t.len() - 1].replace("''", "'")
    } else {
        t.to_string()
    }
}

/// Build a single-line [`Def`] for mainframe line-scanned symbols.
pub(super) fn make_line_def(
    name: String,
    kind: &'static str,
    row: i32,
    col: i32,
    end: i32,
    signature: String,
    owner: Option<String>,
) -> Def {
    let mut def = Def::new(
        name,
        kind,
        [row, col, row, end],
        [row, 0, row, 1000],
        signature,
    );
    def.owner = owner;
    def
}

/// Build a [`Call`] for mainframe line-scanned references.
pub(super) fn make_line_call(name: String, qualifier: &'static str, range: [i32; 4]) -> Call {
    Call::new(name, qualifier.to_string(), range)
}
