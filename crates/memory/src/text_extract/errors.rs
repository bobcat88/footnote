//! Failure signatures: compiler and runtime codes, exception classes, stack frames and failing tests.

use super::commands::{
    extract_exit_code_from_text, extract_text_command_exit_signatures, normalize_command_tool,
};
use super::{
    for_each_backtick_span, has_known_extension, sanitize_sig_part, strip_line_suffix, strip_urls,
};
use crate::supersedes::is_word_byte;
use crate::{HashSet, anchor};

const MAX_ERROR_SIGNATURES: usize = 12;
pub(crate) const MAX_ERROR_SCAN_BYTES: usize = 65_536;
pub(super) const ERROR_SCAN_HEAD_BYTES: usize = 16_384;
const ERROR_SCAN_TAIL_BYTES: usize = 49_152;

const KNOWN_RUNTIME_ERROR_CODES: &[&str] = &[
    "EADDRINUSE",
    "EADDRNOTAVAIL",
    "EACCES",
    "ECONNREFUSED",
    "ECONNRESET",
    "EEXIST",
    "EISDIR",
    "EMFILE",
    "ENFILE",
    "ENOENT",
    "ENOMEM",
    "ENOSPC",
    "ENOTDIR",
    "ENOTEMPTY",
    "EPERM",
    "EPIPE",
    "ETIMEDOUT",
    "ERR_MODULE_NOT_FOUND",
    "ERR_REQUIRE_ESM",
    "ERR_INVALID_ARG_TYPE",
    "ERR_UNHANDLED_REJECTION",
    "SQLITE_BUSY",
    "SQLITE_LOCKED",
    "SQLITE_READONLY",
    "SQLITE_CORRUPT",
    "SQLITE_CONSTRAINT",
    "SQLITE_FULL",
    "SQLITE_IOERR",
    "SQLITE_CANTOPEN",
];

pub(super) fn bounded_error_slice(text: &str) -> std::borrow::Cow<'_, str> {
    if text.len() <= MAX_ERROR_SCAN_BYTES {
        return std::borrow::Cow::Borrowed(text);
    }
    let head_end = text.floor_char_boundary(ERROR_SCAN_HEAD_BYTES.min(text.len()));
    let tail_start = text.ceil_char_boundary(text.len().saturating_sub(ERROR_SCAN_TAIL_BYTES));
    let mut combined = String::with_capacity(head_end + (text.len() - tail_start) + 1);
    combined.push_str(&text[..head_end]);
    combined.push('\n');
    combined.push_str(&text[tail_start..]);
    std::borrow::Cow::Owned(combined)
}

fn file_stem_sig(path: &str) -> Option<String> {
    let norm = path.trim().replace('\\', "/");
    let file = norm.rsplit('/').next()?.trim();
    if file.is_empty() || file.starts_with('<') {
        return None;
    }
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    let stem = stem
        .strip_suffix(".test")
        .or_else(|| stem.strip_suffix(".spec"))
        .unwrap_or(stem);
    if matches!(
        stem.to_ascii_lowercase().as_str(),
        "" | "__init__" | "__main__" | "index" | "mod" | "lib" | "main"
    ) {
        return None;
    }
    sanitize_sig_part(stem)
}

fn is_token_boundary(bytes: &[u8], start: usize, end: usize) -> bool {
    let left_ok = start == 0 || !(is_word_byte(bytes[start - 1]) || bytes[start - 1] == b'#');
    let right_ok = end >= bytes.len() || !is_word_byte(bytes[end]);
    left_ok && right_ok
}

fn is_prefixed_code(tok: &str, prefix: &str, min_digits: usize, max_digits: usize) -> bool {
    let Some(rest) = tok.strip_prefix(prefix) else {
        return false;
    };
    (min_digits..=max_digits).contains(&rest.len())
        && rest.bytes().all(|b| b.is_ascii_digit())
        && rest.bytes().any(|b| b != b'0')
}

