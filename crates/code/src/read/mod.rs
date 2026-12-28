//! Lean C1: graph-first code reads, guarded source slicing, outline-first file navigation,
//! and pre-edit read/search telemetry (#46).
//!
//! All live file reads enforce strict path containment (no traversal or absolute paths),
//! reject symlinks and Windows reparse points inside the repository, cap file size, reject
//! binary/non-UTF-8 files, and bound returned source slices by both line count and byte budget.

pub mod guard;
#[cfg(test)]
mod tests;

pub use crate::telemetry::{
    PairedComparisonReport, PairedTaskDelta, PreEditEventKind, PreEditTracker, TaskMetrics,
    compare_paired,
};
pub use guard::{
    BoundedSlice, GuardCtx, GuardReason, GuardedFile, ReadTarget, is_git_segment,
    normalize_rel_path, safe_read_source, slice_guarded_text,
};
pub(crate) use guard::{guard_canonical_not_excluded, guard_not_excluded};

use anyhow::{Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Maximum live source file size read from disk (4 MiB).
pub const MAX_SOURCE_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Default maximum lines returned for a single symbol body or explicit slice.
pub const DEFAULT_MAX_BODY_LINES: usize = 150;
/// Default maximum UTF-8 bytes returned for a single symbol body or explicit slice.
pub const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024;
/// Default line count above which an indexed file read returns its outline first.
pub const DEFAULT_OUTLINE_FIRST_LINES: usize = 250;
/// Default maximum symbols listed in a bounded outline response.
pub const DEFAULT_OUTLINE_LIMIT: usize = 150;
/// Default maximum caller call-site snippets attached per `op="symbol"` lookup.
pub const DEFAULT_MAX_CALLER_SNIPPETS: usize = 3;
/// Default number of context lines shown above and below each call site.
pub const DEFAULT_CALLER_CONTEXT_LINES: usize = 2;
/// Default UTF-8 byte budget for all inline caller snippets across one symbol response.
pub const DEFAULT_MAX_CALLER_SNIPPET_BYTES: usize = 2_400;
/// Preview line cap for `BodyMode::Preview` (`targeted: true`).
const PREVIEW_MAX_LINES: usize = 6;
/// Preview character cap for `BodyMode::Preview` (`targeted: true`).
const PREVIEW_MAX_CHARS: usize = 480;

/// How much source code to attach to symbol lookup responses.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyMode {
    /// Signatures, line spans, callers, and callees only.
    None,
    /// Short bounded preview (at most 6 lines / 480 chars) for targeted inspection.
    Preview,
    /// Line- and byte-bounded full definition source slice.
    Full,
}

/// Options controlling graph-first code reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOptions {
    /// Maximum callers/callees per symbol or symbols per outline.
    pub limit: usize,
    /// Source body inclusion mode for symbol lookups.
    pub body: BodyMode,
    /// Maximum lines included in one body or explicit slice.
    pub max_body_lines: usize,
    /// Maximum UTF-8 bytes included in one body or explicit slice.
    pub max_body_bytes: usize,
    /// Line threshold above which an indexed file read returns its outline first.
    pub outline_threshold_lines: usize,
    /// When `true`, whole-file `op="read"` targets outside the code graph return guarded `file_slice`
    /// output instead of `fallback` (still refusing traversal, symlinks, `.git/`, and `.footnoteignore`).
    pub read_unindexed_files: bool,
    /// Override inline caller snippets (`None` = auto when `auto_caller_snippets` and `BodyMode::Full`).
    pub caller_snippets: Option<bool>,
    /// Automatically attach bounded caller snippets on unambiguous `BodyMode::Full` symbol lookups.
    pub auto_caller_snippets: bool,
    /// Maximum caller call sites with inline snippets per symbol entry.
    pub max_caller_snippets: usize,
    /// Context lines before and after each caller call-site line.
    pub caller_context_lines: usize,
    /// Total UTF-8 bytes allowed for all inline caller snippets in one lookup response.
    pub max_caller_snippet_bytes: usize,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            limit: 30,
            body: BodyMode::Full,
            max_body_lines: DEFAULT_MAX_BODY_LINES,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            outline_threshold_lines: DEFAULT_OUTLINE_FIRST_LINES,
            read_unindexed_files: false,
            caller_snippets: None,
            auto_caller_snippets: true,
            max_caller_snippets: DEFAULT_MAX_CALLER_SNIPPETS,
            caller_context_lines: DEFAULT_CALLER_CONTEXT_LINES,
            max_caller_snippet_bytes: DEFAULT_MAX_CALLER_SNIPPET_BYTES,
        }
    }
}

/// Privacy-safe byte and cardinality accounting for one graph-first read call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphReadStats {
    pub op: &'static str,
    pub mode: &'static str,
    /// Whole-file bytes of the indexed file(s) whose full reads were avoided.
    pub baseline_bytes: usize,
    /// Serialized bytes returned by the graph-first response.
    pub returned_bytes: usize,
    pub symbols_returned: usize,
    pub files_touched: usize,
    pub outline_first: bool,
    pub fallback: bool,
}

impl GraphReadStats {
    #[must_use]
    pub fn saved_bytes(&self) -> usize {
        self.baseline_bytes.saturating_sub(self.returned_bytes)
    }

    #[must_use]
    pub fn baseline_tokens_est(&self) -> usize {
        estimate_tokens(self.baseline_bytes)
    }

    #[must_use]
    pub fn returned_tokens_est(&self) -> usize {
        estimate_tokens(self.returned_bytes)
    }
}

/// Standard Footnote token estimator (~4 bytes per token, rounded up for non-zero payloads).
#[must_use]
pub const fn estimate_tokens(bytes: usize) -> usize {
    footnote_core::tokens_est(bytes as u64) as usize
}

#[must_use]
pub(crate) fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn has_known_file_ext(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "py"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "go"
            | "java"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "toml"
            | "json"
            | "yaml"
            | "yml"
            | "md"
            | "txt"
            | "sql"
            | "sh"
            | "ps1"
            | "cfg"
            | "ini"
            | "log"
            | "csv"
            | "xml"
            | "html"
            | "css"
    )
}

fn looks_like_file_path(s: &str) -> bool {
    s.contains('/') || s.contains('\\') || has_known_file_ext(s)
}

/// A line `12` or a line range `12-40` as `(start, end)`: 1-based, `end >= start`.
#[must_use]
pub(crate) fn parse_line_range(spec: &str) -> Option<(usize, usize)> {
    if let Some((a, b)) = spec.split_once('-') {
        let start: usize = a.parse().ok()?;
        let end: usize = b.parse().ok()?;
        (start > 0 && end >= start).then_some((start, end))
    } else {
        let line: usize = spec.parse().ok()?;
        (line > 0).then_some((line, line))
    }
}

