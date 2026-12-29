// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: code-8803736978759a0f
// Speak, friend, and enter: every symbol here answers to its name.

//! Footnote Code, stage 1: the precise pass of docs/CODE-GRAPH-DESIGN.md (section 5). A compiler-grade indexer writes SCIP
//! (`rust-analyzer scip` for Rust); Footnote keeps the project's definitions, references and who calls whom in one SQLite file.
//! Every edge says how it was made (`origin`: `compiler` here); the tree-sitter pass for other languages comes later.
pub(crate) mod bridges;
pub mod c_boundary;
pub mod c_unsafe;
pub mod cobol_dead;
mod dead_heuristics;
pub mod dead_symbols;
pub mod deep;
pub mod duplicates;
pub mod io_map;
pub(crate) mod lookup_shape;
pub mod modules;
pub mod radius;
pub mod read;
pub mod refactor;
pub mod scip;
pub(crate) mod stakes;
mod symbol_ids;
pub mod sync;
pub mod telemetry;
pub(crate) mod ts;
pub mod unbuilt_variants;
pub use c_boundary::{
    BoundaryCall, BoundaryDirection, HeaderExport, ModuleBoundaryReport, c_module_boundaries,
};
pub use c_unsafe::{
    UnsafeCounts, UnsafeHotspot, UnsafeHotspotReport, analyze_c_function_body, c_unsafe_hotspots,
};
pub use cobol_dead::{
    CobolDeadReport, DeadLabel, ProgramDeadReport, ProgramStatus, UNREFERENCED_IN_SOURCES,
    analyze_cobol_source, cobol_dead_candidates,
};
pub use duplicates::{
    AuditOptions, AuditReport, DEFAULT_MAX_COMPLEXITY, DEFAULT_MIN_BLOCK_LINES,
    DEFAULT_MIN_BLOCK_TOKENS, DEFAULT_MIN_FUNCTION_TOKENS, code_audit, code_audit_since,
};
pub use io_map::{DEFAULT_IO_LIMIT, IoMapOptions, MAX_IO_FILES, MAX_IO_LIMIT, io_map};
pub use modules::{
    MANIFEST_FILES, ModuleInfo, ModuleResolver, disambiguate_display_names, module_block, raw_block,
};
pub use radius::{
    DirectCaller, EDIT_IMPACT_DEPTH, EditImpact, EditSite, ImpactCounts, LineRange, Radius, Spread,
    SymbolImpact, changed_ranges, edit_impact, edit_impact_in, replacement_ranges, symbol_impacts,
    symbol_impacts_in,
};
pub use read::{
    BodyMode, BoundedSlice, DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_BODY_LINES,
    DEFAULT_OUTLINE_FIRST_LINES, DEFAULT_OUTLINE_LIMIT, GraphReadStats, GuardCtx, GuardReason,
    GuardedFile, MAX_SOURCE_FILE_BYTES, OutlineBatchEntry, PairedComparisonReport, PairedTaskDelta,
    PreEditEventKind, PreEditTracker, ReadOptions, ReadTarget, TaskMetrics, compare_paired,
    estimate_tokens, graph_read, graph_read_in, lookup_with_stats, lookup_with_stats_in,
    markdown_outline_lines, normalize_rel_path, outline_batch_entries, outline_batch_entries_in,
    outline_bounded, outline_bounded_in, parse_read_target, parse_symbol_query, safe_read_source,
    slice_guarded_text,
};
pub use refactor::{
    ApplyReport, FileAction, FilePlan, REFACTOR_PLAN_VERSION, RefactorConflict, RefactorKind,
    RefactorPlan, TextEdit, apply_plan, plan_refactor,
};
pub use sync::{
    Freshness, Reconciled, annotate, check, clear_rust_replay_cache, reconcile, sync, try_sync,
    updating,
};
#[doc(hidden)]
pub use ts::cpp_plugin::load_cpp_language_from;
pub use ts::cpp_plugin::{
    LANG_CPP_ABI_VERSION, LANG_CPP_ASSET, LANG_CPP_PLUGIN_ID, detect_cpp_sources, plugin_path_in,
};
pub use ts::{import_counts, imports, imports_in_source, is_sibling_linked_worktree, pypi_name};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Run a `json_each(?1)` caller-count query in 500-ID batches and collect `(symbol_id -> count)`.
pub(crate) fn query_caller_counts_batched(
    conn: &Connection,
    sql: &str,
    mut sym_ids: Vec<i64>,
) -> Result<HashMap<i64, usize>> {
    let mut caller_counts: HashMap<i64, usize> = HashMap::with_capacity(sym_ids.len());
    if sym_ids.is_empty() {
        return Ok(caller_counts);
    }
    sym_ids.sort_unstable();
    sym_ids.dedup();
    let mut stmt = conn.prepare(sql)?;
    for chunk in sym_ids.chunks(500) {
        let json = serde_json::to_string(chunk)?;
        let mut qrows = stmt.query([json])?;
        while let Some(r) = qrows.next()? {
            let id: i64 = r.get(0)?;
            let cnt: i64 = r.get(1)?;
            caller_counts.insert(id, cnt.max(0) as usize);
        }
    }
    Ok(caller_counts)
}

