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
use aho_corasick::AhoCorasick;
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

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
enum IoCategory {
    Files,
    Config,
    EnvVars,
    Tables,
    Routes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Direction {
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
struct Collector {
    files: BTreeMap<String, IoAccumulator>,
    config: BTreeMap<String, IoAccumulator>,
    env_vars: BTreeMap<String, IoAccumulator>,
    tables: BTreeMap<String, IoAccumulator>,
    routes: BTreeMap<String, IoAccumulator>,
}

impl Collector {
    fn add(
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
    let conn = db.filter(|p| p.is_file()).and_then(|p| {
        Connection::open_with_flags(p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
    });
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
        return Ok(TargetScope::File {
            path: norm,
            ranges: None,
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
            let prefix_like = format!("{norm}/%");
            let has_prefix: bool = c
                .query_row(
                    "SELECT 1 FROM files WHERE path LIKE ?1 LIMIT 1",
                    [&prefix_like],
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
        if let Some(c) = conn
            && let Ok(mut stmt) = c.prepare(
                "SELECT path FROM files WHERE path = ?1 OR (path >= ?2 AND path < ?3) ORDER BY path",
            )
            && let Ok(rows) = stmt.query_map(rusqlite::params![prefix, &pre_lo, &pre_hi], |r| {
                r.get::<_, String>(0)
            })
        {
            for p in rows.flatten() {
                if let Ok(norm) = normalize_rel_path(&p) {
                    set.insert(norm);
                }
            }
        }
        let sub = root.join(prefix);
        if footnote_core::no_links(&sub).is_ok() && sub.is_dir() {
            for p in ts::candidates(&sub) {
                let joined = format!("{prefix}/{p}");
                if let Ok(norm) = normalize_rel_path(&joined) {
                    set.insert(norm);
                }
            }
            for top in [".env", ".env.example", ".env.sample", ".env.template"] {
                if sub.join(top).exists() {
                    set.insert(format!("{prefix}/{top}"));
                }
            }
        } else if sub.is_file()
            && let Ok(norm) = normalize_rel_path(prefix)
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

fn has_file_extension(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.contains('.') && !name.starts_with('.')
}

fn file_ext(path: &str) -> &str {
    path.rsplit_once('.').map_or("", |(_, ext)| ext)
}

fn is_live_dotenv_file(path: &str) -> bool {
    let lower = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    lower == ".env"
        || (lower.starts_with(".env.")
            && !matches!(
                lower.as_str(),
                ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
            ))
}

fn is_env_template_file(path: &str) -> bool {
    let lower = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    matches!(
        lower.as_str(),
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
    )
}

fn is_config_file(path: &str) -> bool {
    if is_live_dotenv_file(path) {
        return false;
    }
    if is_env_template_file(path) {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "cargo.toml"
            | "package.json"
            | "tsconfig.json"
            | "pyproject.toml"
            | "setup.cfg"
            | "wrangler.toml"
            | "wrangler.jsonc"
            | "dockerfile"
            | "docker-compose.yml"
            | "docker-compose.yaml"
            | "compose.yml"
            | "compose.yaml"
            | "tauri.conf.json"
            | "vite.config.js"
            | "vite.config.ts"
            | "next.config.js"
            | "next.config.mjs"
            | "next.config.ts"
    ) {
        return true;
    }
    if lower.ends_with(".lock") || lower == "package-lock.json" {
        return false;
    }
    let ext = file_ext(&lower);
    if matches!(ext, "toml" | "yaml" | "yml" | "ini" | "cfg") {
        return true;
    }
    if ext == "json"
        && (lower.contains("config")
            || lower.contains("settings")
            || lower.contains("policy")
            || lower.contains("manifest")
            || path.starts_with("config/"))
    {
        return true;
    }
    false
}

fn is_toml_or_json_config(path: &str) -> bool {
    matches!(
        file_ext(path).to_ascii_lowercase().as_str(),
        "toml" | "json" | "yaml" | "yml"
    )
}

fn is_cobol_ext(ext: &str) -> bool {
    matches!(ext, "cbl" | "cob" | "cobol" | "cpy" | "copy")
}

fn is_jcl_ext(ext: &str) -> bool {
    matches!(ext, "jcl" | "proc" | "prc")
}

fn is_analyzable_source(path: &str) -> bool {
    let ext = file_ext(path).to_ascii_lowercase();
    is_cobol_ext(&ext)
        || is_jcl_ext(&ext)
        || matches!(
            ext.as_str(),
            "rs" | "ts"
                | "tsx"
                | "mts"
                | "cts"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "py"
                | "go"
                | "java"
                | "sql"
        )
}

fn scan_env_template(text: &str, path: &str, collector: &mut Collector) {
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        if let Some((key, _)) = trimmed.split_once('=') {
            let key = key.trim();
            if is_valid_env_name(key) {
                collector.add(
                    IoCategory::EnvVars,
                    key,
                    Direction::Input,
                    "env_template",
                    path,
                    idx + 1,
                );
            }
        }
    }
}

fn scan_config_file_refs(text: &str, path: &str, collector: &mut Collector) {
    // Only extract `${ENV_VAR}` placeholders in config files (never secret values!).
    for (idx, line) in text.lines().enumerate() {
        let mut rest = line;
        while let Some(pos) = rest.find("${") {
            let after = &rest[pos + 2..];
            if let Some(end) = after.find('}') {
                let expr = &after[..end];
                let name = expr.split([':', '-', '?']).next().unwrap_or("").trim();
                if is_valid_env_name(name) {
                    collector.add(
                        IoCategory::EnvVars,
                        name,
                        Direction::Input,
                        "config_placeholder",
                        path,
                        idx + 1,
                    );
                }
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
    }
}

fn line_in_ranges(line: usize, ranges: Option<&[(usize, usize)]>) -> bool {
    match ranges {
        None => true,
        Some(rs) => rs.iter().any(|(s, e)| line >= *s && line <= *e),
    }
}

fn analyze_source_file(
    text: &str,
    path: &str,
    ranges: Option<&[(usize, usize)]>,
    collector: &mut Collector,
) {
    analyze_source_file_mode(text, path, ranges, collector, false);
}

fn analyze_source_file_mode(
    text: &str,
    path: &str,
    ranges: Option<&[(usize, usize)]>,
    collector: &mut Collector,
    routes_and_tables_only: bool,
) {
    let ext = file_ext(path).to_ascii_lowercase();
    if is_cobol_ext(&ext) {
        scan_cobol_exec_io(text, path, ranges, collector);
        return;
    }
    if is_jcl_ext(&ext) {
        if !routes_and_tables_only {
            scan_jcl_dd_io(text, path, ranges, collector);
        }
        return;
    }
    let is_sql_file = ext == "sql";
    let is_rust = ext == "rs";
    let is_py = ext == "py";
    let is_js = matches!(
        ext.as_str(),
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
    );
    let is_go = ext == "go";
    let is_java = ext == "java";

    let mut in_block_comment = false;
    let mut in_rust_subcommand_enum = false;
    let mut rust_brace_depth: i32 = 0;
    let mut pending_tauri_command = false;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line =
            strip_comments_lang(raw_line, is_py, is_sql_file, is_rust, &mut in_block_comment);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let in_scope = line_in_ranges(line_no, ranges);

        // Track Rust clap Subcommand enums even across scope boundaries so variants inside scope are caught.
        if is_rust {
            if trimmed.contains("derive(") && trimmed.contains("Subcommand") {
                in_rust_subcommand_enum = true;
                rust_brace_depth = 0;
            } else if in_rust_subcommand_enum {
                let prev_depth = rust_brace_depth;
                rust_brace_depth += count_braces(trimmed);
                if prev_depth == 1
                    && in_scope
                    && let Some(variant) = parse_rust_enum_variant(trimmed)
                {
                    let cli_name = to_kebab_case(variant);
                    collector.add(
                        IoCategory::Routes,
                        &format!("cli:{cli_name}"),
                        Direction::Input,
                        "cli",
                        path,
                        line_no,
                    );
                }
                if prev_depth > 0 && rust_brace_depth <= 0 {
                    in_rust_subcommand_enum = false;
                }
            }

            if trimmed.contains("#[tauri::command") {
                pending_tauri_command = true;
            } else if pending_tauri_command {
                if let Some(fn_name) = parse_rust_fn_name(trimmed) {
                    if in_scope {
                        collector.add(
                            IoCategory::Routes,
                            &format!("tauri:{fn_name}"),
                            Direction::Input,
                            "ipc",
                            path,
                            line_no,
                        );
                    }
                    pending_tauri_command = false;
                } else if !trimmed.starts_with('#') {
                    pending_tauri_command = false;
                }
            }
        }

        if !in_scope {
            continue;
        }

        if is_sql_file {
            extract_sql_tables(trimmed, true, &[], path, line_no, collector);
            continue;
        }

        let lang = LangFlags {
            rust: is_rust,
            js: is_js,
            py: is_py,
            go: is_go,
            java: is_java,
        };
        let literals = all_string_literals_in(trimmed, is_rust);
        if !routes_and_tables_only {
            extract_env_vars(trimmed, lang, path, line_no, collector);
            extract_file_io(trimmed, lang, path, line_no, collector);
            extract_config_refs(trimmed, &literals, path, line_no, collector);
        }
        extract_sql_tables(trimmed, false, &literals, path, line_no, collector);
        extract_routes(trimmed, lang, path, line_no, collector);
    }
}

/// Extracts `DD` datasets (`DSN=` / `DSNAME=`) from JCL sources (#293).
fn scan_jcl_dd_io(
    text: &str,
    path: &str,
    ranges: Option<&[(usize, usize)]>,
    collector: &mut Collector,
) {
    for item in ts::jcl::jcl_dd_datasets(text) {
        if !line_in_ranges(item.line, ranges) {
            continue;
        }
        let dir = match item.disp.as_deref() {
            Some("NEW" | "MOD") => Direction::Output,
            _ => Direction::Input,
        };
        let detail = if item.dd_name.is_empty() {
            "jcl:dd".to_string()
        } else {
            format!("jcl:dd:{}", item.dd_name)
        };
        collector.add(IoCategory::Files, &item.dsn, dir, &detail, path, item.line);
    }
}

/// Extracts `EXEC CICS` files, maps, queues, transids and `EXEC SQL` tables from COBOL sources (#291).
fn scan_cobol_exec_io(
    text: &str,
    path: &str,
    ranges: Option<&[(usize, usize)]>,
    collector: &mut Collector,
) {
    for block in ts::cobol::exec_blocks(text) {
        if let Some(rs) = ranges
            && !rs
                .iter()
                .any(|&(s, e)| block.start_line <= e && block.end_line >= s)
        {
            continue;
        }
        match block.kind {
            ts::cobol::ExecKind::Cics => {
                scan_cobol_cics_io(&block.toks, path, block.start_line, collector)
            }
            ts::cobol::ExecKind::Sql => {
                scan_cobol_sql_io(&block.toks, path, block.start_line, collector)
            }
        }
    }
}

fn cics_arg_value(toks: &[ts::cobol::ExecTok]) -> String {
    if let [only] = toks {
        return only.up.trim().to_string();
    }
    let mut out = String::new();
    for t in toks {
        if t.is_other || out.ends_with("(") || out.ends_with(".") {
            out.push_str(t.up.trim());
        } else {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(t.up.trim());
        }
    }
    out
}

fn scan_cobol_cics_io(
    toks: &[ts::cobol::ExecTok],
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    let Some(first) = toks.first().filter(|t| t.is_word) else {
        return;
    };
    let verb_up = first.up.as_str();
    let detail = format!("cics:{}", verb_up.to_ascii_lowercase());
    let mut k = 1;
    while k + 2 < toks.len() {
        if toks[k].is_word
            && matches!(
                toks[k].up.as_str(),
                "FILE" | "DATASET" | "MAP" | "QUEUE" | "TRANSID"
            )
            && toks[k + 1].is_other
            && toks[k + 1].raw == "("
        {
            let mut depth = 1usize;
            let mut close = None;
            for (m, t) in toks.iter().enumerate().skip(k + 2) {
                if t.is_other {
                    if t.raw == "(" {
                        depth += 1;
                    } else if t.raw == ")" {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(m);
                            break;
                        }
                    }
                }
            }
            if let Some(end_idx) = close {
                let val = cics_arg_value(&toks[k + 2..end_idx]);
                if !val.is_empty() {
                    match toks[k].up.as_str() {
                        "FILE" | "DATASET" => {
                            let dir = match verb_up {
                                "READ" | "READNEXT" | "READPREV" | "STARTBR" | "ENDBR"
                                | "RESETBR" => Direction::Input,
                                "WRITE" | "REWRITE" | "DELETE" | "UNLOCK" => Direction::Output,
                                _ => Direction::Both,
                            };
                            collector.add(IoCategory::Files, &val, dir, &detail, path, line_no);
                        }
                        "MAP" => {
                            let dir = match verb_up {
                                "RECEIVE" => Direction::Input,
                                "SEND" => Direction::Output,
                                _ => Direction::Both,
                            };
                            collector.add(
                                IoCategory::Routes,
                                &format!("cics:map:{val}"),
                                dir,
                                &detail,
                                path,
                                line_no,
                            );
                        }
                        "QUEUE" => {
                            let dir = match verb_up {
                                "READQ" => Direction::Input,
                                "WRITEQ" | "DELETEQ" => Direction::Output,
                                _ => Direction::Both,
                            };
                            collector.add(
                                IoCategory::Routes,
                                &format!("cics:queue:{val}"),
                                dir,
                                &detail,
                                path,
                                line_no,
                            );
                        }
                        "TRANSID" => {
                            let dir = match verb_up {
                                "START" | "RETURN" => Direction::Output,
                                _ => Direction::Both,
                            };
                            collector.add(
                                IoCategory::Routes,
                                &format!("cics:transid:{val}"),
                                dir,
                                &detail,
                                path,
                                line_no,
                            );
                        }
                        _ => {}
                    }
                }
                k = end_idx + 1;
                continue;
            }
        }
        k += 1;
    }
}

#[derive(PartialEq, Eq)]
enum CobolSqlTok {
    Ident(String),
    Host,
    Comma,
    Paren(char),
}

fn clean_cobol_sql_table(tok: &CobolSqlTok) -> Option<String> {
    let CobolSqlTok::Ident(raw) = tok else {
        return None;
    };
    let ident = clean_sql_ident(raw)?.to_ascii_uppercase();
    if matches!(
        ident.as_str(),
        "OF" | "CURRENT"
            | "CURSOR"
            | "FOR"
            | "HOLD"
            | "WITH"
            | "SENSITIVE"
            | "INSENSITIVE"
            | "SCROLL"
            | "ASC"
            | "DESC"
            | "FROM"
            | "WHERE"
            | "INTO"
            | "ONLY"
            | "FETCH"
            | "FIRST"
            | "NEXT"
            | "ROW"
            | "ROWS"
            | "RETURNING"
            | "USING"
            | "DESCRIPTOR"
            | "WAIT"
            | "NOWAIT"
            | "ISOLATION"
            | "SKIP"
            | "LOCKED"
            | "DEFAULT"
            | "LOCAL"
            | "SESSION"
    ) {
        return None;
    }
    Some(ident)
}

fn scan_cobol_sql_io(
    toks: &[ts::cobol::ExecTok],
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    if toks.first().is_some_and(|t| t.is_word && t.up == "INCLUDE") {
        return;
    }
    let mut sql: Vec<CobolSqlTok> = Vec::new();
    let mut idx = 0;
    while idx < toks.len() {
        let t = &toks[idx];
        if t.is_other && t.raw == ":" {
            if toks.get(idx + 1).is_some_and(|n| n.is_word) {
                sql.push(CobolSqlTok::Host);
                idx += 2;
                continue;
            }
        } else if t.is_word {
            let mut name = t.up.clone();
            while toks
                .get(idx + 1)
                .is_some_and(|d| d.is_other && d.raw == ".")
                && let Some(sub) = toks.get(idx + 2).filter(|s| s.is_word)
            {
                name.push('.');
                name.push_str(&sub.up);
                idx += 2;
            }
            sql.push(CobolSqlTok::Ident(name));
        } else if t.is_other {
            match t.raw.as_str() {
                "," => sql.push(CobolSqlTok::Comma),
                "(" => sql.push(CobolSqlTok::Paren('(')),
                ")" => sql.push(CobolSqlTok::Paren(')')),
                _ => {}
            }
        }
        idx += 1;
    }

    let up_at = |i: usize| -> &str {
        match sql.get(i) {
            Some(CobolSqlTok::Ident(s)) => s.as_str(),
            _ => "",
        }
    };
    let mut i = 0;
    while i < sql.len() {
        match up_at(i) {
            "INSERT" | "MERGE" => {
                let detail = if up_at(i) == "MERGE" {
                    "sql:merge"
                } else {
                    "sql:insert"
                };
                if up_at(i + 1) == "INTO"
                    && let Some(tbl) = sql.get(i + 2).and_then(clean_cobol_sql_table)
                {
                    collector.add(
                        IoCategory::Tables,
                        &tbl,
                        Direction::Output,
                        detail,
                        path,
                        line_no,
                    );
                    i += 3;
                    continue;
                }
            }
            "UPDATE" => {
                if up_at(i.saturating_sub(1)) != "ON"
                    && let Some(tbl) = sql.get(i + 1).and_then(clean_cobol_sql_table)
                {
                    collector.add(
                        IoCategory::Tables,
                        &tbl,
                        Direction::Output,
                        "sql:update",
                        path,
                        line_no,
                    );
                    i += 2;
                    continue;
                }
            }
            "DELETE" => {
                let next = if up_at(i + 1) == "FROM" { i + 2 } else { i + 1 };
                if let Some(tbl) = sql.get(next).and_then(clean_cobol_sql_table) {
                    collector.add(
                        IoCategory::Tables,
                        &tbl,
                        Direction::Output,
                        "sql:delete",
                        path,
                        line_no,
                    );
                    i = next + 1;
                    continue;
                }
            }
            "FROM" => {
                let mut j = i + 1;
                while let Some(tbl) = sql.get(j).and_then(clean_cobol_sql_table) {
                    collector.add(
                        IoCategory::Tables,
                        &tbl,
                        Direction::Input,
                        "sql:select",
                        path,
                        line_no,
                    );
                    j += 1;
                    if up_at(j) == "AS" {
                        j += 2;
                    } else if sql.get(j).and_then(clean_cobol_sql_table).is_some() {
                        j += 1;
                    }
                    if sql.get(j) == Some(&CobolSqlTok::Comma) {
                        j += 1;
                    } else {
                        break;
                    }
                }
                i = j.max(i + 1);
                continue;
            }
            "JOIN" => {
                if let Some(tbl) = sql.get(i + 1).and_then(clean_cobol_sql_table) {
                    collector.add(
                        IoCategory::Tables,
                        &tbl,
                        Direction::Input,
                        "sql:select",
                        path,
                        line_no,
                    );
                    i += 2;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
}

/// Strips comments from one line, tracking `/* ... */` state across lines.
///
/// Fast path: outside a block comment, a line with no comment opener (`#` for Python, `/*` plus `--`
/// for SQL or `//` for the C family) comes back unchanged and borrowed, with no allocation. The opener
/// check ignores quotes, so a quoted opener only sends the line down the exact scan below.
fn rust_char_literal_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'\'') {
        return None;
    }
    if bytes.get(start + 1) == Some(&b'\\') {
        let mut i = start + 2;
        let limit = (start + 16).min(bytes.len());
        while i < limit {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            if bytes[i] == b'\n' {
                return None;
            }
            i += 1;
        }
        return None;
    }
    let ch = s.get(start + 1..)?.chars().next()?;
    if ch == '\'' || ch == '\\' || ch == '\n' {
        return None;
    }
    let after = start + 1 + ch.len_utf8();
    (bytes.get(after) == Some(&b'\'')).then_some(after + 1)
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by strip_comments unit tests")
)]
fn strip_comments<'a>(
    line: &'a str,
    is_py: bool,
    is_sql: bool,
    in_block: &mut bool,
) -> Cow<'a, str> {
    strip_comments_lang(line, is_py, is_sql, false, in_block)
}

fn strip_comments_lang<'a>(
    line: &'a str,
    is_py: bool,
    is_sql: bool,
    is_rust: bool,
    in_block: &mut bool,
) -> Cow<'a, str> {
    if !*in_block {
        let bytes = line.as_bytes();
        let has_opener = if is_py {
            bytes.contains(&b'#')
        } else {
            line.contains("/*") || line.contains(if is_sql { "--" } else { "//" })
        };
        if !has_opener {
            return Cow::Borrowed(line);
        }
    }
    Cow::Owned(strip_comments_scan_lang(
        line, is_py, is_sql, is_rust, in_block,
    ))
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by strip_comments unit tests")
)]
fn strip_comments_scan(line: &str, is_py: bool, is_sql: bool, in_block: &mut bool) -> String {
    strip_comments_scan_lang(line, is_py, is_sql, false, in_block)
}

fn strip_comments_scan_lang(
    line: &str,
    is_py: bool,
    is_sql: bool,
    is_rust: bool,
    in_block: &mut bool,
) -> String {
    if is_py {
        let mut out = String::with_capacity(line.len());
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for ch in line.chars() {
            if let Some(q) = quote {
                out.push(ch);
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
            } else if ch == '#' {
                break;
            } else {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                }
                out.push(ch);
            }
        }
        return out;
    }

    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    while i < bytes.len() {
        if *in_block {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            let b = bytes[i];
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            if let Some(ch) = line[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        if is_sql && i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            break;
        }
        if !is_sql && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'"'
            || bytes[i] == b'`'
            || (bytes[i] == b'\'' && (!is_rust || rust_char_literal_end(line, i).is_some()))
        {
            quote = Some(bytes[i]);
        }
        if let Some(ch) = line[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn count_braces(line: &str) -> i32 {
    let mut delta = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut iter = line.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
        } else {
            match ch {
                '"' => quote = Some('"'),
                '\'' => {
                    if let Some(end) = rust_char_literal_end(line, idx) {
                        while let Some(&(next_idx, _)) = iter.peek() {
                            if next_idx < end {
                                iter.next();
                            } else {
                                break;
                            }
                        }
                    }
                }
                '{' => delta += 1,
                '}' => delta -= 1,
                _ => {}
            }
        }
    }
    delta
}

fn parse_rust_enum_variant(trimmed: &str) -> Option<&str> {
    if trimmed.starts_with('#') || trimmed.starts_with('}') || trimmed.starts_with("pub ") {
        return None;
    }
    let ident_end = trimmed
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(trimmed.len());
    let ident = &trimmed[..ident_end];
    if ident.is_empty() || !ident.chars().next()?.is_ascii_uppercase() {
        return None;
    }
    let after = trimmed[ident_end..].trim_start();
    if after.is_empty()
        || after.starts_with('{')
        || after.starts_with('(')
        || after.starts_with(',')
    {
        Some(ident)
    } else {
        None
    }
}

fn parse_rust_fn_name(trimmed: &str) -> Option<&str> {
    let pos = trimmed.find("fn ")?;
    let rest = &trimmed[pos + 3..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    (!name.is_empty()).then_some(name)
}

fn to_kebab_case(pascal: &str) -> String {
    let mut out = String::with_capacity(pascal.len() + 4);
    for (i, ch) in pascal.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Extract the first quoted string literal immediately following `prefix` (skipping spaces/whitespace).
fn find_call_string_args<'a>(line: &'a str, needle: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        if let Some(s) = first_string_literal(after) {
            out.push(s);
        }
        rest = after;
    }
    out
}

fn first_string_literal(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    // Allow optional Rust raw string `r"..."` or Python `f"..."`/`r"..."`/`b"..."`
    let trimmed = trimmed
        .strip_prefix("r\"")
        .map(|r| (b'"', r))
        .or_else(|| trimmed.strip_prefix('"').map(|r| (b'"', r)))
        .or_else(|| trimmed.strip_prefix('\'').map(|r| (b'\'', r)))
        .or_else(|| trimmed.strip_prefix('`').map(|r| (b'`', r)));
    let (quote, rest) = trimmed?;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return Some(&rest[..i]);
        }
        i += 1;
    }
    None
}

fn all_string_literals_in(s: &str, is_rust: bool) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let q = bytes[i];
        if is_rust && q == b'\'' {
            if let Some(end) = rust_char_literal_end(s, i) {
                i = end;
            } else {
                i += 1;
            }
            continue;
        }
        if q == b'"' || q == b'\'' || q == b'`' {
            let start = i + 1;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    out.push(&s[start..i]);
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

fn is_valid_env_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 {
        return false;
    }
    if !(bytes[0].is_ascii_uppercase() || bytes[0] == b'_') {
        return false;
    }
    let has_letter = bytes.iter().any(u8::is_ascii_uppercase);
    has_letter
        && bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

#[derive(Clone, Copy)]
struct LangFlags {
    rust: bool,
    js: bool,
    py: bool,
    go: bool,
    java: bool,
}

#[expect(
    clippy::expect_used,
    reason = "static Aho-Corasick patterns are infallible"
)]
fn extract_env_vars(
    line: &str,
    lang: LangFlags,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    let LangFlags {
        rust: is_rust,
        js: is_js,
        py: is_py,
        go: is_go,
        java: is_java,
    } = lang;
    // One pass over the line rules out every env marker below (all languages) for most lines.
    static ENV_MARKERS: OnceLock<AhoCorasick> = OnceLock::new();
    let has_marker = ENV_MARKERS
        .get_or_init(|| {
            AhoCorasick::new([
                "env::var(",
                "env::var_os(",
                "option_env!(",
                "env!(",
                "dotenvy::var(",
                "dotenv::var(",
                "env::set_var(",
                ".env(",
                "process.env.",
                "import.meta.env.",
                "Bun.env.",
                "process.env[",
                "Deno.env.get(",
                "Deno.env.set(",
                "os.getenv(",
                "os.environ.get(",
                "environ.get(",
                "os.environ[",
                "environ[",
                "os.putenv(",
                "os.Getenv(",
                "os.LookupEnv(",
                "os.Setenv(",
                "System.getenv(",
            ])
            .expect("static env marker patterns")
        })
        .is_match(line);
    if !has_marker {
        return;
    }
    if is_rust {
        for pat in [
            "env::var(",
            "env::var_os(",
            "option_env!(",
            "env!(",
            "dotenvy::var(",
            "dotenv::var(",
        ] {
            for val in find_call_string_args(line, pat) {
                if is_valid_env_name(val) {
                    collector.add(
                        IoCategory::EnvVars,
                        val,
                        Direction::Input,
                        "env",
                        path,
                        line_no,
                    );
                }
            }
        }
        for pat in ["env::set_var(", ".env("] {
            for val in find_call_string_args(line, pat) {
                if is_valid_env_name(val) {
                    collector.add(
                        IoCategory::EnvVars,
                        val,
                        Direction::Output,
                        "env",
                        path,
                        line_no,
                    );
                }
            }
        }
    }

    if is_js {
        for prefix in ["process.env.", "import.meta.env.", "Bun.env."] {
            let mut rest = line;
            while let Some(pos) = rest.find(prefix) {
                let after = &rest[pos + prefix.len()..];
                let end = after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(after.len());
                let name = &after[..end];
                if is_valid_env_name(name) {
                    let after_name = after[end..].trim_start();
                    let dir = if after_name.starts_with('=') && !after_name.starts_with("==") {
                        Direction::Output
                    } else {
                        Direction::Input
                    };
                    collector.add(IoCategory::EnvVars, name, dir, "env", path, line_no);
                }
                rest = &after[end..];
            }
        }
        for pat in ["process.env[", "Deno.env.get("] {
            for val in find_call_string_args(line, pat) {
                if is_valid_env_name(val) {
                    collector.add(
                        IoCategory::EnvVars,
                        val,
                        Direction::Input,
                        "env",
                        path,
                        line_no,
                    );
                }
            }
        }
        for val in find_call_string_args(line, "Deno.env.set(") {
            if is_valid_env_name(val) {
                collector.add(
                    IoCategory::EnvVars,
                    val,
                    Direction::Output,
                    "env",
                    path,
                    line_no,
                );
            }
        }
    }

    if is_py {
        for pat in ["os.getenv(", "os.environ.get(", "environ.get("] {
            let mut rest = line;
            let mut offset = 0usize;
            while let Some(pos) = rest.find(pat) {
                let abs_pos = offset + pos;
                let prev_ok = pat != "environ.get("
                    || abs_pos == 0
                    || (!line.as_bytes()[abs_pos - 1].is_ascii_alphanumeric()
                        && line.as_bytes()[abs_pos - 1] != b'_'
                        && line.as_bytes()[abs_pos - 1] != b'.');
                let after = &rest[pos + pat.len()..];
                if prev_ok {
                    let window = &after[..after.floor_char_boundary(after.len().min(256))];
                    if let Some(val) = first_string_literal(window)
                        && is_valid_env_name(val)
                    {
                        collector.add(
                            IoCategory::EnvVars,
                            val,
                            Direction::Input,
                            "env",
                            path,
                            line_no,
                        );
                    }
                }
                offset += pos + pat.len();
                rest = after;
            }
        }
        for pat in ["os.environ[", "environ["] {
            let mut rest = line;
            let mut offset = 0usize;
            while let Some(pos) = rest.find(pat) {
                let abs_pos = offset + pos;
                let prev_ok = pat != "environ["
                    || abs_pos == 0
                    || (!line.as_bytes()[abs_pos - 1].is_ascii_alphanumeric()
                        && line.as_bytes()[abs_pos - 1] != b'_'
                        && line.as_bytes()[abs_pos - 1] != b'.');
                let after = &rest[pos + pat.len()..];
                let window = &after[..after.floor_char_boundary(after.len().min(256))];
                if prev_ok
                    && let Some(val) = first_string_literal(window)
                    && is_valid_env_name(val)
                {
                    let dir = if window
                        .find(']')
                        .map(|i| window[i + 1..].trim_start())
                        .is_some_and(|s| s.starts_with('=') && !s.starts_with("=="))
                    {
                        Direction::Output
                    } else {
                        Direction::Input
                    };
                    collector.add(IoCategory::EnvVars, val, dir, "env", path, line_no);
                }
                offset += pos + pat.len();
                rest = after;
            }
        }
        for val in find_call_string_args(line, "os.putenv(") {
            if is_valid_env_name(val) {
                collector.add(
                    IoCategory::EnvVars,
                    val,
                    Direction::Output,
                    "env",
                    path,
                    line_no,
                );
            }
        }
    }

    if is_go {
        for pat in ["os.Getenv(", "os.LookupEnv("] {
            for val in find_call_string_args(line, pat) {
                if is_valid_env_name(val) {
                    collector.add(
                        IoCategory::EnvVars,
                        val,
                        Direction::Input,
                        "env",
                        path,
                        line_no,
                    );
                }
            }
        }
        for val in find_call_string_args(line, "os.Setenv(") {
            if is_valid_env_name(val) {
                collector.add(
                    IoCategory::EnvVars,
                    val,
                    Direction::Output,
                    "env",
                    path,
                    line_no,
                );
            }
        }
    }

    if is_java {
        for val in find_call_string_args(line, "System.getenv(") {
            if is_valid_env_name(val) {
                collector.add(
                    IoCategory::EnvVars,
                    val,
                    Direction::Input,
                    "env",
                    path,
                    line_no,
                );
            }
        }
    }
}

fn looks_like_file_literal(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty()
        || t.len() > 160
        || t.starts_with("http://")
        || t.starts_with("https://")
        || t.contains('\n')
        || t.contains('\r')
        || t.contains('{')
        || t.contains('}')
        || t.contains(' ')
        || t == "."
        || t == ".."
    {
        return false;
    }
    // Must contain a path separator or file extension.
    t.contains('/') || t.contains('\\') || (t.contains('.') && t.len() >= 3)
}

fn check_file_calls(
    line: &str,
    patterns: &[&str],
    dir: Direction,
    detail: &str,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    for pat in patterns {
        if !line.contains(pat) {
            continue;
        }
        let direct = find_call_string_args(line, pat);
        let mut emitted = false;
        for lit in direct {
            if looks_like_file_literal(lit) {
                collector.add(IoCategory::Files, lit, dir, detail, path, line_no);
                emitted = true;
            }
        }
        // Handle joined paths like `fs::read_to_string(dir.join("data/report.csv"))`.
        if !emitted && line.contains(".join(") {
            for lit in find_call_string_args(line, ".join(") {
                if looks_like_file_literal(lit) {
                    collector.add(IoCategory::Files, lit, dir, detail, path, line_no);
                }
            }
        }
    }
}

#[expect(
    clippy::expect_used,
    reason = "static Aho-Corasick patterns are infallible"
)]
fn extract_file_io(
    line: &str,
    lang: LangFlags,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    let LangFlags {
        rust: is_rust,
        js: is_js,
        py: is_py,
        go: is_go,
        java: is_java,
    } = lang;
    // One pass over the line rules out every file call marker below (all languages) for most lines.
    static FILE_MARKERS: OnceLock<AhoCorasick> = OnceLock::new();
    let has_marker = FILE_MARKERS
        .get_or_init(|| {
            AhoCorasick::new([
                "fs::read_to_string(",
                "fs::read(",
                "File::open(",
                "include_str!(",
                "include_bytes!(",
                "fs::write(",
                "File::create(",
                "fs::append(",
                "fs::remove_file(",
                "readFileSync(",
                "readFile(",
                "createReadStream(",
                "Bun.file(",
                "writeFileSync(",
                "writeFile(",
                "appendFileSync(",
                "appendFile(",
                "createWriteStream(",
                "open(",
                "read_text(",
                "read_bytes(",
                "write_text(",
                "write_bytes(",
                "os.ReadFile(",
                "os.Open(",
                "ioutil.ReadFile(",
                "os.WriteFile(",
                "os.Create(",
                "ioutil.WriteFile(",
                "Files.readString(",
                "Files.readAllBytes(",
                "FileInputStream(",
                "FileReader(",
                "Files.writeString(",
                "Files.write(",
                "FileOutputStream(",
                "FileWriter(",
            ])
            .expect("static file marker patterns")
        })
        .is_match(line);
    if !has_marker {
        return;
    }
    if is_rust {
        check_file_calls(
            line,
            &[
                "fs::read_to_string(",
                "fs::read(",
                "File::open(",
                "include_str!(",
                "include_bytes!(",
            ],
            Direction::Input,
            "read",
            path,
            line_no,
            collector,
        );
        check_file_calls(
            line,
            &[
                "fs::write(",
                "File::create(",
                "fs::append(",
                "fs::remove_file(",
            ],
            Direction::Output,
            "write",
            path,
            line_no,
            collector,
        );
    }

    if is_js {
        check_file_calls(
            line,
            &[
                "readFileSync(",
                "readFile(",
                "createReadStream(",
                "Bun.file(",
            ],
            Direction::Input,
            "read",
            path,
            line_no,
            collector,
        );
        check_file_calls(
            line,
            &[
                "writeFileSync(",
                "writeFile(",
                "appendFileSync(",
                "appendFile(",
                "createWriteStream(",
            ],
            Direction::Output,
            "write",
            path,
            line_no,
            collector,
        );
    }

    if is_py {
        // `open("file.csv", "w")` vs `open("file.csv", "r")`
        if line.contains("open(") {
            let mut rest = line;
            while let Some(pos) = rest.find("open(") {
                let prev_ok = pos == 0
                    || (!rest.as_bytes()[pos - 1].is_ascii_alphanumeric()
                        && rest.as_bytes()[pos - 1] != b'_');
                let after = &rest[pos + 5..];
                let window = &after[..after.floor_char_boundary(after.len().min(256))];
                let call_args = window.find(')').map_or(window, |end| &window[..end]);
                if prev_ok
                    && let Some(lit) = first_string_literal(call_args)
                    && looks_like_file_literal(lit)
                {
                    let is_write = all_string_literals_in(call_args, false)
                        .into_iter()
                        .skip(1)
                        .any(|lit| {
                            !lit.is_empty()
                                && lit.len() <= 4
                                && lit.bytes().all(|b| {
                                    matches!(b, b'r' | b'w' | b'a' | b'x' | b'b' | b't' | b'+')
                                })
                                && lit.bytes().any(|b| matches!(b, b'w' | b'a' | b'x' | b'+'))
                        });
                    let (dir, det) = if is_write {
                        (Direction::Output, "write")
                    } else {
                        (Direction::Input, "read")
                    };
                    collector.add(IoCategory::Files, lit, dir, det, path, line_no);
                }
                rest = after;
            }
        }
        if line.contains("read_text(") || line.contains("read_bytes(") {
            for lit in find_call_string_args(line, "Path(") {
                if looks_like_file_literal(lit) {
                    collector.add(
                        IoCategory::Files,
                        lit,
                        Direction::Input,
                        "read",
                        path,
                        line_no,
                    );
                }
            }
        }
        if line.contains("write_text(") || line.contains("write_bytes(") {
            for lit in find_call_string_args(line, "Path(") {
                if looks_like_file_literal(lit) {
                    collector.add(
                        IoCategory::Files,
                        lit,
                        Direction::Output,
                        "write",
                        path,
                        line_no,
                    );
                }
            }
        }
    }

    if is_go {
        check_file_calls(
            line,
            &["os.ReadFile(", "os.Open(", "ioutil.ReadFile("],
            Direction::Input,
            "read",
            path,
            line_no,
            collector,
        );
        check_file_calls(
            line,
            &["os.WriteFile(", "os.Create(", "ioutil.WriteFile("],
            Direction::Output,
            "write",
            path,
            line_no,
            collector,
        );
    }

    if is_java {
        check_file_calls(
            line,
            &[
                "Files.readString(",
                "Files.readAllBytes(",
                "FileInputStream(",
                "FileReader(",
            ],
            Direction::Input,
            "read",
            path,
            line_no,
            collector,
        );
        check_file_calls(
            line,
            &[
                "Files.writeString(",
                "Files.write(",
                "FileOutputStream(",
                "FileWriter(",
            ],
            Direction::Output,
            "write",
            path,
            line_no,
            collector,
        );
    }
}