/// Parse a target string into a file slice, whole file path, or (optionally qualified) symbol.
#[must_use]
pub fn parse_read_target(raw: &str, db: Option<&Connection>) -> ReadTarget {
    let trimmed = raw.trim();

    // 1. Explicit file slice: `path:start-end` or `path:line`.
    if let Some((lhs, rhs)) = trimmed.rsplit_once(':')
        && !lhs.is_empty()
        && !lhs.ends_with(':')
        && let Some((start, end)) = parse_line_range(rhs)
        && looks_like_file_path(lhs)
    {
        return ReadTarget::FileSlice {
            path: lhs.replace('\\', "/").trim_start_matches("./").to_string(),
            start,
            end,
        };
    }

    // 2. File-qualified symbol: `path/to/file.rs::symbol`, `path/to/file.rs:symbol`, or `path/to/file.rs::Owner::symbol`.
    if let Some(target) = parse_file_qualified_symbol(trimmed) {
        return target;
    }
    if let Some((lhs, rhs)) = trimmed
        .rsplit_once("::")
        .or_else(|| trimmed.rsplit_once(':'))
        && looks_like_file_path(lhs)
        && is_ident(rhs)
        && !lhs.contains("::")
    {
        let file = lhs.replace('\\', "/").trim_start_matches("./").to_string();
        return ReadTarget::Symbol {
            name: rhs.to_string(),
            qualifier: None,
            file_filter: Some(file),
        };
    }

    // 3. Exact indexed file path in the database, or explicit file path syntax.
    let norm = trimmed
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string();
    let indexed_file = db.is_some_and(|c| {
        c.query_row(
            "SELECT 1 FROM files WHERE path = ?1 LIMIT 1",
            [&norm],
            |_| Ok(true),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(false)
    });
    if indexed_file || looks_like_file_path(trimmed) {
        return ReadTarget::File(norm);
    }

    // 4. Module/type-qualified or bare symbol (`a::b`, `a.b`, `sym`).
    parse_symbol_query(trimmed)
}

/// Split `path::Owner::name`, `path:Owner::name`, `path::Owner.name`, or `path::name`
/// at the first `::` or `:` right after a known file extension.
fn parse_file_qualified_symbol(trimmed: &str) -> Option<ReadTarget> {
    for (idx, _) in trimmed.match_indices(':') {
        let lhs = &trimmed[..idx];
        if !has_known_file_ext(lhs) {
            continue;
        }
        let rest = trimmed[idx..]
            .strip_prefix("::")
            .or_else(|| trimmed[idx..].strip_prefix(':'))?;
        if rest.is_empty() {
            return None;
        }
        let file = lhs.replace('\\', "/").trim_start_matches("./").to_string();
        if let Some((qual, name)) = rest.rsplit_once("::")
            && !qual.is_empty()
            && is_ident(name)
        {
            return Some(ReadTarget::Symbol {
                name: name.to_string(),
                qualifier: Some(qual.to_string()),
                file_filter: Some(file),
            });
        }
        if let Some((qual, name)) = rest.rsplit_once('.')
            && !qual.is_empty()
            && is_ident(name)
        {
            return Some(ReadTarget::Symbol {
                name: name.to_string(),
                qualifier: Some(qual.to_string()),
                file_filter: Some(file),
            });
        }
        if is_ident(rest) {
            return Some(ReadTarget::Symbol {
                name: rest.to_string(),
                qualifier: None,
                file_filter: Some(file),
            });
        }
        return None;
    }
    None
}

/// Parse a symbol query string (`sym`, `mod::sym`, `file.rs::sym`, `file.rs::Owner::sym`, `mod.sym`).
#[must_use]
pub fn parse_symbol_query(raw: &str) -> ReadTarget {
    let trimmed = raw.trim();
    if let Some(target) = parse_file_qualified_symbol(trimmed) {
        return target;
    }
    if let Some((lhs, rhs)) = trimmed
        .rsplit_once("::")
        .or_else(|| trimmed.rsplit_once(':'))
        && looks_like_file_path(lhs)
        && is_ident(rhs)
        && !lhs.contains("::")
    {
        return ReadTarget::Symbol {
            name: rhs.to_string(),
            qualifier: None,
            file_filter: Some(lhs.replace('\\', "/").trim_start_matches("./").to_string()),
        };
    }
    if let Some((qual, name)) = trimmed.rsplit_once("::")
        && !qual.is_empty()
        && !name.is_empty()
    {
        return ReadTarget::Symbol {
            name: name.to_string(),
            qualifier: Some(qual.to_string()),
            file_filter: None,
        };
    }
    if let Some((qual, name)) = trimmed.rsplit_once('.')
        && !qual.is_empty()
        && is_ident(name)
        && !has_known_file_ext(trimmed)
    {
        return ReadTarget::Symbol {
            name: name.to_string(),
            qualifier: Some(qual.to_string()),
            file_filter: None,
        };
    }
    ReadTarget::Symbol {
        name: trimmed.to_string(),
        qualifier: None,
        file_filter: None,
    }
}

pub(crate) fn qualifier_matches(qualifier: &str, path: &str, signature: &str, scip: &str) -> bool {
    let hay = format!(
        "{} {} {}",
        path.replace('\\', "/"),
        signature,
        scip.replace('\\', "/")
    )
    .to_ascii_lowercase();
    let ql = qualifier.to_ascii_lowercase();
    qualifier_in_hay(&ql, &hay)
}

/// Match a qualifier against a symbol's owner/signature/scip only (case-sensitive, excluding path),
/// used when a file filter already narrows the lookup to a specific file.
pub(crate) fn owner_matches(qualifier: &str, signature: &str, scip: &str) -> bool {
    let hay = format!("{signature} {}", scip.replace('\\', "/"));
    qualifier_in_hay(qualifier, &hay)
}

fn qualifier_in_hay(qualifier: &str, hay: &str) -> bool {
    if hay.contains(qualifier) {
        return true;
    }
    let parts: Vec<&str> = qualifier
        .split("::")
        .flat_map(|p| p.split('.'))
        .filter(|p| !p.is_empty())
        .collect();
    !parts.is_empty() && parts.iter().all(|part| hay.contains(part))
}

fn is_markdown_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

/// Parses ATX headings (`#`..`######`) outside fenced code blocks into
/// `(start_line, end_line, title, level)` tuples (1-based inclusive line numbers).
fn parse_markdown_headings(lines: &[&str]) -> Vec<(usize, usize, String, usize)> {
    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut fence_len = 0usize;
    let mut raw: Vec<(usize, String, usize)> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some(first) = trimmed.chars().next()
            && (first == '`' || first == '~')
        {
            let run_len = trimmed.bytes().take_while(|&b| b == first as u8).count();
            if run_len >= 3 {
                if !in_fence {
                    in_fence = true;
                    fence_char = first;
                    fence_len = run_len;
                } else if first == fence_char
                    && run_len >= fence_len
                    && trimmed[run_len..].trim().is_empty()
                {
                    in_fence = false;
                }
                continue;
            }
        }
        if in_fence {
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let title = rest.trim().trim_end_matches('#').trim();
                if !title.is_empty() {
                    raw.push((idx + 1, title.to_string(), hashes));
                }
            }
        }
    }

    let total_lines = lines.len().max(1);
    let mut out = Vec::with_capacity(raw.len());
    for i in 0..raw.len() {
        let (start, ref title, level) = raw[i];
        let mut end = total_lines;
        for &(next_start, _, next_level) in &raw[i + 1..] {
            if next_level <= level {
                end = next_start.saturating_sub(1).max(start);
                break;
            }
        }
        out.push((start, end, title.clone(), level));
    }
    out
}