fn extract_compiler_and_runtime_codes(text: &str, out: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !(bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let end = i;
        let tok = &text[start..end];

        // `clippy::<lint_name>`
        if tok == "clippy" && text[end..].starts_with("::") {
            let lint_start = end + 2;
            let lint_len = bytes[lint_start..]
                .iter()
                .take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || **b == b'_')
                .count();
            if lint_len >= 3 {
                let lint = &text[lint_start..lint_start + lint_len];
                if lint.as_bytes()[0].is_ascii_lowercase() {
                    out.push(format!("err:lint:clippy::{lint}"));
                    i = lint_start + lint_len;
                    continue;
                }
            }
        }

        if !is_token_boundary(bytes, start, end) {
            continue;
        }

        if is_prefixed_code(tok, "E", 4, 4)
            || is_prefixed_code(tok, "TS", 4, 5)
            || is_prefixed_code(tok, "CS", 4, 4)
            || is_prefixed_code(tok, "LNK", 4, 4)
            || is_prefixed_code(tok, "MSB", 4, 4)
            || KNOWN_RUNTIME_ERROR_CODES.contains(&tok)
        {
            out.push(format!("err:code:{}", tok.to_ascii_lowercase()));
        }
    }
}

pub(super) fn is_exception_class(tok: &str) -> bool {
    if !(6..=64).contains(&tok.len())
        || !tok.as_bytes()[0].is_ascii_uppercase()
        || !tok.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return false;
    }
    let prefix = tok
        .strip_suffix("Error")
        .or_else(|| tok.strip_suffix("Exception"));
    let Some(prefix) = prefix else {
        return false;
    };
    prefix.len() >= 2 && prefix.bytes().any(|b| b.is_ascii_alphabetic())
}

fn is_stdlib_python_path(path: &str) -> bool {
    let low = path.to_ascii_lowercase().replace('\\', "/");
    low.contains("site-packages/")
        || low.contains("dist-packages/")
        || low.contains("/usr/lib/python")
        || low.contains("/lib/python")
        || low.contains("/python3")
        || low.starts_with("<frozen")
        || low.contains("importlib")
}

fn is_internal_js_frame(line: &str) -> bool {
    let low = line.to_ascii_lowercase().replace('\\', "/");
    low.contains("node:internal") || low.contains("(internal/") || low.contains("node_modules/")
}

fn parse_python_traceback_frame(line: &str) -> Option<(String, Option<String>)> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("File \"")?;
    let (file_path, after_file) = rest.split_once("\", line ")?;
    let (_, func_raw) = after_file.split_once(", in ")?;
    let func_raw = func_raw.trim();
    let frame_key = if !func_raw.starts_with('<')
        && !matches!(func_raw, "main" | "wrapper" | "run" | "inner")
        && func_raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        sanitize_sig_part(func_raw)
    } else {
        file_stem_sig(file_path)
    };
    Some((file_path.to_string(), frame_key))
}

fn parse_js_stack_frame(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("at ")?;
    if rest.is_empty() {
        return None;
    }
    let rest = rest
        .strip_prefix("async ")
        .or_else(|| rest.strip_prefix("new "))
        .unwrap_or(rest)
        .trim();
    if let Some((before_paren, inside)) = rest.split_once(" (") {
        let fn_raw = before_paren
            .split(" [as ")
            .next()
            .unwrap_or(before_paren)
            .trim();
        let fn_tail = fn_raw.rsplit('.').next().unwrap_or(fn_raw);
        if !fn_tail.is_empty()
            && !fn_tail.starts_with('<')
            && !matches!(
                fn_tail.to_ascii_lowercase().as_str(),
                "anonymous" | "object" | "module" | "exports" | "run" | "main"
            )
            && let Some(key) = sanitize_sig_part(fn_tail)
        {
            return Some(key);
        }
        let path_part = inside.trim_end_matches(')');
        let file_only = strip_line_suffix(path_part);
        return file_stem_sig(file_only);
    }
    let file_only = strip_line_suffix(rest);
    file_stem_sig(file_only)
}