fn is_valid_config_key(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 2 || t.len() > 80 {
        return false;
    }
    t.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && t.chars().any(|c| c.is_ascii_alphabetic())
}

/// Config key reads (input) and writes (output): call prefixes whose first string argument is a key.
const CONFIG_READ_CALLS: [&str; 11] = [
    "config.get(",
    "settings.get(",
    "get_config(",
    "read_config(",
    "viper.Get(",
    "viper.GetString(",
    "viper.GetInt(",
    "viper.GetBool(",
    "product_settings(",
    "config[",
    "settings[",
];
const CONFIG_WRITE_CALLS: [&str; 4] = ["config.set(", "settings.set(", "set_config(", "viper.Set("];

fn extract_config_refs(
    line: &str,
    literals: &[&str],
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    // One pass over the line rules out the 15 call prefixes below, which almost no line contains.
    static CONFIG_CALLS: OnceLock<AhoCorasick> = OnceLock::new();
    #[expect(
        clippy::expect_used,
        reason = "static Aho-Corasick patterns are infallible"
    )]
    let has_call = CONFIG_CALLS
        .get_or_init(|| {
            AhoCorasick::new(CONFIG_READ_CALLS.iter().chain(&CONFIG_WRITE_CALLS))
                .expect("static config call patterns")
        })
        .is_match(line);
    if has_call {
        for (pats, dir) in [
            (&CONFIG_READ_CALLS[..], Direction::Input),
            (&CONFIG_WRITE_CALLS[..], Direction::Output),
        ] {
            for pat in pats {
                for key in find_call_string_args(line, pat) {
                    if is_valid_config_key(key) {
                        collector.add(IoCategory::Config, key, dir, "config_key", path, line_no);
                    }
                }
            }
        }
    }
    // Explicit config filenames referenced in code literals.
    for &lit in literals {
        if looks_like_file_literal(lit) && is_config_file(lit) {
            let dir = if line.contains("write") || line.contains("create") || line.contains("save")
            {
                Direction::Output
            } else {
                Direction::Input
            };
            collector.add(IoCategory::Config, lit, dir, "config_file", path, line_no);
        }
    }
}

