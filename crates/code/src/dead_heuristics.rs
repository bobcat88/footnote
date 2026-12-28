//! Source-lazy, bounded heuristics that reduce false positives in [`crate::dead_symbols`] (#1164).
//!
//! When `meta WHERE key='root'` is absent (e.g., in-memory databases), all source-based checks
//! return false/empty with zero disk I/O. Every disk read goes through [`GuardCtx`] so containment,
//! symlink/reparse refusal, `.git`/`.footnoteignore` exclusion, size caps, and binary checks apply.

use crate::query::is_test_caller;
use crate::read::GuardCtx;
use crate::unbuilt_variants::skip_rust_string_at;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Max `.py` test files scanned for `unittest.mock.patch` string targets.
pub(crate) const MAX_MOCK_SCAN_FILES: usize = 500;
/// Max cumulative bytes read across `.py` test files during mock-patch scanning.
pub(crate) const MAX_MOCK_SCAN_BYTES: usize = 16 * 1024 * 1024;
/// Max attribute/comment lines inspected immediately above a definition or enclosing header.
const MAX_ATTR_LINES: i64 = 15;
/// Max decorator/comment lines inspected immediately above a Python function.
const MAX_DECORATOR_LINES: i64 = 25;
/// Max lines scanned upward to locate an enclosing Rust `impl`, `struct`, or `enum` block.
const MAX_ENCLOSING_SCAN_LINES: i64 = 400;
/// Max lines accumulated for a single multi-line Rust block header (up to `{`).
const MAX_HEADER_LINES: i64 = 10;

/// Derives on a Rust `struct`/`enum` whose fields or variants are read/constructed via generated code.
const DERIVED_FIELD_TRAITS: &[&str] = &[
    "Serialize",
    "Deserialize",
    "Parser",
    "Subcommand",
    "Args",
    "ValueEnum",
];

/// Next.js App Router file stems matched with JS/TS extensions.
const APP_ROUTER_STEMS: &[&str] = &[
    "route",
    "page",
    "layout",
    "loading",
    "error",
    "not-found",
    "template",
    "default",
    "global-error",
    "middleware",
    "instrumentation",
];

/// Exported symbols Next.js App Router invokes by convention.
pub(crate) const APP_ROUTER_CONVENTIONS: &[&str] = &[
    "GET",
    "POST",
    "PUT",
    "PATCH",
    "DELETE",
    "HEAD",
    "OPTIONS",
    "default",
    "metadata",
    "generateMetadata",
    "generateStaticParams",
    "viewport",
    "generateViewport",
    "dynamic",
    "revalidate",
    "runtime",
    "middleware",
    "register",
    "config",
];

/// Pydantic decorators that register functions invoked implicitly during validation/serialization.
const PYDANTIC_DECORATORS: &[&str] = &[
    "field_validator",
    "model_validator",
    "validator",
    "root_validator",
    "computed_field",
    "field_serializer",
    "model_serializer",
];

/// Read the indexed repository root from `meta`, returning `None` when absent or not a directory.
pub(crate) fn load_root(c: &Connection) -> Option<PathBuf> {
    let raw: String = c
        .query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0))
        .optional()
        .ok()??;
    if raw.trim().is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    p.is_dir().then_some(p)
}

/// Cached UTF-8 file contents with precomputed line byte offsets.
pub(crate) struct CachedFile {
    pub(crate) text: String,
    line_starts: Vec<usize>,
    /// Rust callback function names referenced in `#[serde(...)]` / `value_parser = ...`.
    serde_clap_fns: Option<HashSet<String>>,
    /// Rust function names referenced in `wrap_pyfunction!(...)`.
    wrap_pyfns: Option<HashSet<String>>,
    /// Local identifiers imported from `next/font/*`.
    next_font_loaders: Option<HashSet<String>>,
}

impl CachedFile {
    fn from_text(text: String) -> Self {
        let mut line_starts = vec![0];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }
        Self {
            text,
            line_starts,
            serde_clap_fns: None,
            wrap_pyfns: None,
            next_font_loaders: None,
        }
    }

    /// Return the 1-based line without trailing `\r` or `\n`.
    pub(crate) fn line(&self, line_1based: i64) -> Option<&str> {
        if line_1based < 1 {
            return None;
        }
        let idx = (line_1based - 1) as usize;
        let &start = self.line_starts.get(idx)?;
        let end = self
            .line_starts
            .get(idx + 1)
            .copied()
            .unwrap_or(self.text.len());
        Some(self.text[start..end].trim_end_matches(['\r', '\n']))
    }

    /// Lazily extract callback function names from `#[serde(...)]` and `value_parser = ...`.
    pub(crate) fn serde_clap_callbacks(&mut self) -> &HashSet<String> {
        self.serde_clap_fns
            .get_or_insert_with(|| extract_serde_clap_callbacks(&self.text))
    }

    /// Lazily extract function names referenced inside `wrap_pyfunction!(...)`.
    pub(crate) fn wrap_pyfunction_names(&mut self) -> &HashSet<String> {
        self.wrap_pyfns
            .get_or_insert_with(|| extract_wrap_pyfunctions(&self.text))
    }

    /// Whether `line_1based` declares `name` initialized by calling a `next/font/*` loader
    /// (e.g. `const inter = Inter({ subsets: ["latin"] });`).
    pub(crate) fn is_next_font_decl(&mut self, line_1based: i64, name: &str) -> bool {
        let loaders = self
            .next_font_loaders
            .get_or_insert_with(|| extract_next_font_loaders(&self.text));
        if loaders.is_empty() || line_1based < 1 || !is_ident_str(name) {
            return false;
        }
        let idx = (line_1based - 1) as usize;
        let Some(&start) = self.line_starts.get(idx) else {
            return false;
        };
        let end = self
            .line_starts
            .get(idx + 1)
            .copied()
            .unwrap_or(self.text.len());
        let line = self.text[start..end].trim_end_matches(['\r', '\n']);
        line_declares_font_loader(line, name, loaders)
    }
}

/// Max cumulative bytes retained in [`SourceCache`] before evicting cached file contents.
const MAX_SOURCE_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Lazy per-file cache backed by [`GuardCtx`].
pub(crate) struct SourceCache<'a> {
    guard: Option<GuardCtx<'a>>,
    files: HashMap<String, Option<CachedFile>>,
    cached_bytes: usize,
}

impl<'a> SourceCache<'a> {
    pub(crate) fn new(root: Option<&'a Path>) -> Self {
        Self {
            guard: root.map(GuardCtx::new),
            files: HashMap::new(),
            cached_bytes: 0,
        }
    }

    pub(crate) fn has_root(&self) -> bool {
        self.guard.is_some()
    }

    pub(crate) fn get(&mut self, rel_path: &str) -> Option<&mut CachedFile> {
        let guard = self.guard.as_ref()?;
        if !self.files.contains_key(rel_path) {
            let loaded = guard
                .read(rel_path)
                .ok()
                .map(|g| CachedFile::from_text(g.text));
            let bytes = loaded.as_ref().map_or(0, |f| f.text.len());
            if bytes > 0 && self.cached_bytes.saturating_add(bytes) > MAX_SOURCE_CACHE_BYTES {
                self.files.retain(|_, v| v.is_none());
                self.cached_bytes = 0;
            }
            self.cached_bytes = self.cached_bytes.saturating_add(bytes);
            self.files.insert(rel_path.to_string(), loaded);
        }
        self.files.get_mut(rel_path).and_then(Option::as_mut)
    }