fn extract_quoted_after(text: &str, needle: &str) -> Option<String> {
    let low = text.to_ascii_lowercase();
    let pos = low.find(needle)?;
    let after = text[pos + needle.len()..].trim_start();
    let quote = after.as_bytes().first().copied()?;
    if !matches!(quote, b'\'' | b'"' | b'`') {
        return None;
    }
    let inner = &after[1..];
    let end = inner.find(quote as char)?;
    let raw = inner[..end].trim();
    let cleaned = raw.trim_start_matches("./").trim_start_matches("../");
    sanitize_sig_part(cleaned)
}

fn looks_like_code_target(raw: &str) -> Option<String> {
    let quoted = raw.starts_with('`')
        || raw.starts_with('\'')
        || raw.starts_with('"')
        || raw.ends_with('`')
        || raw.ends_with('\'')
        || raw.ends_with('"');
    let stripped = raw.trim_matches(|c: char| {
        matches!(
            c,
            '`' | '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';' | ':' | '.'
        )
    });
    let stripped = stripped.strip_suffix("()").unwrap_or(stripped);
    if stripped.len() < 2 || stripped.len() > 80 {
        return None;
    }
    if has_known_extension(stripped) {
        return file_stem_sig(stripped);
    }
    let has_code_shape = quoted
        || stripped.contains('_')
        || stripped.contains("::")
        || stripped.contains('-')
        || (stripped.bytes().skip(1).any(|b| b.is_ascii_uppercase())
            && stripped.bytes().any(|b| b.is_ascii_lowercase()));
    if !has_code_shape {
        return None;
    }
    let tail = stripped.rsplit("::").next().unwrap_or(stripped);
    sanitize_sig_part(tail)
}