#[expect(
    clippy::expect_used,
    reason = "static Aho-Corasick patterns are infallible"
)]
fn looks_like_sql_context(text: &str) -> bool {
    static SQL_KEYWORDS: OnceLock<AhoCorasick> = OnceLock::new();
    SQL_KEYWORDS
        .get_or_init(|| {
            AhoCorasick::builder()
                .ascii_case_insensitive(true)
                .build([
                    "SELECT ",
                    "INSERT ",
                    "UPDATE ",
                    "DELETE ",
                    "REPLACE ",
                    "CREATE TABLE",
                    "CREATE TEMP TABLE",
                    "CREATE TEMPORARY TABLE",
                    "CREATE VIEW",
                    "CREATE TEMP VIEW",
                    "CREATE TEMPORARY VIEW",
                    "ALTER TABLE",
                    "DROP TABLE",
                    "DROP VIEW",
                ])
                .expect("static SQL keyword patterns")
        })
        .is_match(text)
}

fn clean_sql_ident(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '[' | ']' | '(' | ')' | ',' | ';'));
    if trimmed.len() < 2 || trimmed.len() > 64 {
        return None;
    }
    let first = trimmed.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "select"
            | "from"
            | "where"
            | "join"
            | "inner"
            | "left"
            | "right"
            | "outer"
            | "cross"
            | "natural"
            | "into"
            | "values"
            | "set"
            | "update"
            | "delete"
            | "insert"
            | "replace"
            | "create"
            | "table"
            | "view"
            | "index"
            | "trigger"
            | "if"
            | "not"
            | "exists"
            | "temp"
            | "temporary"
            | "or"
            | "and"
            | "as"
            | "on"
            | "by"
            | "order"
            | "group"
            | "limit"
            | "offset"
            | "null"
            | "true"
            | "false"
            | "case"
            | "when"
            | "then"
            | "else"
            | "end"
            | "distinct"
            | "all"
            | "union"
            | "except"
            | "intersect"
            | "with"
            | "dual"
            | "json_each"
            | "sqlite_master"
            | "sqlite_schema"
            | "information_schema"
    ) {
        return None;
    }
    Some(trimmed.to_string())
}

