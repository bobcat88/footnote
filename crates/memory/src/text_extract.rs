//! Text extraction: code anchors, error signatures and command tools.

use super::{HashSet, MAX_AUTO_ANCHORS, anchor};

const MAX_ERROR_SIGNATURES: usize = 12;
pub(crate) const MAX_ERROR_SCAN_BYTES: usize = 65_536;
const ERROR_SCAN_HEAD_BYTES: usize = 16_384;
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

const KNOWN_SINGLE_TOOLS: &[&str] = &[
    "rustc",
    "rustfmt",
    "pytest",
    "jest",
    "vitest",
    "mocha",
    "tsc",
    "eslint",
    "prettier",
    "biome",
    "ruff",
    "mypy",
    "flake8",
    "black",
    "pip",
    "node",
    "deno",
    "make",
    "cmake",
    "ninja",
    "msbuild",
    "gcc",
    "clang",
    "g++",
    "javac",
    "mvn",
    "gradle",
    "kubectl",
    "terraform",
    "wrangler",
    "cf",
    "sqlite3",
    "psql",
    "mysql",
    "curl",
    "ssh",
    "scp",
    "rsync",
    "tar",
    "footnote",
];

const CARGO_SUBCMDS: &[&str] = &[
    "build", "test", "clippy", "check", "run", "fmt", "doc", "bench", "install", "publish",
    "update", "nextest", "add", "fetch", "package",
];
const GIT_SUBCMDS: &[&str] = &[
    "commit",
    "push",
    "pull",
    "fetch",
    "merge",
    "rebase",
    "checkout",
    "switch",
    "worktree",
    "clone",
    "cherry-pick",
    "bisect",
    "apply",
    "am",
    "stash",
    "tag",
    "status",
    "diff",
];
const PM_SUBCMDS: &[&str] = &[
    "test",
    "build",
    "install",
    "ci",
    "publish",
    "lint",
    "exec",
    "add",
    "typecheck",
    "check",
    "dev",
];
const GO_SUBCMDS: &[&str] = &["test", "build", "vet", "run", "mod", "generate", "install"];
const DOCKER_SUBCMDS: &[&str] = &["build", "compose", "run", "push", "pull", "exec"];
const GH_SUBCMDS: &[&str] = &["pr", "issue", "run", "workflow", "release", "api", "auth"];
const UV_SUBCMDS: &[&str] = &["sync", "run", "pip", "venv", "build", "publish", "test"];
const DOTNET_SUBCMDS: &[&str] = &["build", "test", "run", "restore", "publish"];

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
    let norm = trimmed.replace('\\', "/");
    let norm = norm.trim_start_matches("./");
    // Reject absolute paths and Windows drive paths (e.g. C:/...)
    if norm.starts_with('/')
        || (norm.len() >= 2
            && norm.as_bytes()[0].is_ascii_alphabetic()
            && norm.as_bytes()[1] == b':')
    {
        return None;
    }
    let norm = norm.trim_end_matches('/');
    if norm.is_empty() {
        return None;
    }
    if norm.contains('/') {
        let segments: Vec<&str> = norm.split('/').collect();
        if segments.len() < 2 || !segments.iter().all(|s| is_valid_path_segment(s)) {
            return None;
        }
        let last = segments.last().copied()?;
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
    let parts: Vec<&str> = s.split("::").collect();
    if parts.iter().all(|p| is_ident_part(p)) && s.bytes().any(|b| b.is_ascii_alphabetic()) {
        return anchor(s);
    }
    None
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
    let mut push = |cand: String| {
        if out.len() < MAX_AUTO_ANCHORS && seen.insert(cand.clone()) {
            out.push(cand);
        }
    };

    // 1. Repo-relative file paths
    for tok in cleaned.split_whitespace() {
        if let Some(p) = extract_path_candidate(tok) {
            push(p);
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
            push(a);
        }
    }

    // 3. Explicit backticked code identifiers / symbols
    let mut rest = cleaned.as_str();
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        let inner = &after[..end];
        if let Some(sym) = extract_backtick_symbol(inner) {
            push(sym);
        }
        rest = &after[end + 1..];
    }

    // 4. Normalized failure / error signatures (#84)
    // `cleaned` is already URL-free, so skip the second `strip_urls` pass.
    for sig in error_signatures_from_stripped(&bounded_error_slice(&cleaned)) {
        push(sig);
    }

    out
}

