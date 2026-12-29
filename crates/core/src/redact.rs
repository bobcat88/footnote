// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Deterministic, zero-allocation-on-clean-input local credential detector and redactor.
//!
//! Operates strictly on exact UTF-8 byte offsets in `text` (never indexing `text` with offsets
//! derived from `to_lowercase()`, which can grow characters such as `'İ'`).

use std::borrow::Cow;
use std::sync::OnceLock;

/// Replacement token written in place of detected credential spans.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Maximum byte window scanned after a PEM private key header for its closing footer.
const MAX_PEM_BLOCK_BYTES: usize = 64 * 1024;

/// Maximum byte length between `-----BEGIN ` and `PRIVATE KEY-----` on a header line.
const MAX_PEM_LABEL_BYTES: usize = 64;

/// Credential prefixes, in the order of the match indices used by [`secret_prefix_match_len`].
const SECRET_PREFIXES: [&str; 10] = [
    "AKIA",
    "ASIA",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "sk-",
    "eyJ",
];

/// Vendor credential prefixes merged into [`secret_prefix_automaton`], with minimum tail length
/// and extra tail bytes allowed beside ASCII alphanumerics: GitLab, Slack, Google, npm and Stripe.
const VENDOR_PREFIXES: [(&str, usize, &[u8]); 13] = [
    ("glpat-", 20, b"_-"),
    ("xoxb-", 10, b"-"),
    ("xoxp-", 10, b"-"),
    ("xoxa-", 10, b"-"),
    ("xoxs-", 10, b"-"),
    ("AIza", 35, b"_-"),
    ("npm_", 30, b""),
    ("sk_live_", 16, b""),
    ("sk_test_", 16, b""),
    ("rk_live_", 16, b""),
    ("rk_test_", 16, b""),
    ("pk_live_", 16, b""),
    ("pk_test_", 16, b""),
];

/// Name stems that make an identifier a credential name (`MYSQL_PASSWORD`, `"client_secret"`).
const SECRET_NAME_STEMS: [&str; 12] = [
    "secret",
    "token",
    "password",
    "passwd",
    "passphrase",
    "credential",
    "api_key",
    "api-key",
    "apikey",
    "private_key",
    "private-key",
    "privatekey",
];

/// Suffix segments that identify non-secret metadata fields when separated by `_`, `-`, or camelCase.
const METADATA_KEY_SUFFIXES: [&str; 29] = [
    "file", "path", "dir", "env", "var", "url", "uri", "endpoint", "host", "header", "type",
    "kind", "mode", "format", "schema", "policy", "helper", "handler", "count", "limit", "budget",
    "len", "length", "size", "ttl", "timeout", "enabled", "required", "optional",
];

const KW_PEM: u32 = 1 << 0;
const KW_URL: u32 = 1 << 1;
const KW_AUTH: u32 = 1 << 2;
const KW_KV_STEM: u32 = 1 << 3;

const CREDENTIAL_PREFILTER: &[(&str, u32)] = &[
    ("-----begin ", KW_PEM),
    ("://", KW_URL),
    ("authorization", KW_AUTH),
    ("secret", KW_KV_STEM),
    ("token", KW_KV_STEM),
    ("password", KW_KV_STEM),
    ("passwd", KW_KV_STEM),
    ("passphrase", KW_KV_STEM),
    ("credential", KW_KV_STEM),
    ("api_key", KW_KV_STEM),
    ("api-key", KW_KV_STEM),
    ("apikey", KW_KV_STEM),
    ("private_key", KW_KV_STEM),
    ("private-key", KW_KV_STEM),
    ("privatekey", KW_KV_STEM),
];

#[inline]
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn keyword_left_ok(bytes: &[u8], start: usize) -> bool {
    start == 0 || !bytes[start - 1].is_ascii_alphanumeric()
}

#[expect(
    clippy::expect_used,
    reason = "static credential prefix list is infallible"
)]
fn secret_prefix_automaton() -> &'static aho_corasick::AhoCorasick {
    static AC: OnceLock<aho_corasick::AhoCorasick> = OnceLock::new();
    AC.get_or_init(|| {
        aho_corasick::AhoCorasick::builder()
            .match_kind(aho_corasick::MatchKind::Standard)
            .build(
                SECRET_PREFIXES
                    .into_iter()
                    .chain(VENDOR_PREFIXES.iter().map(|&(p, _, _)| p)),
            )
            .expect("static credential prefixes build")
    })
}

#[expect(
    clippy::expect_used,
    reason = "static credential prefilter list is infallible"
)]
fn credential_prefilter_automaton() -> &'static aho_corasick::AhoCorasick {
    static AC: OnceLock<aho_corasick::AhoCorasick> = OnceLock::new();
    AC.get_or_init(|| {
        aho_corasick::AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .match_kind(aho_corasick::MatchKind::Standard)
            .build(CREDENTIAL_PREFILTER.iter().map(|&(p, _)| p))
            .expect("static credential prefilter builds")
    })
}

#[expect(
    clippy::expect_used,
    reason = "static authorization header needle is infallible"
)]
fn authorization_automaton() -> &'static aho_corasick::AhoCorasick {
    static AC: OnceLock<aho_corasick::AhoCorasick> = OnceLock::new();
    AC.get_or_init(|| {
        aho_corasick::AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .match_kind(aho_corasick::MatchKind::Standard)
            .build(["authorization"])
            .expect("static authorization automaton builds")
    })
}

#[expect(
    clippy::expect_used,
    reason = "static credential stem list is infallible"
)]
fn kv_stem_automaton() -> &'static aho_corasick::AhoCorasick {
    static AC: OnceLock<aho_corasick::AhoCorasick> = OnceLock::new();
    AC.get_or_init(|| {
        aho_corasick::AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .match_kind(aho_corasick::MatchKind::Standard)
            .build(SECRET_NAME_STEMS)
            .expect("static credential stems build")
    })
}

