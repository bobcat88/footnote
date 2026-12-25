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

fn strip_urls(text: &str) -> std::borrow::Cow<'_, str> {
    #[cfg(test)]
    STRIP_URL_CALLS.with(|c| c.set(c.get() + 1));
    let mut out: Option<String> = None;
    let mut copied_from = 0;
    let mut search = 0;
    while let Some(rel) = text[search..].find("://") {
        let colon = search + rel;
        let prefix = &text[copied_from..colon];
        let scheme_len = if prefix.ends_with("https") {
            5
        } else if prefix.ends_with("http") || prefix.ends_with("file") {
            4
        } else if prefix.ends_with("ftp") {
            3
        } else {
            search = colon + 3;
            continue;
        };
        let scheme_start = colon - scheme_len;
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.push_str(&text[copied_from..scheme_start]);
        let after = &text[scheme_start..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\'' | '`'))
            .unwrap_or(after.len());
        buf.extend(std::iter::repeat_n(' ', end));
        copied_from = scheme_start + end;
        search = copied_from;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[copied_from..]);
            std::borrow::Cow::Owned(buf)
        }
        None => std::borrow::Cow::Borrowed(text),
    }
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

#[cfg(test)]
mod perf_979_parity {
    use super::*;
    use std::borrow::Cow;

    #[test]
    fn strip_urls_borrows_without_urls_and_handles_unknown_schemes() {
        let plain = "no links here, only custom://ignored/path and src/lib.rs";
        let res = strip_urls(plain);
        assert!(matches!(res, Cow::Borrowed(_)));
        assert_eq!(&*res, plain);

        let mixed = "custom://keep https://example.com/a/b)http://foo.bar/c ok";
        let stripped = strip_urls(mixed);
        assert!(matches!(stripped, Cow::Owned(_)));
        assert!(stripped.starts_with("custom://keep "));
        assert!(!stripped.contains("example.com"));
        assert!(!stripped.contains("foo.bar"));
        assert!(stripped.ends_with(" ok"));
    }

    #[test]
    fn extract_text_anchors_exits_early_at_cap() {
        let mut text = String::new();
        for i in 0..20 {
            text.push_str(&format!("src/file_{i}.rs "));
        }
        text.push_str("#1234 `my_symbol_name` error[E0308]: mismatched types");
        let anchors = extract_text_anchors(&text);
        assert_eq!(anchors.len(), crate::MAX_AUTO_ANCHORS);
        assert_eq!(anchors[0], "src/file_0.rs");
        assert_eq!(anchors[15], "src/file_15.rs");
    }

    #[test]
    fn extract_exit_code_respects_marker_priority_and_is_zero_alloc() {
        // Warm up OnceLock automaton.
        assert_eq!(extract_exit_code_from_text("exit code 1"), Some(1));

        let sample = "first return code: 9 then exited with status 7 then exit code 101";
        let (code, allocs) =
            crate::test_alloc::count_allocs(|| extract_exit_code_from_text(sample));
        assert_eq!(code, Some(101));
        assert_eq!(allocs, 0, "extract_exit_code_from_text allocated {allocs}");

        let overlap = "child EXITED WITH CODE 42";
        assert_eq!(extract_exit_code_from_text(overlap), Some(42));
    }

    #[test]
    fn windows_backslash_frames_skip_stdlib_and_node_modules() {
        let py = "Traceback (most recent call last):\n\
                  File \"D:\\repo\\src\\runner.py\", line 12, in run_worker\n\
                  File \"C:\\Python312\\Lib\\site-packages\\pkg\\mod.py\", line 9, in helper\n\
                  RuntimeError: boom";
        let py_sigs = extract_error_signatures(py);
        assert!(py_sigs.contains(&"err:exc:runtimeerror:run_worker".to_string()));
        assert!(!py_sigs.contains(&"err:exc:runtimeerror:helper".to_string()));

        let js = "TypeError: bad\n\
                  at handle (C:\\app\\node_modules\\pkg\\index.js:1:1)\n\
                  at parseReq (C:\\app\\src\\req.js:10:2)";
        let js_sigs = extract_error_signatures(js);
        assert!(js_sigs.contains(&"err:exc:typeerror:parsereq".to_string()));
        assert!(!js_sigs.contains(&"err:exc:typeerror:handle".to_string()));
    }
}