/// Format compact markdown heading outline lines (`start-end hN title`), returning `(lines, total_headings)`.
fn compact_markdown_outline(text: &str, cap: usize) -> (Vec<String>, usize) {
    let line_refs: Vec<&str> = text.lines().collect();
    let headings = parse_markdown_headings(&line_refs);
    let total = headings.len();
    let lines = headings
        .into_iter()
        .take(cap)
        .map(|(start, end, name, level)| format!("{start}-{end} h{level} {name}"))
        .collect();
    (lines, total)
}

/// Look up `(file_id, sha256)` for a normalized repository-relative path.
fn lookup_file_row(c: &Connection, norm: &str) -> Result<Option<(i64, String)>> {
    c.query_row(
        "SELECT id, sha256 FROM files WHERE path = ?1",
        [norm],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

/// Build a bounded file/slice payload from a [`GuardedFile`] and [`GuardedSlice`].
fn build_slice_payload(
    mode: &str,
    indexed: bool,
    norm: &str,
    total_lines: usize,
    file_bytes: usize,
    sliced: &BoundedSlice,
) -> Value {
    let mut payload = json!({
        "mode": mode,
        "indexed": indexed,
        "path": norm,
        "lines": [sliced.start_line, sliced.end_line],
        "total_lines": total_lines,
        "file_bytes": file_bytes,
        "body": sliced.text,
    });
    if let Some(cut) = sliced.cut_at_lines {
        payload["body_cut_at"] = json!(cut);
    }
    if sliced.truncated_bytes {
        payload["body_truncated_bytes"] = json!(true);
    }
    payload
}

/// Returns `(start_line, end_line, heading_name)` spans for a Markdown file, if readable and non-empty.
pub fn markdown_outline_lines(
    root: &Path,
    norm: &str,
    max_entries: usize,
) -> Option<Vec<(usize, usize, String)>> {
    if !is_markdown_path(norm) {
        return None;
    }
    let file = safe_read_source(root, norm).ok()?;
    let line_refs: Vec<&str> = file.text.lines().collect();
    let headings = parse_markdown_headings(&line_refs);
    if headings.is_empty() {
        return None;
    }
    Some(
        headings
            .into_iter()
            .take(max_entries.max(1))
            .map(|(s, e, name, _)| (s, e, name))
            .collect(),
    )
}

/// Bounded file outline on an already-open graph reader, with the graph's `graph` block (#415, #597).
pub fn outline_bounded_in(
    c: &Connection,
    db: &Path,
    root: &Path,
    path: &str,
    limit: usize,
) -> Result<(Value, GraphReadStats)> {
    let (mut v, stats) = outline_bounded_inner_in(c, root, path, limit)?;
    crate::sync::annotate(db, &mut v);
    Ok((v, stats))
}

/// Bounded file outline (see `outline_bounded_in`), opening a fresh read-only connection.
pub fn outline_bounded(
    db: &Path,
    root: &Path,
    path: &str,
    limit: usize,
) -> Result<(Value, GraphReadStats)> {
    let c = crate::open_reader(db)?;
    outline_bounded_in(&c, db, root, path, limit)
}

/// Compact outline data for one file returned by [`outline_batch_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineBatchEntry {
    pub target: String,
    pub lines: Vec<String>,
    pub total_symbols: usize,
}

/// Extract compact outline lines across multiple files on an already-open read-only connection (#597).
pub fn outline_batch_entries_in(
    c: &Connection,
    root: &Path,
    paths: &[String],
    limit: usize,
) -> Result<(Vec<OutlineBatchEntry>, GraphReadStats)> {
    let cap_usize = limit.max(1);
    let guard = LazyCell::new(|| GuardCtx::new(root));
    let cap = i64::try_from(cap_usize).unwrap_or(i64::MAX);
    let normed: Vec<String> = paths
        .iter()
        .map(|raw| normalize_rel_path(raw).map_err(|r| anyhow::anyhow!("{}", r.message())))
        .collect::<Result<_>>()?;

    let mut file_ids: std::collections::HashMap<String, i64> =
        std::collections::HashMap::with_capacity(normed.len());
    {
        let mut stmt_files = c.prepare_cached(
            "SELECT path, id FROM files WHERE path IN (SELECT value FROM json_each(?1))",
        )?;
        for chunk in normed.chunks(500) {
            let json = serde_json::to_string(chunk)?;
            let mut rows = stmt_files.query([json])?;
            while let Some(r) = rows.next()? {
                file_ids.insert(r.get(0)?, r.get(1)?);
            }
        }
    }

    let mut unique_ids: Vec<i64> = file_ids.values().copied().collect();
    unique_ids.sort_unstable();
    unique_ids.dedup();

    let mut counts: std::collections::HashMap<i64, usize> =
        std::collections::HashMap::with_capacity(unique_ids.len());
    let mut syms_by_file: std::collections::HashMap<i64, Vec<String>> =
        std::collections::HashMap::with_capacity(unique_ids.len());
    if !unique_ids.is_empty() {
        let mut stmt_counts = c.prepare_cached(
            "SELECT file_id, count(*) FROM symbols \
             WHERE file_id IN (SELECT value FROM json_each(?1)) \
               AND kind != 'module' AND kind != 'other' AND trim(name) != '' \
             GROUP BY file_id",
        )?;
        let mut stmt_syms = c.prepare_cached(
            "SELECT file_id, name, kind, line, end_line FROM ( \
               SELECT file_id, name, kind, line, end_line, \
                      row_number() OVER (PARTITION BY file_id ORDER BY line) AS rn \
               FROM symbols \
               WHERE file_id IN (SELECT value FROM json_each(?1)) \
                 AND kind != 'module' AND kind != 'other' AND trim(name) != '' \
             ) WHERE rn <= ?2 ORDER BY file_id, line",
        )?;
        for chunk in unique_ids.chunks(500) {
            let json = serde_json::to_string(chunk)?;
            let mut rows = stmt_counts.query([&json])?;
            while let Some(r) = rows.next()? {
                let fid: i64 = r.get(0)?;
                let cnt: i64 = r.get(1)?;
                counts.insert(fid, usize::try_from(cnt).unwrap_or(0));
            }
            let mut rows = stmt_syms.query(params![&json, cap])?;
            while let Some(r) = rows.next()? {
                let fid: i64 = r.get(0)?;
                let name: String = r.get(1)?;
                let kind: String = r.get(2)?;
                let start: i64 = r.get(3)?;
                let end: i64 = r.get(4)?;
                syms_by_file
                    .entry(fid)
                    .or_default()
                    .push(format!("{start}-{end} {kind} {}", name.trim()));
            }
        }
    }

    let mut entries = Vec::with_capacity(paths.len());
    let mut baseline_bytes = 0usize;
    let mut returned_bytes = 0usize;
    let mut symbols_returned = 0usize;
    let mut files_touched = 0usize;
    let mut any_fallback = false;

    for (raw_target, norm) in paths.iter().zip(normed.iter()) {
        if let Some(&file_id) = file_ids.get(norm) {
            let total_symbols = counts.get(&file_id).copied().unwrap_or(0);
            let lines = syms_by_file.get(&file_id).cloned().unwrap_or_default();
            for line in &lines {
                returned_bytes += line.len() + 1;
            }
            let file_bytes = std::fs::symlink_metadata(root.join(norm))
                .ok()
                .filter(std::fs::Metadata::is_file)
                .map_or(0usize, |m| usize::try_from(m.len()).unwrap_or(usize::MAX));
            baseline_bytes = baseline_bytes.saturating_add(file_bytes);
            if file_bytes > 0 {
                files_touched += 1;
            }
            symbols_returned += lines.len();
            entries.push(OutlineBatchEntry {
                target: raw_target.clone(),
                lines,
                total_symbols,
            });
        } else if is_markdown_path(norm)
            && let Ok(file) = guard.read(norm)
        {
            let (lines, total_symbols) = compact_markdown_outline(&file.text, cap_usize);
            for line in &lines {
                returned_bytes += line.len() + 1;
            }
            baseline_bytes = baseline_bytes.saturating_add(file.bytes);
            if file.bytes > 0 {
                files_touched += 1;
            }
            symbols_returned += lines.len();
            entries.push(OutlineBatchEntry {
                target: raw_target.clone(),
                lines,
                total_symbols,
            });
        } else {
            any_fallback = true;
            entries.push(OutlineBatchEntry {
                target: raw_target.clone(),
                lines: Vec::new(),
                total_symbols: 0,
            });
        }
    }

    Ok((
        entries,
        GraphReadStats {
            op: "outline",
            mode: "batch_outline",
            baseline_bytes,
            returned_bytes,
            symbols_returned,
            files_touched,
            outline_first: files_touched > 0,
            fallback: any_fallback,
        },
    ))
}

/// Extract compact outline lines across multiple files, opening a fresh read-only connection.
pub fn outline_batch_entries(
    db: &Path,
    root: &Path,
    paths: &[String],
    limit: usize,
) -> Result<(Vec<OutlineBatchEntry>, GraphReadStats)> {
    let c = crate::open_reader(db)?;
    outline_batch_entries_in(&c, root, paths, limit)
}

/// Bounded file outline with live line/byte counts, staleness check, and savings stats on an open connection.
fn outline_bounded_inner_in(
    c: &Connection,
    root: &Path,
    path: &str,
    limit: usize,
) -> Result<(Value, GraphReadStats)> {
    let norm = normalize_rel_path(path).map_err(|r| anyhow::anyhow!("{}", r.message()))?;
    let cap = limit.max(1);

    let file_row = lookup_file_row(c, &norm)?;

    let Some((file_id, indexed_sha)) = file_row else {
        if is_markdown_path(&norm)
            && let Ok(file) = safe_read_source(root, &norm)
        {
            let line_refs: Vec<&str> = file.text.lines().collect();
            let headings = parse_markdown_headings(&line_refs);
            let total = headings.len();
            let symbols: Vec<Value> = headings
                .into_iter()
                .take(cap)
                .map(|(start, end, name, level)| {
                    json!({
                        "name": name,
                        "kind": format!("h{level}"),
                        "signature": format!("{} {name}", "#".repeat(level)),
                        "lines": [start, end],
                    })
                })
                .collect();
            let payload = json!({
                "path": norm,
                "indexed": false,
                "mode": "markdown_headings",
                "symbols": symbols,
                "total_symbols": total,
                "truncated": total > symbols.len(),
                "total_lines": file.total_lines(),
                "file_bytes": file.bytes,
            });
            let returned_bytes = serialized_len(&payload);
            return Ok((
                payload,
                GraphReadStats {
                    op: "outline",
                    mode: "markdown_headings",
                    baseline_bytes: file.bytes,
                    returned_bytes,
                    symbols_returned: symbols.len(),
                    files_touched: 1,
                    outline_first: true,
                    fallback: false,
                },
            ));
        }
        let payload = json!({
            "path": norm,
            "indexed": false,
            "symbols": [],
            "note": "file is not in the code graph; use Read, Grep, or Glob directly",
        });
        let returned_bytes = serialized_len(&payload);
        return Ok((
            payload,
            GraphReadStats {
                op: "outline",
                mode: "fallback",
                baseline_bytes: 0,
                returned_bytes,
                symbols_returned: 0,
                files_touched: 0,
                outline_first: false,
                fallback: true,
            },
        ));
    };

    let total_symbols: usize = c.query_row(
        "SELECT count(*) FROM symbols WHERE file_id = ?1 AND kind != 'module'",
        [file_id],
        |r| r.get::<_, i64>(0),
    )? as usize;

    let mut stmt = c.prepare_cached(
        "SELECT s.name, s.kind, s.signature, s.line, s.end_line
         FROM symbols s
         WHERE s.file_id = ?1 AND s.kind != 'module'
         ORDER BY s.line
         LIMIT ?2",
    )?;
    let symbols: Vec<Value> = stmt
        .query_map(
            params![file_id, i64::try_from(cap).unwrap_or(i64::MAX)],
            |r| {
                Ok(json!({
                    "name": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "signature": r.get::<_, String>(2)?,
                    "lines": [r.get::<_, i64>(3)?, r.get::<_, i64>(4)?],
                }))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;

    let mut payload = json!({
        "path": norm,
        "indexed": true,
        "symbols": symbols,
        "total_symbols": total_symbols,
        "truncated": total_symbols > symbols.len(),
    });

    let mut baseline_bytes = 0usize;
    match safe_read_source(root, &norm) {
        Ok(file) => {
            baseline_bytes = file.bytes;
            payload["total_lines"] = json!(file.total_lines());
            payload["file_bytes"] = json!(file.bytes);
            payload["stale"] = json!(indexed_sha != file.sha256);
            if file.total_lines() > DEFAULT_OUTLINE_FIRST_LINES {
                payload["hint"] = json!(format!(
                    "Use footnote_code(op=\"read\", target=\"<symbol>\") for body+callers+callees, or target=\"{norm}:start-end\" for a slice."
                ));
            }
        }
        Err(reason) => {
            payload["stale"] = json!(true);
            payload["file_guard"] = json!(reason.code());
        }
    }

    let returned_bytes = serialized_len(&payload);
    let stats = GraphReadStats {
        op: "outline",
        mode: "outline",
        baseline_bytes,
        returned_bytes,
        symbols_returned: symbols.len(),
        files_touched: usize::from(baseline_bytes > 0),
        outline_first: true,
        fallback: false,
    };
    Ok((payload, stats))
}

/// Lookup one or more definitions matching `target` on an already-open graph reader,
/// optionally attaching guarded line-bounded bodies (or previews) plus callers and callees.
pub fn lookup_with_stats_in(
    c: &Connection,
    db: &Path,
    root: &Path,
    target: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let guard = LazyCell::new(|| GuardCtx::new(root));
    let graph_root: String =
        c.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0))?;
    let limit = opts.limit.max(1);
    let targeted = opts.body == BodyMode::Preview;
    let matched_rows = matching_defs(c, target)?;

    // Cache guarded file reads per unique relative path so multi-symbol responses read each file once.
    let mut file_cache: BTreeMap<String, std::result::Result<GuardedFile, GuardReason>> =
        BTreeMap::new();
    let mut def_paths: BTreeSet<String> = BTreeSet::new();
    let mut all_paths: BTreeSet<String> = BTreeSet::new();
    let mut found = Vec::new();

    // First pass: gather graph edges and populate guarded file cache for definition files.
    let mut entries = Vec::with_capacity(matched_rows.len());
    for def in matched_rows {
        let edges = crate::lookup_shape::symbol_edges(c, &def, limit)?;
        def_paths.insert(def.path.clone());
        all_paths.insert(def.path.clone());
        for caller in &edges.callers {
            if let Some(cp) = caller["path"].as_str() {
                all_paths.insert(cp.to_string());
            }
        }
        if opts.body != BodyMode::None && !file_cache.contains_key(&def.path) {
            file_cache.insert(def.path.clone(), guard.read(&def.path));
        }
        entries.push((def, edges));
    }

    let stale = stale_paths(c, &all_paths, &file_cache, &guard)?;
    let stale_set: BTreeSet<&str> = stale.iter().map(String::as_str).collect();
    let attach_callers = match opts.caller_snippets {
        Some(v) => v,
        None => opts.auto_caller_snippets && opts.body == BodyMode::Full && entries.len() <= 2,
    };
    let mut remaining_caller_bytes = opts.max_caller_snippet_bytes;

    for (def, edges) in entries {
        let mut hit = if targeted {
            crate::lookup_shape::targeted_hit(&def, &edges)
        } else {
            crate::lookup_shape::full_hit(c, &def, edges, limit)?
        };
        if opts.body != BodyMode::None && def.line > 0 && def.end >= def.line {
            let skip_stale_preview = targeted && stale_set.contains(def.path.as_str());
            if !skip_stale_preview {
                attach_body(&mut hit, file_cache.get(&def.path), &def, targeted, opts);
            }
        }
        if attach_callers && opts.max_caller_snippets > 0 && remaining_caller_bytes > 0 {
            attach_caller_snippets(
                &mut hit,
                &def.path,
                &guard,
                &stale_set,
                &mut file_cache,
                opts,
                &mut remaining_caller_bytes,
            );
        }
        found.push(hit);
    }

    // Baseline bytes: full size of each unique definition file whose whole-file Read was avoided.
    let mut baseline_bytes = 0usize;
    for p in &def_paths {
        baseline_bytes += match file_cache.get(p) {
            Some(Ok(file)) => file.bytes,
            // A refused read is not tried again.
            Some(Err(_)) => 0,
            // No body was asked for: the file's size is what a whole-file read would have cost.
            None => guard.check(p).map_or(0, |checked| {
                usize::try_from(checked.meta.len()).unwrap_or(usize::MAX)
            }),
        };
    }

    let mut payload = json!({
        "root": graph_root,
        "origin": crate::origin(c)?,
        "symbols": found,
        "stale": stale,
    });
    crate::sync::annotate(db, &mut payload);
    let returned_bytes = serialized_len(&payload);
    let symbols_returned = payload["symbols"].as_array().map_or(0, Vec::len);
    let mode = match opts.body {
        BodyMode::None => "symbol",
        BodyMode::Preview => "symbol_targeted",
        BodyMode::Full => "symbol_body",
    };
    let stats = GraphReadStats {
        op: "symbol",
        mode,
        baseline_bytes,
        returned_bytes,
        symbols_returned,
        files_touched: def_paths.len(),
        outline_first: false,
        fallback: symbols_returned == 0,
    };
    Ok((payload, stats))
}

/// Definitions matching `target` (`name`, `qualifier::name`, `path::name`, or `path::qualifier::name`), at most ten.
fn matching_defs(c: &Connection, target: &str) -> Result<Vec<crate::lookup_shape::Def>> {
    use crate::lookup_shape::{DEF_COLUMNS, Def};
    const MAX_DEFS: usize = 10;
    let (name, qualifier, file_filter) = match parse_symbol_query(target) {
        ReadTarget::Symbol {
            name,
            qualifier,
            file_filter,
        } => (name, qualifier, file_filter),
        _ => (target.trim().to_string(), None, None),
    };
    let mut matched = Vec::new();
    let mut push_if_match = |row: rusqlite::Result<Def>| -> Result<bool> {
        let d = row?;
        let matches = qualifier.as_deref().is_none_or(|q| {
            if file_filter.is_some() {
                owner_matches(q, &d.signature, &d.scip)
            } else {
                qualifier_matches(q, &d.path, &d.signature, &d.scip)
            }
        });
        if matches {
            matched.push(d);
        }
        Ok(matched.len() >= MAX_DEFS)
    };
    if let Some(ref fpath) = file_filter {
        let mut defs = c.prepare_cached(&format!(
            "SELECT {DEF_COLUMNS}
             FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND f.path = ?2 AND s.kind != 'module'
             ORDER BY s.line"
        ))?;
        let rows = defs.query_map(params![&name, fpath], Def::from_row)?;
        for row in rows {
            if push_if_match(row)? {
                break;
            }
        }
    } else {
        let mut defs = c.prepare_cached(&format!(
            "SELECT {DEF_COLUMNS}
             FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND s.kind != 'module'
             ORDER BY f.path, s.line"
        ))?;
        let rows = defs.query_map(params![&name], Def::from_row)?;
        for row in rows {
            if push_if_match(row)? {
                break;
            }
        }
    }
    Ok(matched)
}

/// Answer files changed since indexing. A file already read for the answer is compared by its hash. Any other file is
/// current without being read when its `stamps` row (size and time on disk, outside the racy window) still vouches for the
/// indexed hash, as [`crate::sync::check`] decides; the rest are hashed through the guarded read. A file the guard refuses
/// (a link, over the size cap, outside the root) is not vouched for, so it is stale, as a missing one is.
pub(crate) fn stale_paths<'p>(
    c: &Connection,
    paths: impl IntoIterator<Item = &'p String>,
    file_cache: &BTreeMap<String, std::result::Result<GuardedFile, GuardReason>>,
    guard: &GuardCtx,
) -> Result<Vec<String>> {
    let path_list: Vec<&String> = paths.into_iter().collect();
    if path_list.is_empty() {
        return Ok(Vec::new());
    }
    let racy_from = crate::sync::stamps_racy_from(c);
    type RowInfo = (String, Option<i64>, Option<i64>, Option<String>);
    let mut rows: std::collections::HashMap<String, RowInfo> =
        std::collections::HashMap::with_capacity(path_list.len());
    const CHUNK: usize = 500;
    for chunk in path_list.chunks(CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = if racy_from.is_some() {
            format!(
                "SELECT f.path, f.sha256, s.size, s.mtime, s.sha256
                 FROM files f LEFT JOIN stamps s ON s.path = f.path
                 WHERE f.path IN ({placeholders})"
            )
        } else {
            format!(
                "SELECT path, sha256, NULL, NULL, NULL
                 FROM files
                 WHERE path IN ({placeholders})"
            )
        };
        let mut stmt = c.prepare(&sql)?;
        let mapped = stmt.query_map(
            rusqlite::params_from_iter(chunk.iter().map(|p| p.as_str())),
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ),
                ))
            },
        )?;
        for item in mapped {
            let (path, info) = item?;
            rows.insert(path, info);
        }
    }
    let mut stale = Vec::new();
    for p in path_list {
        let row = rows.get(p.as_str());
        let indexed = row.map(|r| r.0.as_str());
        let current = if let Some(cached) = file_cache.get(p) {
            cached.as_ref().ok().map(|f| f.sha256.as_str()) == indexed
        } else {
            match guard.check(p) {
                Err(_) => indexed.is_none(),
                Ok(checked) => {
                    let vouched = match (row, racy_from) {
                        (Some((sha, Some(size), Some(mtime), Some(stamp_sha))), Some(from)) => {
                            stamp_sha == sha
                                && crate::sync::stamp_holds(
                                    &checked.meta,
                                    u64::try_from(*size).unwrap_or(u64::MAX),
                                    *mtime,
                                    from,
                                )
                        }
                        _ => false,
                    };
                    vouched
                        || GuardCtx::read_checked(checked)
                            .ok()
                            .map(|f| f.sha256)
                            .as_deref()
                            == indexed
                }
            }
        };
        if !current {
            stale.push(p.clone());
        }
    }
    Ok(stale)
}