/// Returns the byte length of the credential starting at the beginning of `rest` for `pattern`,
/// or `None` when the candidate fails length or charset validation.
fn secret_prefix_match_len(pattern: usize, rest: &str) -> Option<usize> {
    let b = rest.as_bytes();
    let tail_len = |from: usize, extra: &[u8]| {
        b.get(from..)
            .unwrap_or(&[])
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || extra.contains(c))
            .count()
    };
    match pattern {
        // AKIA / ASIA: exactly 20 uppercase-or-digit characters, then a non-word byte or the end.
        0 | 1 => (b.len() >= 20
            && b[4..20]
                .iter()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && (b.len() == 20 || !is_word_byte(b[20])))
        .then_some(20),
        2..=6 => {
            let tail = tail_len(4, b"");
            (tail >= 20).then_some(4 + tail)
        }
        7 => {
            const PREFIX_LEN: usize = "github_pat_".len();
            let tail = tail_len(PREFIX_LEN, b"_");
            (tail >= 20).then_some(PREFIX_LEN + tail)
        }
        8 => {
            let after = &rest[3..];
            let sub_len = ["ant-", "proj-", "live-", "test-"]
                .iter()
                .find_map(|sub| after.starts_with(sub).then_some(sub.len()))
                .unwrap_or(0);
            let tail = tail_len(3 + sub_len, b"_-");
            (tail >= 20).then_some(3 + sub_len + tail)
        }
        // JWT: three dot-separated base64url parts.
        9 => {
            let len = b
                .iter()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(**c, b'_' | b'-' | b'.'))
                .count();
            let tok = rest[..len].trim_end_matches('.');
            let mut parts = tok.split('.');
            matches!(
                (parts.next(), parts.next(), parts.next(), parts.next()),
                (Some(p1), Some(p2), Some(p3), None)
                    if p1.len() >= 13
                        && p2.starts_with("eyJ")
                        && p2.len() >= 13
                        && p3.len() >= 10
            )
            .then_some(tok.len())
        }
        _ => {
            let (prefix, min_tail, extra) = VENDOR_PREFIXES[pattern - SECRET_PREFIXES.len()];
            let tail = tail_len(prefix.len(), extra);
            (tail >= min_tail).then_some(prefix.len() + tail)
        }
    }
}

fn scan_secret_prefixes(text: &str, mut out: Option<&mut Vec<(usize, usize)>>) -> bool {
    let b = text.as_bytes();
    let mut found = false;
    // Overlapping search: a prefix rejected at one position must not hide one starting inside it.
    for m in secret_prefix_automaton().find_overlapping_iter(text) {
        let i = m.start();
        if (i == 0 || !is_word_byte(b[i - 1]))
            && let Some(len) = secret_prefix_match_len(m.pattern().as_usize(), &text[i..])
        {
            found = true;
            match out.as_deref_mut() {
                Some(spans) => spans.push((i, i + len)),
                None => return true,
            }
        }
    }
    found
}

/// Returns `true` when `text` contains a known credential or vendor token prefix at a left word
/// boundary with a valid tail. Performs no heap allocation.
#[must_use]
pub fn has_secret_prefix(text: &str) -> bool {
    scan_secret_prefixes(text, None)
}

fn credential_prefilter_flags(text: &str) -> u32 {
    if !text.is_ascii() {
        return u32::MAX;
    }
    let mut flags = 0u32;
    for m in credential_prefilter_automaton().find_overlapping_iter(text) {
        flags |= CREDENTIAL_PREFILTER[m.pattern().as_usize()].1;
    }
    flags
}

fn is_pem_label(label: &str) -> bool {
    label.len() <= MAX_PEM_LABEL_BYTES
        && label
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b' ')
}

/// Finds the end offset of a line starting at `pos` (excluding `\r`/`\n`) and the start of the
/// following line (or `text.len()`).
fn split_line_at(text: &str, pos: usize) -> (usize, usize) {
    let rest = &text[pos..];
    match rest.find('\n') {
        Some(rel) => {
            let line_end = pos + rel;
            let content_end = if line_end > pos && text.as_bytes()[line_end - 1] == b'\r' {
                line_end - 1
            } else {
                line_end
            };
            (content_end, line_end + 1)
        }
        None => {
            let content_end = rest
                .strip_suffix('\r')
                .map_or(text.len(), |s| pos + s.len());
            (content_end, text.len())
        }
    }
}

const PEM_KEY_SUFFIXES: [&str; 2] = ["PRIVATE KEY BLOCK-----", "PRIVATE KEY-----"];

fn match_pem_suffix(line: &str) -> Option<(&str, &'static str)> {
    PEM_KEY_SUFFIXES
        .iter()
        .find_map(|&suf| line.find(suf).map(|idx| (&line[..idx], suf)))
}

fn is_pem_metadata_line(line: &str) -> bool {
    const PREFIXES: [&str; 7] = [
        "proc-type:",
        "dek-info:",
        "version:",
        "comment:",
        "messageid:",
        "hash:",
        "charset:",
    ];
    let trimmed = line.trim_start();
    PREFIXES.iter().any(|p| {
        trimmed
            .as_bytes()
            .get(..p.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(p.as_bytes()))
    })
}

fn is_pem_body_line(line: &str) -> bool {
    !line.is_empty()
        && line
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'=' | b'\\'))
}

fn find_pem_footer_end(
    text: &str,
    after_header: usize,
    expected_label: &str,
    expected_suffix: &str,
) -> Option<usize> {
    const END_PREFIX: &str = "-----END ";
    let window_end = text.floor_char_boundary(
        after_header
            .saturating_add(MAX_PEM_BLOCK_BYTES)
            .min(text.len()),
    );
    let mut search = after_header;
    while let Some(rel) = text[search..window_end].find(END_PREFIX) {
        let end_start = search + rel;
        let label_start = end_start + END_PREFIX.len();
        let (line_end, _) = split_line_at(text, label_start);
        let after_label = &text[label_start..line_end];
        if let Some(suf_rel) = after_label.find(expected_suffix)
            && &after_label[..suf_rel] == expected_label
        {
            return Some(label_start + suf_rel + expected_suffix.len());
        }
        search = label_start;
    }
    None
}