pub(crate) struct TempFileGuard {
    pub(crate) path: PathBuf,
    pub(crate) armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Temporary files of `db` (`.<graph>.<pid>.<seq>.<ext>`) older than an hour: left by a build or sync that was killed.
/// Builds and syncs call it holding the graph's lock, so no live build of this graph owns one.
pub(crate) fn sweep_temps(db: &Path) {
    const AGE: std::time::Duration = std::time::Duration::from_secs(3600);
    let (Some(parent), Some(stem)) = (db.parent(), db.file_name().and_then(|s| s.to_str())) else {
        return;
    };
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let prefix = format!(".{stem}.");
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let mut parts = rest.splitn(3, '.');
        let numbered = parts.next().is_some_and(|p| p.parse::<u32>().is_ok())
            && parts.next().is_some_and(|q| q.parse::<u64>().is_ok());
        let temp = matches!(parts.next(), Some("building" | "scip" | "fresh"));
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|a| a > AGE);
        if numbered && temp && old && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

pub(crate) fn unique_temp_path(db: &Path, ext: &str) -> Result<PathBuf> {
    let parent = db.parent().context("database path")?;
    let stem = db
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("code");
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!(".{stem}.{}.{seq}.{ext}", std::process::id());
    Ok(if parent.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        parent.join(name)
    })
}

pub(crate) fn validate_scip_doc(
    root: &Path,
    canon_root: Option<&Path>,
    raw: &str,
) -> Option<(String, String)> {
    let norm = normalize_rel_path(raw).ok()?;
    let guard = read::GuardCtx::new(root);
    guard.not_excluded(&norm).ok()?;
    let mut cur = root.to_path_buf();
    let mut exists = true;
    let mut last_meta = None;
    for seg in norm.split('/') {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || footnote_core::is_link(&cur) {
                    return None;
                }
                last_meta = Some(meta);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                exists = false;
                break;
            }
            Err(_) => return None,
        }
    }
    if !exists {
        return Some((norm, String::new()));
    }
    let meta = last_meta?;
    if !meta.is_file() {
        return None;
    }
    let canon_root = canon_root?;
    let canon_file = std::fs::canonicalize(&cur).ok()?;
    if !canon_file.starts_with(canon_root) {
        return None;
    }
    guard.canonical_not_excluded(canon_root, &canon_file).ok()?;
    // Bounded like every other hash of `files.sha256`: a path from the index may name a huge file (`""`: unknown).
    let sha = sync::hash_file(root, &norm).unwrap_or_default();
    Some((norm, sha))
}

/// The graph's tables and indexes (one statement per `;`, so no comment may sit inside). `refs_symbol` carries the caller, file,
/// line and origin of each reference after the symbol, so the reads of a symbol's callers (lookup, impact, reference counts)
/// are answered from the index alone. A graph built before that keeps its narrower `refs_symbol` and answers the same; its
/// next write (every index or sync rebuilds the file) creates the wider one.
///
/// Unresolved calls repeat the same candidate list many times, so each distinct list is stored once in `candidate_lists`
/// (#1092). `unresolved` is a view with the columns the older table had (`candidates` as text, and `rowid`), so one query
/// reads both shapes of graph. Nothing looks a symbol up by `scip` or an unresolved call by `name`: neither is indexed.
pub(crate) const SCHEMA: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,
  signature TEXT NOT NULL, file_id INTEGER REFERENCES files(id), line INTEGER, end_line INTEGER);