/// Attaches the guarded body (or, when `targeted`, a short preview) of `def` to `hit`, or the guard's refusal.
fn attach_body(
    hit: &mut Value,
    cached: Option<&std::result::Result<GuardedFile, GuardReason>>,
    def: &crate::lookup_shape::Def,
    targeted: bool,
    opts: ReadOptions,
) {
    match cached {
        Some(Ok(file)) => {
            let max_lines = if targeted {
                PREVIEW_MAX_LINES
            } else {
                opts.max_body_lines
            };
            let sliced = slice_guarded_text(
                &file.text,
                def.line as usize,
                def.end as usize,
                max_lines,
                opts.max_body_bytes,
            );
            if targeted {
                hit["preview"] = json!(
                    sliced
                        .text
                        .chars()
                        .take(PREVIEW_MAX_CHARS)
                        .collect::<String>()
                );
            } else {
                hit["body"] = json!(sliced.text);
                if let Some(cut) = sliced.cut_at_lines {
                    hit["body_cut_at"] = json!(cut);
                }
                if sliced.truncated_bytes {
                    hit["body_truncated_bytes"] = json!(true);
                }
            }
        }
        Some(Err(reason)) => {
            hit["body_error"] = json!(reason.code());
        }
        None => {}
    }
}

/// Lookup one or more definitions matching `target`, opening a fresh read-only graph connection.
pub fn lookup_with_stats(
    db: &Path,
    root: &Path,
    target: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let c = crate::open_reader(db)?;
    lookup_with_stats_in(&c, db, root, target, opts)
}

