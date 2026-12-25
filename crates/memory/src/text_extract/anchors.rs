//! Code anchors: repo-relative paths, issue references and backticked symbols.

use super::errors::{bounded_error_slice, error_signatures_from_stripped};
use super::{for_each_backtick_span, strip_line_suffix, strip_urls};
use crate::{HashSet, MAX_AUTO_ANCHORS, anchor};

const KNOWN_PATH_PREFIXES: &[&str] = &[
    "src/",
    "crates/",
    "bench/",
    "apps/",
    "docs/",
    "scripts/",
    "tests/",
    "installer/",
    "rules/",
    ".github/",
];

const KNOWN_PATH_EXTENSIONS: &[&str] = &[
    "rs", "py", "js", "jsx", "ts", "tsx", "mjs", "cjs", "md", "toml", "json", "jsonl", "yaml",
    "yml", "sql", "sh", "ps1", "html", "css", "scss", "c", "h", "cpp", "hpp", "java", "go", "txt",
    "lock", "cfg", "ini", "xml", "svg",
];

pub(crate) const KNOWN_ROOT_FILES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "README.md",
    "CHANGELOG.md",
    "Makefile",
    "Dockerfile",
];

/// A relative path that cannot leave the repository root: non-empty, not absolute, not a Windows
/// drive path, and with no empty, `.` or `..` segment. The one path-safety check for anchors, sweep
/// and path extraction.
pub(crate) fn is_safe_repo_rel_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.starts_with('\\')
        && !path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        && !(path.len() >= 2
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':')
}

pub(crate) fn is_valid_path_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(crate) fn has_known_extension(file: &str) -> bool {
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && stem.bytes().any(|b| b.is_ascii_alphabetic())
        && KNOWN_PATH_EXTENSIONS
            .iter()
            .any(|e| ext.eq_ignore_ascii_case(e))
}

fn extract_path_candidate(raw_token: &str) -> Option<String> {
    let trimmed = raw_token
        .trim_start_matches(|c: char| {
            matches!(
                c,
                '`' | '\'' | '"' | '(' | '[' | '{' | '<' | ',' | ';' | '!' | '?'
            )
        })
        .trim_end_matches(|c: char| {
            matches!(
                c,
                '`' | '\'' | '"' | ')' | ']' | '}' | '>' | ',' | ';' | '!' | '?' | '.' | ':'
            )
        });
    let trimmed = strip_line_suffix(trimmed);
    if trimmed.is_empty() || trimmed.contains("://") {
        return None;
    }
    let norm: std::borrow::Cow<'_, str> = if trimmed.contains('\\') {
        std::borrow::Cow::Owned(trimmed.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    };
    let norm = norm.trim_start_matches("./");
    // Rejects absolute paths, Windows drive paths (e.g. C:/...) and `.`/`..`/empty segments.
    let norm = norm.trim_end_matches('/');
    if !is_safe_repo_rel_path(norm) {
        return None;
    }
    if norm.contains('/') {
        let mut count = 0usize;
        let mut last = "";
        for seg in norm.split('/') {
            if !is_valid_path_segment(seg) {
                return None;
            }
            count += 1;
            last = seg;
        }
        if count < 2 {
            return None;
        }
        let known_prefix = KNOWN_PATH_PREFIXES.iter().any(|p| norm.starts_with(p));
        if !known_prefix && !has_known_extension(last) {
            return None;
        }
        return anchor(norm);
    }
    if KNOWN_ROOT_FILES.contains(&norm)
        || (is_valid_path_segment(norm) && has_known_extension(norm))
    {
        return anchor(norm);
    }
    None
}

pub(crate) fn is_ident_part(part: &str) -> bool {
    let bytes = part.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn extract_backtick_symbol(inner: &str) -> Option<String> {
    let s = inner.trim();
    if s.is_empty() || s.chars().any(char::is_whitespace) || s.contains('/') || s.contains('\\') {
        return None;
    }
    let s = s.strip_suffix("()").unwrap_or(s);
    if s.len() < 4 || s.len() > 120 || !(s.contains("::") || s.contains('_')) {
        return None;
    }
    if has_known_extension(s) || KNOWN_ROOT_FILES.contains(&s) {
        return None;
    }
    if s.split("::").all(is_ident_part) && s.bytes().any(|b| b.is_ascii_alphabetic()) {
        return anchor(s);
    }
    None
}

fn push_anchor(out: &mut Vec<String>, seen: &mut HashSet<String>, cand: String) {
    if out.len() < MAX_AUTO_ANCHORS && seen.insert(cand.clone()) {
        out.push(cand);
    }
}

/// Extract deterministic, scope-safe anchors from memory text (#512):
/// - repo-relative file paths (`\` -> `/`, rejecting URLs and version strings)
/// - issue/PR references (`#NNN` with 2-6 digits, rejecting hex colors and `#1` noise)
/// - unambiguous backticked code symbols (containing `::` or `_`, `>= 4` chars)
///
/// Capped at `MAX_AUTO_ANCHORS` (16) and deduplicated in deterministic order.
#[must_use]
pub fn extract_text_anchors(text: &str) -> Vec<String> {
    let cleaned = strip_urls(text);
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // 1. Repo-relative file paths
    for tok in cleaned.split_whitespace() {
        if let Some(p) = extract_path_candidate(tok) {
            push_anchor(&mut out, &mut seen, p);
            if out.len() >= MAX_AUTO_ANCHORS {
                return out;
            }
        }
    }

    // 2. Issue / PR references (#NNN, 2-6 digits)
    let bytes = cleaned.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'#' {
            continue;
        }
        let prev_ok = i == 0
            || cleaned[..i].chars().next_back().is_some_and(|c| {
                c.is_whitespace() || matches!(c, '(' | '[' | '{' | '/' | '`' | '"' | '\'' | ',')
            });
        if !prev_ok {
            continue;
        }
        let rest = &bytes[i + 1..];
        let digits_len = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        if !(2..=6).contains(&digits_len) {
            continue;
        }
        let next_ok = rest
            .get(digits_len)
            .is_none_or(|&c| !(c.is_ascii_alphanumeric() || c == b'_'));
        if !next_ok {
            continue;
        }
        if let Some(a) = anchor(&cleaned[i..i + 1 + digits_len]) {
            push_anchor(&mut out, &mut seen, a);
            if out.len() >= MAX_AUTO_ANCHORS {
                return out;
            }
        }
    }

    // 3. Explicit backticked code identifiers / symbols
    for_each_backtick_span(&cleaned, |inner| {
        if out.len() < MAX_AUTO_ANCHORS
            && let Some(sym) = extract_backtick_symbol(inner)
        {
            push_anchor(&mut out, &mut seen, sym);
        }
    });
    if out.len() >= MAX_AUTO_ANCHORS {
        return out;
    }

    // 4. Normalized failure / error signatures (#84)
    // `cleaned` is already URL-free, so skip the second `strip_urls` pass.
    for sig in error_signatures_from_stripped(&bounded_error_slice(&cleaned)) {
        push_anchor(&mut out, &mut seen, sig);
    }

    out
}