fn scan_pem_private_keys(text: &str, mut out: Option<&mut Vec<(usize, usize)>>) -> bool {
    const BEGIN_PREFIX: &str = "-----BEGIN ";
    let mut found = false;
    let mut search = 0;
    while let Some(rel) = text[search..].find(BEGIN_PREFIX) {
        let begin_start = search + rel;
        let label_start = begin_start + BEGIN_PREFIX.len();
        let (line_end, _) = split_line_at(text, label_start);
        let header_tail = &text[label_start..line_end];
        let Some((label, suffix)) = match_pem_suffix(header_tail) else {
            search = label_start;
            continue;
        };
        if !is_pem_label(label) {
            search = label_start;
            continue;
        }
        let header_end = label_start + label.len() + suffix.len();
        let is_pgp = suffix == "PRIVATE KEY BLOCK-----";
        let block_end =
            if let Some(footer_end) = find_pem_footer_end(text, header_end, label, suffix) {
                footer_end
            } else {
                // Unclosed/truncated PEM or PGP block: consume contiguous metadata/armor headers
                // (stepping over at most one blank line before the body) and base64 body lines,
                // stopping at the first blank line in the body or prose line.
                let mut end = header_end;
                let mut saw_metadata = false;
                let mut skipped_blank = false;
                let mut in_body = false;
                let (_, mut cursor) = split_line_at(text, header_end);
                while cursor < text.len() {
                    let (content_end, next_line) = split_line_at(text, cursor);
                    let line = text[cursor..content_end].trim();
                    if line.is_empty() {
                        if !in_body && !skipped_blank && (saw_metadata || is_pgp) {
                            skipped_blank = true;
                            cursor = next_line;
                            continue;
                        }
                        break;
                    }
                    if !in_body && is_pem_metadata_line(line) {
                        saw_metadata = true;
                        end = content_end;
                        cursor = next_line;
                        continue;
                    }
                    if is_pem_body_line(line) {
                        in_body = true;
                        end = content_end;
                        cursor = next_line;
                        continue;
                    }
                    break;
                }
                end
            };
        found = true;
        search = block_end;
        match out.as_deref_mut() {
            Some(spans) => spans.push((begin_start, block_end)),
            None => return true,
        }
    }
    found
}

fn is_redacted_token(raw: &str) -> bool {
    let Some(after) = raw.strip_prefix(REDACTED_PLACEHOLDER) else {
        return false;
    };
    after
        .trim_end_matches(['"', '\'', '`', ',', ';', ')', '}', ']'])
        .is_empty()
}

fn scan_url_credentials(text: &str, mut out: Option<&mut Vec<(usize, usize)>>) -> bool {
    let mut found = false;
    let mut search = 0;
    while let Some(rel) = text[search..].find("://") {
        let idx = search + rel;
        let scheme_ok = idx > 0
            && text[..idx]
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(*c, '+' | '.' | '-'))
                .count()
                >= 2;
        if scheme_ok {
            let auth_start = idx + 3;
            let auth = &text[auth_start..];
            let authority = auth
                .split([
                    '/', '?', '#', ' ', '\t', '\n', '\r', '"', '\'', ')', '>', ']', '}', ',',
                ])
                .next()
                .unwrap_or("");
            // `rsplit_once('@')` handles passwords containing literal `@`.
            if let Some((creds, host)) = authority.rsplit_once('@')
                && !host.is_empty()
                && let Some((user, pass)) = creds.split_once(':')
                && !user.is_empty()
                && user.len() <= 64
                && pass.len() >= 6
                && !pass.starts_with('<')
                && !pass.contains("**")
                && !is_var_reference(pass, false)
                && !pass.starts_with("{{")
                && !(pass.starts_with('%') && pass.ends_with('%'))
                && !pass.eq_ignore_ascii_case(REDACTED_PLACEHOLDER)
            {
                let pass_start = auth_start + user.len() + 1;
                let pass_end = pass_start + pass.len();
                found = true;
                match out.as_deref_mut() {
                    Some(spans) => spans.push((pass_start, pass_end)),
                    None => return true,
                }
            }
        }
        search = idx + 3;
    }
    found
}

pub fn skip_ascii_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

fn skip_optional_quote(bytes: &[u8], pos: usize) -> usize {
    if bytes.get(pos) == Some(&b'\\')
        && bytes
            .get(pos + 1)
            .is_some_and(|c| matches!(*c, b'"' | b'\''))
    {
        pos + 2
    } else if bytes
        .get(pos)
        .is_some_and(|c| matches!(*c, b'"' | b'\'' | b'`'))
    {
        pos + 1
    } else {
        pos
    }
}

fn scan_authorization_secrets(text: &str, mut out: Option<&mut Vec<(usize, usize)>>) -> bool {
    let b = text.as_bytes();
    let mut found = false;
    for m in authorization_automaton().find_overlapping_iter(text) {
        let start = m.start();
        if !keyword_left_ok(b, start) {
            continue;
        }
        let mut pos = skip_ascii_ws(b, m.end());
        pos = skip_optional_quote(b, pos);
        pos = skip_ascii_ws(b, pos);
        if b.get(pos) != Some(&b':') {
            continue;
        }
        pos = skip_ascii_ws(b, pos + 1);
        pos = skip_optional_quote(b, pos);
        pos = skip_ascii_ws(b, pos);
        let scheme_len = if b
            .get(pos..pos + 6)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"bearer"))
        {
            6
        } else if b
            .get(pos..pos + 5)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"basic"))
        {
            5
        } else {
            continue;
        };
        let after_scheme = pos + scheme_len;
        if !b.get(after_scheme).is_some_and(u8::is_ascii_whitespace) {
            continue;
        }
        let tok_start = skip_ascii_ws(b, after_scheme);
        let tok_len = b[tok_start..]
            .iter()
            .take_while(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(**c, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
            })
            .count();
        if tok_len >= 8 {
            found = true;
            match out.as_deref_mut() {
                Some(spans) => spans.push((tok_start, tok_start + tok_len)),
                None => return true,
            }
        }
    }
    found
}

/// Is `name` a token counter (`max_tokens`, `inputTokenCount`) rather than a credential name?
/// Anything also naming a password, secret, key or PIN is never a counter (#1037).
fn is_token_count_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let compact: String = lower.chars().filter(|c| !matches!(c, '_' | '-')).collect();
    if ["password", "passwd", "passphrase", "secret", "apikey", "privatekey"]
        .iter()
        .any(|stem| compact.contains(stem))
        // Checked with separators kept, so `top_input` does not read as a PIN.
        || lower.contains("pin")
    {
        return false;
    }
    compact == "token"
        || compact.ends_with("tokens")
        || [
            "maxtoken",
            "mintoken",
            "numtoken",
            "inputtoken",
            "outputtoken",
            "prompttoken",
            "completiontoken",
            "contexttoken",
            "totaltoken",
            "tokencount",
            "tokenlimit",
            "tokenbudget",
        ]
        .iter()
        .any(|stem| compact.contains(stem))
}