fn attach_caller_snippets(
    hit: &mut Value,
    def_path: &str,
    guard: &GuardCtx,
    stale_set: &BTreeSet<&str>,
    file_cache: &mut BTreeMap<String, std::result::Result<GuardedFile, GuardReason>>,
    opts: ReadOptions,
    remaining_bytes: &mut usize,
) {
    let Some(callers) = hit.get_mut("callers").and_then(Value::as_array_mut) else {
        return;
    };
    let mut cross_indices = Vec::new();
    let mut same_indices = Vec::new();
    for (idx, edge) in callers.iter().enumerate() {
        if edge["path"].as_str() == Some(def_path) {
            same_indices.push(idx);
        } else {
            cross_indices.push(idx);
        }
    }
    let ctx = opts.caller_context_lines;
    let max_lines = ctx.saturating_mul(2).saturating_add(1);
    let mut attached = 0usize;
    for idx in cross_indices.into_iter().chain(same_indices) {
        if attached >= opts.max_caller_snippets || *remaining_bytes == 0 {
            break;
        }
        let Some(caller_path) = callers[idx]
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        if stale_set.contains(caller_path.as_str()) {
            continue;
        }
        let call_line = callers[idx]
            .get("lines")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_i64)
            .or_else(|| callers[idx].get("line").and_then(Value::as_i64));
        let Some(line) = call_line
            .and_then(|l| usize::try_from(l).ok())
            .filter(|&l| l >= 1)
        else {
            continue;
        };
        if !file_cache.contains_key(&caller_path) {
            file_cache.insert(caller_path.clone(), guard.read(&caller_path));
        }
        let Some(Ok(caller_file)) = file_cache.get(&caller_path) else {
            continue;
        };
        let start = line.saturating_sub(ctx).max(1);
        let end = line.saturating_add(ctx);
        let sliced = slice_guarded_text(&caller_file.text, start, end, max_lines, *remaining_bytes);
        if sliced.text.is_empty() || sliced.text.len() > *remaining_bytes {
            continue;
        }
        *remaining_bytes -= sliced.text.len();
        if let Some(obj) = callers[idx].as_object_mut() {
            obj.insert("snippet".into(), json!(sliced.text));
            obj.insert(
                "snippet_lines".into(),
                json!([sliced.start_line, sliced.end_line]),
            );
            attached += 1;
        }
    }
}

