//! Text extraction: code anchors, error signatures and command tools.

mod anchors;
mod commands;
mod errors;

pub use anchors::extract_text_anchors;
pub use commands::{extract_exit_code_from_text, normalize_command_tool};
pub use errors::{extract_command_failure_signatures, extract_error_signatures};

pub(crate) use anchors::{
    KNOWN_ROOT_FILES, has_known_extension, is_ident_part, is_safe_repo_rel_path,
    is_valid_path_segment,
};
#[cfg(test)]
pub(crate) use errors::MAX_ERROR_SCAN_BYTES;
pub(crate) use errors::{fts_probe_tokens_for_tier1, sig_specificity};

#[cfg(test)]
thread_local! {
    /// How many times `strip_urls` ran on this thread (tests count passes).
    static STRIP_URL_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn strip_urls(text: &str) -> String {
    #[cfg(test)]
    STRIP_URL_CALLS.with(|c| c.set(c.get() + 1));
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = ["http://", "https://", "ftp://", "file://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\'' | '`'))
            .unwrap_or(after.len());
        for _ in 0..end {
            out.push(' ');
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn strip_line_suffix(s: &str) -> &str {
    // Strip trailing `#L123` / `#L123-L456`
    let s = if let Some(hash) = s.rfind("#L") {
        let tail = &s[hash + 2..];
        if !tail.is_empty()
            && tail
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'-' || b == b'L')
        {
            &s[..hash]
        } else {
            s
        }
    } else {
        s
    };
    // Strip trailing `:123`, `:123:45`, or `:123-456`
    let mut base = s;
    for _ in 0..2 {
        if let Some(colon) = base.rfind(':') {
            let tail = &base[colon + 1..];
            let is_line_or_range = !tail.is_empty()
                && (tail.bytes().all(|b| b.is_ascii_digit())
                    || tail.split_once('-').is_some_and(|(a, b)| {
                        !a.is_empty()
                            && !b.is_empty()
                            && a.bytes().all(|c| c.is_ascii_digit())
                            && b.bytes().all(|c| c.is_ascii_digit())
                    }));
            if is_line_or_range {
                base = &base[..colon];
                continue;
            }
        }
        break;
    }
    base
}

/// Call `f` with the text between each pair of backticks in `text` (an unpaired trailing backtick ends
/// the scan).
fn for_each_backtick_span(text: &str, mut f: impl FnMut(&str)) {
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        f(&after[..end]);
        rest = &after[end + 1..];
    }
}

fn sanitize_sig_part(raw: &str) -> Option<String> {
    let trimmed = raw.trim_matches(|c: char| {
        matches!(
            c,
            '\'' | '"'
                | '`'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | ','
                | ';'
                | ':'
                | '.'
                | '!'
                | '?'
        )
    });
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_underscore = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if matches!(ch, '_' | '-' | '.') {
            if !prev_underscore && !out.is_empty() {
                out.push('_');
                prev_underscore = true;
            }
        } else {
            return None;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.len() < 2 || !out.bytes().any(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests;
