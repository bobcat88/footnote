//! Shared line-scanner helpers for mainframe languages (JCL and HLASM).

use super::{Call, Def};

/// Strip 80-column sequence numbers (cols 73-80) when present, returning `(content, col72_cont)`.
///
/// When `require_col71_space_for_72_len` is `true` (HLASM), a 72-byte line only triggers
/// continuation if column 71 is whitespace and column 72 is non-whitespace, and the returned
/// slice excludes column 72 (`&line[..71]`). Otherwise (JCL), `&line[..72]` is returned for
/// >72..=80 byte lines with trailing sequence numbers.
pub(super) fn strip_80col_seq(line: &str, require_col71_space_for_72_len: bool) -> (&str, bool) {
    let bytes = line.as_bytes();
    let keep = if require_col71_space_for_72_len {
        71
    } else {
        72
    };
    if bytes.len() > 72
        && bytes.len() <= 80
        && line.is_char_boundary(keep)
        && bytes[72..]
            .iter()
            .all(|b| b.is_ascii_digit() || b.is_ascii_whitespace())
    {
        let cont = !bytes[71].is_ascii_whitespace();
        (&line[..keep], cont)
    } else if require_col71_space_for_72_len
        && bytes.len() == 72
        && line.is_char_boundary(71)
        && !bytes[71].is_ascii_whitespace()
        && bytes[70].is_ascii_whitespace()
    {
        (&line[..71], true)
    } else {
        (line, false)
    }
}

/// Return the operand slice up to the first unquoted whitespace (where inline comments/remarks start).
pub(super) fn operand_slice(s: &str) -> &str {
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
pub(super) fn split_operands(ops: &str) -> Vec<&str> {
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