/// Unified graph-first read on an already-open graph reader, with the graph's `graph` block (#415, #597).
pub fn graph_read_in(
    c: &Connection,
    db: &Path,
    root: &Path,
    target: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let (mut v, stats) = graph_read_inner_in(c, db, root, target, opts)?;
    crate::sync::annotate(db, &mut v);
    Ok((v, stats))
}

/// Unified graph-first read (see `graph_read_in`), opening a fresh read-only connection.
pub fn graph_read(
    db: &Path,
    root: &Path,
    target: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let c = crate::open_reader(db)?;
    graph_read_in(&c, db, root, target, opts)
}

/// Unified graph-first read (`footnote_code(op="read", target=...)`):
/// - Symbol target (`foo`, `mod::foo`, `src/a.rs::foo`): returns guarded body + callers + callees in one call.
/// - Large indexed file target (`src/big.rs`): returns its outline FIRST before any slice is read.
/// - Small indexed file target (`src/small.rs`): returns outline + bounded source in one call.
/// - Explicit slice target (`src/big.rs:40-85`): returns guarded line-bounded slice + enclosing symbols.
/// - Unindexed file or missing symbol: returns a clean `fallback` response pointing to normal Read/Grep/Glob.
fn graph_read_inner_in(
    c: &Connection,
    db: &Path,
    root: &Path,
    target: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let trimmed = target.trim();
    ensure!(!trimmed.is_empty(), "`target` must not be empty");

    match parse_read_target(trimmed, Some(c)) {
        ReadTarget::FileSlice { path, start, end } => {
            graph_read_file_slice(c, root, &path, start, end, opts)
        }
        ReadTarget::File(path) => graph_read_file(c, root, &path, opts),
        ReadTarget::Symbol { .. } => {
            let sym_opts = ReadOptions {
                body: BodyMode::Full,
                ..opts
            };
            let (mut payload, mut stats) = lookup_with_stats_in(c, db, root, trimmed, sym_opts)?;
            stats.op = "read";
            if stats.symbols_returned == 0 {
                payload["mode"] = json!("fallback");
                payload["indexed"] = json!(false);
                payload["target"] = json!(trimmed);
                payload["note"] =
                    json!("symbol not found in the code graph; use Grep, Glob, or Read directly");
                stats.mode = "fallback";
                stats.fallback = true;
                stats.returned_bytes = serialized_len(&payload);
            } else {
                payload["mode"] = json!("symbol");
                stats.mode = "symbol";
                stats.returned_bytes = serialized_len(&payload);
            }
            Ok((payload, stats))
        }
    }
}