CREATE INDEX symbols_name ON symbols(name);
CREATE INDEX IF NOT EXISTS symbols_file_line ON symbols(file_id, line);
CREATE INDEX IF NOT EXISTS symbols_module_file ON symbols(file_id, name, line, end_line) WHERE kind = 'module';
CREATE TABLE refs(symbol_id INTEGER NOT NULL REFERENCES symbols(id), file_id INTEGER NOT NULL REFERENCES files(id),
  line INTEGER NOT NULL, caller_id INTEGER REFERENCES symbols(id), origin TEXT NOT NULL);
CREATE INDEX refs_symbol ON refs(symbol_id, caller_id, file_id, line, origin);
CREATE INDEX refs_caller ON refs(caller_id, symbol_id, line);
CREATE TABLE guesses(symbol_id INTEGER NOT NULL REFERENCES symbols(id), file_id INTEGER NOT NULL REFERENCES files(id),
  line INTEGER NOT NULL, caller_id INTEGER REFERENCES symbols(id), rule TEXT NOT NULL);
CREATE INDEX guesses_symbol ON guesses(symbol_id);
CREATE TABLE candidate_lists(id INTEGER PRIMARY KEY, text TEXT NOT NULL UNIQUE);
CREATE TABLE unresolved_calls(file_id INTEGER NOT NULL REFERENCES files(id), line INTEGER NOT NULL,
  caller_id INTEGER REFERENCES symbols(id), name TEXT NOT NULL, candidates_id INTEGER NOT NULL REFERENCES candidate_lists(id));
CREATE VIEW unresolved AS SELECT u.rowid AS rowid, u.file_id, u.line, u.caller_id, u.name, u.candidates_id, c.text AS candidates
  FROM unresolved_calls u JOIN candidate_lists c ON c.id = u.candidates_id;
CREATE INDEX IF NOT EXISTS unresolved_file ON unresolved_calls(file_id);
CREATE INDEX IF NOT EXISTS unresolved_caller ON unresolved_calls(caller_id);
CREATE TABLE outside(file_id INTEGER NOT NULL REFERENCES files(id), package TEXT NOT NULL, version TEXT NOT NULL,
  refs INTEGER NOT NULL);";

/// How the graph's links were made: `compiler` (a precise indexer) or `resolved` (tree-sitter, through scopes and imports).
/// Graphs built before the grade was stored are compiler graphs.
pub(crate) fn origin(c: &Connection) -> Result<String> {
    Ok(
        c.query_row("SELECT value FROM meta WHERE key='origin'", [], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or_else(|| "compiler".into()),
    )
}

/// Package and version of a SCIP symbol (`<scheme> <manager> <package> <version> <descriptors>`).
pub(crate) fn package(symbol: &str) -> Option<(&str, &str)> {
    if symbol.starts_with("local ") {
        return None;
    }
    let mut f = symbol.splitn(5, ' ');
    let (_, _, pkg, ver) = (f.next()?, f.next()?, f.next()?, f.next()?);
    Some((pkg, ver))
}

/// What a SCIP symbol is, from its last descriptor (`().` method, `#` type, `/` namespace, `.` term).
pub(crate) fn kind(symbol: &str) -> &'static str {
    if symbol.ends_with(").") {
        "function"
    } else if symbol.ends_with('#') {
        "type"
    } else if symbol.ends_with('/') {
        "module"
    } else if symbol.ends_with('.') {
        "value"
    } else {
        "other"
    }
}