fn bounded_error_slice(text: &str) -> std::borrow::Cow<'_, str> {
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
    let left_ok = start == 0
        || !(bytes[start - 1].is_ascii_alphanumeric()
            || bytes[start - 1] == b'_'
            || bytes[start - 1] == b'#');
    let right_ok =
        end >= bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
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

fn is_exception_class(tok: &str) -> bool {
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
            let mut rest = line;
            while let Some(s) = rest.find('`') {
                let after = &rest[s + 1..];
                let Some(e) = after.find('`') else {
                    break;
                };
                let inner = after[..e].trim();
                if !inner.is_empty()
                    && !inner.contains(char::is_whitespace)
                    && let Some(target) = looks_like_code_target(&format!("`{inner}`"))
                    && target != cls
                {
                    composite_out.push(format!("err:exc:{cls}:{target}"));
                }
                rest = &after[e + 1..];
            }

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

fn split_shell_segments(cmd: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            } else if c == '\\'
                && q == '"'
                && let Some(next) = chars.next()
            {
                cur.push(next);
            }
            continue;
        }
        match c {
            '"' | '\'' => {
                quote = Some(c);
                cur.push(c);
            }
            ';' => {
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            }
            '|' if chars.peek() == Some(&'|') => {
                chars.next();
                if !cur.trim().is_empty() {
                    segments.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        segments.push(cur);
    }
    segments
}

fn tokenize_shell(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = seg.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\'
                && q == '"'
                && let Some(next) = chars.next()
            {
                cur.push(next);
            } else {
                cur.push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn normalize_bin_name(raw: &str) -> String {
    let mut out = String::new();
    normalize_bin_name_into(raw, &mut out);
    out
}

/// `normalize_bin_name` into a reusable buffer (cleared first), so scanning a long log allocates
/// only while the buffer grows.
fn normalize_bin_name_into(raw: &str, out: &mut String) {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    out.clear();
    out.push_str(base);
    out.make_ascii_lowercase();
    let keep = [".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .find_map(|ext| out.strip_suffix(ext))
        .map_or(out.len(), str::len);
    out.truncate(keep);
    let alias = if out == "py" || out == "python3" || out.starts_with("python3.") {
        "python"
    } else if out == "pip3" {
        "pip"
    } else if out == "nodejs" {
        "node"
    } else {
        return;
    };
    out.clear();
    out.push_str(alias);
}

fn first_subcmd<'a>(args: &'a [String], allowed: &[&str]) -> Option<&'a str> {
    for arg in args {
        if arg.starts_with('-') || arg.starts_with('+') {
            continue;
        }
        let low = arg.to_ascii_lowercase();
        if allowed.contains(&low.as_str()) {
            return Some(arg.as_str());
        }
        return None;
    }
    None
}

fn normalize_segment_tool(seg: &str, depth: usize) -> Option<String> {
    if depth > 2 {
        return None;
    }
    let tokens = tokenize_shell(seg);
    if tokens.is_empty() {
        return None;
    }
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let low = t.to_ascii_lowercase();
        // Skip env assignments (`FOO=bar`, `$env:FOO=...`) and transparent wrappers.
        if t.starts_with("$env:") || (t.contains('=') && !t.starts_with('-')) {
            // PowerShell `$env:VAR = 'val'` has separate `=` and value tokens.
            if t.starts_with("$env:") && tokens.get(i + 1).is_some_and(|n| n == "=") {
                i += 3;
            } else {
                i += 1;
            }
            continue;
        }
        if matches!(
            low.as_str(),
            "sudo" | "env" | "time" | "nice" | "nohup" | "npx"
        ) {
            i += 1;
            continue;
        }
        break;
    }
    let bin = normalize_bin_name(tokens.get(i)?);
    let args = &tokens[i + 1..];

    // Skip non-tool directory/env setup builtins.
    if matches!(
        bin.as_str(),
        "cd" | "set-location"
            | "sl"
            | "pushd"
            | "popd"
            | "export"
            | "set"
            | "unset"
            | "echo"
            | "write-output"
            | "true"
            | "false"
            | "sleep"
            | "start-sleep"
    ) {
        return None;
    }

    // Unwrap shell wrappers (`pwsh -Command "..."`, `bash -c "..."`, `cmd /c "..."`).
    if matches!(
        bin.as_str(),
        "bash" | "sh" | "zsh" | "pwsh" | "powershell" | "cmd"
    ) {
        for (idx, arg) in args.iter().enumerate() {
            let low = arg.to_ascii_lowercase();
            if matches!(low.as_str(), "-c" | "/c" | "-command")
                && let Some(inner) = args.get(idx + 1)
            {
                return normalize_command_tool_inner(inner, depth + 1);
            }
        }
        return None;
    }

    // Unwrap `footnote run -- <cmd>` and `uv run <cmd>`.
    if bin == "footnote"
        && args.first().is_some_and(|a| a == "run")
        && let Some(sep) = args.iter().position(|a| a == "--")
        && let Some(rest) = args.get(sep + 1..)
        && !rest.is_empty()
    {
        return normalize_segment_tool(&rest.join(" "), depth + 1);
    }
    if bin == "uv" && args.first().is_some_and(|a| a == "run") && args.len() > 1 {
        let rest = &args[1..];
        if let Some(inner) = normalize_segment_tool(&rest.join(" "), depth + 1) {
            return Some(inner);
        }
    }

    match bin.as_str() {
        "cargo" => Some(match first_subcmd(args, CARGO_SUBCMDS) {
            Some(sub) => format!("cargo_{}", sub.to_ascii_lowercase()),
            None => "cargo".to_string(),
        }),
        "git" => Some(match first_subcmd(args, GIT_SUBCMDS) {
            Some(sub) => format!("git_{}", sub.to_ascii_lowercase().replace('-', "_")),
            None => "git".to_string(),
        }),
        "npm" | "pnpm" | "yarn" | "bun" => {
            if args.first().is_some_and(|a| a.eq_ignore_ascii_case("run"))
                && let Some(script) = args.get(1)
                && let Some(s) = sanitize_sig_part(script)
            {
                return Some(format!("{bin}_{s}"));
            }
            Some(match first_subcmd(args, PM_SUBCMDS) {
                Some(sub) => format!("{bin}_{}", sub.to_ascii_lowercase()),
                None => bin,
            })
        }
        "go" => Some(match first_subcmd(args, GO_SUBCMDS) {
            Some(sub) => format!("go_{}", sub.to_ascii_lowercase()),
            None => "go".to_string(),
        }),
        "docker" => Some(match first_subcmd(args, DOCKER_SUBCMDS) {
            Some(sub) => format!("docker_{}", sub.to_ascii_lowercase()),
            None => "docker".to_string(),
        }),
        "gh" => Some(match first_subcmd(args, GH_SUBCMDS) {
            Some(sub) => format!("gh_{}", sub.to_ascii_lowercase()),
            None => "gh".to_string(),
        }),
        "uv" => Some(match first_subcmd(args, UV_SUBCMDS) {
            Some(sub) => format!("uv_{}", sub.to_ascii_lowercase()),
            None => "uv".to_string(),
        }),
        "dotnet" => Some(match first_subcmd(args, DOTNET_SUBCMDS) {
            Some(sub) => format!("dotnet_{}", sub.to_ascii_lowercase()),
            None => "dotnet".to_string(),
        }),
        "python" => {
            if let Some(pos) = args.iter().position(|a| a == "-m")
                && let Some(module) = args.get(pos + 1)
                && let Some(m) = sanitize_sig_part(module)
            {
                if m == "pytest" {
                    return Some("pytest".to_string());
                }
                return Some(format!("python_{m}"));
            }
            Some("python".to_string())
        }
        other if KNOWN_SINGLE_TOOLS.contains(&other) => Some(other.replace('+', "pp")),
        _ => None,
    }
}

fn normalize_command_tool_inner(cmd: &str, depth: usize) -> Option<String> {
    let segments = split_shell_segments(cmd);
    for seg in segments.iter().rev() {
        if let Some(tool) = normalize_segment_tool(seg, depth) {
            return Some(tool);
        }
    }
    None
}

/// Normalize a shell command line into a canonical tool identifier (e.g. `cargo_test`, `pytest`,
/// `git_push`, `npm_build`) suitable for `err:cmd:<tool>:exit<N>` signatures (#84).
#[must_use]
pub fn normalize_command_tool(cmd: &str) -> Option<String> {
    normalize_command_tool_inner(cmd, 0)
}

fn parse_nonzero_exit_num(after: &str) -> Option<i64> {
    let trimmed =
        after.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '=' | '('));
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 5 {
        return None;
    }
    let next_char = trimmed[digits.len()..].chars().next();
    if next_char.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let code: i64 = digits.parse().ok()?;
    (1..=65_535).contains(&code).then_some(code)
}