/// Returns `true` when the last word segment of `name` (split on `_`, `-`, or a camelCase jump)
/// names metadata such as `password_file`, `apiKeyEnv`, or `token_url`.
fn is_metadata_key_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let mut seg_start = None;
    for (i, &c) in bytes.iter().enumerate() {
        if c == b'_' || c == b'-' {
            if i + 1 < bytes.len() && bytes[i + 1] != b'_' && bytes[i + 1] != b'-' {
                seg_start = Some(i + 1);
            }
        } else if i > 0
            && c.is_ascii_uppercase()
            && (bytes[i - 1].is_ascii_lowercase() || bytes[i - 1].is_ascii_digit())
        {
            seg_start = Some(i);
        }
    }
    let Some(start) = seg_start else {
        return false;
    };
    let tail = name[start..].trim_end_matches(['_', '-']);
    METADATA_KEY_SUFFIXES
        .iter()
        .any(|suf| tail.eq_ignore_ascii_case(suf))
}

/// Returns `true` when `s` is a variable or expression reference (`$NAME`, `${...}`, `$(...)`,
/// `$env:X`, `$obj->field`, `$arr[...]`) rather than a literal secret starting with `$`.
/// For unquoted values, trailing `)`, `]`, and `}` delimiters are trimmed and `$ident` followed
/// by `.`, `->`, `(`, or `[` is treated as an expression.
fn is_var_reference(s: &str, quoted: bool) -> bool {
    let s = if quoted {
        s
    } else {
        s.trim_end_matches([')', ']', '}'])
    };
    let Some(after) = s.strip_prefix('$') else {
        return false;
    };
    if after.starts_with('{') || after.starts_with('(') {
        return true;
    }
    let b = after.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return false;
    }
    let mut i = 1;
    while i < b.len() && is_word_byte(b[i]) {
        i += 1;
    }
    let tail = &after[i..];
    if tail.is_empty() {
        return true;
    }
    if let Some(rest) = tail.strip_prefix(':') {
        return !rest.is_empty() && rest.bytes().all(is_word_byte);
    }
    if !quoted {
        return tail.starts_with('.')
            || tail.starts_with("->")
            || tail.starts_with('(')
            || tail.starts_with('[');
    }
    if let Some(rest) = tail.strip_prefix("->") {
        return !rest.is_empty()
            && rest
                .bytes()
                .all(|c| is_word_byte(c) || matches!(c, b'-' | b'>'));
    }
    tail.starts_with('[') && tail.ends_with(']')
}

fn find_closing_quote_on_line(line: &str, quote: u8, escaped: bool) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if escaped && bytes[i + 1] == quote {
                return Some(i);
            }
            i += 2;
            continue;
        }
        if !escaped && bytes[i] == quote {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_password_key_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["password", "passwd", "passphrase"]
        .iter()
        .any(|suf| lower.ends_with(suf))
}

/// Returns the `(start, end)` byte span in `text` of the credential value following `name_end`,
/// or `None` when the assignment is not a credential value.
fn kv_secret_value_span(text: &str, name_start: usize, name_end: usize) -> Option<(usize, usize)> {
    let name = &text[name_start..name_end];
    if is_metadata_key_name(name) {
        return None;
    }
    let b = text.as_bytes();
    let mut pos = skip_optional_quote(b, name_end);
    pos = skip_ascii_ws(b, pos);
    let sep_len = if b
        .get(pos..pos + 2)
        .is_some_and(|s| s == b":=" || s == b"=>")
    {
        2
    } else if b.get(pos).is_some_and(|c| matches!(*c, b':' | b'=')) {
        1
    } else {
        return None;
    };
    let sep_is_eq = sep_len == 1 && b.get(pos) == Some(&b'=');
    pos = skip_ascii_ws(b, pos + sep_len);
    let after_quote = skip_optional_quote(b, pos);
    let (quote, escaped_quote) = if after_quote == pos + 2 {
        (Some(b[pos + 1]), true)
    } else if after_quote == pos + 1 {
        (Some(b[pos]), false)
    } else {
        (None, false)
    };
    pos = after_quote;
    let rest = &text[pos..];
    // Placeholders and masks are not credentials. Single leading `*` inside quotes is masked.
    if rest.starts_with('<')
        || rest.starts_with("{{")
        || rest.starts_with("**")
        || (quote.is_none() && rest.starts_with('*'))
    {
        return None;
    }
    let line_end = rest.find(['\n', '\r']).map_or(text.len(), |r| pos + r);
    let line_rest = &text[pos..line_end];
    let closing_quote_rel =
        quote.and_then(|q| find_closing_quote_on_line(line_rest, q, escaped_quote));
    let raw_val = match closing_quote_rel {
        Some(close_rel) => &line_rest[..close_rel],
        None => rest.split(char::is_whitespace).next().unwrap_or(""),
    };
    if is_redacted_token(raw_val) {
        return None;
    }
    let first_word = raw_val.split(char::is_whitespace).next().unwrap_or("");
    let var_candidate = match closing_quote_rel {
        Some(_) => first_word,
        None => raw_val.trim_end_matches([',', ';']),
    };
    if is_var_reference(var_candidate, quote.is_some()) {
        return None;
    }
    let val = first_word.trim_end_matches(['"', '\'', '`', ',', ';', ')', '}', ']']);
    // For multi-word quoted passphrases with a short first word, mask only when the key ends in
    // password/passwd/passphrase and the separator is `=`.
    if val.len() < 8 {
        if let Some(close_rel) = closing_quote_rel
            && sep_is_eq
            && is_password_key_name(name)
        {
            let full = &line_rest[..close_rel];
            if full.len() >= 8 && !full.contains(char::is_control) {
                return Some((pos, pos + close_rel));
            }
        }
        return None;
    }
    if val.contains(char::is_control) {
        return None;
    }
    // Non-secret paths, URLs, scoped Rust/C++ symbols, generic types and env-var names.
    if val.starts_with("http://")
        || val.starts_with("https://")
        || val.starts_with('/')
        || val.starts_with("./")
        || val.starts_with("../")
        || val.contains("::")
        || (val.starts_with('<') && val.ends_with('>'))
        || (val.contains('_') && val.bytes().all(|c| c.is_ascii_uppercase() || c == b'_'))
    {
        return None;
    }
    // Counts and bare words next to generic names (`max_tokens: 100000000`, `token: refreshed`, `--token: declarations`).
    let bare_name = name.trim_start_matches('-');
    let generic = bare_name.eq_ignore_ascii_case("token")
        || bare_name.eq_ignore_ascii_case("tokens")
        || bare_name.eq_ignore_ascii_case("credential")
        || bare_name.eq_ignore_ascii_case("credentials");
    if val.bytes().all(|c| c.is_ascii_digit()) && is_token_count_name(name) {
        return None;
    }
    if generic && val.bytes().all(|c| c.is_ascii_lowercase() || c == b'-') {
        return None;
    }
    let end = match closing_quote_rel {
        Some(close_rel) => {
            let full = &line_rest[..close_rel];
            if !full.contains(char::is_control) {
                pos + close_rel
            } else {
                pos + val.len()
            }
        }
        None => pos + val.len(),
    };
    Some((pos, end))
}