/// Calls inside macro arguments, which rust-analyzer's index leaves out (#197): the parser's link, moved onto the compiler's
/// own definition (same file, line and name) and kept graded `resolved` through `scip::MACRO_ARG`.
pub(crate) fn merge_macro_calls(docs: &mut [scip::Document], parsed: &[scip::Document]) {
    let norm = |p: &str| normalize_rel_path(p).unwrap_or_else(|_| p.replace('\\', "/"));
    let mut defs: HashMap<(String, i32, String), String> = HashMap::new();
    for d in docs.iter() {
        let file = members(d);
        for o in d
            .occurrences
            .iter()
            .filter(|o| o.roles & scip::DEFINITION != 0 && !o.symbol.starts_with("local "))
        {
            defs.entry((norm(&d.path), o.range[0], short_name(&o.symbol, &file)))
                .or_insert_with(|| o.symbol.clone());
        }
    }
    let at: HashMap<String, usize> = docs
        .iter()
        .enumerate()
        .map(|(i, d)| (norm(&d.path), i))
        .collect();
    for p in parsed {
        let Some(&i) = at.get(&norm(&p.path)) else {
            continue;
        };
        let mut macro_occs = p
            .occurrences
            .iter()
            .filter(|o| o.roles & scip::MACRO_ARG != 0)
            .peekable();
        if macro_occs.peek().is_none() {
            continue;
        }
        let doc = &mut docs[i];
        let mut existing: HashSet<(i32, String)> = doc
            .occurrences
            .iter()
            .map(|x| (x.range[0], x.symbol.clone()))
            .collect();
        for o in macro_occs {
            let Some(target) = treesitter_target(&o.symbol).and_then(|k| defs.get(&k)) else {
                continue;
            };
            if !existing.insert((o.range[0], target.clone())) {
                continue; // the compiler has this one already
            }
            doc.occurrences.push(scip::Occurrence {
                range: o.range,
                symbol: target.clone(),
                roles: scip::MACRO_ARG,
                enclosing: None,
                ..Default::default()
            });
        }
    }
}

/// Propagate `scip::TEST` from parsed tree-sitter definitions onto matching SCIP compiler definitions.
pub(crate) fn merge_test_roles(docs: &mut [scip::Document], parsed: &[scip::Document]) {
    let norm = |p: &str| normalize_rel_path(p).unwrap_or_else(|_| p.replace('\\', "/"));
    let test_defs: HashSet<(String, i32, String)> = parsed
        .iter()
        .flat_map(|p| p.occurrences.iter())
        .filter(|o| o.roles & scip::DEFINITION != 0 && o.roles & scip::TEST != 0)
        .filter_map(|o| treesitter_target(&o.symbol))
        .collect();
    if test_defs.is_empty() {
        return;
    }
    for d in docs {
        let path = norm(&d.path);
        let file_members: HashSet<String> = members(d).into_iter().map(str::to_string).collect();
        let file_refs: HashSet<&str> = file_members.iter().map(String::as_str).collect();
        for o in &mut d.occurrences {
            if o.roles & scip::DEFINITION != 0
                && !o.symbol.starts_with("local ")
                && test_defs.contains(&(
                    path.clone(),
                    o.range[0],
                    short_name(&o.symbol, &file_refs),
                ))
            {
                o.roles |= scip::TEST;
            }
        }
    }
}

/// `treesitter local <project> . <path>/<name>:<line><suffix>` -> (path, line, name).
pub(crate) fn treesitter_target(s: &str) -> Option<(String, i32, String)> {
    let (path, tail) = s.split_once(" . ")?.1.rsplit_once('/')?;
    let (name, line) = tail.split_once(':')?;
    let line = line
        .trim_end_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .ok()?;
    Some((path.to_string(), line, name.to_string()))
}

/// A file's object-member symbols (`…:`): the context `short_name` reads their counters from.
pub(crate) fn members(d: &scip::Document) -> HashSet<&str> {
    d.occurrences
        .iter()
        .map(|o| o.symbol.as_str())
        .filter(|s| s.ends_with(':'))
        .collect()
}

/// Last name in a SCIP symbol, for symbols the indexer gave no display name. `file` holds the `members` of its file.
pub(crate) fn short_name(symbol: &str, file: &HashSet<&str>) -> String {
    if let Some(m) = symbol.strip_suffix(':') {
        return short_name(&format!("{}.", member_name(m, file)), file);
    }
    let mut s = symbol.trim_end_matches(['.', '#', '/']);
    if s.ends_with(')') {
        s = s.rfind('(').map_or(s, |i| &s[..i]); // method disambiguator: `run().`, `run(+1).`
    }
    // `:` too: a member of an inline type is `typeLiteral10:entry_date.` (scip-typescript).
    s.rsplit(['/', '#', '.', ' ', ':'])
        .next()
        .unwrap_or(s)
        .trim_matches('`')
        .to_string()
}