    /// Guarded read without retaining the file in the line cache (used for bulk test-file scanning).
    pub(crate) fn read_uncached(&self, rel_path: &str) -> Option<(String, usize)> {
        let g = self.guard.as_ref()?.read(rel_path).ok()?;
        Some((g.text, g.bytes))
    }
}

/// Whether `b` can be part of a Rust/Python/JS identifier.
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident_str(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes.iter().all(|&b| is_ident_byte(b))
}

/// Last `::` segment of a Rust path, stripped of trailing generic arguments (`<...>`).
fn last_rust_path_segment(raw: &str) -> Option<&str> {
    let trimmed = raw.trim().split('<').next()?.trim();
    let seg = trimmed.rsplit("::").next()?.trim();
    is_ident_str(seg).then_some(seg)
}

/// If `src[i]` starts a single-character Rust literal (`'x'` or `'\x'`), return the byte index
/// just past its closing quote. Leaves lifetimes like `'a` returning `None`.
fn skip_char_literal(src: &[u8], i: usize) -> Option<usize> {
    if src[i] != b'\'' {
        return None;
    }
    if i + 3 < src.len() && src[i + 1] == b'\\' && src[i + 3] == b'\'' {
        return Some(i + 4);
    }
    if i + 2 < src.len() && src[i + 1] != b'\\' && src[i + 2] == b'\'' {
        return Some(i + 3);
    }
    None
}

/// Return a slice of `line` with any trailing `//` comment and quoted string/char contents masked
/// out, keeping byte positions aligned for brace/delimiter scanning.
fn rust_code_bytes(line: &str) -> Vec<u8> {
    let src = line.as_bytes();
    let mut out = vec![b' '; src.len()];
    let mut i = 0;
    while i < src.len() {
        let b = src[i];
        if b == b'/' && i + 1 < src.len() && src[i + 1] == b'/' {
            break;
        }
        if let Some(next) = skip_rust_string_at(src, i) {
            i = next;
            continue;
        }
        // Handle single-char literals like `'{'` or `'\''` without confusing lifetime `'a`.
        if let Some(next) = skip_char_literal(src, i) {
            i = next;
            continue;
        }
        out[i] = b;
        i += 1;
    }
    out
}

