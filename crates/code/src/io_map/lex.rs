//! Lightweight comment stripping, string-literal scanning, and Rust syntax helpers.

use std::borrow::Cow;

fn rust_char_literal_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'\'') {
        return None;
    }
    if bytes.get(start + 1) == Some(&b'\\') {
        let mut i = start + 2;
        let limit = (start + 16).min(bytes.len());
        while i < limit {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            if bytes[i] == b'\n' {
                return None;
            }
            i += 1;
        }
        return None;
    }
    let ch = s.get(start + 1..)?.chars().next()?;
    if ch == '\'' || ch == '\\' || ch == '\n' {
        return None;
    }
    let after = start + 1 + ch.len_utf8();
    (bytes.get(after) == Some(&b'\'')).then_some(after + 1)
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by strip_comments unit tests")
)]
pub(super) fn strip_comments<'a>(
    line: &'a str,
    is_py: bool,
    is_sql: bool,
    in_block: &mut bool,
) -> Cow<'a, str> {
    strip_comments_lang(line, is_py, is_sql, false, in_block)
}

pub(super) fn strip_comments_lang<'a>(
    line: &'a str,
    is_py: bool,
    is_sql: bool,
    is_rust: bool,
    in_block: &mut bool,
) -> Cow<'a, str> {
    if !*in_block {
        let bytes = line.as_bytes();
        let has_opener = if is_py {
            bytes.contains(&b'#')
        } else {
            line.contains("/*") || line.contains(if is_sql { "--" } else { "//" })
        };
        if !has_opener {
            return Cow::Borrowed(line);
        }
    }
    Cow::Owned(strip_comments_scan_lang(
        line, is_py, is_sql, is_rust, in_block,
    ))
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by strip_comments unit tests")
)]
pub(super) fn strip_comments_scan(
    line: &str,
    is_py: bool,
    is_sql: bool,
    in_block: &mut bool,
) -> String {
    strip_comments_scan_lang(line, is_py, is_sql, false, in_block)
}

fn strip_comments_scan_lang(
    line: &str,
    is_py: bool,
    is_sql: bool,
    is_rust: bool,
    in_block: &mut bool,
) -> String {
    if is_py {
        let mut out = String::with_capacity(line.len());
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for ch in line.chars() {
            if let Some(q) = quote {
                out.push(ch);
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            } else if ch == '#' {
                break;
            } else {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                }
                out.push(ch);
            }
        }
        return out;
    }

    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    while i < bytes.len() {
        if *in_block {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            let b = bytes[i];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            if let Some(ch) = line[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        if is_sql && i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            break;
        }
        if !is_sql && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'"'
            || bytes[i] == b'`'
            || (bytes[i] == b'\'' && (!is_rust || rust_char_literal_end(line, i).is_some()))
        {
            quote = Some(bytes[i]);
        }
        if let Some(ch) = line[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

pub(super) fn count_braces(line: &str) -> i32 {
    let mut delta = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut iter = line.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
        } else {
            match ch {
                '"' => quote = Some('"'),
                '\'' => {
                    if let Some(end) = rust_char_literal_end(line, idx) {
                        while let Some(&(next_idx, _)) = iter.peek() {
                            if next_idx < end {
                                iter.next();
                            } else {
                                break;
                            }
                        }
                    }
                }
                '{' => delta += 1,
                '}' => delta -= 1,
                _ => {}
            }
        }
    }
    delta
}

pub(super) fn parse_rust_enum_variant(trimmed: &str) -> Option<&str> {
    if trimmed.starts_with('#') || trimmed.starts_with('}') || trimmed.starts_with("pub ") {
        return None;
    }
    let ident_end = trimmed
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(trimmed.len());
    let ident = &trimmed[..ident_end];
    if ident.is_empty() || !ident.chars().next()?.is_ascii_uppercase() {
        return None;
    }
    let after = trimmed[ident_end..].trim_start();
    if after.is_empty()
        || after.starts_with('{')
        || after.starts_with('(')
        || after.starts_with(',')
    {
        Some(ident)
    } else {
        None
    }
}

pub(super) fn parse_rust_fn_name(trimmed: &str) -> Option<&str> {
    let pos = trimmed.find("fn ")?;
    let rest = &trimmed[pos + 3..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    (!name.is_empty()).then_some(name)
}

pub(super) fn to_kebab_case(pascal: &str) -> String {
    let mut out = String::with_capacity(pascal.len() + 4);
    for (i, ch) in pascal.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Extract the first quoted string literal immediately following `prefix` (skipping spaces/whitespace).
pub(super) fn find_call_string_args<'a>(line: &'a str, needle: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        if let Some(s) = first_string_literal(after) {
            out.push(s);
        }
        rest = after;
    }
    out
}

pub(super) fn first_string_literal(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    // Allow optional Rust raw string `r"..."` or Python `f"..."`/`r"..."`/`b"..."`
    let trimmed = trimmed
        .strip_prefix("r\"")
        .map(|r| (b'"', r))
        .or_else(|| trimmed.strip_prefix('"').map(|r| (b'"', r)))
        .or_else(|| trimmed.strip_prefix('\'').map(|r| (b'\'', r)))
        .or_else(|| trimmed.strip_prefix('`').map(|r| (b'`', r)));
    let (quote, rest) = trimmed?;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return Some(&rest[..i]);
        }
        i += 1;
    }
    None
}

pub(super) fn all_string_literals_in(s: &str, is_rust: bool) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let q = bytes[i];
        if is_rust && q == b'\'' {
            if let Some(end) = rust_char_literal_end(s, i) {
                i = end;
            } else {
                i += 1;
            }
            continue;
        }
        if q == b'"' || q == b'\'' || q == b'`' {
            let start = i + 1;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    out.push(&s[start..i]);
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}