/// scip-typescript names an object-literal member `<name><n>:`, `n` counting the earlier members of that name in the file
/// (#216): `base640:` is the first `base64`, `retry21:` the second `retry2`. A split is possible when the counter's lower
/// values all appear in `file`. The longest possible counter wins: `x10:` beside `x0:`..`x9:` is the eleventh `x`, since a
/// name used often in a file is more common than a digit-ended name beside it. Without context one digit goes.
pub(crate) fn member_name<'a>(m: &'a str, file: &HashSet<&str>) -> &'a str {
    let digits = m.len() - m.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    for k in (1..=digits).rev() {
        let (name, n) = m.split_at(m.len() - k);
        if n.len() > 1 && n.starts_with('0') {
            continue; // a counter has no leading zero
        }
        let Ok(n) = n.parse::<u32>() else { continue };
        if n as usize > file.len() {
            continue; // the scan below needs `n` distinct members, more than `file` holds
        }
        let mut buf = String::with_capacity(name.len() + k + 1);
        buf.push_str(name);
        let base_len = buf.len();
        let all_present = (0..n).all(|j| {
            use std::fmt::Write;
            buf.truncate(base_len);
            write!(buf, "{j}:").is_ok() && file.contains(buf.as_str())
        });
        if all_present {
            return name;
        }
    }
    &m[..m.len() - digits.min(1)]
}

pub(crate) fn contains(outer: [i32; 4], at: [i32; 4]) -> bool {
    (outer[0], outer[1]) <= (at[0], at[1]) && (at[2], at[3]) <= (outer[2], outer[3])
}

#[derive(Clone, Copy)]
pub(crate) struct DefSpan<'a> {
    pub(crate) sym: &'a str,
    pub(crate) span: [i32; 4],
    pub(crate) orig_idx: usize,
}

/// Pre-sorted definition spans of one file for `O((n + m) log m)` enclosing-caller lookups.
pub(crate) struct SpanIndex<'a> {
    pub(crate) by_start: Vec<DefSpan<'a>>,
}

impl<'a> SpanIndex<'a> {
    fn new(items: &[(&'a str, [i32; 4])]) -> Self {
        let mut by_start: Vec<DefSpan<'a>> = items
            .iter()
            .enumerate()
            .map(|(orig_idx, &(sym, span))| DefSpan {
                sym,
                span,
                orig_idx,
            })
            .collect();
        by_start.sort_by(|a, b| {
            (a.span[0], a.span[1], a.orig_idx).cmp(&(b.span[0], b.span[1], b.orig_idx))
        });
        Self { by_start }
    }

    fn sweep<Q, K>(
        &self,
        queries: Vec<(usize, Q)>,
        mut start_of: impl FnMut(&Q) -> (i64, i64),
        mut active_end_ok: impl FnMut([i32; 4], &Q) -> bool,
        mut contains_q: impl FnMut([i32; 4], &Q) -> bool,
        mut score_key: impl FnMut([i32; 4], usize) -> K,
    ) -> Vec<Option<&'a str>>
    where
        K: Ord,
    {
        let mut out = vec![None; queries.len()];
        if self.by_start.is_empty() || queries.is_empty() {
            return out;
        }
        let mut ordered = queries;
        ordered.sort_by_key(|(idx, q)| (start_of(q), *idx));
        let mut cursor = 0usize;
        let mut active: Vec<DefSpan<'a>> = Vec::new();
        for (q_idx, q) in ordered {
            let q_start = start_of(&q);
            while cursor < self.by_start.len() {
                let d = self.by_start[cursor];
                if (i64::from(d.span[0]), i64::from(d.span[1])) > q_start {
                    break;
                }
                if active_end_ok(d.span, &q) {
                    active.push(d);
                }
                cursor += 1;
            }
            active.retain(|d| active_end_ok(d.span, &q));
            out[q_idx] = active
                .iter()
                .filter(|d| contains_q(d.span, &q))
                .min_by_key(|d| score_key(d.span, d.orig_idx))
                .map(|d| d.sym);
        }
        out
    }

    fn resolve_ranges(&self, ranges: &[[i32; 4]]) -> Vec<Option<&'a str>> {
        let queries: Vec<(usize, [i32; 4])> = ranges.iter().copied().enumerate().collect();
        self.sweep(
            queries,
            |r| (i64::from(r[0]), i64::from(r[1])),
            |span, r| (span[2], span[3]) >= (r[0], r[1]),
            |span, r| contains(span, *r),
            |span, orig| (size(span[0], span[2]), size(span[1], span[3]), orig),
        )
    }

    /// Lines are 0-based and `i64`: one comes from a 1-based line minus one, which `i32` could not hold for `i32::MIN`.
    fn resolve_lines(&self, lines: &[i64]) -> Vec<Option<&'a str>> {
        let queries: Vec<(usize, i64)> = lines.iter().copied().enumerate().collect();
        self.sweep(
            queries,
            |&at| (at, i64::MAX),
            |span, &at| i64::from(span[2]) >= at,
            |span, &at| i64::from(span[0]) <= at && at <= i64::from(span[2]),
            |span, orig| (size(span[0], span[2]), 0, orig),
        )
    }
}

