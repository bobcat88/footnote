//! On-demand static Inputs and Outputs map (#16): files, config keys/files, env vars,
//! SQL tables/views, and HTTP/CLI/RPC routes, with exact repo-relative `path:line` evidence.
//!
//! Security and performance invariants:
//! - Strictly static analysis: zero project code execution and zero network access.
//! - Every live file read goes through `crate::read::safe_read_source`, enforcing path
//!   containment, symlink/reparse-point refusal, file-size cap, binary rejection, and UTF-8 checks.
//! - Never discloses environment variable or config secret values (names and `path:line` only).
//! - Bounded file count, per-file byte cap, per-category item cap, and per-item evidence cap.
//! - Deterministic, sorted, deduplicated output across repeated runs.

use crate::read::{is_ident, normalize_rel_path, parse_line_range};
use crate::ts;
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

mod config;
mod lex;
mod mainframe;
mod source;
mod sql;
#[cfg(test)]
mod tests;

use config::{
    has_file_extension, is_analyzable_source, is_config_file, is_env_template_file,
    is_live_dotenv_file, is_toml_or_json_config, scan_config_file_refs, scan_env_template,
};
#[cfg(test)]
use lex::{strip_comments, strip_comments_scan};
use source::{analyze_source_file, analyze_source_file_mode};
#[cfg(test)]
use sql::looks_like_sql_context;

/// Default maximum items emitted per I/O category.
pub const DEFAULT_IO_LIMIT: usize = 50;
/// Hard ceiling on items emitted per I/O category.
pub const MAX_IO_LIMIT: usize = 200;
/// Maximum number of repository files scanned in one on-demand pass.
pub const MAX_IO_FILES: usize = 500;
/// Maximum file size analyzed per file (512 KiB; `safe_read_source` also enforces 4 MiB).
const MAX_ANALYZED_FILE_BYTES: usize = 512 * 1024;
/// Maximum `path:line` evidence citations retained per deduplicated I/O entry.
const MAX_EVIDENCE_PER_ITEM: usize = 8;

/// Options controlling on-demand I/O map extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoMapOptions {
    /// Optional repo-relative file path, folder/block prefix, or indexed symbol name.
    pub target: Option<String>,
    /// Maximum items returned per category (clamped to `1..=MAX_IO_LIMIT`).
    pub limit: usize,
}