fn extract_exceptions_and_frames(
    text: &str,
    composite_out: &mut Vec<String>,
    bare_out: &mut Vec<String>,
    codes_out: &mut Vec<String>,
) {
    // 1. Collect Python traceback & JS stack frames across lines.
    let mut py_project_frame: Option<String> = None;
    let mut py_any_frame: Option<String> = None;
    let mut js_frame: Option<String> = None;
    let mut js_any_frame: Option<String> = None;

    for line in text.lines() {
        if let Some((file_path, key)) = parse_python_traceback_frame(line)
            && let Some(key) = key
        {
            py_any_frame = Some(key.clone());
            if !is_stdlib_python_path(&file_path) {
                py_project_frame = Some(key);
            }
        }
        if line.trim_start().starts_with("at ")
            && let Some(key) = parse_js_stack_frame(line)
        {
            if js_any_frame.is_none() {
                js_any_frame = Some(key.clone());
            }
            if js_frame.is_none() && !is_internal_js_frame(line) {
                js_frame = Some(key);
            }
        }
    }
    let trace_frame = py_project_frame
        .or(js_frame)
        .or(py_any_frame)
        .or(js_any_frame);

    // 2. Special-case Node/JS `Cannot find module '<mod>'` (often printed with bare `Error:`).
    if let Some(mod_key) = extract_quoted_after(text, "cannot find module ") {
        composite_out.push(format!("err:exc:module_not_found:{mod_key}"));
        codes_out.push("err:code:err_module_not_found".to_string());
    }

    // 3. Scan line-by-line for exception classes + local/traceback details.
    for line in text.lines() {
        // `is_exception_class` needs a token ending in `Error` or `Exception`.
        if !(line.contains("Error") || line.contains("Exception")) {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        for (idx, &raw) in tokens.iter().enumerate() {
            let trimmed = raw.trim_matches(|c: char| {
                matches!(
                    c,
                    '`' | '\''
                        | '"'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | ','
                        | ';'
                        | ':'
                        | '!'
                        | '?'
                )
            });
            let trimmed = trimmed.trim_end_matches('.');
            let class_tok = trimmed.rsplit(['.', ':']).next().unwrap_or(trimmed);
            if !is_exception_class(class_tok) {
                continue;
            }
            let cls = class_tok.to_ascii_lowercase();

            // 3a. Python `No module named '<mod>'` on this line.
            if let Some(mod_key) = extract_quoted_after(line, "no module named ") {
                composite_out.push(format!("err:exc:{cls}:{mod_key}"));
            }
            // 3b. Python `cannot import name '<sym>'` on this line.
            if let Some(sym_key) = extract_quoted_after(line, "cannot import name ") {
                composite_out.push(format!("err:exc:{cls}:{sym_key}"));
            }
            // 3c. Traceback/stack frame paired with this exception.
            if let Some(ref frame) = trace_frame {
                composite_out.push(format!("err:exc:{cls}:{frame}"));
            }
            // 3d. Prose context: `<Exception> in/at/for/from/on/during/of <code_target>`.
            for j in (idx + 1)..tokens.len().min(idx + 7) {
                let prep = tokens[j]
                    .trim_matches(|c: char| !c.is_ascii_alphabetic())
                    .to_ascii_lowercase();
                if matches!(
                    prep.as_str(),
                    "in" | "at" | "for" | "from" | "on" | "during" | "of"
                ) && let Some(&next_tok) = tokens.get(j + 1)
                    && let Some(target) = looks_like_code_target(next_tok)
                    && target != cls
                {
                    composite_out.push(format!("err:exc:{cls}:{target}"));
                    break;
                }
            }
            // 3e. Backticked code symbol on the same line (prose fix memories).
            for_each_backtick_span(line, |inner| {
                let inner = inner.trim();
                if !inner.is_empty()
                    && !inner.contains(char::is_whitespace)
                    && let Some(target) = looks_like_code_target(&format!("`{inner}`"))
                    && target != cls
                {
                    composite_out.push(format!("err:exc:{cls}:{target}"));
                }
            });

            bare_out.push(format!("err:exc:{cls}"));
        }
    }
}

fn extract_failing_tests(text: &str, out: &mut Vec<String>) {
    for line in text.lines() {
        let trimmed = line.trim();
        // Rust `cargo test`: `test foo::bar::my_test ... FAILED`
        if let Some(rest) = trimmed.strip_prefix("test ")
            && let Some((name, status)) = rest.split_once(" ... ")
            && status.trim().starts_with("FAILED")
        {
            let tail = name.trim().rsplit("::").next().unwrap_or(name.trim());
            if let Some(sig) = sanitize_sig_part(tail) {
                out.push(format!("err:test:{sig}"));
            }
        }
        // Rust panic: `thread 'foo::bar' panicked at ...`
        if let Some(rest) = trimmed.strip_prefix("thread '")
            && let Some((name, after)) = rest.split_once("' panicked at")
            && !after.is_empty()
        {
            let tail = name.trim().rsplit("::").next().unwrap_or(name.trim());
            if !matches!(tail, "main" | "<unnamed>" | "unnamed")
                && let Some(sig) = sanitize_sig_part(tail)
            {
                out.push(format!("err:test:{sig}"));
            }
        }
        // Pytest: `FAILED tests/test_auth.py::TestCls::test_refresh[param] - ...`
        if let Some(rest) = trimmed.strip_prefix("FAILED ")
            && let Some(target) = rest.split_whitespace().next()
            && target.contains("::")
        {
            let tail = target.rsplit("::").next().unwrap_or(target);
            let base = tail.split('[').next().unwrap_or(tail);
            if let Some(sig) = sanitize_sig_part(base) {
                out.push(format!("err:test:{sig}"));
            }
        }
    }

    // Prose fix memories naming a `test_<name>` alongside failure/fix terminology.
    let low = text.to_ascii_lowercase();
    let has_fail_context = [
        "fail", "failed", "failure", "panic", "panicked", "assert", "broke", "broken", "flaky",
        "fix", "fixed",
    ]
    .iter()
    .any(|w| low.contains(w));
    if has_fail_context {
        for raw in text.split_whitespace() {
            let tok =
                raw.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':');
            let tail = tok.rsplit("::").next().unwrap_or(tok);
            if tail.len() >= 6
                && tail.starts_with("test_")
                && tail.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && let Some(sig) = sanitize_sig_part(tail)
            {
                out.push(format!("err:test:{sig}"));
            }
        }
    }
}