fn scan_key_value_secrets(text: &str, mut out: Option<&mut Vec<(usize, usize)>>) -> bool {
    let b = text.as_bytes();
    let name_byte = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'-';
    let mut last_checked_end = 0usize;
    let mut found = false;
    for m in kv_stem_automaton().find_overlapping_iter(text) {
        let at = m.start();
        if at < last_checked_end {
            continue;
        }
        // Grow the match to the whole ASCII identifier around it (keeps exact byte offsets in `text`).
        let mut start = at;
        while start > 0 && name_byte(b[start - 1]) {
            start -= 1;
        }
        let mut end = m.end();
        while end < b.len() && name_byte(b[end]) {
            end += 1;
        }
        last_checked_end = end;
        if let Some(span) = kv_secret_value_span(text, start, end) {
            found = true;
            match out.as_deref_mut() {
                Some(spans) => spans.push(span),
                None => return true,
            }
        }
    }
    found
}

fn scan_credentials(text: &str, mut out: Option<&mut Vec<(usize, usize)>>) -> bool {
    let mut found = scan_secret_prefixes(text, out.as_deref_mut());
    if found && out.is_none() {
        return true;
    }
    let flags = credential_prefilter_flags(text);
    if flags == 0 {
        return found;
    }
    if (flags & KW_PEM) != 0 && scan_pem_private_keys(text, out.as_deref_mut()) {
        found = true;
        if out.is_none() {
            return true;
        }
    }
    if (flags & KW_URL) != 0 && scan_url_credentials(text, out.as_deref_mut()) {
        found = true;
        if out.is_none() {
            return true;
        }
    }
    if (flags & KW_AUTH) != 0 && scan_authorization_secrets(text, out.as_deref_mut()) {
        found = true;
        if out.is_none() {
            return true;
        }
    }
    if (flags & KW_KV_STEM) != 0 && scan_key_value_secrets(text, out) {
        found = true;
    }
    found
}

/// Returns `true` when `text` contains any deterministic credential match (prefix token, PEM
/// private key block, embedded URL password, `Authorization: Bearer|Basic` token, or key-value
/// credential assignment). Performs no heap allocation on clean text.
#[must_use]
pub fn has_credential_secret(text: &str) -> bool {
    scan_credentials(text, None)
}