impl Default for IoMapOptions {
    fn default() -> Self {
        Self {
            target: None,
            limit: DEFAULT_IO_LIMIT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum IoCategory {
    Files,
    Config,
    EnvVars,
    Tables,
    Routes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Direction {
    Input,
    Output,
    Both,
}

impl Direction {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Output => "output",
            Self::Both => "both",
        }
    }

    const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Input, Self::Input) => Self::Input,
            (Self::Output, Self::Output) => Self::Output,
            _ => Self::Both,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct EvidenceKey {
    path: String,
    line: usize,
    direction: Direction,
}

#[derive(Debug, Clone)]
struct IoAccumulator {
    direction: Direction,
    details: BTreeSet<String>,
    evidence: BTreeSet<EvidenceKey>,
    occurrences: usize,
}

impl IoAccumulator {
    fn record(&mut self, dir: Direction, detail: &str, path: &str, line: usize) {
        self.direction = self.direction.merge(dir);
        if !detail.is_empty() {
            self.details.insert(detail.to_string());
        }
        self.occurrences += 1;
        if self.evidence.len() < MAX_EVIDENCE_PER_ITEM {
            self.evidence.insert(EvidenceKey {
                path: path.to_string(),
                line,
                direction: dir,
            });
        } else {
            let candidate = EvidenceKey {
                path: path.to_string(),
                line,
                direction: dir,
            };
            if let Some(last) = self.evidence.last()
                && candidate < *last
            {
                self.evidence.pop_last();
                self.evidence.insert(candidate);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Collector {
    files: BTreeMap<String, IoAccumulator>,
    config: BTreeMap<String, IoAccumulator>,
    env_vars: BTreeMap<String, IoAccumulator>,
    tables: BTreeMap<String, IoAccumulator>,
    routes: BTreeMap<String, IoAccumulator>,
}

impl Collector {
    pub(super) fn add(
        &mut self,
        category: IoCategory,
        name: &str,
        dir: Direction,
        detail: &str,
        path: &str,
        line: usize,
    ) {
        let name = name.trim();
        if name.is_empty() || name.len() > 160 || name.chars().any(char::is_control) {
            return;
        }
        let map = match category {
            IoCategory::Files => &mut self.files,
            IoCategory::Config => &mut self.config,
            IoCategory::EnvVars => &mut self.env_vars,
            IoCategory::Tables => &mut self.tables,
            IoCategory::Routes => &mut self.routes,
        };
        let entry = map
            .entry(name.to_string())
            .or_insert_with(|| IoAccumulator {
                direction: dir,
                details: BTreeSet::new(),
                evidence: BTreeSet::new(),
                occurrences: 0,
            });
        entry.record(dir, detail, path, line);
    }

    fn render_category(
        map: &BTreeMap<String, IoAccumulator>,
        limit: usize,
    ) -> (Vec<Value>, usize, bool) {
        let total = map.len();
        let truncated = total > limit;
        let items = map
            .iter()
            .take(limit)
            .map(|(name, acc)| {
                let detail = acc
                    .details
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                let evidence: Vec<Value> = acc
                    .evidence
                    .iter()
                    .map(|ev| {
                        json!({
                            "path": ev.path,
                            "line": ev.line,
                            "cite": format!("{}:{}", ev.path, ev.line),
                            "direction": ev.direction.as_str(),
                        })
                    })
                    .collect();
                json!({
                    "name": name,
                    "direction": acc.direction.as_str(),
                    "detail": detail,
                    "occurrences": acc.occurrences,
                    "evidence": evidence,
                })
            })
            .collect();
        (items, total, truncated)
    }
}

pub(crate) struct FileIoRef {
    pub name: String,
    pub detail: String,
    pub line: usize,
    pub is_input: bool,
    pub is_output: bool,
}

pub(crate) struct FileBridgeIo {
    pub routes: Vec<FileIoRef>,
    pub tables: Vec<FileIoRef>,
}

/// Extract static route and SQL table I/O references from a single file for bridge matching.
pub(crate) fn extract_file_bridge_io(text: &str, path: &str) -> FileBridgeIo {
    let mut collector = Collector::default();
    analyze_source_file_mode(text, path, None, &mut collector, true);
    let convert = |map: BTreeMap<String, IoAccumulator>| -> Vec<FileIoRef> {
        map.into_iter()
            .flat_map(|(name, acc)| {
                let detail = acc.details.iter().next().cloned().unwrap_or_default();
                acc.evidence.into_iter().map(move |ev| FileIoRef {
                    name: name.clone(),
                    detail: detail.clone(),
                    line: ev.line,
                    is_input: matches!(ev.direction, Direction::Input | Direction::Both),
                    is_output: matches!(ev.direction, Direction::Output | Direction::Both),
                })
            })
            .collect()
    };
    FileBridgeIo {
        routes: convert(collector.routes),
        tables: convert(collector.tables),
    }
}

/// Resolved target filter restricting which files and line ranges are scanned.
#[derive(Debug, Clone)]
enum TargetScope {
    All,
    /// Specific repo-relative file, optionally narrowed to inclusive 1-based line ranges.
    File {
        path: String,
        ranges: Option<Vec<(usize, usize)>>,
    },
    /// Folder / block prefix (`prefix/`).
    Prefix(String),
    /// Resolved symbol spans across one or more files.
    SymbolSpans {
        symbol: String,
        spans: BTreeMap<String, Vec<(usize, usize)>>,
    },
}

/// Build an on-demand Inputs and Outputs map for `root`, optionally narrowed by `opts.target`.
///
/// Works with or without a pre-built code graph at `db`: when `db` exists, indexed file paths
/// and symbol spans are used; when `db` is absent, candidate repository files are discovered
/// statically with `.gitignore` and symlink guards.
pub fn io_map(db: Option<&Path>, root: &Path, opts: IoMapOptions) -> Result<Value> {
    if !root.is_dir() {
        bail!("{}: project folder does not exist", root.display());
    }
    let limit = opts.limit.clamp(1, MAX_IO_LIMIT);
    let conn = db
        .filter(|p| p.is_file())
        .and_then(|p| crate::query::open_read_only(p).ok());
    let indexed = conn.is_some();

    let scope = resolve_target(conn.as_ref(), root, opts.target.as_deref())?;
    let selected_files = select_files(conn.as_ref(), root, &scope);

    let files_total = selected_files.len();
    let truncated_files = files_total > MAX_IO_FILES;
    let mut files_scanned = 0usize;
    let mut files_skipped = 0usize;
    let mut guard_notes: BTreeMap<String, usize> = BTreeMap::new();
    let mut collector = Collector::default();

    let guard = crate::read::GuardCtx::new(root);
    for rel in selected_files.into_iter().take(MAX_IO_FILES) {
        let line_ranges = ranges_for_file(&scope, &rel);
        // Record repository config files by path before reading (never leak secret values from .env).
        if is_config_file(&rel) && line_ranges.is_none() {
            // Still verify path containment / non-symlink before citing the file.
            match guard.read(&rel) {
                Ok(guarded) => {
                    files_scanned += 1;
                    collector.add(
                        IoCategory::Config,
                        &rel,
                        Direction::Input,
                        "config_file",
                        &rel,
                        1,
                    );
                    if is_env_template_file(&rel) && guarded.bytes <= MAX_ANALYZED_FILE_BYTES {
                        scan_env_template(&guarded.text, &rel, &mut collector);
                    } else if is_toml_or_json_config(&rel)
                        && guarded.bytes <= MAX_ANALYZED_FILE_BYTES
                    {
                        scan_config_file_refs(&guarded.text, &rel, &mut collector);
                    }
                }
                Err(reason) => {
                    files_skipped += 1;
                    *guard_notes.entry(reason.code().to_string()).or_default() += 1;
                }
            }
            continue;
        }

        // Never read real `.env` files with live secrets; still cite presence as an input config file if regular.
        if is_live_dotenv_file(&rel) {
            match guard.check_regular(&rel) {
                Ok(_) => {
                    collector.add(
                        IoCategory::Config,
                        &rel,
                        Direction::Input,
                        "env_file",
                        &rel,
                        1,
                    );
                }
                Err(reason) => {
                    files_skipped += 1;
                    *guard_notes.entry(reason.code().to_string()).or_default() += 1;
                }
            }
            continue;
        }

        if !is_analyzable_source(&rel) {
            continue;
        }

        match guard.read(&rel) {
            Ok(guarded) => {
                if guarded.bytes > MAX_ANALYZED_FILE_BYTES {
                    files_skipped += 1;
                    *guard_notes.entry("file_too_large".to_string()).or_default() += 1;
                    continue;
                }
                files_scanned += 1;
                analyze_source_file(&guarded.text, &rel, line_ranges.as_deref(), &mut collector);
            }
            Err(reason) => {
                files_skipped += 1;
                *guard_notes.entry(reason.code().to_string()).or_default() += 1;
            }
        }
    }

    let (files_json, files_count, files_trunc) =
        Collector::render_category(&collector.files, limit);
    let (config_json, config_count, config_trunc) =
        Collector::render_category(&collector.config, limit);
    let (env_json, env_count, env_trunc) = Collector::render_category(&collector.env_vars, limit);
    let (tables_json, tables_count, tables_trunc) =
        Collector::render_category(&collector.tables, limit);
    let (routes_json, routes_count, routes_trunc) =
        Collector::render_category(&collector.routes, limit);

    let total_items = files_count + config_count + env_count + tables_count + routes_count;
    let truncated =
        truncated_files || files_trunc || config_trunc || env_trunc || tables_trunc || routes_trunc;

    let mut out = json!({
        "root": root,
        "indexed": indexed,
        "target": opts.target,
        "limit": limit,
        "files_scanned": files_scanned,
        "files_total": files_total,
        "files_skipped": files_skipped,
        "truncated": truncated,
        "counts": {
            "files": files_count,
            "config": config_count,
            "env_vars": env_count,
            "tables": tables_count,
            "routes": routes_count,
            "total": total_items,
        },
        "files": files_json,
        "config": config_json,
        "env_vars": env_json,
        "tables": tables_json,
        "routes": routes_json,
    });
    if !guard_notes.is_empty() {
        out["guards"] = json!(guard_notes);
    }
    if let TargetScope::SymbolSpans { symbol, spans } = &scope {
        out["resolved_symbol"] = json!({
            "name": symbol,
            "files": spans.keys().collect::<Vec<_>>(),
        });
    }
    Ok(out)
}

fn looks_like_unsafe_path(raw: &str) -> bool {
    crate::read::normalize_rel_path(raw).is_err()
}

fn resolve_target(
    conn: Option<&Connection>,
    root: &Path,
    raw_target: Option<&str>,
) -> Result<TargetScope> {
    let Some(raw) = raw_target.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(TargetScope::All);
    };

    // 1. Explicit file:line or file:start-end slice.
    if let Some((lhs, rhs)) = raw.rsplit_once(':')
        && !lhs.is_empty()
        && !lhs.ends_with(':')
        && let Some((start, end)) = parse_line_range(rhs)
    {
        let norm = normalize_rel_path(lhs)
            .map_err(|r| anyhow::anyhow!("invalid target `{raw}`: {}", r.message()))?;
        return Ok(TargetScope::File {
            path: norm,
            ranges: Some(vec![(start, end)]),
        });
    }

    // 2. File-qualified symbol `path/to/file.rs::symbol`.
    if let Some((lhs, rhs)) = raw.rsplit_once("::")
        && is_ident(rhs)
        && (lhs.contains('/') || lhs.contains('\\') || lhs.contains('.'))
    {
        let norm = normalize_rel_path(lhs)
            .map_err(|r| anyhow::anyhow!("invalid target `{raw}`: {}", r.message()))?;
        let ranges = lookup_symbol_spans(conn, rhs, Some(&norm));
        if let Some(spans) = ranges.get(&norm) {
            return Ok(TargetScope::File {
                path: norm,
                ranges: Some(spans.clone()),
            });
        }
        return Ok(TargetScope::SymbolSpans {
            symbol: format!("{norm}::{rhs}"),
            spans: BTreeMap::new(),
        });
    }

    let is_qualified_ident = raw.split("::").all(is_ident);
    if !is_qualified_ident && looks_like_unsafe_path(raw) {
        bail!("target `{raw}` escapes repository root or uses disallowed path components");
    }

    // 3. Direct repo-relative path (file or directory on disk or in code graph).
    if let Ok(norm) = normalize_rel_path(raw) {
        let candidate = root.join(&norm);
        if footnote_core::no_links(&candidate).is_err() {
            bail!("target `{raw}` is a symlink or reparse point, which is not allowed");
        }
        if candidate.is_file() {
            return Ok(TargetScope::File {
                path: norm,
                ranges: None,
            });
        }
        if candidate.is_dir() {
            return Ok(TargetScope::Prefix(norm));
        }
        if let Some(c) = conn {
            let exact_file: bool = c
                .query_row(
                    "SELECT 1 FROM files WHERE path = ?1 LIMIT 1",
                    [&norm],
                    |_| Ok(true),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or(false);
            if exact_file {
                return Ok(TargetScope::File {
                    path: norm,
                    ranges: None,
                });
            }
            // `0` is the byte after `/`: the range is every path under `norm/`, read from the path index.
            let has_prefix: bool = c
                .query_row(
                    "SELECT 1 FROM files WHERE path > ?1 AND path < ?2 LIMIT 1",
                    [format!("{norm}/"), format!("{norm}0")],
                    |_| Ok(true),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or(false);
            if has_prefix {
                return Ok(TargetScope::Prefix(norm));
            }
        }
        if raw.contains('/') || raw.contains('\\') || has_file_extension(&norm) {
            return Ok(TargetScope::File {
                path: norm,
                ranges: None,
            });
        }
    }

    // 4. Symbol lookup in the code graph (falls back to empty span set if unindexed/missing).
    let sym_name = raw.rsplit("::").next().unwrap_or(raw);
    let spans = lookup_symbol_spans(conn, sym_name, None);
    Ok(TargetScope::SymbolSpans {
        symbol: sym_name.to_string(),
        spans,
    })
}

fn lookup_symbol_spans(
    conn: Option<&Connection>,
    name: &str,
    file_filter: Option<&str>,
) -> BTreeMap<String, Vec<(usize, usize)>> {
    let mut out: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    let Some(c) = conn else {
        return out;
    };
    let rows: Vec<(String, i64, i64)> = if let Some(path) = file_filter {
        c.prepare(
            "SELECT f.path, s.line, s.end_line
             FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND f.path = ?2 AND s.kind != 'module'
             ORDER BY f.path, s.line LIMIT 20",
        )
        .and_then(|mut st| {
            st.query_map(rusqlite::params![name, path], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .and_then(|iter| iter.collect::<rusqlite::Result<Vec<_>>>())
        })
        .unwrap_or_default()
    } else {
        c.prepare(
            "SELECT f.path, s.line, s.end_line
             FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND s.kind != 'module'
             ORDER BY f.path, s.line LIMIT 20",
        )
        .and_then(|mut st| {
            st.query_map([name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .and_then(|iter| iter.collect::<rusqlite::Result<Vec<_>>>())
        })
        .unwrap_or_default()
    };
    for (path, start, end) in rows {
        let p = path.replace('\\', "/");
        let s = usize::try_from(start.max(1)).unwrap_or(1);
        let e = usize::try_from(end.max(start).max(1)).unwrap_or(s);
        out.entry(p).or_default().push((s, e));
    }
    out
}

#[cfg(test)]
thread_local! {
    /// Whole-repo listings run on this thread (tests prove narrow targets skip them).
    static CANDIDATE_LISTINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn collect_candidate_files(
    conn: Option<&Connection>,
    root: &Path,
    prefix: Option<&str>,
) -> Vec<String> {
    #[cfg(test)]
    CANDIDATE_LISTINGS.with(|c| c.set(c.get() + 1));
    let mut set: BTreeSet<String> = BTreeSet::new();
    if let Some(prefix) = prefix {
        let pre_lo = format!("{prefix}/");
        let pre_hi = format!("{prefix}0");
        let ig = ts::load_footnote_ignore(root);
        if let Some(c) = conn
            && let Ok(mut stmt) = c.prepare(
                "SELECT path FROM files WHERE path = ?1 OR (path >= ?2 AND path < ?3) ORDER BY path",
            )
            && let Ok(rows) = stmt.query_map(rusqlite::params![prefix, &pre_lo, &pre_hi], |r| {
                r.get::<_, String>(0)
            })
        {
            for p in rows.flatten() {
                if let Ok(norm) = normalize_rel_path(&p)
                    && !ts::is_ignored_rel(&ig, &norm)
                {
                    set.insert(norm);
                }
            }
        }
        let sub = root.join(prefix);
        if footnote_core::no_links(&sub).is_ok() && sub.is_dir() {
            let mut sub_files = Vec::new();
            for p in ts::candidates(&sub) {
                let joined = format!("{prefix}/{p}");
                if let Ok(norm) = normalize_rel_path(&joined)
                    && !ts::is_ignored_rel(&ig, &norm)
                {
                    sub_files.push(norm);
                }
            }
            for norm in ts::keep_listed(root, sub_files) {
                set.insert(norm);
            }
            for top in [".env", ".env.example", ".env.sample", ".env.template"] {
                if sub.join(top).exists()
                    && let Ok(norm) = normalize_rel_path(&format!("{prefix}/{top}"))
                    && !ts::is_ignored_rel(&ig, &norm)
                {
                    set.insert(norm);
                }
            }
        } else if sub.is_file()
            && let Ok(norm) = normalize_rel_path(prefix)
            && !ts::is_ignored_rel(&ig, &norm)
        {
            set.insert(norm);
        }
    } else {
        if let Some(c) = conn
            && let Ok(mut stmt) = c.prepare("SELECT path FROM files ORDER BY path")
            && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
        {
            for p in rows.flatten() {
                if let Ok(norm) = normalize_rel_path(&p) {
                    set.insert(norm);
                }
            }
        }
        // Always merge static repo candidates (captures SQL, config files, and unindexed repos).
        for p in ts::candidates(root) {
            if let Ok(norm) = normalize_rel_path(&p) {
                set.insert(norm);
            }
        }
        // Check top-level dotfiles like `.env.example` / `.env` which `ts::candidates` may include or omit.
        for top in [".env", ".env.example", ".env.sample", ".env.template"] {
            if root.join(top).exists() {
                set.insert(top.to_string());
            }
        }
    }
    // Prioritize non-test source/config files before tests/fixtures when bounding at MAX_IO_FILES.
    let mut primary = Vec::new();
    let mut secondary = Vec::new();
    for p in set {
        if is_test_or_fixture_path(&p) {
            secondary.push(p);
        } else {
            primary.push(p);
        }
    }
    primary.extend(secondary);
    primary
}

/// Tests, benches and fixtures, by folder or file name (case-insensitive).
#[must_use]
pub(crate) fn is_test_or_fixture_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.starts_with("benches/")
        || lower.starts_with("bench/")
        || lower.starts_with("fixtures/")
        || lower.contains("/tests/")
        || lower.contains("/fixtures/")
        || lower.ends_with("_test.rs")
        || lower.ends_with(".test.js")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.tsx")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.js")
}

/// Files to scan for `scope`. Only whole-repo and folder scopes enumerate the repository; a file
/// or symbol target already names its paths, and `safe_read_source` guards each one later.
fn select_files(conn: Option<&Connection>, root: &Path, scope: &TargetScope) -> Vec<String> {
    match scope {
        TargetScope::All => collect_candidate_files(conn, root, None),
        TargetScope::File { path, .. } => vec![path.clone()],
        TargetScope::Prefix(prefix) => collect_candidate_files(conn, root, Some(prefix)),
        TargetScope::SymbolSpans { spans, .. } => spans.keys().cloned().collect(),
    }
}

fn ranges_for_file(scope: &TargetScope, path: &str) -> Option<Vec<(usize, usize)>> {
    match scope {
        TargetScope::File { ranges, .. } => ranges.clone(),
        TargetScope::SymbolSpans { spans, .. } => spans.get(path).cloned(),
        TargetScope::All | TargetScope::Prefix(_) => None,
    }
}

#[cfg(test)]
mod prefix_ignore_tests {
    use super::*;

    #[test]
    fn prefix_respects_root_footnoteignore_and_outside_git_ignore_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(".footnoteignore"), "src/secret.rs\nsrc/.env\n").unwrap();
        std::fs::write(root.join(".gitignore"), "src/gitignored.rs\n").unwrap();
        std::fs::write(root.join(".ignore"), "src/ripgrep_ignored.rs\n").unwrap();
        std::fs::write(
            root.join("src/secret.rs"),
            "pub fn s() { std::env::var(\"S_VAR\").ok(); }\n",
        )
        .unwrap();
        std::fs::write(root.join("src/.env"), "TOKEN=x\n").unwrap();
        std::fs::write(
            root.join("src/gitignored.rs"),
            "pub fn g() { std::env::var(\"G_VAR\").ok(); }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/ripgrep_ignored.rs"),
            "pub fn i() { std::env::var(\"I_VAR\").ok(); }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/keep.rs"),
            "pub fn k() { std::env::var(\"K_VAR\").ok(); }\n",
        )
        .unwrap();

        let got = collect_candidate_files(None, root, Some("src"));
        assert_eq!(got, vec!["src/keep.rs"]);

        let res = io_map(
            None,
            root,
            IoMapOptions {
                target: Some("src".to_string()),
                limit: 50,
            },
        )
        .unwrap();
        assert_eq!(res["files_total"], 1, "{res}");
        let envs: Vec<&str> = res["env_vars"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        assert_eq!(envs, vec!["K_VAR"], "{res}");
    }
}
