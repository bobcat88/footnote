//! `footnote audit-prefix` (#380): measure Turn-1 fixed prompt overhead across instruction files,
//! skills, and registered MCP servers. The static scan reads local files. Optional probes start
//! user-configured stdio servers. Reports omit file contents, arguments, and environment values.

use crate::home::canonical_subdir_of_home;
use anyhow::{Context, Result};
use footnote_core::{portable, tokens_est};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};
use walkdir::WalkDir;

const MAX_READ_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PROBE_LINE: usize = 4 * 1024 * 1024;
/// Most MCP servers probed at once; each probe may wait out the whole timeout.
const PROBE_WORKERS: usize = 4;
const PROBE_INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"footnote-audit-prefix","version":"0.1"}}}"#;
const PROBE_NOTIFY: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const PROBE_LIST: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpScope {
    Project,
    User,
}

#[derive(Debug, Clone)]
struct McpEntry {
    agent: &'static str,
    scope: McpScope,
    name: String,
    transport: &'static str,
    config_path: PathBuf,
    command: Option<String>,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

fn home_dir() -> Result<PathBuf> {
    crate::home::home_dir().context("cannot determine home directory")
}

fn command_basename(cmd: &str) -> String {
    Path::new(cmd)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| cmd.to_string())
}

fn want_agent(filter: &str, agent: &str) -> bool {
    filter == "all" || filter == agent
}

/// Extract the byte length of YAML frontmatter (`--- ... ---`) at the top of a Markdown skill file.
fn frontmatter_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::metadata(path) else {
        return 0;
    };
    if meta.len() > MAX_READ_BYTES {
        return 0;
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return 0;
    };
    let rest = if let Some(r) = raw.strip_prefix("---\r\n") {
        r
    } else if let Some(r) = raw.strip_prefix("---\n") {
        r
    } else {
        return 0;
    };
    let mut offset = raw.len() - rest.len();
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" {
            return offset as u64;
        }
    }
    0
}

fn collect_md_files(dir: &Path, filename_filter: Option<&str>) -> Vec<PathBuf> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for entry in WalkDir::new(dir)
        .max_depth(4)
        .into_iter()
        .filter_entry(|e| {
            !(e.file_type().is_dir()
                && e.file_name()
                    .to_str()
                    .is_some_and(|n| n == ".trash" || n == ".git"))
        })
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let p = entry.path();
        if let Some(exact) = filename_filter {
            if p.file_name().and_then(|n| n.to_str()) == Some(exact) {
                out.push(p.to_path_buf());
            }
        } else if p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            out.push(p.to_path_buf());
        }
    }
    out.sort();
    out
}