/// Return code bytes of a Python line with `#` comments and quoted strings masked out.
fn py_code_bytes(line: &str) -> Vec<u8> {
    let src = line.as_bytes();
    let mut out = vec![b' '; src.len()];
    let mut i = 0;
    while i < src.len() {
        let b = src[i];
        if b == b'#' {
            break;
        }
        if b == b'"' || b == b'\'' {
            let quote = b;
            i += 1;
            while i < src.len() {
                if src[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if src[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        out[i] = b;
        i += 1;
    }
    out
}

fn count_delims(code: &[u8], open: u8, close: u8) -> (i32, i32) {
    let mut opens = 0i32;
    let mut closes = 0i32;
    for &b in code {
        if b == open {
            opens += 1;
        } else if b == close {
            closes += 1;
        }
    }
    (opens, closes)
}

/// Collect contiguous Rust attribute/comment lines immediately above `line_1based` (top-down).
/// Tracks `[`/`]` depth so multi-line attributes such as `#[derive(\n    Serialize,\n)]` stay intact.
fn rust_attr_lines_above(file: &CachedFile, line_1based: i64, max_lines: i64) -> Vec<String> {
    let mut collected = Vec::new();
    let mut cur = line_1based - 1;
    let min_line = (cur - max_lines).max(1);
    let mut bracket_depth = 0i32;
    while cur >= min_line {
        let Some(raw) = file.line(cur) else { break };
        let trimmed = raw.trim();
        let code = rust_code_bytes(raw);
        let (opens, closes) = count_delims(&code, b'[', b']');
        let next_depth = bracket_depth + closes - opens;
        if trimmed.starts_with("//") && bracket_depth == 0 {
            cur -= 1;
            continue;
        }
        if bracket_depth == 0 {
            if trimmed.is_empty() {
                break;
            }
            if !trimmed.starts_with("#[") && next_depth <= 0 {
                break;
            }
        }
        collected.push(trimmed.to_string());
        bracket_depth = next_depth.max(0);
        cur -= 1;
    }
    collected.reverse();
    collected
}

/// Whether `#[cfg(` appears immediately above `d.line`.
pub(crate) fn has_cfg_attr(file: &CachedFile, line_1based: i64) -> bool {
    rust_attr_lines_above(file, line_1based, MAX_ATTR_LINES)
        .iter()
        .any(|l| l.starts_with("#[cfg("))
}

/// Check whether an attribute line starts with one of the given PyO3 attribute names at a boundary.
fn line_has_pyo3_attr(line: &str, names: &[&str]) -> bool {
    let Some(rest) = line.strip_prefix("#[") else {
        return false;
    };
    let rest = rest.trim_start();
    let rest = rest.strip_prefix("pyo3::").unwrap_or(rest);
    names.iter().any(|&name| {
        let Some(after) = rest.strip_prefix(name) else {
            return false;
        };
        after.is_empty()
            || matches!(
                after.as_bytes()[0],
                b']' | b'(' | b' ' | b'\t' | b'\r' | b'\n'
            )
    })
}

/// Whether `#[pymodule]`, `#[pymodule_init]`, or `#[pyfunction]` appears immediately above `line_1based`.
pub(crate) fn has_pyo3_fn_attr(file: &CachedFile, line_1based: i64) -> bool {
    rust_attr_lines_above(file, line_1based, MAX_ATTR_LINES)
        .iter()
        .any(|l| line_has_pyo3_attr(l, &["pymodule", "pymodule_init", "pyfunction"]))
}

struct EnclosingBlock {
    /// 1-based line of the block's opening `{`.
    open_line: i64,
    /// Byte offset of the block's opening `{` within `open_line`.
    open_col: usize,
    /// 1-based line where the block's declaration starts (used to inspect attributes above it).
    header_line: i64,
    /// Normalized header text preceding `{`.
    header: String,
}

/// Locate the immediate enclosing Rust `{ ... }` block above `line_1based`.
fn enclosing_block(file: &CachedFile, line_1based: i64) -> Option<EnclosingBlock> {
    enclosing_block_before(file, line_1based, None)
}

/// Locate the immediate enclosing Rust `{ ... }` block strictly before `line_1based` (or before
/// byte offset `col_limit` on `line_1based` when given).
fn enclosing_block_before(
    file: &CachedFile,
    line_1based: i64,
    col_limit: Option<usize>,
) -> Option<EnclosingBlock> {
    let mut cur = if col_limit.is_some() {
        line_1based
    } else {
        line_1based - 1
    };
    let min_line = (cur - MAX_ENCLOSING_SCAN_LINES).max(1);
    let mut depth = 0i32;
    let mut open_pos: Option<(i64, usize)> = None;
    while cur >= min_line {
        let raw = file.line(cur)?;
        let slice = if cur == line_1based
            && let Some(limit) = col_limit
        {
            &raw[..limit.min(raw.len())]
        } else {
            raw
        };
        let code = rust_code_bytes(slice);
        for (idx, &b) in code.iter().enumerate().rev() {
            if b == b'}' {
                depth += 1;
            } else if b == b'{' {
                depth -= 1;
                if depth < 0 {
                    open_pos = Some((cur, idx));
                    break;
                }
            }
        }
        if open_pos.is_some() {
            break;
        }
        cur -= 1;
    }
    let (open_line, open_col) = open_pos?;
    let mut parts: Vec<String> = Vec::new();
    let mut header_line = open_line;
    let first_prefix = file.line(open_line)?[..open_col].trim();
    if !first_prefix.is_empty() {
        parts.push(first_prefix.to_string());
    }
    let mut hcur = open_line - 1;
    let hmin = (hcur - MAX_HEADER_LINES).max(1);
    while hcur >= hmin {
        let raw = file.line(hcur)?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            if !parts.is_empty() {
                break;
            }
            hcur -= 1;
            continue;
        }
        if trimmed.starts_with("//") {
            hcur -= 1;
            continue;
        }
        let code = rust_code_bytes(raw);
        let last_code = code
            .iter()
            .rev()
            .find(|b| !b.is_ascii_whitespace())
            .copied();
        if trimmed.starts_with("#[")
            || matches!(last_code, Some(b';' | b'}' | b'{'))
            || line_closes_attribute(file, hcur)
        {
            break;
        }
        header_line = hcur;
        parts.push(trimmed.to_string());
        hcur -= 1;
    }
    parts.reverse();
    let header = parts.join(" ");
    Some(EnclosingBlock {
        open_line,
        open_col,
        header_line,
        header,
    })
}

/// Whether `line_1based` ends with `]` closing a Rust `#[...]` attribute (handles multi-line
/// attributes like `#[derive(\n    Deserialize,\n)]` without stopping on `impl Trait for [u8; N]`).
fn line_closes_attribute(file: &CachedFile, line_1based: i64) -> bool {
    let Some(raw) = file.line(line_1based) else {
        return false;
    };
    if !raw.trim_end().ends_with(']') {
        return false;
    }
    let mut cur = line_1based;
    let min_line = (cur - MAX_ATTR_LINES).max(1);
    let mut depth = 0i32;
    while cur >= min_line {
        let Some(l) = file.line(cur) else {
            return false;
        };
        let code = rust_code_bytes(l);
        for (idx, &b) in code.iter().enumerate().rev() {
            if b == b']' {
                depth += 1;
            } else if b == b'[' {
                depth -= 1;
                if depth == 0 {
                    return idx > 0 && code[idx - 1] == b'#';
                }
            }
        }
        cur -= 1;
    }
    false
}

/// First declaration keyword in a Rust header, skipping visibility and qualifiers.
fn header_keyword(header: &str) -> Option<&str> {
    let bytes = header.as_bytes();
    let mut i = 0;
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        if i == start {
            return None;
        }
        let word = &header[start..i];
        match word {
            "pub" => {
                // Skip optional `pub(crate)` / `pub(super)` / `pub(in ...)`.
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'(' {
                    let mut pd = 0i32;
                    while j < bytes.len() {
                        if bytes[j] == b'(' {
                            pd += 1;
                        } else if bytes[j] == b')' {
                            pd -= 1;
                            if pd == 0 {
                                i = j + 1;
                                break;
                            }
                        }
                        j += 1;
                    }
                }
            }
            "unsafe" | "async" | "const" | "default" => {}
            other => return Some(other),
        }
    }
}

/// Whether `header` contains the keyword `for` outside `<...>` generic arguments
/// (distinguishes `impl<T: for<'a> Fn(&'a u8)> Foo<T>` from `impl<T> Trait<T> for Foo<T>`).
fn header_has_top_level_for(header: &str) -> bool {
    let bytes = header.as_bytes();
    let mut angle = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'<' => angle += 1,
            b'>' if angle > 0 && !(i > 0 && matches!(bytes[i - 1], b'-' | b'=')) => angle -= 1,
            b'w' if angle == 0
                && i + 5 <= bytes.len()
                && &bytes[i..i + 5] == b"where"
                && (i == 0 || !is_ident_byte(bytes[i - 1]))
                && (i + 5 == bytes.len() || !is_ident_byte(bytes[i + 5])) =>
            {
                return false;
            }
            b'f' if angle == 0
                && i + 3 <= bytes.len()
                && &bytes[i..i + 3] == b"for"
                && (i == 0 || !is_ident_byte(bytes[i - 1]))
                && (i + 3 == bytes.len() || !is_ident_byte(bytes[i + 3])) =>
            {
                return true;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Whether `line_1based` sits directly inside a Rust trait impl (`impl ... for ... {`).
pub(crate) fn is_in_trait_impl(file: &CachedFile, line_1based: i64) -> bool {
    let Some(block) = enclosing_block(file, line_1based) else {
        return false;
    };
    header_keyword(&block.header) == Some("impl") && header_has_top_level_for(&block.header)
}

/// Whether `line_1based` sits directly inside a `#[pymethods] impl ... {` block.
pub(crate) fn is_in_pymethods_impl(file: &CachedFile, line_1based: i64) -> bool {
    let Some(block) = enclosing_block(file, line_1based) else {
        return false;
    };
    if header_keyword(&block.header) != Some("impl") {
        return false;
    }
    rust_attr_lines_above(file, block.header_line, MAX_ATTR_LINES)
        .iter()
        .any(|l| line_has_pyo3_attr(l, &["pymethods"]))
}

/// If a Rust field/variant sits inside a `struct`/`enum` deriving any of `DERIVED_FIELD_TRAITS`,
/// return the matched derive name.
pub(crate) fn enclosing_derived_field_trait(
    file: &CachedFile,
    line_1based: i64,
) -> Option<&'static str> {
    let mut block = enclosing_block(file, line_1based)?;
    if !matches!(header_keyword(&block.header), Some("struct" | "enum")) {
        // Climb from an enum struct variant `Variant { ... }` to its enclosing `enum` header.
        let (climb_line, climb_col) = if block.header_line < block.open_line {
            (block.header_line, None)
        } else {
            (block.open_line, Some(block.open_col))
        };
        block = enclosing_block_before(file, climb_line, climb_col)?;
        if header_keyword(&block.header) != Some("enum") {
            return None;
        }
    }
    let attrs = rust_attr_lines_above(file, block.header_line, MAX_ATTR_LINES).join(" ");
    let mut rest = attrs.as_str();
    while let Some(pos) = rest.find("derive(") {
        let inside = &rest[pos + "derive(".len()..];
        let end = inside.find(')').unwrap_or(inside.len());
        for item in inside[..end].split(',') {
            let trait_name = item.trim().rsplit("::").next().unwrap_or("").trim();
            if let Some(&matched) = DERIVED_FIELD_TRAITS.iter().find(|&&t| t == trait_name) {
                return Some(matched);
            }
        }
        rest = &inside[end..];
    }
    None
}

/// Advance past a `//` comment, char literal, or Rust string literal while iterating attribute text.
fn skip_rust_comments_to_attr(src: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut i = start;
    while i < src.len() {
        if src[i] == b'/' && i + 1 < src.len() && src[i + 1] == b'/' {
            while i < src.len() && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if let Some(next) = skip_char_literal(src, i) {
            i = next;
            continue;
        }
        if let Some(next) = skip_rust_string_at(src, i) {
            i = next;
            continue;
        }
        if src[i] == b'#' && i + 1 < src.len() && src[i + 1] == b'[' {
            let body_start = i + 2;
            let mut j = body_start;
            let mut depth = 1i32;
            while j < src.len() && depth > 0 {
                if let Some(next) = skip_char_literal(src, j) {
                    j = next;
                    continue;
                }
                if let Some(next) = skip_rust_string_at(src, j) {
                    j = next;
                    continue;
                }
                if src[j] == b'[' {
                    depth += 1;
                } else if src[j] == b']' {
                    depth -= 1;
                    if depth == 0 {
                        return Some((body_start, j));
                    }
                }
                j += 1;
            }
            return None;
        }
        i += 1;
    }
    None
}

/// Extract the inner text of a regular (`"..."`) or raw (`r"..."`, `r#"..."#`) Rust string literal
/// at the start of `s`.
fn parse_rust_str_literal(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if bytes[0] == b'"' {
        let mut i = 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                return Some(&s[1..i]);
            }
            i += 1;
        }
        return None;
    }
    if bytes[0] == b'r' {
        let mut hashes = 0usize;
        let mut i = 1;
        while i < bytes.len() && bytes[i] == b'#' {
            hashes += 1;
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            return None;
        }
        let content_start = i + 1;
        i = content_start;
        while i < bytes.len() {
            if bytes[i] == b'"'
                && i + hashes < bytes.len()
                && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
            {
                return Some(&s[content_start..i]);
            }
            i += 1;
        }
        return None;
    }
    None
}

/// Extract quoted function names from `default = "..."`, `serialize_with = "..."`,
/// `deserialize_with = "..."`, `with = "..."`, and `skip_serializing_if = "..."` inside
/// `#[serde(...)]` (including raw strings like `r"..."` and `r#"..."#`), plus unquoted
/// `value_parser = <fn>` inside Rust attributes.
fn extract_serde_clap_callbacks(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let src = text.as_bytes();
    let mut pos = 0;
    while let Some((body_start, body_end)) = skip_rust_comments_to_attr(src, pos) {
        pos = body_end + 1;
        let body = &text[body_start..body_end];
        let body_trimmed = body.trim_start();
        if let Some(after_doc) = body_trimmed.strip_prefix("doc")
            && after_doc
                .as_bytes()
                .first()
                .is_some_and(|b| matches!(b, b'=' | b' ' | b'\t'))
        {
            continue;
        }
        if body.contains("serde(") {
            for key in [
                "default",
                "serialize_with",
                "deserialize_with",
                "with",
                "skip_serializing_if",
            ] {
                let mut search = body;
                while let Some(idx) = search.find(key) {
                    let prev_ok = idx == 0 || !is_ident_byte(search.as_bytes()[idx - 1]);
                    let after_key = &search[idx + key.len()..];
                    search = after_key;
                    if !prev_ok {
                        continue;
                    }
                    let Some(after_eq) = after_key.trim_start().strip_prefix('=') else {
                        continue;
                    };
                    let Some(val) = parse_rust_str_literal(after_eq.trim_start()) else {
                        continue;
                    };
                    if let Some(name) = last_rust_path_segment(val) {
                        out.insert(name.to_string());
                    }
                }
            }
        }
        if body.contains("value_parser") {
            let mut search = body;
            while let Some(idx) = search.find("value_parser") {
                let prev_ok = idx == 0 || !is_ident_byte(search.as_bytes()[idx - 1]);
                let after_key = &search[idx + "value_parser".len()..];
                search = after_key;
                if !prev_ok {
                    continue;
                }
                let Some(after_eq) = after_key.trim_start().strip_prefix('=') else {
                    continue;
                };
                let rhs = after_eq.trim_start();
                let end = rhs
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
                    .unwrap_or(rhs.len());
                if let Some(name) = last_rust_path_segment(&rhs[..end]) {
                    out.insert(name.to_string());
                }
            }
        }
    }
    out
}

/// Extract Rust function names referenced inside `wrap_pyfunction!(<path>...)`.
fn extract_wrap_pyfunctions(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let src = text.as_bytes();
    let needle = b"wrap_pyfunction!";
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'/' && i + 1 < src.len() && src[i + 1] == b'/' {
            while i < src.len() && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if let Some(next) = skip_char_literal(src, i) {
            i = next;
            continue;
        }
        if let Some(next) = skip_rust_string_at(src, i) {
            i = next;
            continue;
        }
        if src[i..].starts_with(needle) && (i == 0 || !is_ident_byte(src[i - 1])) {
            let mut j = i + needle.len();
            while j < src.len() && src[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < src.len() && src[j] == b'(' {
                let arg_start = j + 1;
                let rest = &text[arg_start..];
                let end = rest.find([',', ')']).unwrap_or(rest.len());
                if let Some(name) = last_rust_path_segment(&rest[..end]) {
                    out.insert(name.to_string());
                }
                i = arg_start + end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Whether `path` is a JS/TS source file.
pub(crate) fn is_js_ts_path(path: &str) -> bool {
    matches!(
        path.rsplit('.').next(),
        Some("ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" | "cts" | "cjs")
    )
}

/// Whether `path` is a Next.js App Router special file (`route.ts`, `page.tsx`, etc.).
pub(crate) fn is_nextjs_app_router_file(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    let Some((stem, ext)) = base.rsplit_once('.') else {
        return false;
    };
    matches!(ext, "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs") && APP_ROUTER_STEMS.contains(&stem)
}

/// Whether the source line at `line_1based` begins with `export ` (recovers exports omitted from
/// `scip-typescript` signatures).
pub(crate) fn source_line_has_export(file: &CachedFile, line_1based: i64) -> bool {
    file.line(line_1based).is_some_and(|l| {
        let t = l.trim_start();
        t.starts_with("export ") || t.starts_with("export\t")
    })
}

/// Whether `file` contains `export default <name>` (e.g. `export default HomePage;` in `app/page.tsx`).
pub(crate) fn file_default_exports(file: &CachedFile, name: &str) -> bool {
    if !is_ident_str(name) {
        return false;
    }
    file.text.lines().any(|line| {
        let t = line.trim_start();
        let Some(rest) = t
            .strip_prefix("export ")
            .or_else(|| t.strip_prefix("export\t"))
        else {
            return false;
        };
        let rest = rest.trim_start();
        let Some(after_default) = rest.strip_prefix("default") else {
            return false;
        };
        if !after_default
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_whitespace())
        {
            return false;
        }
        let target = after_default.trim_start();
        target.strip_prefix(name).is_some_and(|after_name| {
            after_name.is_empty() || matches!(after_name.as_bytes()[0], b';' | b' ' | b'\t' | b'/')
        })
    })
}

/// Whether `file` re-exports `name` via single- or multi-line `export { ..., name, ... }` or
/// `export default name`.
pub(crate) fn file_exports_convention(file: &CachedFile, name: &str) -> bool {
    if !is_ident_str(name) {
        return false;
    }
    if file_default_exports(file, name) {
        return true;
    }
    const MAX_EXPORT_BLOCK_LEN: usize = 2048;
    let text = file.text.as_str();
    let mut offset = 0usize;
    while offset < text.len() {
        let line_end = text[offset..]
            .find('\n')
            .map_or(text.len(), |rel| offset + rel);
        let line = &text[offset..line_end];
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed
            .strip_prefix("export ")
            .or_else(|| trimmed.strip_prefix("export\t"))
            && let Some(after_brace) = rest.trim_start().strip_prefix('{')
        {
            let brace_start = line_end - after_brace.len();
            let mut scan_end = text
                .len()
                .min(brace_start.saturating_add(MAX_EXPORT_BLOCK_LEN));
            while !text.is_char_boundary(scan_end) {
                scan_end -= 1;
            }
            let slice = &text[brace_start..scan_end];
            let end = slice.find('}').unwrap_or(slice.len());
            if slice[..end].split(',').any(|entry| {
                let mut parts = entry
                    .lines()
                    .map(|l| l.split("//").next().unwrap_or(l))
                    .flat_map(str::split_whitespace);
                parts.next() == Some(name)
            }) {
                return true;
            }
        }
        if line_end == text.len() {
            break;
        }
        offset = line_end + 1;
    }
    false
}

/// Extract the bare decorator name from a trimmed `@...` line (last `.` segment before `(` or space).
fn pydantic_decorator_name(trimmed: &str) -> Option<&str> {
    let rest = trimmed.strip_prefix('@')?.trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
        .unwrap_or(rest.len());
    let name = rest[..end].rsplit('.').next()?;
    PYDANTIC_DECORATORS.contains(&name).then_some(name)
}

/// Whether a Pydantic validator/serializer/computed_field decorator sits immediately above `line_1based`.
pub(crate) fn has_pydantic_decorator(file: &CachedFile, line_1based: i64) -> bool {
    let mut cur = line_1based - 1;
    let min_line = (cur - MAX_DECORATOR_LINES).max(1);
    let mut paren_depth = 0i32;
    while cur >= min_line {
        let Some(raw) = file.line(cur) else { break };
        let trimmed = raw.trim();
        if trimmed.starts_with('#') && paren_depth == 0 {
            cur -= 1;
            continue;
        }
        let code = py_code_bytes(raw);
        let (opens, closes) = count_delims(&code, b'(', b')');
        let next_depth = paren_depth + closes - opens;
        if paren_depth == 0 && trimmed.is_empty() {
            break;
        }
        if trimmed.starts_with('@') && next_depth <= 0 {
            if pydantic_decorator_name(trimmed).is_some() {
                return true;
            }
            paren_depth = 0;
            cur -= 1;
            continue;
        }
        if paren_depth == 0 && next_depth <= 0 {
            break;
        }
        paren_depth = next_depth.max(0);
        cur -= 1;
    }
    false
}

/// Parse a Python string literal starting at `start` (supports optional `r`/`R`/`u`/`U` prefix).
fn parse_py_string_literal(src: &[u8], start: usize) -> Option<(String, usize)> {
    let mut i = start;
    while i < src.len() && matches!(src[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    if i < src.len() && matches!(src[i], b'r' | b'R' | b'u' | b'U') {
        i += 1;
    }
    if i >= src.len() || !matches!(src[i], b'"' | b'\'') {
        return None;
    }
    let quote = src[i];
    i += 1;
    let mut buf = Vec::new();
    while i < src.len() {
        if src[i] == b'\\' && i + 1 < src.len() {
            buf.push(src[i + 1]);
            i += 2;
            continue;
        }
        if src[i] == quote {
            let s = String::from_utf8(buf).ok()?;
            return Some((s, i + 1));
        }
        buf.push(src[i]);
        i += 1;
    }
    None
}

/// Skip the first argument of a `patch.object(target, "attr", ...)` call, returning the byte index
/// just after the top-level comma.
fn skip_first_py_arg(src: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut depth = 0i32;
    while i < src.len() {
        match src[i] {
            b'#' => {
                while i < src.len() && src[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' | b'\'' => {
                let q = src[i];
                i += 1;
                while i < src.len() {
                    if src[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if src[i] == q {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                i += 1;
            }
            b',' if depth == 0 => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Record exact string target and its final `.segment` from a `patch(...)` / `patch.object(...)` call.
fn record_patch_target(raw: &str, out: &mut HashSet<String>) {
    if raw.is_empty() {
        return;
    }
    out.insert(raw.to_string());
    if let Some(leaf) = raw.rsplit('.').next()
        && is_ident_str(leaf)
    {
        out.insert(leaf.to_string());
    }
}

/// Extract string targets from `patch("...")` and `patch.object(obj, "...")` calls in Python text.
fn extract_patch_targets(text: &str, out: &mut HashSet<String>) {
    let src = text.as_bytes();
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'#' {
            while i < src.len() && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if src[i..].starts_with(b"patch") && (i == 0 || !is_ident_byte(src[i - 1])) {
            let after = i + 5;
            if src[after..].starts_with(b"(") {
                if let Some((target, end)) = parse_py_string_literal(src, after + 1) {
                    record_patch_target(&target, out);
                    i = end;
                    continue;
                }
            } else if src[after..].starts_with(b".object(")
                && let Some(arg2) = skip_first_py_arg(src, after + ".object(".len())
                && let Some((target, end)) = parse_py_string_literal(src, arg2)
            {
                record_patch_target(&target, out);
                i = end;
                continue;
            }
        }
        i += 1;
    }
}

/// Strip `//` and `/* ... */` JS/TS comments from a single line while tracking multi-line
/// block comment state.
fn strip_js_comments_line(line: &str, in_block: &mut bool) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if *in_block {
            if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                *in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                break;
            }
            if bytes[i + 1] == b'*' {
                *in_block = true;
                i += 2;
                continue;
            }
        }
        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Find the module specifier after `from` in a normalized JS/TS import statement, returning
/// `(import_clause, module_path)`.
fn split_import_from(stmt: &str) -> Option<(&str, &str)> {
    let bytes = stmt.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i + 4 <= bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' if depth > 0 => depth -= 1,
            b'f' if depth == 0 && &bytes[i..i + 4] == b"from" => {
                let prev_ok = i > 0 && (bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'}');
                let after = stmt[i + 4..].trim_start();
                let next_ok = bytes[i + 4..].len() > after.len()
                    && matches!(after.as_bytes().first(), Some(b'"' | b'\''));
                if prev_ok && next_ok {
                    let quote = after.as_bytes()[0];
                    let rest = &after[1..];
                    let end = rest.find(quote as char)?;
                    return Some((stmt[..i].trim(), &rest[..end]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Parse one normalized `import ... from "next/font/..."` statement (without leading `import`).
fn record_next_font_import(stmt: &str, out: &mut HashSet<String>) {
    let Some((clause, mod_path)) = split_import_from(stmt) else {
        return;
    };
    if !mod_path.starts_with("next/font/") {
        return;
    }
    let clause = clause.trim();
    if let Some(after_type) = clause.strip_prefix("type")
        && after_type
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'{')
    {
        return;
    }
    if let Some(open) = clause.find('{') {
        let default_part = clause[..open].trim().trim_end_matches(',').trim();
        if is_ident_str(default_part) {
            out.insert(default_part.to_string());
        }
        let inside = clause[open + 1..].split('}').next().unwrap_or("");
        for item in inside.split(',') {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            if let Some(after_type) = item.strip_prefix("type")
                && after_type
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                continue;
            }
            let local = item
                .split_once(" as ")
                .map_or(item, |(_, alias)| alias)
                .trim();
            if is_ident_str(local) {
                out.insert(local.to_string());
            }
        }
    } else {
        let default_part = clause.split(',').next().unwrap_or("").trim();
        if is_ident_str(default_part) {
            out.insert(default_part.to_string());
        }
    }
}

/// Extract local loader names imported from `"next/font/..."` or `'next/font/...'`,
/// including single-line and multi-line import clauses.
fn extract_next_font_loaders(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    if !text.contains("next/font/") {
        return out;
    }
    const MAX_PENDING_IMPORT_LINES: usize = 16;
    const MAX_PENDING_IMPORT_BYTES: usize = 4096;
    let mut in_block = false;
    let mut pending: Option<(String, usize)> = None;
    for raw in text.lines() {
        let clean = strip_js_comments_line(raw, &mut in_block);
        let t = clean.trim();
        if t.is_empty() {
            continue;
        }
        if let Some((ref mut buf, ref mut lines)) = pending {
            *lines += 1;
            if *lines > MAX_PENDING_IMPORT_LINES
                || buf.len() + t.len() + 1 > MAX_PENDING_IMPORT_BYTES
            {
                pending = None;
                continue;
            }
            buf.push(' ');
            buf.push_str(t);
            if split_import_from(buf).is_some()
                && let Some((stmt, _)) = pending.take()
            {
                record_next_font_import(&stmt, &mut out);
            } else if t.contains(';') {
                pending = None;
            }
            continue;
        }
        let Some(after_import) = t
            .strip_prefix("import")
            .filter(|rest| rest.starts_with([' ', '\t', '{']))
            .map(str::trim_start)
        else {
            continue;
        };
        // Completed side-effect import (`import "./foo"` / `import './foo'`) has no `from` clause.
        if after_import.starts_with(['"', '\'']) {
            continue;
        }
        if split_import_from(after_import).is_some() {
            record_next_font_import(after_import, &mut out);
        } else if !after_import.contains(';') && after_import.len() <= MAX_PENDING_IMPORT_BYTES {
            pending = Some((after_import.to_string(), 1));
        }
    }
    out
}

/// Advance past an optional TypeScript `: <type>` annotation starting at `s[pos]`, stopping at
/// the top-level `=` initializer (rejecting `==`, `=>`, `,`, or `;`).
fn skip_ts_annotation_to_eq(bytes: &[u8], mut i: usize) -> Option<usize> {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b':' {
        i += 1;
        let (mut paren, mut brace, mut bracket, mut angle) = (0i32, 0i32, 0i32, 0i32);
        while i < bytes.len() {
            match bytes[i] {
                b'(' => paren += 1,
                b')' if paren > 0 => paren -= 1,
                b'{' => brace += 1,
                b'}' if brace > 0 => brace -= 1,
                b'[' => bracket += 1,
                b']' if bracket > 0 => bracket -= 1,
                b'<' => angle += 1,
                b'>' if angle > 0 && !(i > 0 && matches!(bytes[i - 1], b'-' | b'=')) => angle -= 1,
                b'=' if paren == 0 && brace == 0 && bracket == 0 && angle == 0 => break,
                b';' | b',' if paren == 0 && brace == 0 && bracket == 0 && angle == 0 => {
                    return None;
                }
                _ => {}
            }
            i += 1;
        }
    }
    if i >= bytes.len() || bytes[i] != b'=' {
        return None;
    }
    if i + 1 < bytes.len() && matches!(bytes[i + 1], b'=' | b'>') {
        return None;
    }
    Some(i + 1)
}

/// Whether `line` specifically initializes `name` via `= <loader>(` for a `next/font/*` loader
/// (so multiple declarations on the same line do not share evidence).
fn line_declares_font_loader(line: &str, name: &str, loaders: &HashSet<String>) -> bool {
    let bytes = line.as_bytes();
    let (mut paren, mut brace, mut bracket) = (0i32, 0i32, 0i32);
    let mut last_sig_byte: Option<u8> = None;
    let mut prev_word: Option<&str> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                break;
            }
            if bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
        }
        if matches!(b, b'"' | b'\'' | b'`') {
            let quote = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            last_sig_byte = Some(quote);
            prev_word = None;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if is_ident_byte(b) {
            let start = i;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let word = &line[start..i];
            let ctx_ok = matches!(last_sig_byte, None | Some(b';' | b','))
                || matches!(prev_word, Some("const" | "let" | "var"));
            if paren == 0
                && brace == 0
                && bracket == 0
                && word == name
                && ctx_ok
                && let Some(rhs_start) = skip_ts_annotation_to_eq(bytes, i)
            {
                let rhs = line[rhs_start..].trim_start();
                let end = rhs
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rhs.len());
                let callee = &rhs[..end];
                if loaders.contains(callee) && rhs[end..].trim_start().starts_with('(') {
                    return true;
                }
            }
            last_sig_byte = Some(bytes[i - 1]);
            prev_word = Some(word);
            continue;
        }
        match b {
            b'(' => paren += 1,
            b')' if paren > 0 => paren -= 1,
            b'{' => brace += 1,
            b'}' if brace > 0 => brace -= 1,
            b'[' => bracket += 1,
            b']' if bracket > 0 => bracket -= 1,
            _ => {}
        }
        last_sig_byte = Some(b);
        prev_word = None;
        i += 1;
    }
    false
}

/// Leading indentation width in a Python line (spaces = 1, tabs = 4).
fn py_leading_indent(line: &str) -> usize {
    let mut width = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => width += 1,
            b'\t' => width += 4,
            _ => break,
        }
    }
    width
}

/// Whether `line_1based` sits directly inside a Python `class` body (indented under `class ...`
/// without an intervening `def` / `async def` at a smaller indent).
pub(crate) fn is_in_python_class(file: &CachedFile, line_1based: i64) -> bool {
    let Some(cur_line) = file.line(line_1based) else {
        return false;
    };
    let cur_indent = py_leading_indent(cur_line);
    if cur_indent == 0 {
        return false;
    }
    let mut target_indent = cur_indent;
    let mut cur = line_1based - 1;
    while cur >= 1 {
        let Some(raw) = file.line(cur) else {
            break;
        };
        let t = raw.trim_start();
        if t.is_empty() || t.starts_with('#') {
            cur -= 1;
            continue;
        }
        let ind = py_leading_indent(raw);
        if ind < target_indent {
            if let Some(after) = t.strip_prefix("class")
                && after
                    .as_bytes()
                    .first()
                    .is_some_and(|b| matches!(b, b' ' | b'\t' | b':' | b'('))
            {
                return true;
            }
            if t.starts_with("def ")
                || t.starts_with("def\t")
                || t.starts_with("async def ")
                || t.starts_with("async def\t")
            {
                return false;
            }
            if ind == 0 {
                return false;
            }
            target_indent = ind;
        }
        cur -= 1;
    }
    false
}

/// Python implicit references gathered in one bounded scan across indexed `.py` files.
#[derive(Default)]
pub(crate) struct PythonImplicitRefs {
    /// Targets named in `unittest.mock.patch(...)` / `patch.object(...)` in test files.
    pub(crate) mock_patched: HashSet<String>,
    /// Function/method leaf names passed as `target=<name>` keyword arguments in prod files.
    pub(crate) callback_targets: HashSet<String>,
    /// Method names called via `self.<name>(` or `cls.<name>(` in prod files.
    pub(crate) self_method_calls: HashSet<String>,
}

/// Mask `#` comments and single/triple-quoted string literals on a Python line, tracking
/// multi-line triple-quote state across lines.
fn py_code_bytes_multiline(line: &str, in_triple: &mut Option<u8>) -> Vec<u8> {
    let src = line.as_bytes();
    let mut out = vec![b' '; src.len()];
    let mut i = 0;
    while i < src.len() {
        if let Some(q) = *in_triple {
            if i + 2 < src.len() && src[i] == q && src[i + 1] == q && src[i + 2] == q {
                *in_triple = None;
                i += 3;
            } else if src[i] == b'\\' {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        let b = src[i];
        if b == b'#' {
            break;
        }
        if b == b'"' || b == b'\'' {
            if i + 2 < src.len() && src[i + 1] == b && src[i + 2] == b {
                *in_triple = Some(b);
                i += 3;
                continue;
            }
            let quote = b;
            i += 1;
            while i < src.len() {
                if src[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if src[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        out[i] = b;
        i += 1;
    }
    out
}

/// Extract `target=<callback>` keyword arguments (only inside a call context) and
/// `self.<method>(` / `cls.<method>(` calls from non-test Python source text.
fn extract_py_callbacks_and_self_calls(
    text: &str,
    callback_targets: &mut HashSet<String>,
    self_method_calls: &mut HashSet<String>,
) {
    let mut in_triple = None;
    let mut paren_depth = 0usize;
    let mut last_sig_byte: Option<u8> = None;
    for line in text.lines() {
        let has_target = line.contains("target");
        let has_recv = line.contains("self.") || line.contains("cls.");
        let has_paren = line.contains('(') || line.contains(')');
        if in_triple.is_none()
            && paren_depth == 0
            && !has_target
            && !has_recv
            && !has_paren
            && !line.contains("\"\"\"")
            && !line.contains("'''")
        {
            continue;
        }
        let code = py_code_bytes_multiline(line, &mut in_triple);
        let len = code.len();
        let mut i = 0;
        while i < len {
            let prev_ident = i > 0 && is_ident_byte(code[i - 1]);
            // `target=<ident>` or `target=<obj>.<ident>` only as a keyword arg inside parens
            // (preceded by `(` or `,`, not `==`/`!=`/`<=`/`>=`, not followed by `(`).
            if paren_depth > 0
                && matches!(last_sig_byte, Some(b'(' | b','))
                && !prev_ident
                && code[i..].starts_with(b"target")
                && (i + 6 == len || !is_ident_byte(code[i + 6]))
            {
                let mut j = i + 6;
                while j < len && matches!(code[j], b' ' | b'\t') {
                    j += 1;
                }
                if j < len && code[j] == b'=' && !(j + 1 < len && code[j + 1] == b'=') {
                    j += 1;
                    while j < len && matches!(code[j], b' ' | b'\t') {
                        j += 1;
                    }
                    let expr_start = j;
                    while j < len && (is_ident_byte(code[j]) || code[j] == b'.') {
                        j += 1;
                    }
                    if j > expr_start {
                        let mut k = j;
                        while k < len && matches!(code[k], b' ' | b'\t') {
                            k += 1;
                        }
                        if !(k < len && code[k] == b'(') {
                            let expr = &line[expr_start..j];
                            if let Some(leaf) = expr.rsplit('.').next()
                                && is_ident_str(leaf)
                                && !matches!(leaf, "None" | "True" | "False" | "lambda")
                            {
                                callback_targets.insert(leaf.to_string());
                            }
                        }
                    }
                    for &b in &code[i..j] {
                        if !b.is_ascii_whitespace() {
                            last_sig_byte = Some(b);
                        }
                    }
                    i = j;
                    continue;
                }
            }
            // `self.<method>(` or `cls.<method>(`
            let recv_len = if !prev_ident && (i == 0 || code[i - 1] != b'.') {
                if code[i..].starts_with(b"self.") {
                    5
                } else if code[i..].starts_with(b"cls.") {
                    4
                } else {
                    0
                }
            } else {
                0
            };
            if recv_len > 0 {
                let name_start = i + recv_len;
                let mut j = name_start;
                while j < len && is_ident_byte(code[j]) {
                    j += 1;
                }
                if j > name_start {
                    let mut k = j;
                    while k < len && matches!(code[k], b' ' | b'\t') {
                        k += 1;
                    }
                    if k < len && code[k] == b'(' {
                        self_method_calls.insert(line[name_start..j].to_string());
                    }
                }
                for &b in &code[i..j] {
                    if !b.is_ascii_whitespace() {
                        last_sig_byte = Some(b);
                    }
                }
                i = j;
                continue;
            }
            let b = code[i];
            if b == b'(' {
                paren_depth += 1;
            } else if b == b')' {
                paren_depth = paren_depth.saturating_sub(1);
            }
            if !b.is_ascii_whitespace() {
                last_sig_byte = Some(b);
            }
            i += 1;
        }
    }
}

/// Scan indexed Python files (bounded by independent count and byte budgets for test vs. prod)
/// for `unittest.mock.patch` targets in test files, and `target=` callbacks plus
/// `self`/`cls.<method>()` calls in prod files. Returns empty sets immediately when `cache` has
/// no root.
pub(crate) fn scan_python_implicit_refs(
    c: &Connection,
    cache: &SourceCache<'_>,
) -> PythonImplicitRefs {
    scan_python_implicit_refs_with_budget(c, cache, MAX_MOCK_SCAN_FILES, MAX_MOCK_SCAN_BYTES)
}

fn scan_python_implicit_refs_with_budget(
    c: &Connection,
    cache: &SourceCache<'_>,
    max_files: usize,
    max_bytes: usize,
) -> PythonImplicitRefs {
    let mut refs = PythonImplicitRefs::default();
    if !cache.has_root() {
        return refs;
    }
    let Ok(mut stmt) = c.prepare("SELECT path FROM files WHERE path LIKE '%.py' ORDER BY path")
    else {
        return refs;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
        return refs;
    };
    let mut scanned_test_files = 0usize;
    let mut scanned_prod_files = 0usize;
    let mut scanned_test_bytes = 0usize;
    let mut scanned_prod_bytes = 0usize;
    for row in rows.flatten() {
        let test_done = scanned_test_files >= max_files || scanned_test_bytes >= max_bytes;
        let prod_done = scanned_prod_files >= max_files || scanned_prod_bytes >= max_bytes;
        if test_done && prod_done {
            break;
        }
        let path = row.replace('\\', "/");
        let is_test = is_test_caller(&path, "<top-level>", "file", None);
        if is_test {
            if test_done {
                continue;
            }
        } else if prod_done {
            continue;
        }
        let Some((text, bytes)) = cache.read_uncached(&path) else {
            continue;
        };
        if is_test {
            scanned_test_bytes = scanned_test_bytes.saturating_add(bytes);
            if scanned_test_bytes > max_bytes {
                continue;
            }
            scanned_test_files += 1;
            if text.contains("patch") {
                extract_patch_targets(&text, &mut refs.mock_patched);
            }
        } else {
            scanned_prod_bytes = scanned_prod_bytes.saturating_add(bytes);
            if scanned_prod_bytes > max_bytes {
                continue;
            }
            scanned_prod_files += 1;
            if text.contains("target") || text.contains("self.") || text.contains("cls.") {
                extract_py_callbacks_and_self_calls(
                    &text,
                    &mut refs.callback_targets,
                    &mut refs.self_method_calls,
                );
            }
        }
    }
    refs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_strings_do_not_hide_serde_clap_or_pyo3_callbacks() {
        let src = r##"
const WIN: &str = r"C:\";
const QUOTE: &str = r#"say "hi""#;

#[derive(Deserialize)]
struct Cfg {
    #[serde(default = "after_raw_default")]
    a: u32,
}

#[derive(Parser)]
struct Cli {
    #[arg(value_parser = after_raw_parser)]
    b: u32,
}

fn reg(m: &Bound<'_, PyModule>) {
    let _ = r"C:\";
    m.add_function(wrap_pyfunction!(after_raw_pyfn, m));
}
"##;
        let serde_clap = extract_serde_clap_callbacks(src);
        assert!(
            serde_clap.contains("after_raw_default"),
            "missing serde callback: {serde_clap:?}"
        );
        assert!(
            serde_clap.contains("after_raw_parser"),
            "missing clap callback: {serde_clap:?}"
        );

        let pyfns = extract_wrap_pyfunctions(src);
        assert!(
            pyfns.contains("after_raw_pyfn"),
            "missing wrap_pyfunction callback: {pyfns:?}"
        );

        // Raw string ending in `\` containing `}` must not leak brace characters.
        let masked = rust_code_bytes(r#"let p = r"}\";"#);
        assert!(!masked.contains(&b'}'), "{:?}", String::from_utf8(masked));
    }

    #[test]
    fn enclosing_derived_field_trait_climbs_from_struct_variant_to_enum() {
        let src = r#"
#[derive(Debug, Deserialize)]
enum Event {
    Unit,
    Tuple(u8),
    First {
        one: u8,
    },
    Filler1,
    Filler2,
    Filler3,
    Filler4,
    Filler5,
    Filler6,

    #[serde(rename = "big")]
    Big {
        alpha: u32,
        beta: u32,
    },
}

enum Plain {
    #[doc = "plain"]
    Variant {
        plain_field: u32,
    },
}

fn helper() {
    let local = 1;
}
"#;
        let file = CachedFile::from_text(src.to_string());
        let line_of = |needle: &str| -> i64 {
            src.lines().position(|l| l.contains(needle)).expect(needle) as i64 + 1
        };

        assert_eq!(
            enclosing_derived_field_trait(&file, line_of("one: u8")),
            Some("Deserialize")
        );
        assert_eq!(
            enclosing_derived_field_trait(&file, line_of("alpha: u32")),
            Some("Deserialize")
        );
        assert_eq!(
            enclosing_derived_field_trait(&file, line_of("beta: u32")),
            Some("Deserialize")
        );
        assert_eq!(
            enclosing_derived_field_trait(&file, line_of("plain_field: u32")),
            None
        );
        assert_eq!(
            enclosing_derived_field_trait(&file, line_of("let local = 1")),
            None
        );
    }

    #[test]
    fn serde_raw_string_callbacks_are_extracted() {
        let src = r###"
#[derive(Deserialize)]
struct Cfg {
    #[serde(default = r"default_fn")]
    a: u32,
    #[serde(deserialize_with = r#"some_mod::parse_val"#)]
    b: u32,
    #[serde(skip_serializing_if = r##"nested::is_zero"##)]
    c: u32,
}
"###;
        let found = extract_serde_clap_callbacks(src);
        assert!(found.contains("default_fn"), "{found:?}");
        assert!(found.contains("parse_val"), "{found:?}");
        assert!(found.contains("is_zero"), "{found:?}");
    }

    #[test]
    fn prod_python_byte_budget_does_not_starve_test_mock_scan() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("tests")).unwrap();
        // Alphabetically earlier prod file exceeds the byte budget on its own.
        std::fs::write(dir.path().join("src/aaa_big.py"), "x = 1\n".repeat(40)).unwrap();
        std::fs::write(
            dir.path().join("tests/test_mock.py"),
            "patch('pkg.mocked_fn')\n",
        )
        .unwrap();

        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "
            CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL);
            INSERT INTO files(id, path) VALUES
                (1, 'src/aaa_big.py'),
                (2, 'tests/test_mock.py');
            ",
        )
        .unwrap();

        let cache = SourceCache::new(Some(dir.path()));
        let refs = scan_python_implicit_refs_with_budget(&c, &cache, 10, 64);
        assert!(
            refs.mock_patched.contains("mocked_fn"),
            "test mock scan was starved by prod budget: {:?}",
            refs.mock_patched
        );
    }

    #[test]
    fn next_font_multiline_import_and_same_line_binding() {
        let src = r#"
/*
import { FakeFont } from "next/font/google";
*/
import {
  Inter,
  // aliased font
  Roboto_Mono as MonoFont,
  type NextFont,
} from "next/font/google";
import localFont, {
  type NextFontWithVariable,
} from 'next/font/local';
const inter = Inter({ subsets: ['latin'] }), other = makeOther();
const typed: { className: string } = MonoFont({ subsets: ['latin'] });
const custom = localFont({ src: './f.woff2' });
"#;
        let loaders = extract_next_font_loaders(src);
        assert!(loaders.contains("Inter"), "{loaders:?}");
        assert!(loaders.contains("MonoFont"), "{loaders:?}");
        assert!(loaders.contains("localFont"), "{loaders:?}");
        assert!(!loaders.contains("FakeFont"), "{loaders:?}");
        assert!(!loaders.contains("NextFont"), "{loaders:?}");
        assert!(!loaders.contains("NextFontWithVariable"), "{loaders:?}");

        let same_line = "const inter = Inter({ subsets: ['latin'] }), other = makeOther();";
        assert!(line_declares_font_loader(same_line, "inter", &loaders));
        assert!(!line_declares_font_loader(same_line, "other", &loaders));

        let typed = "const typed: { className: string } = MonoFont({ subsets: ['latin'] });";
        assert!(line_declares_font_loader(typed, "typed", &loaders));

        let nested = "const dead = wrap(inter = Inter({}));";
        assert!(!line_declares_font_loader(nested, "dead", &loaders));
        assert!(!line_declares_font_loader(nested, "inter", &loaders));
    }

    #[test]
    fn python_callback_target_requires_call_context() {
        let src = r#"
target = _assigned
if target == _compared:
    pass
if target != _neq:
    pass
threading.Thread(target=_single_arg).start()
threading.Thread(
    name="w",
    # comment keeps paren context
    target=_multi_arg,
).start()
"#;
        let mut callbacks = HashSet::new();
        let mut self_calls = HashSet::new();
        extract_py_callbacks_and_self_calls(src, &mut callbacks, &mut self_calls);
        assert!(callbacks.contains("_single_arg"), "{callbacks:?}");
        assert!(callbacks.contains("_multi_arg"), "{callbacks:?}");
        assert!(!callbacks.contains("_assigned"), "{callbacks:?}");
        assert!(!callbacks.contains("_compared"), "{callbacks:?}");
        assert!(!callbacks.contains("_neq"), "{callbacks:?}");
    }
}