/// Extract a non-zero exit code from command output or memory prose (e.g. `exit code 101`,
/// `exited with status 128`, `returncode 2`).
#[must_use]
pub fn extract_exit_code_from_text(text: &str) -> Option<i64> {
    let low = text.to_ascii_lowercase();
    for marker in [
        "exit code ",
        "exit code:",
        "exit_code=",
        "exit_code:",
        "exit status ",
        "exit status:",
        "exited with code ",
        "exited with status ",
        "exited with ",
        "returncode ",
        "returncode=",
        "return code ",
        "return code:",
    ] {
        if let Some(pos) = low.find(marker)
            && let Some(code) = parse_nonzero_exit_num(&text[pos + marker.len()..])
        {
            return Some(code);
        }
    }
    None
}

fn extract_text_command_exit_signatures(text: &str, out: &mut Vec<String>) {
    let Some(code) = extract_exit_code_from_text(text) else {
        return;
    };
    // Stream the words through a three-word window of reusable buffers instead of collecting a
    // `Vec<String>` for the whole log.
    let mut words = text
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '`' | '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';' | ':'
                )
        })
        .filter(|w| !w.is_empty());
    let mut win: [String; 3] = Default::default();
    let mut have = [false; 3];
    for (slot, present) in win.iter_mut().zip(&mut have) {
        let Some(raw) = words.next() else { break };
        normalize_bin_name_into(raw, slot);
        *present = true;
    }
    while have[0] {
        let w = win[0].as_str();
        let next = have[1].then(|| win[1].as_str());
        let next2 = have[2].then(|| win[2].as_str());
        let matched = match w {
            "cargo" => match next {
                Some(sub) if CARGO_SUBCMDS.contains(&sub) => Some(format!("cargo_{sub}")),
                _ => Some("cargo".to_string()),
            },
            "git" => match next {
                Some(sub) if GIT_SUBCMDS.contains(&sub) => {
                    Some(format!("git_{}", sub.replace('-', "_")))
                }
                _ => Some("git".to_string()),
            },
            "npm" | "pnpm" | "yarn" | "bun" => {
                if next == Some("run")
                    && let Some(script) = next2
                    && let Some(s) = sanitize_sig_part(script)
                {
                    Some(format!("{w}_{s}"))
                } else if let Some(sub) = next
                    && PM_SUBCMDS.contains(&sub)
                {
                    Some(format!("{w}_{sub}"))
                } else {
                    Some(w.to_string())
                }
            }
            "go" => match next {
                Some(sub) if GO_SUBCMDS.contains(&sub) => Some(format!("go_{sub}")),
                _ => None, // Avoid matching English word "go" without a subcommand
            },
            "docker" => match next {
                Some(sub) if DOCKER_SUBCMDS.contains(&sub) => Some(format!("docker_{sub}")),
                _ => Some("docker".to_string()),
            },
            "gh" => match next {
                Some(sub) if GH_SUBCMDS.contains(&sub) => Some(format!("gh_{sub}")),
                _ => None,
            },
            "uv" => match next {
                Some(sub) if UV_SUBCMDS.contains(&sub) => Some(format!("uv_{sub}")),
                _ => None,
            },
            "dotnet" => match next {
                Some(sub) if DOTNET_SUBCMDS.contains(&sub) => Some(format!("dotnet_{sub}")),
                _ => Some("dotnet".to_string()),
            },
            "pytest" | "jest" | "vitest" | "tsc" | "rustc" | "eslint" | "ruff" | "mypy"
            | "cmake" | "msbuild" | "ninja" | "wrangler" | "webpack" | "gradle" | "mvn"
            | "kubectl" | "terraform" | "python" => Some(w.to_string()),
            _ => None,
        };
        if let Some(tool) = matched {
            out.push(format!("err:cmd:{tool}:exit{code}"));
        }
        win.rotate_left(1);
        have.rotate_left(1);
        match words.next() {
            Some(raw) => {
                normalize_bin_name_into(raw, &mut win[2]);
                have[2] = true;
            }
            None => have[2] = false,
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
fn error_signatures_from_stripped(cleaned: &str) -> Vec<String> {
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

#[cfg(test)]
mod tests;