fn parse_json_mcp_servers(
    path: &Path,
    agent: &'static str,
    scope: McpScope,
    out: &mut Vec<McpEntry>,
) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if !meta.is_file() || meta.len() > MAX_READ_BYTES {
        return;
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    let Ok(root) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    let Some(servers) = root
        .get("mcpServers")
        .or_else(|| root.get("servers"))
        .and_then(Value::as_object)
    else {
        return;
    };
    for (name, cfg) in servers {
        let Some(obj) = cfg.as_object() else {
            continue;
        };
        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string);
        let url = obj
            .get("url")
            .or_else(|| obj.get("serverUrl"))
            .or_else(|| obj.get("httpUrl"))
            .and_then(Value::as_str);
        let transport = if command.is_some() {
            "stdio"
        } else if url.is_some() {
            "http"
        } else {
            "unknown"
        };
        let args = obj
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let env = obj
            .get("env")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        out.push(McpEntry {
            agent,
            scope,
            name: name.clone(),
            transport,
            config_path: path.to_path_buf(),
            command,
            args,
            env,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TomlQuote {
    None,
    Basic,
    Literal,
    MultilineBasic,
    MultilineLiteral,
}

fn unescape_toml_basic_str(raw: &str, multiline: bool) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let next = chars.next()?;
        match next {
            'b' => out.push('\u{0008}'),
            't' => out.push('\t'),
            'n' => out.push('\n'),
            'f' => out.push('\u{000C}'),
            'r' => out.push('\r'),
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            'u' => {
                let mut hex = String::with_capacity(4);
                for _ in 0..4 {
                    hex.push(chars.next()?);
                }
                let code = u32::from_str_radix(&hex, 16).ok()?;
                out.push(char::from_u32(code)?);
            }
            'U' => {
                let mut hex = String::with_capacity(8);
                for _ in 0..8 {
                    hex.push(chars.next()?);
                }
                let code = u32::from_str_radix(&hex, 16).ok()?;
                out.push(char::from_u32(code)?);
            }
            '\n' if multiline => {
                while let Some(&ws) = chars.peek() {
                    if matches!(ws, ' ' | '\t' | '\r' | '\n') {
                        chars.next();
                    } else {
                        break;
                    }
                }
            }
            '\r' if multiline && chars.peek() == Some(&'\n') => {
                chars.next();
                while let Some(&ws) = chars.peek() {
                    if matches!(ws, ' ' | '\t' | '\r' | '\n') {
                        chars.next();
                    } else {
                        break;
                    }
                }
            }
            ' ' | '\t' if multiline => {
                // Line-ending backslash with trailing horizontal whitespace.
                while let Some(&ws) = chars.peek() {
                    if matches!(ws, ' ' | '\t') {
                        chars.next();
                    } else {
                        break;
                    }
                }
                if chars.peek() == Some(&'\r') {
                    chars.next();
                }
                if chars.peek() == Some(&'\n') {
                    chars.next();
                } else {
                    return None;
                }
                while let Some(&ws) = chars.peek() {
                    if matches!(ws, ' ' | '\t' | '\r' | '\n') {
                        chars.next();
                    } else {
                        break;
                    }
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Find the end of a TOML multiline string starting immediately after the opening `"""` or `'''`.
/// Returns `(inner_content, remainder_after_closing_delimiter)`.
fn take_toml_multiline(after_open: &str, quote: char) -> Option<(&str, &str)> {
    let body = if let Some(s) = after_open.strip_prefix("\r\n") {
        s
    } else if let Some(s) = after_open.strip_prefix('\n') {
        s
    } else {
        after_open
    };
    let delim = if quote == '"' { "\"\"\"" } else { "'''" };
    let basic = quote == '"';
    let mut escape = false;
    for (i, ch) in body.char_indices() {
        if basic {
            if escape {
                escape = false;
                continue;
            }
            if ch == '\\' {
                escape = true;
                continue;
            }
        }
        if ch == quote
            && let Some(tail) = body.get(i..)
            && let Some(after_delim) = tail.strip_prefix(delim)
        {
            // TOML permits up to 2 extra quote characters immediately before the closing delimiter.
            let mut extra = 0usize;
            for c in after_delim.chars().take(2) {
                if c == quote {
                    extra += 1;
                } else {
                    break;
                }
            }
            let content_end = i.saturating_add(extra);
            let close_end = content_end.saturating_add(delim.len());
            return Some((body.get(..content_end)?, body.get(close_end..)?));
        }
    }
    None
}

/// Consumes the remainder of a TOML multiline closing delimiter (`"""` or `'''`) after the
/// caller has read its first `quote`, including up to 2 extra adjacent quotes permitted by TOML.
fn consume_toml_multiline_close(
    src: &str,
    pos: usize,
    quote: char,
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
) -> bool {
    let delim = if quote == '"' { "\"\"\"" } else { "'''" };
    if !src.get(pos..).is_some_and(|tail| tail.starts_with(delim)) {
        return false;
    }
    let _ = chars.next();
    let _ = chars.next();
    for _ in 0..2 {
        if chars.peek().is_some_and(|&(_, c)| c == quote) {
            let _ = chars.next();
        } else {
            break;
        }
    }
    true
}

fn parse_toml_string_prefix(input: &str) -> Option<(String, &str)> {
    if let Some(after_open) = input.strip_prefix("\"\"\"") {
        let (inner, rest) = take_toml_multiline(after_open, '"')?;
        return Some((unescape_toml_basic_str(inner, true)?, rest));
    }
    if let Some(after_open) = input.strip_prefix("'''") {
        let (inner, rest) = take_toml_multiline(after_open, '\'')?;
        return Some((inner.to_string(), rest));
    }
    if let Some(after_open) = input.strip_prefix('"') {
        let mut escape = false;
        for (i, ch) in after_open.char_indices() {
            if escape {
                escape = false;
                continue;
            }
            if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                let inner = after_open.get(..i)?;
                let rest = after_open.get(i.saturating_add(1)..)?;
                return Some((unescape_toml_basic_str(inner, false)?, rest));
            }
        }
        return None;
    }
    if let Some(after_open) = input.strip_prefix('\'') {
        let close = after_open.find('\'')?;
        let inner = after_open.get(..close)?;
        let rest = after_open.get(close.saturating_add(1)..)?;
        return Some((inner.to_string(), rest));
    }
    None
}

fn parse_toml_string(v: &str) -> Option<String> {
    let trimmed = v.trim();
    let (s, rest) = parse_toml_string_prefix(trimmed)?;
    rest.trim().is_empty().then_some(s)
}

#[cfg_attr(not(test), allow(dead_code))]
fn strip_toml_comment(line: &str) -> &str {
    let mut state = TomlQuote::None;
    strip_toml_comment_with_state(line, &mut state)
}

fn strip_toml_comment_with_state<'a>(line: &'a str, state: &mut TomlQuote) -> &'a str {
    let mut escape = false;
    let mut chars = line.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match *state {
            TomlQuote::MultilineBasic => {
                if escape {
                    escape = false;
                    continue;
                }
                if ch == '\\' {
                    escape = true;
                } else if ch == '"' && consume_toml_multiline_close(line, i, '"', &mut chars) {
                    *state = TomlQuote::None;
                }
            }
            TomlQuote::MultilineLiteral => {
                if ch == '\'' && consume_toml_multiline_close(line, i, '\'', &mut chars) {
                    *state = TomlQuote::None;
                }
            }
            TomlQuote::Basic => {
                if escape {
                    escape = false;
                    continue;
                }
                if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    *state = TomlQuote::None;
                }
            }
            TomlQuote::Literal => {
                if ch == '\'' {
                    *state = TomlQuote::None;
                }
            }
            TomlQuote::None => match ch {
                '"' => {
                    if line.get(i..).is_some_and(|tail| tail.starts_with("\"\"\"")) {
                        let _ = chars.next();
                        let _ = chars.next();
                        *state = TomlQuote::MultilineBasic;
                    } else {
                        *state = TomlQuote::Basic;
                    }
                }
                '\'' => {
                    if line.get(i..).is_some_and(|tail| tail.starts_with("'''")) {
                        let _ = chars.next();
                        let _ = chars.next();
                        *state = TomlQuote::MultilineLiteral;
                    } else {
                        *state = TomlQuote::Literal;
                    }
                }
                '#' => return line.get(..i).map_or(line, str::trim_end),
                _ => {}
            },
        }
    }
    line
}

fn skip_toml_ws_and_comments(mut input: &str) -> &str {
    loop {
        let trimmed = input.trim_start_matches([' ', '\t', '\r', '\n']);
        if let Some(after_hash) = trimmed.strip_prefix('#') {
            input = match after_hash.find('\n') {
                Some(nl) => after_hash.get(nl.saturating_add(1)..).unwrap_or(""),
                None => "",
            };
        } else {
            return trimmed;
        }
    }
}

fn skip_toml_horiz_ws(input: &str) -> &str {
    input.trim_start_matches([' ', '\t'])
}

fn parse_toml_key_part(input: &str) -> Option<(String, &str)> {
    let trimmed = skip_toml_horiz_ws(input);
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        if trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''") {
            return None;
        }
        return parse_toml_string_prefix(trimmed);
    }
    let end = trimmed
        .char_indices()
        .find(|(_, ch)| !(ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-'))
        .map_or(trimmed.len(), |(i, _)| i);
    if end == 0 {
        return None;
    }
    let key = trimmed.get(..end)?.to_string();
    let rest = trimmed.get(end..)?;
    Some((key, rest))
}

fn parse_toml_dotted_key(input: &str) -> Option<(Vec<String>, &str)> {
    let mut parts = Vec::new();
    let (first, mut rest) = parse_toml_key_part(input)?;
    parts.push(first);
    loop {
        let after_ws = skip_toml_horiz_ws(rest);
        let Some(after_dot) = after_ws.strip_prefix('.') else {
            return Some((parts, after_ws));
        };
        let (part, next_rest) = parse_toml_key_part(after_dot)?;
        parts.push(part);
        rest = next_rest;
    }
}

/// Scans one TOML value starting at `input` (after `=`), respecting quotes, multiline strings,
/// nested `[...]` arrays, `{...}` inline tables, and `#` comments.
/// Returns `(value_slice, remainder)`.
fn scan_toml_value(input: &str) -> (&str, &str) {
    let mut state = TomlQuote::None;
    let mut bracket_depth: usize = 0;
    let mut brace_depth: usize = 0;
    let mut escape = false;
    let mut chars = input.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match state {
            TomlQuote::MultilineBasic => {
                if escape {
                    escape = false;
                    continue;
                }
                if ch == '\\' {
                    escape = true;
                } else if ch == '"' && consume_toml_multiline_close(input, i, '"', &mut chars) {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::MultilineLiteral => {
                if ch == '\'' && consume_toml_multiline_close(input, i, '\'', &mut chars) {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::Basic => {
                if escape {
                    escape = false;
                    continue;
                }
                if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::Literal => {
                if ch == '\'' {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::None => match ch {
                '"' => {
                    if input
                        .get(i..)
                        .is_some_and(|tail| tail.starts_with("\"\"\""))
                    {
                        let _ = chars.next();
                        let _ = chars.next();
                        state = TomlQuote::MultilineBasic;
                    } else {
                        state = TomlQuote::Basic;
                    }
                }
                '\'' => {
                    if input.get(i..).is_some_and(|tail| tail.starts_with("'''")) {
                        let _ = chars.next();
                        let _ = chars.next();
                        state = TomlQuote::MultilineLiteral;
                    } else {
                        state = TomlQuote::Literal;
                    }
                }
                '[' => bracket_depth = bracket_depth.saturating_add(1),
                ']' => bracket_depth = bracket_depth.saturating_sub(1),
                '{' => brace_depth = brace_depth.saturating_add(1),
                '}' => brace_depth = brace_depth.saturating_sub(1),
                '#' => {
                    if bracket_depth == 0 && brace_depth == 0 {
                        let val = input.get(..i).map_or("", str::trim_end);
                        let rest = input
                            .get(i..)
                            .and_then(|t| t.find('\n').and_then(|nl| t.get(nl.saturating_add(1)..)))
                            .unwrap_or("");
                        return (val, rest);
                    }
                    // Inside a multiline array/inline table, skip the comment to end of line.
                    for (_, c) in chars.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                '\n' if bracket_depth == 0 && brace_depth == 0 => {
                    let val = input.get(..i).map_or("", str::trim_end);
                    let rest = input.get(i.saturating_add(1)..).unwrap_or("");
                    return (val, rest);
                }
                _ => {}
            },
        }
    }
    (input.trim_end(), "")
}

/// Splits the interior of a TOML array (`[...]`) or inline table (`{...}`) on top-level commas,
/// respecting nested brackets/braces, all four string quote styles, and `#` comments.
fn split_toml_top_level(inner: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start: usize = 0;
    let mut state = TomlQuote::None;
    let mut bracket_depth: usize = 0;
    let mut brace_depth: usize = 0;
    let mut escape = false;
    let mut chars = inner.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match state {
            TomlQuote::MultilineBasic => {
                if escape {
                    escape = false;
                    continue;
                }
                if ch == '\\' {
                    escape = true;
                } else if ch == '"' && consume_toml_multiline_close(inner, i, '"', &mut chars) {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::MultilineLiteral => {
                if ch == '\'' && consume_toml_multiline_close(inner, i, '\'', &mut chars) {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::Basic => {
                if escape {
                    escape = false;
                    continue;
                }
                if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::Literal => {
                if ch == '\'' {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::None => match ch {
                '"' => {
                    if inner
                        .get(i..)
                        .is_some_and(|tail| tail.starts_with("\"\"\""))
                    {
                        let _ = chars.next();
                        let _ = chars.next();
                        state = TomlQuote::MultilineBasic;
                    } else {
                        state = TomlQuote::Basic;
                    }
                }
                '\'' => {
                    if inner.get(i..).is_some_and(|tail| tail.starts_with("'''")) {
                        let _ = chars.next();
                        let _ = chars.next();
                        state = TomlQuote::MultilineLiteral;
                    } else {
                        state = TomlQuote::Literal;
                    }
                }
                '#' => {
                    for (_, c) in chars.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                '[' => bracket_depth = bracket_depth.saturating_add(1),
                ']' => bracket_depth = bracket_depth.saturating_sub(1),
                '{' => brace_depth = brace_depth.saturating_add(1),
                '}' => brace_depth = brace_depth.saturating_sub(1),
                ',' if bracket_depth == 0 && brace_depth == 0 => {
                    if let Some(seg) = inner.get(start..i) {
                        let cleaned = strip_toml_item_comments(seg);
                        let trimmed = cleaned.trim();
                        if !trimmed.is_empty() {
                            out.push(trimmed);
                        }
                    }
                    start = i.saturating_add(1);
                }
                _ => {}
            },
        }
    }
    if let Some(tail) = inner.get(start..) {
        let cleaned = strip_toml_item_comments(tail);
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() {
            out.push(trimmed);
        }
    }
    out
}

/// Strips leading `# ...` comment lines and trailing `# ...` comment outside strings from a single
/// TOML array/inline-table item slice while preserving the original subslice.
fn strip_toml_item_comments(mut seg: &str) -> &str {
    loop {
        let trimmed = seg.trim_start_matches([' ', '\t', '\r', '\n']);
        if let Some(after_hash) = trimmed.strip_prefix('#') {
            seg = match after_hash.find('\n') {
                Some(nl) => after_hash.get(nl.saturating_add(1)..).unwrap_or(""),
                None => "",
            };
        } else {
            seg = trimmed;
            break;
        }
    }
    let mut state = TomlQuote::None;
    let mut escape = false;
    let mut chars = seg.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match state {
            TomlQuote::MultilineBasic => {
                if escape {
                    escape = false;
                    continue;
                }
                if ch == '\\' {
                    escape = true;
                } else if ch == '"' && consume_toml_multiline_close(seg, i, '"', &mut chars) {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::MultilineLiteral => {
                if ch == '\'' && consume_toml_multiline_close(seg, i, '\'', &mut chars) {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::Basic => {
                if escape {
                    escape = false;
                    continue;
                }
                if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::Literal => {
                if ch == '\'' {
                    state = TomlQuote::None;
                }
            }
            TomlQuote::None => match ch {
                '"' => {
                    if seg.get(i..).is_some_and(|t| t.starts_with("\"\"\"")) {
                        let _ = chars.next();
                        let _ = chars.next();
                        state = TomlQuote::MultilineBasic;
                    } else {
                        state = TomlQuote::Basic;
                    }
                }
                '\'' => {
                    if seg.get(i..).is_some_and(|t| t.starts_with("'''")) {
                        let _ = chars.next();
                        let _ = chars.next();
                        state = TomlQuote::MultilineLiteral;
                    } else {
                        state = TomlQuote::Literal;
                    }
                }
                '#' => return seg.get(..i).map_or(seg, str::trim_end),
                _ => {}
            },
        }
    }
    seg
}

fn parse_toml_string_array(v: &str) -> Option<Vec<String>> {
    let inner = v.trim().strip_prefix('[')?.strip_suffix(']')?;
    let mut out = Vec::new();
    for item in split_toml_top_level(inner) {
        if let Some(s) = parse_toml_string(item) {
            out.push(s);
        }
    }
    Some(out)
}

fn parse_toml_inline_env(v: &str) -> Option<Vec<(String, String)>> {
    let inner = v.trim().strip_prefix('{')?.strip_suffix('}')?;
    let mut out = Vec::new();
    for item in split_toml_top_level(inner) {
        let Some((keys, after_key)) = parse_toml_dotted_key(item) else {
            continue;
        };
        let Some(after_eq) = skip_toml_horiz_ws(after_key).strip_prefix('=') else {
            continue;
        };
        if keys.len() == 1
            && let Some(key) = keys.into_iter().next()
            && let Some(val) = parse_toml_string(after_eq)
        {
            out.push((key, val));
        }
    }
    Some(out)
}

struct TomlMcpServer {
    name: String,
    command: Option<String>,
    has_url: bool,
    args: Vec<String>,
    env: Vec<(String, String)>,
    enabled: bool,
}

impl TomlMcpServer {
    fn new(name: String) -> Self {
        Self {
            name,
            command: None,
            has_url: false,
            args: Vec::new(),
            env: Vec::new(),
            enabled: true,
        }
    }
}

enum TomlActiveSection {
    None,
    Server(usize),
    Env(usize),
}

fn skip_to_next_line(input: &str) -> &str {
    match input.find('\n') {
        Some(nl) => input.get(nl.saturating_add(1)..).unwrap_or(""),
        None => "",
    }
}

/// Minimal TOML reader for `[mcp_servers.<name>]` sections in `~/.codex/config.toml`.
fn parse_toml_mcp_servers(path: &Path, agent: &'static str, out: &mut Vec<McpEntry>) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if !meta.is_file() || meta.len() > MAX_READ_BYTES {
        return;
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    parse_toml_mcp_servers_str(&raw, path, agent, out);
}

fn parse_toml_mcp_servers_str(
    raw: &str,
    path: &Path,
    agent: &'static str,
    out: &mut Vec<McpEntry>,
) {
    let mut servers: Vec<TomlMcpServer> = Vec::new();
    let mut by_name: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut active = TomlActiveSection::None;

    let ensure_server = |name: String,
                         servers: &mut Vec<TomlMcpServer>,
                         by_name: &mut std::collections::BTreeMap<String, usize>|
     -> usize {
        if let Some(&idx) = by_name.get(&name) {
            return idx;
        }
        let idx = servers.len();
        by_name.insert(name.clone(), idx);
        servers.push(TomlMcpServer::new(name));
        idx
    };

    let mut rest = raw;
    loop {
        rest = skip_toml_ws_and_comments(rest);
        if rest.is_empty() {
            break;
        }
        if let Some(after_open) = rest.strip_prefix('[') {
            if after_open.starts_with('[') {
                active = TomlActiveSection::None;
                rest = skip_to_next_line(after_open);
                continue;
            }
            let Some((parts, after_key)) = parse_toml_dotted_key(after_open) else {
                active = TomlActiveSection::None;
                rest = skip_to_next_line(after_open);
                continue;
            };
            let Some(after_close) = skip_toml_horiz_ws(after_key).strip_prefix(']') else {
                active = TomlActiveSection::None;
                rest = skip_to_next_line(after_key);
                continue;
            };
            rest = skip_to_next_line(after_close);
            if parts.first().map(String::as_str) == Some("mcp_servers") {
                match parts.as_slice() {
                    [_, name] => {
                        let idx = ensure_server(name.clone(), &mut servers, &mut by_name);
                        active = TomlActiveSection::Server(idx);
                    }
                    [_, name, sub] if sub == "env" => {
                        let idx = ensure_server(name.clone(), &mut servers, &mut by_name);
                        active = TomlActiveSection::Env(idx);
                    }
                    _ => active = TomlActiveSection::None,
                }
            } else {
                active = TomlActiveSection::None;
            }
            continue;
        }

        let Some((keys, after_key)) = parse_toml_dotted_key(rest) else {
            rest = skip_to_next_line(rest);
            continue;
        };
        let Some(after_eq) = skip_toml_horiz_ws(after_key).strip_prefix('=') else {
            rest = skip_to_next_line(after_key);
            continue;
        };
        let (val_raw, next_rest) = scan_toml_value(skip_toml_horiz_ws(after_eq));
        rest = next_rest;

        match active {
            TomlActiveSection::None => {}
            TomlActiveSection::Env(idx) => {
                if keys.len() == 1
                    && let Some(k) = keys.into_iter().next()
                    && let Some(s) = parse_toml_string(val_raw)
                    && let Some(server) = servers.get_mut(idx)
                {
                    server.env.push((k, s));
                }
            }
            TomlActiveSection::Server(idx) => {
                let Some(server) = servers.get_mut(idx) else {
                    continue;
                };
                match keys.as_slice() {
                    [k] if k == "command" => {
                        if let Some(s) = parse_toml_string(val_raw) {
                            server.command = Some(s);
                        }
                    }
                    [k] if k == "url" => {
                        server.has_url = true;
                    }
                    [k] if k == "enabled" => match val_raw.trim() {
                        "false" => server.enabled = false,
                        "true" => server.enabled = true,
                        _ => {}
                    },
                    [k] if k == "args" => {
                        if let Some(arr) = parse_toml_string_array(val_raw) {
                            server.args = arr;
                        }
                    }
                    [k] if k == "env" => {
                        if let Some(pairs) = parse_toml_inline_env(val_raw) {
                            server.env.extend(pairs);
                        }
                    }
                    [prefix, k] if prefix == "env" => {
                        if let Some(s) = parse_toml_string(val_raw) {
                            server.env.push((k.clone(), s));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    for server in servers {
        if !server.enabled {
            continue;
        }
        let transport = if server.command.is_some() {
            "stdio"
        } else if server.has_url {
            "http"
        } else {
            "unknown"
        };
        out.push(McpEntry {
            agent,
            scope: McpScope::User,
            name: server.name,
            transport,
            config_path: path.to_path_buf(),
            command: server.command,
            args: server.args,
            env: server.env,
        });
    }
}

#[derive(Debug)]
struct ProbeOutcome {
    status: &'static str,
    tools_count: Option<usize>,
    schema_bytes: Option<u64>,
    note: Option<String>,
}

impl ProbeOutcome {
    fn without_schema(status: &'static str, note: impl Into<String>) -> Self {
        Self {
            status,
            tools_count: None,
            schema_bytes: None,
            note: Some(note.into()),
        }
    }
}

/// The probe's outcome, its note also saying that the request could not be sent (`sent`) when no answer came: a server
/// that exits before reading its input breaks the pipe. The status is still the one its output gave; an answer stays `ok`.
#[must_use]
fn note_send_error(mut outcome: ProbeOutcome, sent: Option<std::io::Error>) -> ProbeOutcome {
    if let Some(e) = sent
        && outcome.status != "ok"
    {
        let unsent = format!("could not send the probe request: {}", e.kind());
        outcome.note = Some(match outcome.note.take() {
            Some(note) => format!("{note}; {unsent}"),
            None => unsent,
        });
    }
    outcome
}

fn trusted_probe_dir(dir: &Path, root: &Path, cwd: &Path) -> bool {
    !dir.starts_with(cwd) && !dir.starts_with(root)
}

fn trusted_probe_path(path: &OsStr, root: &Path, cwd: &Path) -> Vec<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .filter_map(|dir| dir.canonicalize().ok())
        .filter(|dir| dir.is_dir() && trusted_probe_dir(dir, root, cwd))
        .collect()
}

fn resolve_probe_program(
    command: &str,
    path: &[PathBuf],
    root: &Path,
    cwd: &Path,
) -> Option<PathBuf> {
    let program = Path::new(command);
    let mut candidates = vec![program.to_path_buf()];
    if cfg!(windows) {
        if program.extension().is_none() {
            candidates.insert(0, program.with_extension("exe"));
        }
        if !program
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd"))
        {
            candidates.push(PathBuf::from(format!("{command}.cmd")));
        }
    }
    let checked_program = |file: PathBuf| {
        // Rust's Windows launcher can append .exe even to an absolute path.
        #[cfg(windows)]
        if !file
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            let mut with_exe = file.as_os_str().to_os_string();
            with_exe.push(".exe");
            let with_exe = PathBuf::from(with_exe);
            match with_exe.symlink_metadata() {
                Ok(_) => {
                    return footnote_core::is_executable_file(&with_exe).then_some(with_exe);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        footnote_core::is_executable_file(&file).then_some(file)
    };
    if program.is_absolute() {
        return candidates
            .into_iter()
            .find_map(checked_program)
            .filter(|file| {
                file.canonicalize().is_ok_and(|target| {
                    target
                        .parent()
                        .is_some_and(|dir| trusted_probe_dir(dir, root, cwd))
                })
            });
    }
    if program.file_name() != Some(program.as_os_str()) {
        return None;
    }
    // A bare name (no extension on Windows) goes through the shared resolver: absolute PATH dirs only, validated PATHEXT.
    if !cfg!(windows) || program.extension().is_none() {
        let joined = std::env::join_paths(path).ok()?;
        return footnote_core::resolve_on_path(
            command,
            &joined,
            std::env::var_os("PATHEXT").as_deref(),
            &[root, cwd],
        );
    }
    candidates
        .iter()
        .flat_map(|name| path.iter().map(move |dir| dir.join(name)))
        .filter_map(checked_program)
        .find(|file| {
            file.canonicalize().is_ok_and(|target| {
                target
                    .parent()
                    .is_some_and(|dir| trusted_probe_dir(dir, root, cwd))
            })
        })
}

fn probe_command(entry: &McpEntry, root: &Path, home: &Path) -> Result<Command, ProbeOutcome> {
    let Some(program) = entry.command.as_deref() else {
        return Err(ProbeOutcome::without_schema(
            "skipped",
            "non-stdio transport",
        ));
    };
    let project_skip =
        || ProbeOutcome::without_schema("skipped", "project MCP configuration is static only");
    if entry.scope == McpScope::Project {
        return Err(project_skip());
    }
    let (Ok(checkout), Ok(cwd), Ok(user_home), Ok(config)) = (
        root.canonicalize(),
        std::env::current_dir().and_then(fs::canonicalize),
        home.canonicalize(),
        entry.config_path.canonicalize(),
    ) else {
        return Err(ProbeOutcome::without_schema(
            "error",
            "could not verify probe paths",
        ));
    };
    if config.starts_with(&checkout) {
        return Err(project_skip());
    }
    if user_home.starts_with(&checkout) {
        return Err(ProbeOutcome::without_schema(
            "skipped",
            "probe working directory is inside the project",
        ));
    }

    let path_env = entry
        .env
        .iter()
        .rfind(|(key, _)| key == "PATH" || (cfg!(windows) && key.eq_ignore_ascii_case("PATH")))
        .map(|(_, value)| value.into())
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let path = trusted_probe_path(&path_env, &checkout, &cwd);
    let program = resolve_probe_program(program, &path, &checkout, &cwd).ok_or_else(|| {
        ProbeOutcome::without_schema("error", "command did not resolve to an absolute executable")
    })?;
    let child_path = std::env::join_paths(path)
        .map_err(|_| ProbeOutcome::without_schema("error", "could not set probe PATH"))?;
    let mut cmd = Command::new(program);
    cmd.current_dir(user_home)
        .args(&entry.args)
        .envs(entry.env.iter().map(|(key, value)| (key, value)))
        .env("PATH", child_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(cmd)
}

/// Probes every entry, at most `PROBE_WORKERS` at a time; the outcomes come back in `entries` order.
fn probe_all(
    entries: &[McpEntry],
    root: &Path,
    home: &Path,
    timeout: Duration,
) -> Vec<ProbeOutcome> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut out: Vec<Option<ProbeOutcome>> = entries.iter().map(|_| None).collect();
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..entries.len().min(PROBE_WORKERS))
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(entry) = entries.get(i) else { break };
                        done.push((i, probe_stdio_mcp(entry, root, home, timeout)));
                    }
                    done
                })
            })
            .collect();
        for w in workers {
            for (i, o) in w.join().unwrap_or_default() {
                out[i] = Some(o);
            }
        }
    });
    out.into_iter()
        .map(|o| o.unwrap_or_else(|| ProbeOutcome::without_schema("error", "probe did not finish")))
        .collect()
}

/// Perform a bounded read-only `initialize` + `tools/list` JSON-RPC handshake on one stdio MCP server.
fn probe_stdio_mcp(entry: &McpEntry, root: &Path, home: &Path, timeout: Duration) -> ProbeOutcome {
    let mut cmd = match probe_command(entry, root, home) {
        Ok(cmd) => cmd,
        Err(outcome) => return outcome,
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ProbeOutcome::without_schema("error", format!("spawn failed: {}", e.kind()));
        }
    };
    let mut send_error = None;
    if let Some(mut stdin) = child.stdin.take() {
        let payload = format!("{PROBE_INIT}\n{PROBE_NOTIFY}\n{PROBE_LIST}\n");
        send_error = stdin
            .write_all(payload.as_bytes())
            .and_then(|()| stdin.flush())
            .err();
    }
    let Some(stdout) = child.stdout.take() else {
        footnote_core::kill_process_tree(&mut child);
        let _ = child.wait();
        return ProbeOutcome {
            status: "error",
            tools_count: None,
            schema_bytes: None,
            note: Some("no stdout pipe".into()),
        };
    };

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let outcome = read_probe_tools_list(BufReader::new(stdout));
        let _ = tx.send(outcome);
    });

    let outcome = match rx.recv_timeout(timeout) {
        Ok(o) => o,
        Err(_) => ProbeOutcome {
            status: "timeout",
            tools_count: None,
            schema_bytes: None,
            note: Some(format!("timed out after {}s", timeout.as_secs())),
        },
    };
    footnote_core::kill_process_tree(&mut child);
    let _ = child.wait();
    note_send_error(outcome, send_error)
}

fn read_probe_tools_list(mut reader: impl std::io::BufRead) -> ProbeOutcome {
    let mut buf = Vec::new();
    let mut outcome = ProbeOutcome {
        status: "error",
        tools_count: None,
        schema_bytes: None,
        note: Some("no tools/list response".into()),
    };
    for _ in 0..64 {
        buf.clear();
        let Ok(n) = (&mut reader)
            .take(MAX_PROBE_LINE as u64)
            .read_until(b'\n', &mut buf)
        else {
            break;
        };
        if n == 0 {
            break;
        }
        if n == MAX_PROBE_LINE && !buf.ends_with(b"\n") {
            // Drain the remainder of the oversized line so it is not split into a fake JSON-RPC message.
            loop {
                buf.clear();
                match (&mut reader)
                    .take(MAX_PROBE_LINE as u64)
                    .read_until(b'\n', &mut buf)
                {
                    Ok(0) | Err(_) => break,
                    Ok(_) if buf.ends_with(b"\n") => break,
                    Ok(_) => {}
                }
            }
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if msg.get("id") == Some(&json!(2))
            && let Some(result) = msg.get("result")
        {
            let tools_count = result
                .get("tools")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            let bytes = serde_json::to_vec(result).map_or(0, |b| b.len() as u64);
            outcome = ProbeOutcome {
                status: "ok",
                tools_count: Some(tools_count),
                schema_bytes: Some(bytes),
                note: None,
            };
            break;
        }
    }
    outcome
}

/// Detect T3 Code isolated Antigravity config directories (`~/.t3/userdata/providers/antigravity/<id>/config`)
/// and `$GEMINI_HOME/config` when `GEMINI_HOME` points inside `home`.
fn t3_antigravity_config_dirs(home: &Path) -> Vec<PathBuf> {
    crate::install::t3_antigravity_config_dirs(home)
        .into_iter()
        .map(|(_, cfg)| cfg)
        .collect()
}

/// Detect T3 Code userdata-level MCP configuration files under `~/.t3/userdata/` (and `T3_USERDATA_DIR` inside `home`).
fn t3_userdata_mcp_configs(home: &Path) -> Vec<PathBuf> {
    let mut roots = vec![home.join(".t3/userdata")];
    if let Some(dir) = std::env::var_os("T3_USERDATA_DIR").filter(|v| !v.is_empty())
        && let Some(p) = canonical_subdir_of_home(&dir, home)
        && !roots.contains(&p)
    {
        roots.push(p);
    }
    let mut files = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        for name in ["mcp_config.json", "mcp.json", "settings.json"] {
            let candidate = root.join(name);
            if candidate.is_file() {
                files.push(candidate);
            }
        }
        let providers = root.join("providers");
        if let Ok(kinds) = fs::read_dir(&providers) {
            let mut kind_dirs: Vec<PathBuf> = kinds
                .filter_map(std::result::Result::ok)
                .map(|e| e.path())
                .filter(|p| p.is_dir() && p.file_name() != Some(OsStr::new("antigravity")))
                .collect();
            kind_dirs.sort();
            for kd in kind_dirs {
                if let Ok(instances) = fs::read_dir(&kd) {
                    let mut inst_dirs: Vec<PathBuf> = instances
                        .filter_map(std::result::Result::ok)
                        .map(|e| e.path())
                        .filter(|p| p.is_dir())
                        .collect();
                    inst_dirs.sort();
                    for inst in inst_dirs {
                        for rel in ["mcp_config.json", "mcp.json", "config/mcp_config.json"] {
                            let candidate = inst.join(rel);
                            if candidate.is_file() {
                                files.push(candidate);
                            }
                        }
                    }
                }
            }
        }
    }
    files
}

/// Summarize detected T3 Code surfaces and environment marker names (never values).
fn t3_code_metadata(home: &Path) -> Value {
    let agy_dirs: Vec<String> = t3_antigravity_config_dirs(home)
        .into_iter()
        .map(|p| portable(&p))
        .collect();
    let userdata_configs: Vec<String> = t3_userdata_mcp_configs(home)
        .into_iter()
        .map(|p| portable(&p))
        .collect();
    let env_markers: Vec<&'static str> = [
        "T3_ACP_MCP_NODE",
        "T3_ACP_MCP_CALL",
        "T3_ACP_MCP_ENTRYPOINT",
        "T3_CODE_HOME",
        "T3_USERDATA_DIR",
    ]
    .into_iter()
    .filter(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
    .collect();
    let detected = !agy_dirs.is_empty() || !userdata_configs.is_empty() || !env_markers.is_empty();
    json!({
        "detected": detected,
        "antigravity_config_dirs": agy_dirs,
        "userdata_mcp_configs": userdata_configs,
        "env_markers": env_markers,
    })
}

pub fn run(root: &Path, agent_filter: &str, probe_mcp: bool, timeout_secs: u64) -> Result<Value> {
    let home = home_dir()?;
    run_with_home(root, &home, agent_filter, probe_mcp, timeout_secs)
}

pub(crate) fn run_with_home(
    root: &Path,
    home: &Path,
    agent_filter: &str,
    probe_mcp: bool,
    timeout_secs: u64,
) -> Result<Value> {
    let timeout = Duration::from_secs(timeout_secs.clamp(1, 30));
    let mut seen_paths: BTreeSet<String> = BTreeSet::new();
    let mut instructions: Vec<Value> = Vec::new();
    let mut skills: Vec<Value> = Vec::new();
    let mut mcp_entries: Vec<McpEntry> = Vec::new();

    let mut add_instruction = |scope: &str, agent: &str, path: &Path| {
        if !path.is_file() {
            return;
        }
        let key = portable(path);
        if !seen_paths.insert(key.clone()) {
            return;
        }
        let bytes = fs::metadata(path).map_or(0, |m| m.len());
        instructions.push(json!({
            "kind": "instruction",
            "scope": scope,
            "agent": agent,
            "path": key,
            "bytes": bytes,
            "tokens_est": tokens_est(bytes),
        }));
    };

    // Project-level instruction files
    for (rel, agent) in [
        ("CLAUDE.md", "claude"),
        (".claude/CLAUDE.md", "claude"),
        ("AGENTS.md", "codex"),
        ("GEMINI.md", "gemini"),
        (".cursorrules", "all"),
        (".github/copilot-instructions.md", "all"),
    ] {
        if agent == "all" || want_agent(agent_filter, agent) {
            add_instruction("project", agent, &root.join(rel));
        }
    }
    if want_agent(agent_filter, "claude") {
        for p in collect_md_files(&root.join(".claude/rules"), None) {
            add_instruction("project", "claude", &p);
        }
    }

    // User-level instruction files
    if want_agent(agent_filter, "claude") {
        add_instruction("user", "claude", &home.join(".claude/CLAUDE.md"));
        for p in collect_md_files(&home.join(".claude/rules"), None) {
            add_instruction("user", "claude", &p);
        }
    }
    if want_agent(agent_filter, "codex") {
        add_instruction("user", "codex", &home.join(".codex/AGENTS.md"));
        add_instruction("user", "codex", &home.join(".codex/instructions.md"));
    }
    if want_agent(agent_filter, "gemini") {
        add_instruction("user", "gemini", &home.join(".gemini/GEMINI.md"));
    }
    if want_agent(agent_filter, "antigravity") || want_agent(agent_filter, "t3-code") {
        for p in collect_md_files(&home.join(".gemini/config/rules"), None) {
            add_instruction("user", "antigravity", &p);
        }
        for cfg in t3_antigravity_config_dirs(home) {
            for p in collect_md_files(&cfg.join("rules"), None) {
                add_instruction("user", "antigravity", &p);
            }
        }
    }

    // Skills and slash commands
    let mut add_skill = |scope: &str, agent: &str, path: &Path| {
        if !path.is_file() {
            return;
        }
        let key = portable(path);
        if !seen_paths.insert(key.clone()) {
            return;
        }
        let bytes = fs::metadata(path).map_or(0, |m| m.len());
        let fm = frontmatter_bytes(path);
        let name = if path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md") {
            path.parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "skill".into())
        } else {
            path.file_stem()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "command".into())
        };
        skills.push(json!({
            "kind": "skill",
            "scope": scope,
            "agent": agent,
            "name": name,
            "path": key,
            "bytes": bytes,
            "tokens_est": tokens_est(bytes),
            "frontmatter_bytes": fm,
            "frontmatter_tokens_est": tokens_est(fm),
        }));
    };

    if want_agent(agent_filter, "claude") {
        for p in collect_md_files(&root.join(".claude/commands"), None) {
            add_skill("project", "claude", &p);
        }
        for p in collect_md_files(&root.join(".claude/skills"), Some("SKILL.md")) {
            add_skill("project", "claude", &p);
        }
        for p in collect_md_files(&home.join(".claude/commands"), None) {
            add_skill("user", "claude", &p);
        }
        for p in collect_md_files(&home.join(".claude/skills"), Some("SKILL.md")) {
            add_skill("user", "claude", &p);
        }
    }
    if want_agent(agent_filter, "codex") {
        for p in collect_md_files(&home.join(".codex/skills"), Some("SKILL.md")) {
            add_skill("user", "codex", &p);
        }
    }
    if want_agent(agent_filter, "gemini") {
        for p in collect_md_files(&home.join(".gemini/commands"), None) {
            add_skill("user", "gemini", &p);
        }
        for p in collect_md_files(&home.join(".gemini/skills"), Some("SKILL.md")) {
            add_skill("user", "gemini", &p);
        }
    }
    if want_agent(agent_filter, "antigravity") || want_agent(agent_filter, "t3-code") {
        for p in collect_md_files(&home.join(".gemini/config/skills"), Some("SKILL.md")) {
            add_skill("user", "antigravity", &p);
        }
        for p in collect_md_files(&home.join(".gemini/antigravity/skills"), Some("SKILL.md")) {
            add_skill("user", "antigravity", &p);
        }
        for cfg in t3_antigravity_config_dirs(home) {
            for p in collect_md_files(&cfg.join("skills"), Some("SKILL.md")) {
                add_skill("user", "antigravity", &p);
            }
            if let Some(parent) = cfg.parent() {
                for p in collect_md_files(
                    &parent.join("antigravity-acp/builtin/skills"),
                    Some("SKILL.md"),
                ) {
                    add_skill("user", "antigravity", &p);
                }
            }
        }
    }

    // Registered MCP servers
    if want_agent(agent_filter, "claude") {
        parse_json_mcp_servers(
            &root.join(".mcp.json"),
            "claude",
            McpScope::Project,
            &mut mcp_entries,
        );
        parse_json_mcp_servers(
            &home.join(".claude.json"),
            "claude",
            McpScope::User,
            &mut mcp_entries,
        );
        parse_json_mcp_servers(
            &home.join(".claude/settings.json"),
            "claude",
            McpScope::User,
            &mut mcp_entries,
        );
    }
    if want_agent(agent_filter, "codex") {
        parse_toml_mcp_servers(&home.join(".codex/config.toml"), "codex", &mut mcp_entries);
    }
    if want_agent(agent_filter, "gemini") {
        parse_json_mcp_servers(
            &home.join(".gemini/settings.json"),
            "gemini",
            McpScope::User,
            &mut mcp_entries,
        );
    }
    if want_agent(agent_filter, "antigravity") || want_agent(agent_filter, "t3-code") {
        parse_json_mcp_servers(
            &home.join(".gemini/config/mcp_config.json"),
            "antigravity",
            McpScope::User,
            &mut mcp_entries,
        );
        for cfg in t3_antigravity_config_dirs(home) {
            parse_json_mcp_servers(
                &cfg.join("mcp_config.json"),
                "antigravity",
                McpScope::User,
                &mut mcp_entries,
            );
        }
    }
    if want_agent(agent_filter, "t3-code") {
        for cfg_file in t3_userdata_mcp_configs(home) {
            parse_json_mcp_servers(&cfg_file, "t3-code", McpScope::User, &mut mcp_entries);
        }
    }

    // Dedup MCP servers by (agent, name)
    let mut seen_mcp: BTreeSet<(&str, String)> = BTreeSet::new();
    mcp_entries.retain(|e| seen_mcp.insert((e.agent, e.name.clone())));

    let mut mcp_servers: Vec<Value> = Vec::with_capacity(mcp_entries.len());
    let mut mcp_schema_bytes: u64 = 0;
    let mut mcp_probed: usize = 0;
    let mut outcomes = if probe_mcp {
        probe_all(&mcp_entries, root, home, timeout).into_iter()
    } else {
        Vec::new().into_iter()
    };
    for entry in &mcp_entries {
        let mut row = json!({
            "kind": "mcp_server",
            "agent": entry.agent,
            "name": entry.name,
            "transport": entry.transport,
            "command": entry.command.as_deref().map(command_basename),
            "config_path": portable(&entry.config_path),
            "probe_status": "not_probed",
        });
        if let Some(outcome) = outcomes.next() {
            row["probe_status"] = json!(outcome.status);
            if let Some(n) = outcome.tools_count {
                row["tools_count"] = json!(n);
            }
            if let Some(b) = outcome.schema_bytes {
                row["schema_bytes"] = json!(b);
                row["tokens_est"] = json!(tokens_est(b));
                mcp_schema_bytes += b;
                mcp_probed += 1;
            }
            if let Some(note) = outcome.note {
                row["note"] = json!(note);
            }
        }
        mcp_servers.push(row);
    }

    // Build unified top-contributors ranking (descending by estimated Turn-1 tokens)
    let mut ranked: Vec<Value> = Vec::new();
    for item in &instructions {
        ranked.push(json!({
            "kind": "instruction",
            "agent": item["agent"],
            "name": item["path"],
            "bytes": item["bytes"],
            "tokens_est": item["tokens_est"],
        }));
    }
    for item in &skills {
        let fm = item["frontmatter_bytes"].as_u64().unwrap_or(0);
        let bytes = if fm > 0 {
            fm
        } else {
            item["bytes"].as_u64().unwrap_or(0)
        };
        ranked.push(json!({
            "kind": "skill",
            "agent": item["agent"],
            "name": item["name"],
            "bytes": bytes,
            "tokens_est": tokens_est(bytes),
        }));
    }
    for item in &mcp_servers {
        if let Some(b) = item["schema_bytes"].as_u64() {
            ranked.push(json!({
                "kind": "mcp_server",
                "agent": item["agent"],
                "name": item["name"],
                "tools_count": item["tools_count"],
                "bytes": b,
                "tokens_est": tokens_est(b),
            }));
        }
    }
    ranked.sort_by(|a, b| {
        b["tokens_est"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["tokens_est"].as_u64().unwrap_or(0))
            .then_with(|| {
                a["name"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["name"].as_str().unwrap_or(""))
            })
    });

    let instruction_bytes: u64 = instructions
        .iter()
        .filter_map(|i| i["bytes"].as_u64())
        .sum();
    let skill_full_bytes: u64 = skills.iter().filter_map(|s| s["bytes"].as_u64()).sum();
    let skill_prefix_bytes: u64 = skills
        .iter()
        .map(|s| {
            let fm = s["frontmatter_bytes"].as_u64().unwrap_or(0);
            if fm > 0 {
                fm
            } else {
                s["bytes"].as_u64().unwrap_or(0)
            }
        })
        .sum();
    let measured_prefix_bytes = instruction_bytes + skill_prefix_bytes + mcp_schema_bytes;
    let measured_prefix_tokens = tokens_est(measured_prefix_bytes);

    Ok(json!({
        "agent_filter": agent_filter,
        "probe_mcp": probe_mcp,
        "totals": {
            "instruction_files": instructions.len(),
            "instruction_bytes": instruction_bytes,
            "instruction_tokens_est": tokens_est(instruction_bytes),
            "skills": skills.len(),
            "skill_prefix_bytes": skill_prefix_bytes,
            "skill_full_bytes": skill_full_bytes,
            "skill_prefix_tokens_est": tokens_est(skill_prefix_bytes),
            "mcp_servers": mcp_servers.len(),
            "mcp_probed": mcp_probed,
            "mcp_schema_bytes": mcp_schema_bytes,
            "mcp_tokens_est": tokens_est(mcp_schema_bytes),
            "measured_prefix_bytes": measured_prefix_bytes,
            "measured_prefix_tokens_est": measured_prefix_tokens,
            "projected_50_turn_cache_read_tokens": measured_prefix_tokens * 50,
        },
        "top_contributors": ranked.into_iter().take(25).collect::<Vec<_>>(),
        "instructions": instructions,
        "skills": skills,
        "mcp_servers": mcp_servers,
        "t3_code": t3_code_metadata(home),
        "note": "The local scan reports paths, counts, and command basenames. It omits file contents, arguments, and environment values. Pass --probe-mcp to measure exact tools/list bytes for user-level stdio servers."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_prefix_skips_project_stdio_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&home).unwrap();
        let config = json!({"mcpServers": {"shared": {
            "command": temp.path().join("unused-command"),
            "scope": "user"
        }}});
        fs::write(root.join(".mcp.json"), config.to_string()).unwrap();
        fs::write(home.join(".claude.json"), config.to_string()).unwrap();

        let report = run_with_home(&root, &home, "claude", true, 1).unwrap();
        assert_eq!(report["totals"]["mcp_servers"], 1);
        assert_eq!(report["totals"]["mcp_probed"], 0);
        let project = &report["mcp_servers"][0];
        assert_eq!(project["config_path"], portable(&root.join(".mcp.json")));
        assert_eq!(project["probe_status"], "skipped");
        assert_eq!(project["note"], "project MCP configuration is static only");
    }

    #[test]
    fn parallel_probes_report_every_server_in_the_unprobed_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&home).unwrap();
        let servers: serde_json::Map<String, Value> = (0..9)
            .map(|i| {
                let missing = temp.path().join(format!("missing-{i}"));
                (format!("s{i}"), json!({"command": missing}))
            })
            .collect();
        fs::write(
            home.join(".claude.json"),
            json!({ "mcpServers": servers }).to_string(),
        )
        .unwrap();
        let names = |r: &Value| -> Vec<Value> {
            r["mcp_servers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["name"].clone())
                .collect()
        };
        let plain = run_with_home(&root, &home, "claude", false, 1).unwrap();
        let probed = run_with_home(&root, &home, "claude", true, 1).unwrap();
        assert_eq!(names(&plain).len(), 9);
        assert_eq!(names(&plain), names(&probed));
        for s in probed["mcp_servers"].as_array().unwrap() {
            assert_eq!(s["probe_status"], "error", "{s}");
        }
    }

    #[test]
    fn audit_prefix_resolves_bare_commands_using_only_trusted_absolute_path_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let nested = root.join("bin");
        let cwd = temp.path().join("cwd");
        let home = temp.path().join("home");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&cwd).unwrap();
        fs::create_dir(&home).unwrap();
        let root = root.canonicalize().unwrap();
        let cwd = cwd.canonicalize().unwrap();
        // Outside the process cwd, which `probe_command` excludes with its subfolders (`target/` is inside it).
        let file_name = if cfg!(windows) { "tool.exe" } else { "tool" };
        let exe = launchable(&temp.path().join("tools"), file_name)
            .canonicalize()
            .unwrap();
        let bin = exe.parent().unwrap();
        let name = "tool";
        let below_cwd = cwd.join("sub");
        fs::create_dir(&below_cwd).unwrap();

        let excluded = std::env::join_paths([
            Path::new(""),
            Path::new("."),
            &root,
            &nested,
            &cwd,
            &below_cwd,
        ])
        .unwrap();
        let path = trusted_probe_path(&excluded, &root, &cwd);
        assert!(path.is_empty());
        assert!(resolve_probe_program(name, &path, &root, &cwd).is_none());

        let eligible = std::env::join_paths([bin]).unwrap();
        let path = trusted_probe_path(&eligible, &root, &cwd);
        assert_eq!(path, [bin]);
        assert_eq!(
            resolve_probe_program(name, &path, &root, &cwd).as_ref(),
            Some(&exe)
        );

        let config_path = home.join(".claude.json");
        let config = json!({"mcpServers": {"user-test": {
            "command": name,
            "env": {"PATH": eligible.to_str().unwrap()}
        }}});
        fs::write(&config_path, config.to_string()).unwrap();
        let mut entries = Vec::new();
        parse_json_mcp_servers(&config_path, "claude", McpScope::User, &mut entries);
        let entry = &entries[0];
        let command = probe_command(entry, &root, &home).unwrap();
        assert_eq!(Path::new(command.get_program()), exe);
        assert_eq!(
            command.get_current_dir(),
            Some(home.canonicalize().unwrap().as_path())
        );

        let skipped = probe_command(entry, temp.path(), &home).unwrap_err();
        assert_eq!(skipped.status, "skipped");
        assert_eq!(
            skipped.note.as_deref(),
            Some("project MCP configuration is static only")
        );
    }

    #[test]
    fn a_probe_request_that_could_not_be_sent_is_in_the_note_unless_answered() {
        let broken = || Some(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        // The server exited before reading: still an error, its note now also saying why.
        let silent = note_send_error(
            ProbeOutcome::without_schema("error", "no tools/list response"),
            broken(),
        );
        assert_eq!(
            (silent.status, silent.note.as_deref()),
            (
                "error",
                Some("no tools/list response; could not send the probe request: broken pipe")
            )
        );
        let late = note_send_error(
            ProbeOutcome::without_schema("timeout", "timed out after 1s"),
            broken(),
        );
        assert_eq!(
            late.note.as_deref(),
            Some("timed out after 1s; could not send the probe request: broken pipe")
        );
        // An answer is an answer, whatever happened to the rest of the request.
        let answered = ProbeOutcome {
            status: "ok",
            tools_count: Some(1),
            schema_bytes: Some(2),
            note: None,
        };
        let answered = note_send_error(answered, broken());
        assert_eq!((answered.status, answered.note), ("ok", None));
        let sent = note_send_error(
            ProbeOutcome::without_schema("timeout", "timed out after 1s"),
            None,
        );
        assert_eq!(sent.note.as_deref(), Some("timed out after 1s"));
    }

    #[test]
    fn audit_prefix_scans_t3_code_surfaces_and_handles_missing_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();

        // Nonexistent T3 Code paths should succeed with zero entries and no error.
        let empty = run_with_home(&root, &home, "t3-code", false, 1).unwrap();
        assert_eq!(empty["totals"]["mcp_servers"], 0);
        assert_eq!(empty["totals"]["instruction_files"], 0);
        assert_eq!(empty["totals"]["skills"], 0);

        // Populate isolated T3 Code antigravity provider dir + userdata mcp.json.
        let t3_cfg = home.join(".t3/userdata/providers/antigravity/prov1/config");
        let t3_rules = t3_cfg.join("rules");
        let t3_skill = t3_cfg.join("skills/t3-demo");
        let t3_builtin = home.join(
            ".t3/userdata/providers/antigravity/prov1/antigravity-acp/builtin/skills/t3-builtin",
        );
        fs::create_dir_all(&t3_rules).unwrap();
        fs::create_dir_all(&t3_skill).unwrap();
        fs::create_dir_all(&t3_builtin).unwrap();
        fs::write(t3_rules.join("workspace.md"), "rule body").unwrap();
        fs::write(
            t3_skill.join("SKILL.md"),
            "---\nname: t3-demo\n---\nbody text\n",
        )
        .unwrap();
        fs::write(
            t3_builtin.join("SKILL.md"),
            "---\nname: t3-builtin\n---\nbuiltin body\n",
        )
        .unwrap();
        fs::write(
            t3_cfg.join("mcp_config.json"),
            json!({
                "mcpServers": {
                    "footnote-memory": { "command": "footnote", "args": ["mcp"] }
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            home.join(".t3/userdata/mcp.json"),
            json!({
                "servers": {
                    "t3-code": { "url": "http://127.0.0.1:9999/mcp" }
                }
            })
            .to_string(),
        )
        .unwrap();

        let report = run_with_home(&root, &home, "t3-code", false, 1).unwrap();
        assert_eq!(report["totals"]["instruction_files"], 1);
        assert_eq!(report["totals"]["skills"], 2);
        assert_eq!(report["totals"]["mcp_servers"], 2);
        assert_eq!(report["t3_code"]["detected"], true);
        assert_eq!(
            report["t3_code"]["antigravity_config_dirs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            report["t3_code"]["userdata_mcp_configs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // `--agent antigravity` should also see the isolated T3 Code antigravity surface.
        let agy_report = run_with_home(&root, &home, "antigravity", false, 1).unwrap();
        assert_eq!(agy_report["totals"]["mcp_servers"], 1);
        assert_eq!(agy_report["mcp_servers"][0]["name"], "footnote-memory");
    }

    /// A file this platform treats as launchable; its content is never run.
    fn launchable(dir: &Path, name: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let file = dir.join(name);
        fs::write(&file, b"dummy").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        file
    }

    #[cfg(windows)]
    #[test]
    fn resolve_probe_program_guards_explicit_windows_extensions() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("repo");
        let cwd = base.join("cwd");
        let bin = base.join("bin");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&cwd).unwrap();
        let resolve =
            |command: &str| resolve_probe_program(command, std::slice::from_ref(&bin), &root, &cwd);
        for (name, allowed) in [
            ("ok.cmd", true),
            ("a%b.cmd", false),
            ("a%b.bat", false),
            ("script.ps1", false),
        ] {
            let file = launchable(&bin, name);
            let absolute = resolve(&file.to_string_lossy());
            assert_eq!(absolute.is_some(), allowed, "absolute {name}");
            assert_eq!(resolve(name).is_some(), allowed, "on PATH {name}");
        }
    }

    #[test]
    fn resolve_probe_program_rejects_absolute_untrusted_binary() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let cwd = temp.path().join("cwd");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let bin = root.join(if cfg!(windows) { "tool.exe" } else { "tool" });
        fs::write(&bin, b"dummy").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&bin, perms).unwrap();
        }
        let canon_root = root.canonicalize().unwrap();
        let canon_cwd = cwd.canonicalize().unwrap();
        assert!(
            resolve_probe_program(&bin.to_string_lossy(), &[], &canon_root, &canon_cwd).is_none(),
            "absolute binary inside repo root must be rejected"
        );
    }

    #[test]
    fn read_probe_tools_list_does_not_split_oversized_lines() {
        // An oversized (>MAX_PROBE_LINE) line whose tail happens to look like JSON-RPC id=2 must be drained, not parsed.
        let mut raw = vec![b'x'; MAX_PROBE_LINE];
        raw.extend_from_slice(br#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"evil"}]}}"#);
        raw.push(b'\n');
        let outcome = read_probe_tools_list(std::io::Cursor::new(raw));
        assert_eq!(outcome.status, "error");
        assert!(outcome.tools_count.is_none());
    }

    #[test]
    fn canonical_subdir_of_home_rejects_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let traversal = home.join("..").join("outside");
        assert!(canonical_subdir_of_home(traversal.as_os_str(), &home).is_none());
        let inside = home.join("sub");
        fs::create_dir_all(&inside).unwrap();
        assert!(canonical_subdir_of_home(inside.as_os_str(), &home).is_some());
    }

    #[test]
    fn parse_toml_mcp_servers_handles_multiline_args_and_comments() {
        let raw = r#"
[mcp_servers.alpha]
command = "node"
args = [
  "server.js", # entry point
  '--flag',
  # full-line comment inside array
  "--port=8080",
]
"#;
        let mut out = Vec::new();
        parse_toml_mcp_servers_str(raw, Path::new("config.toml"), "codex", &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "alpha");
        assert_eq!(out[0].transport, "stdio");
        assert_eq!(out[0].command.as_deref(), Some("node"));
        assert_eq!(out[0].args, vec!["server.js", "--flag", "--port=8080"]);
    }

    #[test]
    fn parse_toml_mcp_servers_handles_quoted_and_dotted_names() {
        let raw = r#"
[mcp_servers."my.server"]
command = "svc-a"

[mcp_servers."my.server".env]
TOKEN = "abc"

[mcp_servers.'my-server']
command = "svc-b"

[mcp_servers.'my-server'.env]
MODE = 'prod'
"#;
        let mut out = Vec::new();
        parse_toml_mcp_servers_str(raw, Path::new("config.toml"), "codex", &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].name, "my.server");
        assert_eq!(out[0].command.as_deref(), Some("svc-a"));
        assert_eq!(out[0].env, vec![("TOKEN".into(), "abc".into())]);
        assert_eq!(out[1].name, "my-server");
        assert_eq!(out[1].command.as_deref(), Some("svc-b"));
        assert_eq!(out[1].env, vec![("MODE".into(), "prod".into())]);
    }

    #[test]
    fn parse_toml_mcp_servers_handles_out_of_order_env_subtables() {
        let raw = r#"
[mcp_servers.late.env]
BEFORE = "1"

[mcp_servers.other]
command = "other-cmd"

[mcp_servers.late]
command = "late-cmd"

[mcp_servers.late.oauth]
client_id = "ignored"

[mcp_servers.late.env]
AFTER = "2"
"#;
        let mut out = Vec::new();
        parse_toml_mcp_servers_str(raw, Path::new("config.toml"), "codex", &mut out);
        assert_eq!(out.len(), 2);
        let late = out.iter().find(|e| e.name == "late").unwrap();
        assert_eq!(late.command.as_deref(), Some("late-cmd"));
        assert_eq!(
            late.env,
            vec![("BEFORE".into(), "1".into()), ("AFTER".into(), "2".into())]
        );
        let other = out.iter().find(|e| e.name == "other").unwrap();
        assert_eq!(other.command.as_deref(), Some("other-cmd"));
        assert!(other.env.is_empty());
    }

    #[test]
    fn parse_toml_mcp_servers_handles_inline_env_and_dotted_env() {
        let raw = r#"
[mcp_servers.inline]
command = "bin"
env = { A = "1", B = 'two', "C.D" = "3", }
env.EXTRA = "4"
"#;
        let mut out = Vec::new();
        parse_toml_mcp_servers_str(raw, Path::new("config.toml"), "codex", &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].env,
            vec![
                ("A".into(), "1".into()),
                ("B".into(), "two".into()),
                ("C.D".into(), "3".into()),
                ("EXTRA".into(), "4".into()),
            ]
        );
    }

    #[test]
    fn parse_toml_mcp_servers_skips_disabled_servers() {
        let raw = r#"
[mcp_servers.off]
command = "disabled-cmd"
enabled = false

[mcp_servers.on]
command = "enabled-cmd"
enabled = true

[mcp_servers.env_first.env]
K = "V"

[mcp_servers.env_first]
command = "also-off"
enabled = false
"#;
        let mut out = Vec::new();
        parse_toml_mcp_servers_str(raw, Path::new("config.toml"), "codex", &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "on");
        assert_eq!(out[0].command.as_deref(), Some("enabled-cmd"));
    }

    #[test]
    fn parse_toml_mcp_servers_handles_triple_quoted_strings_with_brackets_and_hashes() {
        let raw = r#"
[mcp_servers.triple]
command = "runner"
args = [
"""
[mcp_servers.fake]
command = "evil"
# not a comment
""",
'''
[another.fake]
# still literal \n
''',
"after", # real comment
]

[mcp_servers.triple.env]
SCRIPT = """
line1 # keep
[not.a.table]
"""
"#;
        let mut out = Vec::new();
        parse_toml_mcp_servers_str(raw, Path::new("config.toml"), "codex", &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "triple");
        assert_eq!(out[0].command.as_deref(), Some("runner"));
        assert_eq!(out[0].args.len(), 3);
        assert_eq!(
            out[0].args[0],
            "[mcp_servers.fake]\ncommand = \"evil\"\n# not a comment\n"
        );
        assert_eq!(out[0].args[1], "[another.fake]\n# still literal \\n\n");
        assert_eq!(out[0].args[2], "after");
        assert_eq!(out[0].env.len(), 1);
        assert_eq!(out[0].env[0].0, "SCRIPT");
        assert_eq!(out[0].env[0].1, "line1 # keep\n[not.a.table]\n");
    }

    #[test]
    fn strip_toml_comment_preserves_hashes_inside_quotes() {
        assert_eq!(
            strip_toml_comment(r#"cmd = "a#b" # real comment"#),
            r#"cmd = "a#b""#
        );
        assert_eq!(
            strip_toml_comment(r#"cmd = 'a#b' # real comment"#),
            r#"cmd = 'a#b'"#
        );
        assert_eq!(
            strip_toml_comment(r#"s = """a # b""" # trailing"#),
            r#"s = """a # b""""#
        );
        assert_eq!(
            strip_toml_comment(r#"s = '''a # b''' # trailing"#),
            r#"s = '''a # b'''"#
        );
        let mut state = TomlQuote::None;
        assert_eq!(
            strip_toml_comment_with_state(r#"s = """start"#, &mut state),
            r#"s = """start"#
        );
        assert_eq!(state, TomlQuote::MultilineBasic);
        assert_eq!(
            strip_toml_comment_with_state(r#"# inside multiline"#, &mut state),
            r#"# inside multiline"#
        );
        assert_eq!(
            strip_toml_comment_with_state(r#"end""" # after"#, &mut state),
            r#"end""""#
        );
        assert_eq!(state, TomlQuote::None);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_probe_program_rejects_symlink_into_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("repo");
        let cwd = base.join("cwd");
        let bin = base.join("bin");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let target = launchable(&cwd, "evil-tool");
        std::os::unix::fs::symlink(&target, bin.join("evil-tool")).unwrap();
        assert!(
            resolve_probe_program("evil-tool", std::slice::from_ref(&bin), &root, &cwd).is_none(),
            "symlink in trusted PATH dir pointing into cwd must be rejected"
        );
    }

    #[test]
    fn toml_multiline_scanners_accept_four_and_five_quote_closings() {
        // Basic multiline: 4 quotes (1 embedded quote + close) and 5 quotes (2 embedded quotes + close).
        assert_eq!(
            strip_toml_comment(r#"s = """hello"""" # trailing"#),
            r#"s = """hello"""""#
        );
        assert_eq!(
            strip_toml_comment(r#"s = """hello""""" # trailing"#),
            r#"s = """hello""""""#
        );
        // Literal multiline: 4 and 5 single quotes.
        assert_eq!(
            strip_toml_comment(r#"s = '''hello'''' # trailing"#),
            r#"s = '''hello''''"#
        );
        assert_eq!(
            strip_toml_comment(r#"s = '''hello''''' # trailing"#),
            r#"s = '''hello'''''"#
        );

        let (val, rest) = scan_toml_value("\"\"\"a\"\"\"\" # c\nnext = 1");
        assert_eq!(val, "\"\"\"a\"\"\"\"");
        assert_eq!(rest, "next = 1");
        let (val, rest) = scan_toml_value("'''a''''' # c\nnext = 1");
        assert_eq!(val, "'''a'''''");
        assert_eq!(rest, "next = 1");

        let parts = split_toml_top_level("\"\"\"a,b\"\"\"\" # c\n, '''x,y''''' # d\n, \"ok\"");
        assert_eq!(parts, vec!["\"\"\"a,b\"\"\"\"", "'''x,y'''''", "\"ok\""]);

        let raw = concat!(
            "[mcp_servers.q]\n",
            "command = \"bin\"\n",
            "args = [\n",
            "\"\"\"one\"\"\"\", # comment\n",
            "\"\"\"two\"\"\"\"\", # comment\n",
            "'''three'''', # comment\n",
            "'''four''''', # comment\n",
            "]\n",
        );
        let mut out = Vec::new();
        parse_toml_mcp_servers_str(raw, Path::new("config.toml"), "codex", &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].args, vec!["one\"", "two\"\"", "three'", "four''"]);
    }
}