fn scan_sql_fragment(fragment: &str, path: &str, line_no: usize, collector: &mut Collector) {
    let mut tokens: Vec<&str> = Vec::new();
    for part in fragment.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ';')) {
        let mut rest = part;
        while let Some(comma) = rest.find(',') {
            if comma > 0 {
                tokens.push(&rest[..comma]);
            }
            tokens.push(",");
            rest = &rest[comma + 1..];
        }
        if !rest.is_empty() {
            tokens.push(rest);
        }
    }
    let tok_eq = |idx: usize, kw: &str| -> bool {
        tokens.get(idx).is_some_and(|s| s.eq_ignore_ascii_case(kw))
    };
    let tok_is_any = |idx: usize, kws: &[&str]| -> bool {
        tokens
            .get(idx)
            .is_some_and(|s| kws.iter().any(|kw| s.eq_ignore_ascii_case(kw)))
    };
    let mut i = 0;
    while i < tokens.len() {
        let Some(cur) = tokens.get(i) else {
            break;
        };
        if cur.eq_ignore_ascii_case("CREATE") {
            let mut j = i + 1;
            if tok_is_any(j, &["TEMP", "TEMPORARY", "VIRTUAL"]) {
                j += 1;
            }
            let is_view = tok_eq(j, "VIEW");
            if is_view || tok_eq(j, "TABLE") {
                let mut k = j + 1;
                if tok_eq(k, "IF") && tok_eq(k + 1, "NOT") && tok_eq(k + 2, "EXISTS") {
                    k += 3;
                }
                if let Some(tok) = tokens.get(k)
                    && let Some(ident) = clean_sql_ident(tok)
                {
                    let detail = if is_view { "view" } else { "table" };
                    collector.add(
                        IoCategory::Tables,
                        &ident,
                        Direction::Output,
                        detail,
                        path,
                        line_no,
                    );
                }
                i = k + 1;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("ALTER") {
            if tok_eq(i + 1, "TABLE")
                && let Some(tok) = tokens.get(i + 2)
                && let Some(ident) = clean_sql_ident(tok)
            {
                collector.add(
                    IoCategory::Tables,
                    &ident,
                    Direction::Output,
                    "table",
                    path,
                    line_no,
                );
                i += 3;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("DROP") {
            let is_view = tok_eq(i + 1, "VIEW");
            if is_view || tok_eq(i + 1, "TABLE") {
                let mut k = i + 2;
                if tok_eq(k, "IF") && tok_eq(k + 1, "EXISTS") {
                    k += 2;
                }
                if let Some(tok) = tokens.get(k)
                    && let Some(ident) = clean_sql_ident(tok)
                {
                    let detail = if is_view { "view" } else { "table" };
                    collector.add(
                        IoCategory::Tables,
                        &ident,
                        Direction::Output,
                        detail,
                        path,
                        line_no,
                    );
                }
                i = k + 1;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("INSERT") || cur.eq_ignore_ascii_case("REPLACE") {
            let mut k = i + 1;
            if tok_eq(k, "OR") && k + 2 < tokens.len() {
                k += 2;
            }
            if tok_eq(k, "INTO")
                && let Some(tok) = tokens.get(k + 1)
                && let Some(ident) = clean_sql_ident(tok)
            {
                collector.add(
                    IoCategory::Tables,
                    &ident,
                    Direction::Output,
                    "table",
                    path,
                    line_no,
                );
                i = k + 2;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("UPDATE") {
            if (i > 0 && tok_eq(i - 1, "ON")) || tok_eq(i + 1, "OF") {
                i += 1;
                continue;
            }
            let mut k = i + 1;
            if tok_eq(k, "OR") && k + 2 < tokens.len() {
                k += 2;
            }
            if let Some(tok) = tokens.get(k)
                && let Some(ident) = clean_sql_ident(tok)
            {
                collector.add(
                    IoCategory::Tables,
                    &ident,
                    Direction::Output,
                    "table",
                    path,
                    line_no,
                );
                i = k + 1;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("DELETE") {
            if tok_eq(i + 1, "FROM")
                && let Some(tok) = tokens.get(i + 2)
                && let Some(ident) = clean_sql_ident(tok)
            {
                collector.add(
                    IoCategory::Tables,
                    &ident,
                    Direction::Output,
                    "table",
                    path,
                    line_no,
                );
                i += 3;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("FROM") {
            let mut k = i + 1;
            while let Some(tok) = tokens.get(k) {
                let Some(ident) = clean_sql_ident(tok) else {
                    break;
                };
                collector.add(
                    IoCategory::Tables,
                    &ident,
                    Direction::Input,
                    "table",
                    path,
                    line_no,
                );
                if tokens.get(k + 1).copied() == Some(",") {
                    k += 2;
                    continue;
                }
                // Skip optional alias (`FROM users u, orders o` or `FROM users AS u, orders o`).
                if tok_eq(k + 1, "AS") && tokens.get(k + 3).copied() == Some(",") {
                    k += 4;
                    continue;
                }
                if tokens.get(k + 2).copied() == Some(",")
                    && !tok_is_any(
                        k + 1,
                        &[
                            "WHERE",
                            "JOIN",
                            "INNER",
                            "LEFT",
                            "RIGHT",
                            "OUTER",
                            "CROSS",
                            "NATURAL",
                            "GROUP",
                            "ORDER",
                            "HAVING",
                            "LIMIT",
                            "OFFSET",
                            "UNION",
                            "EXCEPT",
                            "INTERSECT",
                            "ON",
                            "SET",
                            "VALUES",
                        ],
                    )
                {
                    k += 3;
                    continue;
                }
                k += 1;
                break;
            }
            i = k;
            continue;
        } else if cur.eq_ignore_ascii_case("JOIN")
            && let Some(tok) = tokens.get(i + 1)
            && let Some(ident) = clean_sql_ident(tok)
        {
            collector.add(
                IoCategory::Tables,
                &ident,
                Direction::Input,
                "table",
                path,
                line_no,
            );
            i += 2;
            continue;
        }
        i += 1;
    }
}

fn extract_sql_tables(
    line: &str,
    is_sql_file: bool,
    literals: &[&str],
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    if is_sql_file {
        scan_sql_fragment(line, path, line_no, collector);
        return;
    }
    if !literals.is_empty() {
        for &lit in literals {
            if looks_like_sql_context(lit) {
                scan_sql_fragment(lit, path, line_no, collector);
            }
        }
    } else if looks_like_sql_context(line) {
        // Handles multiline raw SQL string bodies inside Rust/Python/JS files.
        scan_sql_fragment(line, path, line_no, collector);
    }
}

fn looks_like_route_path(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.len() > 160 || t.contains(char::is_whitespace) {
        return false;
    }
    t.starts_with('/')
}

fn looks_like_route_or_url(s: &str, dir: Direction) -> bool {
    if looks_like_route_path(s) {
        return true;
    }
    let t = s.trim();
    dir == Direction::Output
        && !t.is_empty()
        && t.len() <= 160
        && !t.contains(char::is_whitespace)
        && (t.starts_with("http://") || t.starts_with("https://"))
}

fn record_http_route(
    method: Option<&str>,
    route_path: &str,
    dir: Direction,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    if !looks_like_route_or_url(route_path, dir) {
        return;
    }
    let (name, detail) = match method {
        Some(m) => (format!("{m} {route_path}"), format!("http:{m}")),
        None => (route_path.to_string(), "http".to_string()),
    };
    collector.add(IoCategory::Routes, &name, dir, &detail, path, line_no);
}

#[expect(
    clippy::expect_used,
    reason = "static Aho-Corasick patterns are infallible"
)]
fn extract_routes(
    line: &str,
    lang: LangFlags,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    let LangFlags {
        rust: is_rust,
        js: is_js,
        py: is_py,
        go: is_go,
        java: is_java,
    } = lang;
    // One pass over the line rules out every route marker below (all languages) for most lines.
    static ROUTE_MARKERS: OnceLock<AhoCorasick> = OnceLock::new();
    let has_marker = ROUTE_MARKERS
        .get_or_init(|| {
            AhoCorasick::new([
                ".route(",
                "#[get(",
                "#[post(",
                "#[put(",
                "#[delete(",
                "#[patch(",
                ".get(",
                ".post(",
                ".put(",
                ".delete(",
                ".patch(",
                ".command(",
                "add_parser(",
                "HandleFunc(",
                ".GET(",
                ".POST(",
                ".PUT(",
                ".DELETE(",
                ".PATCH(",
                ".Get(",
                ".Post(",
                ".Put(",
                ".Delete(",
                "@GetMapping(",
                "@PostMapping(",
                "@PutMapping(",
                "@DeleteMapping(",
                "@PatchMapping(",
                "@RequestMapping(",
                "@Path(",
                "fetch(",
                "reqwest::get(",
                "http.Get(",
            ])
            .expect("static route marker patterns")
        })
        .is_match(line);
    if !has_marker {
        return;
    }
    if is_rust {
        // Axum / generic `.route("/path", get(...))`
        if line.contains(".route(") {
            for r in find_call_string_args(line, ".route(") {
                let method = if line.contains("post(") {
                    Some("POST")
                } else if line.contains("put(") {
                    Some("PUT")
                } else if line.contains("delete(") {
                    Some("DELETE")
                } else if line.contains("patch(") {
                    Some("PATCH")
                } else if line.contains("get(") {
                    Some("GET")
                } else {
                    None
                };
                record_http_route(method, r, Direction::Input, path, line_no, collector);
            }
        }
        // Actix / Rocket attributes `#[get("/path")]`
        for (attr, method) in [
            ("#[get(", "GET"),
            ("#[post(", "POST"),
            ("#[put(", "PUT"),
            ("#[delete(", "DELETE"),
            ("#[patch(", "PATCH"),
        ] {
            for r in find_call_string_args(line, attr) {
                record_http_route(Some(method), r, Direction::Input, path, line_no, collector);
            }
        }
    }

    if is_js {
        for (pat, method) in [
            (".get(", Some("GET")),
            (".post(", Some("POST")),
            (".put(", Some("PUT")),
            (".delete(", Some("DELETE")),
            (".patch(", Some("PATCH")),
            (".route(", None),
        ] {
            if !line.contains(pat) {
                continue;
            }
            for r in find_call_string_args(line, pat) {
                // Outbound axios/client vs inbound express/hono/fastify route.
                let is_outbound =
                    line.contains("axios.") || line.contains("client.") || line.contains("http.");
                let dir = if is_outbound {
                    Direction::Output
                } else {
                    Direction::Input
                };
                record_http_route(method, r, dir, path, line_no, collector);
            }
        }
        for val in find_call_string_args(line, ".command(") {
            if is_valid_config_key(val) {
                collector.add(
                    IoCategory::Routes,
                    &format!("cli:{val}"),
                    Direction::Input,
                    "cli",
                    path,
                    line_no,
                );
            }
        }
    }

    if is_py {
        for (pat, method) in [
            (".get(", Some("GET")),
            (".post(", Some("POST")),
            (".put(", Some("PUT")),
            (".delete(", Some("DELETE")),
            (".patch(", Some("PATCH")),
            (".route(", None),
        ] {
            if !line.contains(pat) {
                continue;
            }
            for r in find_call_string_args(line, pat) {
                let is_outbound = line.contains("requests.")
                    || line.contains("httpx.")
                    || line.contains("client.");
                let dir = if is_outbound {
                    Direction::Output
                } else {
                    Direction::Input
                };
                record_http_route(method, r, dir, path, line_no, collector);
            }
        }
        for val in find_call_string_args(line, "add_parser(") {
            if is_valid_config_key(val) {
                collector.add(
                    IoCategory::Routes,
                    &format!("cli:{val}"),
                    Direction::Input,
                    "cli",
                    path,
                    line_no,
                );
            }
        }
    }

    if is_go {
        for (pat, method) in [
            ("HandleFunc(", None),
            (".GET(", Some("GET")),
            (".POST(", Some("POST")),
            (".PUT(", Some("PUT")),
            (".DELETE(", Some("DELETE")),
            (".PATCH(", Some("PATCH")),
            (".Get(", Some("GET")),
            (".Post(", Some("POST")),
            (".Put(", Some("PUT")),
            (".Delete(", Some("DELETE")),
        ] {
            if !line.contains(pat) {
                continue;
            }
            for r in find_call_string_args(line, pat) {
                record_http_route(method, r, Direction::Input, path, line_no, collector);
            }
        }
    }

    if is_java {
        for (pat, method) in [
            ("@GetMapping(", Some("GET")),
            ("@PostMapping(", Some("POST")),
            ("@PutMapping(", Some("PUT")),
            ("@DeleteMapping(", Some("DELETE")),
            ("@PatchMapping(", Some("PATCH")),
            ("@RequestMapping(", None),
            ("@Path(", None),
        ] {
            for r in find_call_string_args(line, pat) {
                record_http_route(method, r, Direction::Input, path, line_no, collector);
            }
        }
    }

    // Outbound HTTP URLs via fetch/reqwest/requests/http.Get across languages.
    for pat in ["fetch(", "reqwest::get(", "http.Get("] {
        for url in find_call_string_args(line, pat) {
            if (url.starts_with("http://") || url.starts_with("https://") || url.starts_with('/'))
                && !url.contains(char::is_whitespace)
            {
                collector.add(
                    IoCategory::Routes,
                    url,
                    Direction::Output,
                    "http_client",
                    path,
                    line_no,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn extracts_all_five_categories_with_citations_and_directions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join(".env.example"),
            "DATABASE_URL=postgres://user:secret@localhost/db\nAPI_TOKEN=change-me\n",
        )
        .unwrap();
        fs::write(root.join("config.toml"), "endpoint = \"${WEBHOOK_URL}\"\n").unwrap();
        fs::write(
            root.join("src/server.rs"),
            r#"
use std::env;
use std::fs;

#[derive(Subcommand)]
enum Cli {
    ExportCsv,
}

#[tauri::command]
fn sync_now() {}

pub fn run() {
    let url = env::var("DATABASE_URL").unwrap();
    env::set_var("APP_MODE", "prod");
    let raw = fs::read_to_string("data/input.csv").unwrap();
    fs::write("data/output.csv", raw).unwrap();
    let timeout = settings.get("http.timeout");
    let _q = "SELECT id FROM orders JOIN customers ON orders.cid = customers.id";
    let _w = "INSERT INTO audit_log (msg) VALUES ('ok')";
    let _v = "CREATE VIEW active_orders AS SELECT * FROM orders";
    let _r = router.route("/api/orders", post(create_order));
}
"#,
        )
        .unwrap();

        let res = io_map(None, root, IoMapOptions::default()).unwrap();
        assert_eq!(res["indexed"], false);

        let names = |key: &str| -> Vec<String> {
            res[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["name"].as_str().unwrap().to_string())
                .collect()
        };

        assert_eq!(names("files"), vec!["data/input.csv", "data/output.csv"]);
        assert_eq!(res["files"][0]["direction"], "input");
        assert_eq!(res["files"][1]["direction"], "output");
        assert!(
            res["files"][0]["evidence"][0]["cite"]
                .as_str()
                .unwrap()
                .starts_with("src/server.rs:")
        );

        let cfg = names("config");
        assert!(cfg.contains(&"config.toml".to_string()), "{res}");
        assert!(cfg.contains(&"http.timeout".to_string()), "{res}");

        let envs = names("env_vars");
        assert!(envs.contains(&"DATABASE_URL".to_string()), "{res}");
        assert!(envs.contains(&"API_TOKEN".to_string()), "{res}");
        assert!(envs.contains(&"APP_MODE".to_string()), "{res}");
        assert!(envs.contains(&"WEBHOOK_URL".to_string()), "{res}");
        // Never leak secret values from .env.example.
        assert!(!res.to_string().contains("secret"), "{res}");
        assert!(!res.to_string().contains("change-me"), "{res}");

        let tables = names("tables");
        assert!(tables.contains(&"orders".to_string()), "{res}");
        assert!(tables.contains(&"customers".to_string()), "{res}");
        assert!(tables.contains(&"audit_log".to_string()), "{res}");
        assert!(tables.contains(&"active_orders".to_string()), "{res}");

        let routes = names("routes");
        assert!(routes.contains(&"POST /api/orders".to_string()), "{res}");
        assert!(routes.contains(&"cli:export-csv".to_string()), "{res}");
        assert!(routes.contains(&"tauri:sync_now".to_string()), "{res}");
    }

    #[test]
    fn live_dotenv_never_exposes_values_or_keys() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".env"), "TOP_SECRET_KEY=super_secret_value_123\n").unwrap();
        let res = io_map(None, root, IoMapOptions::default()).unwrap();
        let serialized = res.to_string();
        assert!(!serialized.contains("super_secret_value_123"));
        assert!(!serialized.contains("TOP_SECRET_KEY"));
        assert!(
            res["config"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == ".env")
        );
    }

    #[test]
    fn footnoteignore_hides_live_dotenv_but_unignored_stays_cited() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".env"), "K=v\n").unwrap();
        let cited = |res: &Value| {
            res["config"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == ".env")
        };
        fs::write(root.join(".footnoteignore"), ".env\n").unwrap();
        let res = io_map(None, root, IoMapOptions::default()).unwrap();
        assert!(!cited(&res), "{res}");
        assert_eq!(res["guards"]["path_excluded"], 1, "{res}");
        fs::write(root.join(".footnoteignore"), "other\n").unwrap();
        let res = io_map(None, root, IoMapOptions::default()).unwrap();
        assert!(cited(&res), "{res}");
    }

    #[test]
    fn refuses_path_traversal_targets() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["../outside.rs", "/etc/passwd", "C:\\Windows\\win.ini"] {
            let err = io_map(
                None,
                dir.path(),
                IoMapOptions {
                    target: Some(bad.to_string()),
                    limit: 50,
                },
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("escapes repository root"),
                "{bad}: {err}"
            );
        }
    }

    fn listings() -> usize {
        CANDIDATE_LISTINGS.with(std::cell::Cell::get)
    }

    fn narrow_fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(
            root.join("src/a.rs"),
            "use std::env;
fn one() {
    env::var(\"A_VAR\").ok();
}
fn two() {
    env::var(\"B_VAR\").ok();
}
",
        )
        .unwrap();
        fs::write(
            root.join("src/b.rs"),
            "fn f() { std::env::var(\"C_VAR\").ok(); }
",
        )
        .unwrap();
        fs::write(
            root.join("tests/t.rs"),
            "fn t() { std::env::var(\"T_VAR\").ok(); }
",
        )
        .unwrap();
        dir
    }

    fn run_target(root: &Path, target: Option<&str>) -> Value {
        io_map(
            None,
            root,
            IoMapOptions {
                target: target.map(str::to_string),
                limit: 50,
            },
        )
        .unwrap()
    }

    fn env_names(res: &Value) -> Vec<String> {
        res["env_vars"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn file_and_range_targets_skip_the_whole_repo_listing() {
        let dir = narrow_fixture();
        let root = dir.path();
        let before = listings();
        let file = run_target(root, Some("src/a.rs"));
        assert_eq!(env_names(&file), ["A_VAR", "B_VAR"], "{file}");
        assert_eq!(file["files_total"], 1, "{file}");
        let range = run_target(root, Some("src/a.rs:3"));
        assert_eq!(env_names(&range), ["A_VAR"], "{range}");
        assert_eq!(listings(), before, "file targets must not list the repo");
    }

    #[test]
    fn symbol_scope_selects_its_spans_without_listing_the_repo() {
        let dir = narrow_fixture();
        let scope = TargetScope::SymbolSpans {
            symbol: "one".into(),
            spans: BTreeMap::from([("src/a.rs".to_string(), vec![(2, 4)])]),
        };
        let before = listings();
        assert_eq!(select_files(None, dir.path(), &scope), ["src/a.rs"]);
        assert_eq!(listings(), before);
    }

    #[test]
    fn prefix_and_repo_targets_still_list_and_keep_ordering() {
        let dir = narrow_fixture();
        let root = dir.path();
        let before = listings();
        let prefix = run_target(root, Some("src"));
        assert_eq!(env_names(&prefix), ["A_VAR", "B_VAR", "C_VAR"], "{prefix}");
        assert_eq!(prefix["files_total"], 2, "{prefix}");
        assert_eq!(listings(), before + 1);
        let all = run_target(root, None);
        assert_eq!(all["files_total"], 3, "{all}");
        assert_eq!(listings(), before + 2);
        // Tests and fixtures sort after source files.
        let order = select_files(None, root, &TargetScope::All);
        assert_eq!(order, ["src/a.rs", "src/b.rs", "tests/t.rs"]);
    }

    #[test]
    fn file_target_keeps_the_ignore_guard_without_listing() {
        let dir = narrow_fixture();
        let root = dir.path();
        fs::write(
            root.join(".footnoteignore"),
            "src/b.rs
",
        )
        .unwrap();
        let before = listings();
        let res = run_target(root, Some("src/b.rs"));
        assert_eq!(res["guards"]["path_excluded"], 1, "{res}");
        assert!(env_names(&res).is_empty(), "{res}");
        assert_eq!(listings(), before);
    }

    #[test]
    fn extracts_python_ts_and_go_patterns_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("app.py"),
            r#"
import os
db_url = os.getenv("PY_DB_URL")
@app.get("/health")
def health():
    with open("data/state.json", "r") as f:
        return f.read()
"#,
        )
        .unwrap();
        fs::write(
            root.join("api.ts"),
            r#"
const key = process.env.TS_API_KEY;
app.post("/v1/items", handler);
fetch("https://api.example.com/hook");
"#,
        )
        .unwrap();
        fs::write(
            root.join("main.go"),
            r#"
package main
func main() {
    _ = os.Getenv("GO_PORT")
    http.HandleFunc("/metrics", metricsHandler)
}
"#,
        )
        .unwrap();

        let a = io_map(None, root, IoMapOptions::default()).unwrap();
        let b = io_map(None, root, IoMapOptions::default()).unwrap();
        assert_eq!(a, b);
        let envs: Vec<&str> = a["env_vars"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["name"].as_str().unwrap())
            .collect();
        assert_eq!(envs, vec!["GO_PORT", "PY_DB_URL", "TS_API_KEY"]);
        let routes: Vec<&str> = a["routes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            routes,
            vec![
                "/metrics",
                "GET /health",
                "POST /v1/items",
                "https://api.example.com/hook",
            ]
        );
    }

    #[test]
    fn sql_false_positives_in_english_comments_and_prose_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("notes.rs"),
            r#"
// SELECT something FROM comments_table
pub fn describe() -> &'static str {
    "read from disk and join the results together"
}
"#,
        )
        .unwrap();
        let res = io_map(None, root, IoMapOptions::default()).unwrap();
        assert_eq!(res["counts"]["tables"], 0, "{res}");
    }

    /// Runs the allocation-free fast path and the full scan side by side: same text, same block-comment state.
    fn assert_strip_matches_scan(line: &str, is_py: bool, is_sql: bool, in_block: bool) {
        let (mut fast_state, mut scan_state) = (in_block, in_block);
        let fast = strip_comments(line, is_py, is_sql, &mut fast_state);
        let scan = strip_comments_scan(line, is_py, is_sql, &mut scan_state);
        assert_eq!(
            (fast.as_ref(), fast_state),
            (scan.as_str(), scan_state),
            "line={line:?} py={is_py} sql={is_sql} in_block={in_block}"
        );
    }

    #[test]
    fn strip_comments_borrows_lines_without_openers() {
        let mut in_block = false;
        for (line, py, sql) in [
            ("let x = 1;", false, false),
            ("", false, false),
            ("SELECT a / b FROM t -- not a // opener for C", false, true),
            ("a - b / c; x = 'é' + \"ü\"", false, false),
            ("x = 1 // c-style comment is no comment in sql", false, true),
            ("print('/* not a python comment */')", true, false),
        ] {
            let got = strip_comments(line, py, sql, &mut in_block);
            let expect_borrowed = !(py && line.contains('#')
                || line.contains("/*") && !py
                || !py && !sql && line.contains("//")
                || sql && line.contains("--"));
            assert_eq!(matches!(got, Cow::Borrowed(_)), expect_borrowed, "{line:?}");
            assert!(!in_block);
        }
        // Python never opens a block comment, so a `/* */` pair stays in place.
        let mut in_block = false;
        assert_eq!(
            strip_comments("s = '/* x */' # tail", true, false, &mut in_block),
            "s = '/* x */' "
        );
    }

    #[test]
    fn strip_comments_edge_cases_match_the_full_scan() {
        let lines = [
            "",
            "plain",
            "a // c",
            "a /* c */ b",
            "a /* open",
            "still in block */ after",
            "*/ only a closer",
            "x = '// not a comment' // real",
            "x = \"/* nor this */\" /* real */ y",
            "s = `a // b` + c",
            "-- sql comment",
            "SELECT '--' -- c",
            "a # py comment",
            "s = '#' # c",
            "s = \"a\\\"#b\" # c",
            "é // ü",
            "'é' /* ü */ ß",
            "/**/",
            "/*/ x",
            "//",
            "#",
            "--",
        ];
        for line in lines {
            for in_block in [false, true] {
                for (py, sql) in [(false, false), (false, true), (true, false)] {
                    assert_strip_matches_scan(line, py, sql, in_block);
                }
            }
        }
        // Multi-line block comment carried through the fast path, as in `analyze_source_file`.
        let mut in_block = false;
        let kept: Vec<String> = ["a /* x", "y // z", "w */ b", "c"]
            .iter()
            .map(|l| strip_comments(l, false, false, &mut in_block).into_owned())
            .collect();
        assert_eq!(kept, ["a ", "", " b", "c"]);
        assert!(!in_block);
    }

    #[test]
    fn strip_comments_matches_the_full_scan_on_this_repos_sources() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let (mut lines, mut borrowed) = (0usize, 0usize);
        for entry in ignore::WalkBuilder::new(&root).build().flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if !matches!(
                ext,
                "rs" | "py" | "js" | "mjs" | "jsx" | "ts" | "tsx" | "sql"
            ) {
                continue;
            }
            let Ok(text) = fs::read_to_string(path) else {
                continue;
            };
            for (py, sql) in [(ext == "py", ext == "sql"), (false, false), (true, false)] {
                let (mut fast_state, mut scan_state) = (false, false);
                for line in text.lines() {
                    let fast = strip_comments(line, py, sql, &mut fast_state);
                    let scan = strip_comments_scan(line, py, sql, &mut scan_state);
                    assert_eq!(fast.as_ref(), scan, "{}: {line:?}", path.display());
                    assert_eq!(fast_state, scan_state, "{}: {line:?}", path.display());
                    lines += 1;
                    borrowed += usize::from(matches!(fast, Cow::Borrowed(_)));
                }
            }
        }
        assert!(lines > 10_000, "corpus too small: {lines} lines");
        assert!(
            borrowed * 2 > lines,
            "fast path rarely taken: {borrowed}/{lines}"
        );
    }

    #[test]
    fn prefilters_keep_every_marker_and_case_insensitive_sql() {
        // Each line carries one marker of a prefiltered extractor; dropping a marker from its filter loses the hit.
        let res = |path: &str, text: &str| {
            let mut c = Collector::default();
            analyze_source_file(text, path, None, &mut c);
            let mut out: Vec<String> = Vec::new();
            for (cat, m) in [
                ("files", &c.files),
                ("config", &c.config),
                ("env", &c.env_vars),
                ("tables", &c.tables),
                ("routes", &c.routes),
            ] {
                out.extend(m.keys().map(|k| format!("{cat}:{k}")));
            }
            out
        };
        let rust = res(
            "a.rs",
            "let a = option_env!(\"OPT_ENV\"); let b = fs::read(\"data/in.bin\");
             let c = settings.get(\"ui.theme\"); let d = \"select * from Orders\";
             #[get(\"/ping\")] fn f() {} let e = reqwest::get(\"https://x.test/a\");",
        );
        for want in [
            "env:OPT_ENV",
            "files:data/in.bin",
            "config:ui.theme",
            "tables:Orders",
            "routes:GET /ping",
            "routes:https://x.test/a",
        ] {
            assert!(rust.iter().any(|r| r == want), "{want} missing in {rust:?}");
        }
        let py = res(
            "a.py",
            "x = os.environ['PY_ENV']
open('out.csv', 'w')
Create TABLE audit (id int)
",
        );
        for want in ["env:PY_ENV", "files:out.csv", "tables:audit"] {
            assert!(py.iter().any(|r| r == want), "{want} missing in {py:?}");
        }
        assert!(looks_like_sql_context("drop view v"));
        assert!(looks_like_sql_context("Alter Table t"));
        assert!(!looks_like_sql_context("selection of rows"));
    }

    #[test]
    fn cobol_exec_cics_and_exec_sql_record_names_with_verbs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("app")).unwrap();
        fs::write(
            root.join("app/demo.cbl"),
            "       IDENTIFICATION DIVISION.
       PROGRAM-ID. DEMO.
       PROCEDURE DIVISION.
           EXEC CICS READ DATASET('KSDSCUST') INTO(WS-REC) END-EXEC.
           EXEC CICS REWRITE FILE('KSDSCUST') FROM(WS-REC) END-EXEC.
           EXEC CICS RECEIVE MAP('SSMAPP1') END-EXEC.
           EXEC CICS SEND MAP('SSMAPP1') END-EXEC.
           EXEC CICS WRITEQ TS QUEUE(STSQ-NAME) FROM(WS-Q) END-EXEC.
           EXEC CICS RETURN TRANSID('SSP1') END-EXEC.
           EXEC SQL INCLUDE SQLCA END-EXEC.
           EXEC SQL DECLARE C1 CURSOR WITH HOLD FOR
             SELECT A, B FROM POLICY, CUSTOMER
              WHERE POLICYNUMBER = :WS-NUM
           END-EXEC.
           EXEC SQL INSERT INTO CARDDEMO.AUTHFRDS (CARD_NUM)
             VALUES (:CARD-NUM)
           END-EXEC.
           EXEC SQL UPDATE POLICY SET LASTCHANGED = CURRENT DATE
             WHERE CURRENT OF C1
           END-EXEC.
           EXEC SQL DELETE FROM ENDOWMENT
             WHERE POLICYNUMBER = :WS-NUM
           END-EXEC.
           GOBACK.
",
        )
        .unwrap();

        let res = io_map(None, root, IoMapOptions::default()).unwrap();
        let find = |cat: &str, name: &str| {
            res[cat]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == name)
                .cloned()
        };

        let file_hit = find("files", "KSDSCUST").unwrap_or_else(|| panic!("{res}"));
        assert_eq!(file_hit["direction"], "both");
        assert_eq!(file_hit["detail"], "cics:read, cics:rewrite");

        let map_hit = find("routes", "cics:map:SSMAPP1").unwrap_or_else(|| panic!("{res}"));
        assert_eq!(map_hit["direction"], "both");
        assert_eq!(map_hit["detail"], "cics:receive, cics:send");

        let q_hit = find("routes", "cics:queue:STSQ-NAME").unwrap_or_else(|| panic!("{res}"));
        assert_eq!(q_hit["direction"], "output");
        assert_eq!(q_hit["detail"], "cics:writeq");

        let tx_hit = find("routes", "cics:transid:SSP1").unwrap_or_else(|| panic!("{res}"));
        assert_eq!(tx_hit["direction"], "output");
        assert_eq!(tx_hit["detail"], "cics:return");

        let pol = find("tables", "POLICY").unwrap_or_else(|| panic!("{res}"));
        assert_eq!(pol["direction"], "both");
        assert_eq!(pol["detail"], "sql:select, sql:update");
        assert!(find("tables", "CUSTOMER").is_some(), "{res}");
        assert_eq!(
            find("tables", "CARDDEMO.AUTHFRDS").unwrap()["direction"],
            "output"
        );
        assert_eq!(find("tables", "ENDOWMENT").unwrap()["direction"], "output");
        assert!(find("tables", "OF").is_none(), "OF false positive: {res}");
        assert!(
            find("tables", "C1").is_none(),
            "cursor false positive: {res}"
        );
        assert!(
            find("tables", "SQLCA").is_none(),
            "INCLUDE is not a table: {res}"
        );
    }

    #[test]
    fn jcl_dd_datasets_record_files_and_directions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("app/jcl")).unwrap();
        fs::write(
            root.join("app/jcl/POSTTRAN.jcl"),
            "//POSTTRAN JOB 'POSTTRAN',CLASS=A
//* Comment line
//STEP15 EXEC PGM=CBTRN02C
//TRANFILE DD DISP=SHR,
//         DSN=AWS.M2.CARDDEMO.TRANSACT.VSAM.KSDS
//DALYREJS DD DISP=(NEW,CATLG,DELETE),
//         DSNAME=AWS.M2.CARDDEMO.DALYREJS(+1)
",
        )
        .unwrap();

        let res = io_map(None, root, IoMapOptions::default()).unwrap();
        let find = |name: &str| {
            res["files"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["name"] == name)
                .cloned()
        };
        let tran = find("AWS.M2.CARDDEMO.TRANSACT.VSAM.KSDS").unwrap_or_else(|| panic!("{res}"));
        assert_eq!(tran["direction"], "input");
        assert_eq!(tran["detail"], "jcl:dd:TRANFILE");
        let rejs = find("AWS.M2.CARDDEMO.DALYREJS(+1)").unwrap_or_else(|| panic!("{res}"));
        assert_eq!(rejs["direction"], "output");
        assert_eq!(rejs["detail"], "jcl:dd:DALYREJS");
    }

    #[test]
    fn is_live_dotenv_file_is_case_insensitive() {
        assert!(is_live_dotenv_file(".ENV"));
        assert!(is_live_dotenv_file(".ENV.toml"));
        assert!(is_live_dotenv_file("cfg/.Env.local"));
        assert!(!is_live_dotenv_file(".ENV.example"));
        assert!(!is_config_file(".ENV.toml"));
    }

    #[test]
    fn resolve_target_rejects_symlink_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.rs"), "pub fn s() {}\n").unwrap();
        let link = root.join("sym_dir");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, &link).is_ok();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();
        if linked {
            let res = resolve_target(None, &root, Some("sym_dir/secret.rs"));
            assert!(res.is_err(), "symlink ancestor must be rejected: {res:?}");
        }
    }

    #[test]
    fn single_line_512k_python_is_linear() {
        let mut line = String::with_capacity(524_288);
        for _ in 0..2_000 {
            line.push_str("open(\"a.txt\",\"r\");os.environ[\"FOO\"];");
        }
        while line.len() < 512_000 {
            line.push_str("x=1;");
        }
        let mut col = Collector::default();
        let start = std::time::Instant::now();
        analyze_source_file(&line, "min.py", None, &mut col);
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "512 KiB single-line Python took {elapsed:?}"
        );
    }

    #[test]
    fn rust_lifetimes_do_not_break_comments_strings_or_subcommands() {
        let src = r#"
#[derive(Subcommand)]
enum Cmd<'a> {
    Run(&'a str),
}
fn query<'a>(x: &'a str) { // 'a
    db.execute("SELECT * FROM users");
}
"#;
        let mut col = Collector::default();
        analyze_source_file(src, "src/lib.rs", None, &mut col);
        assert!(
            col.tables.contains_key("users"),
            "expected users table: {:?}",
            col.tables.keys().collect::<Vec<_>>()
        );
        assert!(
            col.routes.contains_key("cli:run"),
            "expected cli:run: {:?}",
            col.routes.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn python_environ_no_double_count_and_open_encoding_not_write() {
        let src = r#"
k1 = os.environ.get("API_KEY")
k2 = os.environ["SECRET_KEY"]
f = open("a.csv", encoding="ascii")
"#;
        let mut col = Collector::default();
        analyze_source_file(src, "app.py", None, &mut col);
        let api_key = col.env_vars.get("API_KEY").unwrap();
        assert_eq!(api_key.occurrences, 1, "os.environ.get double-counted");
        let secret_key = col.env_vars.get("SECRET_KEY").unwrap();
        assert_eq!(secret_key.occurrences, 1, "os.environ[] double-counted");
        let file = col.files.get("a.csv").unwrap();
        assert_eq!(file.direction, Direction::Input);
    }

    #[test]
    fn sql_handles_on_update_cascade_and_comma_joins() {
        let src = "
CREATE TABLE orders (id INT, user_id INT, FOREIGN KEY (user_id) REFERENCES users(id) ON UPDATE CASCADE);
SELECT * FROM users, items WHERE users.id = items.user_id;
";
        let mut col = Collector::default();
        analyze_source_file(src, "q.sql", None, &mut col);
        assert!(
            col.tables
                .get("CASCADE")
                .is_none_or(|a| a.direction != Direction::Output),
            "ON UPDATE CASCADE must not be a table write: {:?}",
            col.tables
        );
        assert!(
            col.tables
                .get("users")
                .is_some_and(|a| a.direction == Direction::Input),
            "expected users read: {:?}",
            col.tables
        );
        assert!(
            col.tables
                .get("items")
                .is_some_and(|a| a.direction == Direction::Input),
            "expected items read: {:?}",
            col.tables
        );
    }

    #[test]
    fn bridge_mode_skips_env_files_config_and_jcl() {
        let py = r#"
k = os.environ["API_KEY"]
f = open("data.csv", "r")
cfg = load_config("app.toml")
@app.get("/users")
def users():
    return db.execute("SELECT * FROM users")
"#;
        let mut full = Collector::default();
        analyze_source_file(py, "app.py", None, &mut full);
        assert!(!full.env_vars.is_empty());
        assert!(!full.files.is_empty());

        let mut bridge = Collector::default();
        analyze_source_file_mode(py, "app.py", None, &mut bridge, true);
        assert!(bridge.env_vars.is_empty());
        assert!(bridge.files.is_empty());
        assert!(bridge.config.is_empty());
        assert_eq!(
            bridge.routes.keys().collect::<Vec<_>>(),
            full.routes.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            bridge.tables.keys().collect::<Vec<_>>(),
            full.tables.keys().collect::<Vec<_>>()
        );

        let jcl = "//STEP1 EXEC PGM=IEFBR14\n//INFILE DD DSN=PROD.INPUT.DATA,DISP=SHR\n";
        let jcl_bridge = extract_file_bridge_io(jcl, "job.jcl");
        assert!(jcl_bridge.routes.is_empty());
        assert!(jcl_bridge.tables.is_empty());
    }

    #[test]
    fn sql_scan_handles_mixed_case_keywords_and_aliases() {
        let sql = "\
CrEaTe TeMpOrArY TaBlE iF nOt ExIsTs tmp_events (id INT);
AlTeR tAbLe accounts ADD COLUMN active INT;
dRoP vIeW iF eXiStS old_summary;
iNsErT oR iGnOrE iNtO audit_log VALUES (1);
uPdAtE users SET active = 1;
dElEtE fRoM stale_sessions;
sElEcT * fRoM users aS u, orders o jOiN items ON items.id = o.item_id;
";
        let mut col = Collector::default();
        analyze_source_file(sql, "mixed.sql", None, &mut col);
        for (tbl, dir) in [
            ("tmp_events", Direction::Output),
            ("accounts", Direction::Output),
            ("old_summary", Direction::Output),
            ("audit_log", Direction::Output),
            ("users", Direction::Both),
            ("stale_sessions", Direction::Output),
            ("orders", Direction::Input),
            ("items", Direction::Input),
        ] {
            let acc = col
                .tables
                .get(tbl)
                .unwrap_or_else(|| panic!("missing table {tbl} in {:?}", col.tables));
            assert_eq!(acc.direction, dir, "unexpected direction for {tbl}");
        }
    }
}