/// Masks every detected credential span in `text` with [`REDACTED_PLACEHOLDER`].
///
/// Returns `(Cow::Borrowed(text), 0)` with zero heap allocations when no credential is found.
/// When one or more credentials match, returns `(Cow::Owned(redacted), count)` where `count` is
/// the number of merged spans replaced.
#[must_use]
pub fn redact_secrets(text: &str) -> (Cow<'_, str>, usize) {
    let mut spans = Vec::new();
    if !scan_credentials(text, Some(&mut spans)) {
        return (Cow::Borrowed(text), 0);
    }
    spans.sort_unstable_by_key(|&(start, end)| (start, end));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if start >= end
            || end > text.len()
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    if merged.is_empty() {
        return (Cow::Borrowed(text), 0);
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for &(start, end) in &merged {
        out.push_str(&text[cursor..start]);
        out.push_str(REDACTED_PLACEHOLDER);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    (Cow::Owned(out), merged.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_redacted_and_idempotent(input: &str, secrets: &[&str], expected_count: usize) {
        assert!(has_credential_secret(input), "expected detect on {input:?}");
        let (r1, n1) = redact_secrets(input);
        assert_eq!(n1, expected_count, "input={input:?} r1={r1:?}");
        assert!(r1.contains(REDACTED_PLACEHOLDER), "r1={r1:?}");
        for secret in secrets {
            assert!(!r1.contains(secret), "secret {secret:?} leaked in {r1:?}");
        }
        assert!(
            !has_credential_secret(&r1),
            "still detected after redact: {r1:?}"
        );
        let (r2, n2) = redact_secrets(&r1);
        assert_eq!(n2, 0, "not idempotent: {r1:?} -> {r2:?}");
        assert!(
            matches!(r2, Cow::Borrowed(_)),
            "expected Borrowed on second pass"
        );
        assert_eq!(r2.as_ref(), r1.as_ref());
    }

    #[test]
    fn redacts_all_suite_and_vendor_credential_families() {
        let ghp1 = format!("ghp_{}", "aB12".repeat(9));
        let ghp2 = format!("ghp_{}", "Zx90".repeat(9));
        let glpat1 = format!("glpat-{}", "a1b2c3".repeat(4));
        let glpat2 = format!("glpat-{}", "Z9Y8X7".repeat(4));
        let akia1 = "AKIA0123456789ABCDEF";
        let akia2 = "AKIAFEDCBA9876543210";
        let rsa_body = format!("MIIE{}", "aB12".repeat(10));
        let rsa_pem =
            format!("-----BEGIN RSA PRIVATE KEY-----\n{rsa_body}\n-----END RSA PRIVATE KEY-----");
        let ssh_body = format!("b3Bl{}", "Zy98".repeat(10));
        let ssh_pem = format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n{ssh_body}\n-----END OPENSSH PRIVATE KEY-----"
        );
        let url_pw1 = "s3cr3tPassWord1234";
        let url_1 = format!("https://svc_ab12:{url_pw1}@internal.example.invalid/repo.git");
        let url_pw2 = "b0tPass@Word567890";
        let url_2 = format!("https://bot_xy98:{url_pw2}@git.example.invalid/app.git");
        let sk_tok = format!("sk-ant-api03-{}", "Ab12_-".repeat(4));
        let slack_tok = format!("xoxb-{}", "123456-abcdef".repeat(2));
        let google_key = format!("AIza{}", "Ab12_".repeat(7));
        let npm_tok = format!("npm_{}", "Ab123".repeat(6));
        let stripe_tok = format!("sk_live_{}", "Ab12".repeat(4));
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N";
        let bearer = "BearerTok_1234567890";
        let basic = "dXNlcjpwYXNzd29yZA==";

        let cases: Vec<(String, Vec<&str>, usize)> = vec![
            (format!("token {ghp1} seen"), vec![ghp1.as_str()], 1),
            (format!("token {ghp2} seen"), vec![ghp2.as_str()], 1),
            (format!("gl {glpat1} ok"), vec![glpat1.as_str()], 1),
            (format!("gl {glpat2} ok"), vec![glpat2.as_str()], 1),
            (format!("aws {akia1} end"), vec![akia1], 1),
            (format!("aws {akia2} end"), vec![akia2], 1),
            (
                format!("key:\n{rsa_pem}\nkeep this line"),
                vec!["BEGIN RSA", rsa_body.as_str(), "END RSA"],
                1,
            ),
            (
                format!("key:\n{ssh_pem}\nkeep this line"),
                vec!["BEGIN OPENSSH", ssh_body.as_str(), "END OPENSSH"],
                1,
            ),
            (format!("clone {url_1} now"), vec![url_pw1], 1),
            (format!("clone {url_2} now"), vec![url_pw2], 1),
            (format!("key {sk_tok}"), vec![sk_tok.as_str()], 1),
            (format!("slack {slack_tok}"), vec![slack_tok.as_str()], 1),
            (format!("gcp {google_key}"), vec![google_key.as_str()], 1),
            (format!("npm {npm_tok}"), vec![npm_tok.as_str()], 1),
            (format!("stripe {stripe_tok}"), vec![stripe_tok.as_str()], 1),
            (format!("jwt {jwt}"), vec![jwt], 1),
            (format!("Authorization: Bearer {bearer}"), vec![bearer], 1),
            (format!("HTTP_Authorization: Basic {basic}"), vec![basic], 1),
            (
                "MYSQL_PASSWORD='Sup3rS3cretValue'".to_string(),
                vec!["Sup3rS3cretValue"],
                1,
            ),
            (
                r#"{"password": "Sup3rS3cretValue"}"#.to_string(),
                vec!["Sup3rS3cretValue"],
                1,
            ),
            (
                "privateKey=supersecret123".to_string(),
                vec!["supersecret123"],
                1,
            ),
        ];
        for (input, secrets, count) in &cases {
            assert_redacted_and_idempotent(input, secrets, *count);
        }
        // Verify surrounding structure is preserved for URL and KV redaction.
        assert_eq!(
            redact_secrets(&url_1).0.as_ref(),
            "https://svc_ab12:[REDACTED]@internal.example.invalid/repo.git"
        );
        assert_eq!(
            redact_secrets(&url_2).0.as_ref(),
            "https://bot_xy98:[REDACTED]@git.example.invalid/app.git"
        );
        assert_eq!(
            redact_secrets("MYSQL_PASSWORD='Sup3rS3cretValue'")
                .0
                .as_ref(),
            "MYSQL_PASSWORD='[REDACTED]'"
        );
        assert_eq!(
            redact_secrets(r#"{"password": "Sup3rS3cretValue"}"#)
                .0
                .as_ref(),
            r#"{"password": "[REDACTED]"}"#
        );
    }

    #[test]
    fn redacts_unclosed_pem_and_stops_at_prose() {
        let input = "-----BEGIN OPENSSH PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nb3BlbnNzaC1rZXktdjE=\n---\nKeep this prose line.\n";
        assert_redacted_and_idempotent(input, &["BEGIN OPENSSH", "b3BlbnNzaC1rZXktdjE="], 1);
        let (r, _) = redact_secrets(input);
        assert!(r.contains("---\nKeep this prose line."), "{r}");

        // Mismatched footer label must not swallow intervening prose up to an unrelated key block.
        let mismatch = "-----BEGIN RSA PRIVATE KEY-----\nMIIEbody\n\nKeepMiddleLine\n-----END OPENSSH PRIVATE KEY-----\n";
        let (r_mis, n_mis) = redact_secrets(mismatch);
        assert_eq!(n_mis, 1, "{r_mis}");
        assert!(r_mis.contains("KeepMiddleLine"), "{r_mis}");
        assert!(!r_mis.contains("MIIEbody"), "{r_mis}");
    }

    #[test]
    fn redacts_url_encoded_password_and_skips_env_percent_placeholder() {
        let encoded = "https://svc:%40secret123@git.example.invalid/repo.git";
        assert_redacted_and_idempotent(encoded, &["%40secret123"], 1);
        let (out, n) = redact_secrets("https://svc:%PASSWORD%@git.example.invalid/repo.git");
        assert_eq!(n, 0, "{out}");
    }

    #[test]
    fn merges_overlapping_spans_into_single_placeholder() {
        let stripe = format!("sk_live_{}", "Ab12".repeat(4));
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N";
        let ghp = format!("ghp_{}", "aB12".repeat(9));
        let pem = format!(
            "private_key = \"-----BEGIN RSA PRIVATE KEY-----\n{ghp}\n-----END RSA PRIVATE KEY-----\""
        );
        assert_redacted_and_idempotent(&format!("api_key={stripe}"), &[stripe.as_str()], 1);
        assert_redacted_and_idempotent(&format!("Authorization: Bearer {jwt}"), &[jwt], 1);
        assert_redacted_and_idempotent(
            &format!("https://u:{ghp}@host.example/repo"),
            &[ghp.as_str()],
            1,
        );
        assert_redacted_and_idempotent(&pem, &[ghp.as_str(), "BEGIN RSA"], 1);
    }

    #[test]
    fn handles_unicode_byte_offsets_safely() {
        let input =
            "İ é 日 \u{212a} privateKey=supersecret123 and token ghp_0123456789abcdefghij0123.";
        assert_redacted_and_idempotent(
            input,
            &["supersecret123", "ghp_0123456789abcdefghij0123"],
            2,
        );
        let (r, _) = redact_secrets(input);
        assert!(r.starts_with("İ é 日 \u{212a} "), "{r}");
    }

    #[test]
    fn handles_adjacent_urls_with_comma() {
        let input = "https://oauth2:$TOKEN@h1.example,https://bot:SecretPass123@h2.example/r";
        assert_redacted_and_idempotent(input, &["SecretPass123"], 1);
    }

    #[test]
    fn leaves_clean_prose_placeholders_and_metadata_keys_untouched() {
        let clean_samples = [
            "The daemon keeps SQLite FTS5 indexes warm in WAL mode.",
            "Authorization: Bearer $API_KEY",
            "password: <redacted>",
            "password=********",
            "password=[REDACTED]",
            r#"{"password": "[REDACTED]"}"#,
            "api_key=$OPENAI_API_KEY_VALUE",
            "api_key_env: OPENAI_API_KEY",
            "password_file: /etc/shadow",
            "token_url: https://auth.example.com/oauth/token",
            "password_policy: rotate-every-90-days",
            "api_key_type: Option<String>",
            "secret_handler: crate::auth::load_secret",
            "MAX_TOKENS=100000000",
            "token: refreshed",
            "--token: declarations",
            "https://example.com/docs/guide",
            "Commit ab12cd34ef5678901234567890abcdef12345678 released 2026-12-25.",
            "sk-learn and ask-me-anything and npm_install",
        ];
        for sample in clean_samples {
            assert!(!has_credential_secret(sample), "false positive: {sample}");
            let (out, count) = redact_secrets(sample);
            assert_eq!(count, 0, "unexpected redaction on {sample}: {out}");
            assert!(matches!(out, Cow::Borrowed(_)), "allocated on {sample}");
        }
    }

    #[test]
    fn redacts_quoted_auth_headers_passphrases_and_pgp_blocks() {
        let bearer_tok = "dummyBearerTok_123456";
        let basic_tok = "dXNlcjpkdW1teXBhc3M=";
        let auth_json = format!(r#"{{"Authorization": "Bearer {bearer_tok}"}}"#);
        let auth_js = format!(r#"{{Authorization: "Basic {basic_tok}"}}"#);
        let auth_escaped = format!(r#"{{\"Authorization\": \"Bearer {bearer_tok}\"}}"#);
        assert_redacted_and_idempotent(&auth_json, &[bearer_tok], 1);
        assert_redacted_and_idempotent(&auth_js, &[basic_tok], 1);
        assert_redacted_and_idempotent(&auth_escaped, &[bearer_tok], 1);

        let phrase = "correct horse battery staple";
        let kv_phrase = format!(r#"password = "{phrase}""#);
        assert_redacted_and_idempotent(&kv_phrase, &[phrase, "correct", "staple"], 1);
        assert_eq!(
            redact_secrets(&kv_phrase).0.as_ref(),
            r#"password = "[REDACTED]""#
        );

        let kv_passphrase = r#"passphrase = "short two three four""#;
        assert_redacted_and_idempotent(kv_passphrase, &["short", "four"], 1);
        assert_eq!(
            redact_secrets(kv_passphrase).0.as_ref(),
            r#"passphrase = "[REDACTED]""#
        );

        let kv_long_first = r#""password": "LongFirstWord extra words here""#;
        assert_redacted_and_idempotent(kv_long_first, &["LongFirstWord", "words", "here"], 1);
        assert_eq!(
            redact_secrets(kv_long_first).0.as_ref(),
            r#""password": "[REDACTED]""#
        );

        let pgp_body = "lQOYBFdummyPGPbodyLine1234567890+/=";
        let pgp_closed = format!(
            "before\n-----BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: Dummy\n\n{pgp_body}\n=abcd\n-----END PGP PRIVATE KEY BLOCK-----\nafter"
        );
        assert_redacted_and_idempotent(&pgp_closed, &["BEGIN PGP", pgp_body, "END PGP"], 1);
        assert!(redact_secrets(&pgp_closed).0.contains("before\n"));
        assert!(redact_secrets(&pgp_closed).0.contains("\nafter"));

        let pgp_truncated = format!(
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\nVersion: Dummy\nComment: test\n\n{pgp_body}\n\nKeep this prose line."
        );
        assert_redacted_and_idempotent(&pgp_truncated, &["BEGIN PGP", pgp_body], 1);
        assert!(
            redact_secrets(&pgp_truncated)
                .0
                .contains("\n\nKeep this prose line.")
        );

        // Must stay untouched.
        for clean in [
            r#""password": "Enter your password""#,
            r#""Authorization": "Bearer $API_KEY""#,
        ] {
            assert!(!has_credential_secret(clean), "false positive: {clean}");
            let (out, n) = redact_secrets(clean);
            assert_eq!(n, 0, "unexpected redaction on {clean}: {out}");
        }
    }

    #[test]
    fn round2_dollar_star_and_url_password_edge_cases() {
        // `$` values: mask literal secrets, skip real variable/expression references.
        assert_redacted_and_idempotent(
            r#"password = "$ecret!Value2024""#,
            &["$ecret!Value2024"],
            1,
        );
        for var_ref in [
            r#"password = "$API_KEY_VALUE""#,
            r#"password = "${API_KEY}""#,
            r#"password = "$(cat /path/to/key)""#,
            r#"password = "$env:MY_PASSWORD""#,
            r#"password = "$obj->field""#,
            r#"password = "$arr[0]""#,
            r#"password = "$ecretValue""#,
            "$password = $this->getPassword();",
            "password = $config.password",
            "connect(password=$DB_PASSWORD)",
        ] {
            assert!(!has_credential_secret(var_ref), "false positive: {var_ref}");
            let (out, n) = redact_secrets(var_ref);
            assert_eq!(n, 0, "unexpected redaction on {var_ref}: {out}");
        }

        // `*` values: mask quoted single leading `*`, skip `**...` and unquoted `*alias`.
        assert_redacted_and_idempotent(r#"password = "*secretValue1""#, &["*secretValue1"], 1);
        for skip_star in [
            r#"password = "**masked_value**""#,
            r#"password = "********""#,
            "password: *alias_target",
            "password = *pointer_name",
        ] {
            assert!(
                !has_credential_secret(skip_star),
                "false positive: {skip_star}"
            );
            let (out, n) = redact_secrets(skip_star);
            assert_eq!(n, 0, "unexpected redaction on {skip_star}: {out}");
        }

        // URL passwords: skip only when starting with `<` or containing `**`.
        assert_redacted_and_idempotent(
            "https://svc:ab*cd1234@host.example/repo",
            &["ab*cd1234"],
            1,
        );
        assert_redacted_and_idempotent(
            "https://svc:ab<cd1234@host.example/repo",
            &["ab<cd1234"],
            1,
        );
        for skip_url in [
            "https://svc:<password>@host.example/repo",
            "https://svc:******@host.example/repo",
            "https://svc:ab**cd@host.example/repo",
        ] {
            assert!(
                !has_credential_secret(skip_url),
                "false positive: {skip_url}"
            );
            let (out, n) = redact_secrets(skip_url);
            assert_eq!(n, 0, "unexpected redaction on {skip_url}: {out}");
        }
    }

    #[test]
    fn minified_json_redaction_is_idempotent_and_skips_empty_values() {
        let with_secret = r#"{"password":"hunter2hunter2","user":"bob"}"#;
        assert_redacted_and_idempotent(with_secret, &["hunter2hunter2"], 1);
        assert_eq!(
            redact_secrets(with_secret).0.as_ref(),
            r#"{"password":"[REDACTED]","user":"bob"}"#
        );

        let empty_pw = r#"{"password":"","user":"bob"}"#;
        assert!(
            !has_credential_secret(empty_pw),
            "false positive: {empty_pw}"
        );
        let (out, count) = redact_secrets(empty_pw);
        assert_eq!(count, 0, "unexpected redaction on {empty_pw}: {out}");
        assert!(matches!(out, Cow::Borrowed(_)), "allocated on {empty_pw}");
    }

    #[test]
    fn wave15_escaped_json_jwt_punct_url_dollar_and_angle_brackets() {
        // Escaped quotes in nested/stringified JSON.
        let escaped_json = r#"{\"password\":\"Sup3rS3cretValue\"}"#;
        assert_redacted_and_idempotent(escaped_json, &["Sup3rS3cretValue"], 1);
        assert_eq!(
            redact_secrets(escaped_json).0.as_ref(),
            r#"{\"password\":\"[REDACTED]\"}"#
        );
        let escaped_single = r#"{\'password\':\'Sup3rS3cretValue\'}"#;
        assert_redacted_and_idempotent(escaped_single, &["Sup3rS3cretValue"], 1);
        assert_eq!(
            redact_secrets(escaped_single).0.as_ref(),
            r#"{\'password\':\'[REDACTED]\'}"#
        );
        for clean_escaped in [
            r#"{\"password\":\"\"}"#,
            r#"{\"password\":\"$API_KEY\"}"#,
            r#"{\"password\":\"[REDACTED]\"}"#,
        ] {
            assert!(
                !has_credential_secret(clean_escaped),
                "false positive: {clean_escaped}"
            );
            let (out, n) = redact_secrets(clean_escaped);
            assert_eq!(n, 0, "unexpected redaction on {clean_escaped}: {out}");
        }

        // JWT followed by sentence punctuation must not swallow trailing `.`.
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature1234";
        let jwt_sentence = format!("Token {jwt}.");
        assert_redacted_and_idempotent(&jwt_sentence, &[jwt], 1);
        assert_eq!(
            redact_secrets(&jwt_sentence).0.as_ref(),
            "Token [REDACTED]."
        );
        let jwt_ellipsis = format!("Token {jwt}...");
        assert_redacted_and_idempotent(&jwt_ellipsis, &[jwt], 1);
        assert_eq!(
            redact_secrets(&jwt_ellipsis).0.as_ref(),
            "Token [REDACTED]..."
        );

        // URL password starting with `$` is redacted unless it is a variable reference.
        let url_literal_dollar = "https://svc:$ecret!Value2024@host.example/repo";
        assert_redacted_and_idempotent(url_literal_dollar, &["$ecret!Value2024"], 1);
        for url_var in [
            "https://svc:$VAR@host.example/repo",
            "https://svc:${VAR}@host.example/repo",
            "https://svc:$(cmd)@host.example/repo",
        ] {
            assert!(!has_credential_secret(url_var), "false positive: {url_var}");
            let (out, n) = redact_secrets(url_var);
            assert_eq!(n, 0, "unexpected redaction on {url_var}: {out}");
        }

        // KV value with internal `<` and `>` is redacted; wrapping `<...>` placeholder is skipped.
        let kv_angles = "password = p<ss>word123";
        assert_redacted_and_idempotent(kv_angles, &["p<ss>word123"], 1);
        assert!(!has_credential_secret("password = <placeholder>"));
    }

    #[test]
    fn produces_zero_false_positives_on_repo_security_and_readme_docs() {
        let security_md = include_str!("../../../SECURITY.md");
        let readme_md = include_str!("../../../README.md");
        for (name, doc) in [("SECURITY.md", security_md), ("README.md", readme_md)] {
            let (out, count) = redact_secrets(doc);
            assert_eq!(
                count,
                0,
                "false positive in {name}: {count} spans redacted; first diff at {:?}",
                doc.bytes()
                    .zip(out.bytes())
                    .position(|(a, b)| a != b)
                    .map(|pos| &doc[pos.saturating_sub(24)
                        ..doc.ceil_char_boundary((pos + 40).min(doc.len()))])
            );
        }
    }
}