/// `end - start` of a SCIP range, exact: the index is another program's data, so any two `i32`s may come.
pub(crate) fn size(start: i32, end: i32) -> i64 {
    i64::from(end) - i64::from(start)
}

/// The 1-based line of a 0-based SCIP line, exact for any `i32` (`i32::MAX` is line 2^31).
pub(crate) fn line_of(line: i32) -> i64 {
    i64::from(line) + 1
}

mod diff;
mod indexer;
mod map;
mod query;
#[cfg(test)]
mod tests;

use diff::hunk_symbol_indexes;
pub use diff::{
    DiffFile, DiffHunk, DiffStatus, impact_diff, impact_from_diff, parse_unified_diff,
    unquote_git_path,
};

use indexer::{Build, build_locked, project_name, replace_db, roots, write_known};
pub use indexer::{
    INSTALL_INDEXER, index, index_fast, index_parser, upgrade_precise, version_probe,
};

#[cfg(test)]
use map::block;
pub use map::{map, map_in};

pub use dead_symbols::{DeadSymbolsOptions, dead_symbols, dead_symbols_with, trace_cut};
use query::{
    ImpactCaller, annotated, edges_rule, is_test_caller, is_test_mod_segment,
    missing_graph_message, walk_impact_callers,
};
pub use query::{
    SymbolSpan, enclosing_symbols, file_dependents, file_dependents_in, impact, impact_in, lookup,
    lookup_in, lookup_in_without_guesses, lookup_summary, lookup_summary_in, lookup_targeted,
    open_reader, outline, outline_in, unresolved, unresolved_in,
};
pub use unbuilt_variants::{
    VariantInputs, query_variant_inputs, scan_unbuilt_variants, unbuilt_variants,
};

#[cfg(test)]
mod scip_guard_tests {
    use super::*;

    #[test]
    fn validate_scip_doc_rejects_excluded_and_git_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "[core]\n").unwrap();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::write(root.join("secrets/key.rs"), "pub fn k() {}\n").unwrap();
        std::fs::write(root.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(root.join(".footnoteignore"), "secrets/\n.env\n").unwrap();

        let canon = std::fs::canonicalize(root).ok();
        assert!(validate_scip_doc(root, canon.as_deref(), ".git/config").is_none());
        assert!(validate_scip_doc(root, canon.as_deref(), "GIT~1/config").is_none());
        assert!(validate_scip_doc(root, canon.as_deref(), ".env").is_none());
        assert!(validate_scip_doc(root, canon.as_deref(), "secrets/key.rs").is_none());
        if cfg!(any(windows, target_os = "macos")) {
            assert!(validate_scip_doc(root, canon.as_deref(), ".ENV").is_none());
            assert!(validate_scip_doc(root, canon.as_deref(), "SECRETS/key.rs").is_none());
        }
    }
}