fn graph_read_file(
    c: &Connection,
    root: &Path,
    path: &str,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let norm = normalize_rel_path(path).map_err(|r| anyhow::anyhow!("{}", r.message()))?;
    let file_row = lookup_file_row(c, &norm)?;

    let Some((file_id, indexed_sha)) = file_row else {
        if opts.read_unindexed_files {
            match safe_read_source(root, &norm) {
                Ok(file) => {
                    let total_lines = file.total_lines();
                    if is_markdown_path(&norm) && total_lines > opts.outline_threshold_lines {
                        let outline_cap = opts.limit.max(DEFAULT_OUTLINE_LIMIT);
                        let (compact_outline, total_symbols) =
                            compact_markdown_outline(&file.text, outline_cap);
                        if !compact_outline.is_empty() {
                            let symbols_returned = compact_outline.len();
                            let payload = json!({
                                "mode": "outline_first",
                                "indexed": false,
                                "path": norm,
                                "total_lines": total_lines,
                                "file_bytes": file.bytes,
                                "total_symbols": total_symbols,
                                "truncated": total_symbols > symbols_returned,
                                "outline": compact_outline,
                                "hint": format!(
                                    "Large markdown file ({total_lines} lines) outlined first; call target=\"{norm}:start-end\" for a slice or Read(offset, limit).",
                                ),
                            });
                            let returned_bytes = serialized_len(&payload);
                            return Ok((
                                payload,
                                GraphReadStats {
                                    op: "read",
                                    mode: "outline_first",
                                    baseline_bytes: file.bytes,
                                    returned_bytes,
                                    symbols_returned,
                                    files_touched: 1,
                                    outline_first: true,
                                    fallback: false,
                                },
                            ));
                        }
                    }
                    let slice_lines = opts.outline_threshold_lines.max(opts.max_body_lines);
                    let sliced = slice_guarded_text(
                        &file.text,
                        1,
                        total_lines.max(1),
                        slice_lines,
                        opts.max_body_bytes,
                    );
                    let payload = build_slice_payload(
                        "file_slice",
                        false,
                        &norm,
                        total_lines,
                        file.bytes,
                        &sliced,
                    );
                    let returned_bytes = serialized_len(&payload);
                    return Ok((
                        payload,
                        GraphReadStats {
                            op: "read",
                            mode: "file_slice",
                            baseline_bytes: file.bytes,
                            returned_bytes,
                            symbols_returned: 0,
                            files_touched: 1,
                            outline_first: false,
                            fallback: false,
                        },
                    ));
                }
                Err(
                    r @ (GuardReason::PathEscape | GuardReason::Symlink | GuardReason::Excluded),
                ) => {
                    bail!("{norm}: {}", r.message());
                }
                Err(_) => {}
            }
        }
        let payload = json!({
            "mode": "fallback",
            "indexed": false,
            "path": norm,
            "note": "file is not in the code graph; use Read, Grep, or Glob directly",
        });
        let returned_bytes = serialized_len(&payload);
        return Ok((
            payload,
            GraphReadStats {
                op: "read",
                mode: "fallback",
                baseline_bytes: 0,
                returned_bytes,
                symbols_returned: 0,
                files_touched: 0,
                outline_first: false,
                fallback: true,
            },
        ));
    };

    let file =
        safe_read_source(root, &norm).map_err(|r| anyhow::anyhow!("{norm}: {}", r.message()))?;
    let outline_cap = opts.limit.max(DEFAULT_OUTLINE_LIMIT);
    let total_symbols: usize = c.query_row(
        "SELECT count(*) FROM symbols
         WHERE file_id = ?1 AND kind != 'module' AND kind != 'other' AND trim(name) != ''",
        [file_id],
        |r| r.get::<_, i64>(0),
    )? as usize;
    let mut stmt = c.prepare_cached(
        "SELECT s.name, s.kind, s.line, s.end_line
         FROM symbols s
         WHERE s.file_id = ?1 AND s.kind != 'module' AND s.kind != 'other' AND trim(name) != ''
         ORDER BY s.line
         LIMIT ?2",
    )?;
    let compact_outline: Vec<String> = stmt
        .query_map(
            params![file_id, i64::try_from(outline_cap).unwrap_or(i64::MAX)],
            |r| {
                let name: String = r.get(0)?;
                let kind: String = r.get(1)?;
                let start: i64 = r.get(2)?;
                let end: i64 = r.get(3)?;
                Ok(format!("{start}-{end} {kind} {}", name.trim()))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    let symbols_returned = compact_outline.len();
    let truncated_symbols = total_symbols > symbols_returned;

    let total_lines = file.total_lines();
    if total_lines > opts.outline_threshold_lines && !compact_outline.is_empty() {
        let payload = json!({
            "mode": "outline_first",
            "indexed": true,
            "path": norm,
            "total_lines": total_lines,
            "file_bytes": file.bytes,
            "stale": indexed_sha != file.sha256,
            "total_symbols": total_symbols,
            "truncated": truncated_symbols,
            "outline": compact_outline,
            "hint": format!(
                "Large file ({total_lines} lines) outlined first; call footnote_code(op=\"read\", target=\"<symbol>\") for body+callers+callees, target=\"{norm}:start-end\" for a slice, or Read(offset, limit).",
            ),
        });
        let returned_bytes = serialized_len(&payload);
        return Ok((
            payload,
            GraphReadStats {
                op: "read",
                mode: "outline_first",
                baseline_bytes: file.bytes,
                returned_bytes,
                symbols_returned,
                files_touched: 1,
                outline_first: true,
                fallback: false,
            },
        ));
    }

    // Small/medium indexed file (or file with no non-module symbols): return bounded source + compact outline.
    let slice_lines = opts.outline_threshold_lines.max(opts.max_body_lines);
    let sliced = slice_guarded_text(
        &file.text,
        1,
        total_lines.max(1),
        slice_lines,
        opts.max_body_bytes,
    );
    let mut payload =
        build_slice_payload("file_slice", true, &norm, total_lines, file.bytes, &sliced);
    payload["stale"] = json!(indexed_sha != file.sha256);
    if !compact_outline.is_empty() {
        payload["outline"] = json!(compact_outline);
        if truncated_symbols {
            payload["total_symbols"] = json!(total_symbols);
            payload["truncated"] = json!(true);
        }
    }
    let returned_bytes = serialized_len(&payload);
    Ok((
        payload,
        GraphReadStats {
            op: "read",
            mode: "file_slice",
            baseline_bytes: file.bytes,
            returned_bytes,
            symbols_returned,
            files_touched: 1,
            outline_first: false,
            fallback: false,
        },
    ))
}

fn graph_read_file_slice(
    c: &Connection,
    root: &Path,
    path: &str,
    start: usize,
    end: usize,
    opts: ReadOptions,
) -> Result<(Value, GraphReadStats)> {
    let norm = normalize_rel_path(path).map_err(|r| anyhow::anyhow!("{}", r.message()))?;
    let file_row = lookup_file_row(c, &norm)?;

    let Some((file_id, indexed_sha)) = file_row else {
        match safe_read_source(root, &norm) {
            Ok(file) => {
                let total_lines = file.total_lines();
                let clamped_end = end.min(total_lines.max(start));
                let sliced = slice_guarded_text(
                    &file.text,
                    start,
                    clamped_end,
                    opts.max_body_lines,
                    opts.max_body_bytes,
                );
                let mut payload =
                    build_slice_payload("slice", false, &norm, total_lines, file.bytes, &sliced);
                payload["enclosing_symbols"] = json!([]);
                let returned_bytes = serialized_len(&payload);
                return Ok((
                    payload,
                    GraphReadStats {
                        op: "read",
                        mode: "slice",
                        baseline_bytes: file.bytes,
                        returned_bytes,
                        symbols_returned: 0,
                        files_touched: 1,
                        outline_first: false,
                        fallback: false,
                    },
                ));
            }
            Err(r @ (GuardReason::PathEscape | GuardReason::Symlink | GuardReason::Excluded)) => {
                bail!("{norm}: {}", r.message());
            }
            Err(_) => {
                let payload = json!({
                    "mode": "fallback",
                    "indexed": false,
                    "path": norm,
                    "requested_lines": [start, end],
                    "note": "file is not in the code graph; use Read, Grep, or Glob directly",
                });
                let returned_bytes = serialized_len(&payload);
                return Ok((
                    payload,
                    GraphReadStats {
                        op: "read",
                        mode: "fallback",
                        baseline_bytes: 0,
                        returned_bytes,
                        symbols_returned: 0,
                        files_touched: 0,
                        outline_first: false,
                        fallback: true,
                    },
                ));
            }
        }
    };

    let file =
        safe_read_source(root, &norm).map_err(|r| anyhow::anyhow!("{norm}: {}", r.message()))?;
    let total_lines = file.total_lines();
    let clamped_end = end.min(total_lines.max(start));
    let sliced = slice_guarded_text(
        &file.text,
        start,
        clamped_end,
        opts.max_body_lines,
        opts.max_body_bytes,
    );

    let mut stmt = c.prepare_cached(
        "SELECT s.name, s.kind, s.signature, s.line, s.end_line
         FROM symbols s
         WHERE s.file_id = ?1 AND s.kind != 'module' AND s.line <= ?2 AND s.end_line >= ?3
         ORDER BY s.line
         LIMIT 20",
    )?;
    let enclosing: Vec<Value> = stmt
        .query_map(
            params![
                file_id,
                i64::try_from(end).unwrap_or(i64::MAX),
                i64::try_from(start).unwrap_or(i64::MAX)
            ],
            |r| {
                Ok(json!({
                    "name": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "signature": r.get::<_, String>(2)?,
                    "lines": [r.get::<_, i64>(3)?, r.get::<_, i64>(4)?],
                }))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;

    let mut payload = build_slice_payload("slice", true, &norm, total_lines, file.bytes, &sliced);
    payload["stale"] = json!(indexed_sha != file.sha256);
    payload["enclosing_symbols"] = json!(enclosing);
    let returned_bytes = serialized_len(&payload);
    let symbols_returned = payload["enclosing_symbols"].as_array().map_or(0, Vec::len);
    Ok((
        payload,
        GraphReadStats {
            op: "read",
            mode: "slice",
            baseline_bytes: file.bytes,
            returned_bytes,
            symbols_returned,
            files_touched: 1,
            outline_first: false,
            fallback: false,
        },
    ))
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub fn serialized_len(value: &Value) -> usize {
    let mut counter = CountingWriter(0);
    if serde_json::to_writer(&mut counter, value).is_ok() {
        counter.0
    } else {
        0
    }
}