/// Extract deterministic, normalized failure signatures from error text, stack traces, or memory
/// prose (#84). Ordered from highest specificity to broadest and capped at `MAX_ERROR_SIGNATURES`.
#[must_use]
pub fn extract_error_signatures(text: &str) -> Vec<String> {
    let bounded = bounded_error_slice(text);
    error_signatures_from_stripped(&strip_urls(&bounded))
}

/// `extract_error_signatures` for text whose URLs `strip_urls` already blanked.
pub(super) fn error_signatures_from_stripped(cleaned: &str) -> Vec<String> {
    let mut codes = Vec::new();
    let mut composite_exc = Vec::new();
    let mut tests = Vec::new();
    let mut cmd_exits = Vec::new();
    let mut bare_exc = Vec::new();

    extract_compiler_and_runtime_codes(cleaned, &mut codes);
    extract_exceptions_and_frames(cleaned, &mut composite_exc, &mut bare_exc, &mut codes);
    extract_failing_tests(cleaned, &mut tests);
    extract_text_command_exit_signatures(cleaned, &mut cmd_exits);

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for sig in codes
        .into_iter()
        .chain(composite_exc)
        .chain(tests)
        .chain(cmd_exits)
        .chain(bare_exc)
    {
        if out.len() >= MAX_ERROR_SIGNATURES {
            break;
        }
        if let Some(norm) = anchor(&sig)
            && seen.insert(norm.clone())
        {
            out.push(norm);
        }
    }
    out
}

/// Extract deterministic, normalized failure signatures for a failed command invocation (#84).
/// Combines `extract_error_signatures(output)` with normalized `err:cmd:<tool>:exit<N>` when a
/// recognized tool and non-zero exit code are present.
#[must_use]
pub fn extract_command_failure_signatures(
    command: &str,
    output: &str,
    exit_code: Option<i64>,
) -> Vec<String> {
    let mut sigs = extract_error_signatures(output);
    let effective_exit = exit_code
        .filter(|&c| (1..=65_535).contains(&c))
        .or_else(|| extract_exit_code_from_text(output));
    if let (Some(code), Some(tool)) = (effective_exit, normalize_command_tool(command)) {
        let cmd_sig = format!("err:cmd:{tool}:exit{code}");
        if !sigs.contains(&cmd_sig) {
            // Place `err:cmd:*` after Tier-1 signatures and before bare `err:exc:*`.
            let pos = sigs
                .iter()
                .position(|s| sig_specificity(s) < 90 && !s.starts_with("err:cmd:"))
                .unwrap_or(sigs.len());
            sigs.insert(pos, cmd_sig);
            sigs.truncate(MAX_ERROR_SIGNATURES);
        }
    }
    sigs
}

pub(crate) fn sig_specificity(sig: &str) -> u32 {
    if let Some(rest) = sig.strip_prefix("err:exc:") {
        if rest.contains(':') { 120 } else { 45 }
    } else if sig.starts_with("err:code:") || sig.starts_with("err:lint:") {
        100
    } else if sig.starts_with("err:test:") {
        90
    } else if sig.starts_with("err:cmd:") {
        35
    } else {
        0
    }
}

pub(crate) fn fts_probe_tokens_for_tier1(signatures: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for sig in signatures {
        if sig_specificity(sig) < 90 {
            continue;
        }
        let raw = if let Some(code) = sig.strip_prefix("err:code:") {
            Some(code.to_string())
        } else if let Some(lint) = sig.strip_prefix("err:lint:") {
            lint.rsplit("::").next().map(str::to_string)
        } else if let Some(rest) = sig.strip_prefix("err:exc:") {
            rest.split_once(':').map(|(_, detail)| detail.to_string())
        } else {
            sig.strip_prefix("err:test:").map(str::to_string)
        };
        if let Some(tok) = raw
            && tok.len() >= 3
            && tok.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && seen.insert(tok.clone())
        {
            out.push(tok);
            if out.len() >= 6 {
                break;
            }
        }
    }
    out
}
