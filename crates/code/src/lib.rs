// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: code-8803736978759a0f
// Speak, friend, and enter: every symbol here answers to its name.

//! Footnote Code, stage 1: the precise pass of docs/CODE-GRAPH-DESIGN.md (section 5). A compiler-grade indexer writes SCIP
//! (`rust-analyzer scip` for Rust); Footnote keeps the project's definitions, references and who calls whom in one SQLite file.
//! Every edge says how it was made (`origin`: `compiler` here); the tree-sitter pass for other languages comes later.
mod bridges;
pub mod c_boundary;
pub mod c_unsafe;
pub mod cobol_dead;
pub mod deep;
pub mod io_map;
mod lookup_shape;
pub mod radius;
pub mod read;
pub mod refactor;
pub mod scip;
mod stakes;
pub mod sync;
mod ts;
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
pub use io_map::{DEFAULT_IO_LIMIT, IoMapOptions, MAX_IO_FILES, MAX_IO_LIMIT, io_map};
pub use radius::{
    DirectCaller, EDIT_IMPACT_DEPTH, EditImpact, EditSite, ImpactCounts, LineRange, Radius, Spread,
    SymbolImpact, changed_ranges, edit_impact, edit_impact_in, replacement_ranges, symbol_impacts,
};
pub use read::{
    BodyMode, BoundedSlice, DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_BODY_LINES,
    DEFAULT_OUTLINE_FIRST_LINES, DEFAULT_OUTLINE_LIMIT, GraphReadStats, GuardReason, GuardedFile,
    MAX_SOURCE_FILE_BYTES, OutlineBatchEntry, PairedComparisonReport, PairedTaskDelta,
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
pub use sync::{Freshness, Reconciled, annotate, check, reconcile, sync, try_sync, updating};
pub use ts::cpp_plugin::{
    LANG_CPP_ABI_VERSION, LANG_CPP_ASSET, LANG_CPP_PLUGIN_ID, detect_cpp_sources,
    load_cpp_language_from, plugin_path_in,
};
pub use ts::{import_counts, imports, imports_in_source, pypi_name};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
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

fn unique_temp_path(db: &Path, ext: &str) -> Result<PathBuf> {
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

fn validate_scip_doc(
    root: &Path,
    canon_root: Option<&Path>,
    raw: &str,
) -> Option<(String, String)> {
    let norm = normalize_rel_path(raw).ok()?;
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
    let canon_file = std::fs::canonicalize(&cur).ok()?;
    if !canon_file.starts_with(canon_root?) {
        return None;
    }
    // Bounded like every other hash of `files.sha256`: a path from the index may name a huge file (`""`: unknown).
    let sha = sync::hash_file(root, &norm).unwrap_or_default();
    Some((norm, sha))
}

/// The graph's tables and indexes (one statement per `;`, so no comment may sit inside). `refs_symbol` carries the caller, file,
/// line and origin of each reference after the symbol, so the reads of a symbol's callers (lookup, impact, reference counts)
/// are answered from the index alone. A graph built before that keeps its narrower `refs_symbol` and answers the same; its
/// next write (every index or sync rebuilds the file) creates the wider one.
const SCHEMA: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
  signature TEXT NOT NULL, file_id INTEGER REFERENCES files(id), line INTEGER, end_line INTEGER);
CREATE INDEX symbols_name ON symbols(name);
CREATE INDEX IF NOT EXISTS symbols_file_line ON symbols(file_id, line);
CREATE TABLE refs(symbol_id INTEGER NOT NULL REFERENCES symbols(id), file_id INTEGER NOT NULL REFERENCES files(id),
  line INTEGER NOT NULL, caller_id INTEGER REFERENCES symbols(id), origin TEXT NOT NULL);
CREATE INDEX refs_symbol ON refs(symbol_id, caller_id, file_id, line, origin);
CREATE INDEX refs_caller ON refs(caller_id, symbol_id, line);
CREATE TABLE guesses(symbol_id INTEGER NOT NULL REFERENCES symbols(id), file_id INTEGER NOT NULL REFERENCES files(id),
  line INTEGER NOT NULL, caller_id INTEGER REFERENCES symbols(id), rule TEXT NOT NULL);
CREATE INDEX guesses_symbol ON guesses(symbol_id);
CREATE TABLE unresolved(file_id INTEGER NOT NULL REFERENCES files(id), line INTEGER NOT NULL, caller_id INTEGER REFERENCES symbols(id),
  name TEXT NOT NULL, candidates TEXT NOT NULL);
CREATE INDEX unresolved_name ON unresolved(name);
CREATE INDEX IF NOT EXISTS unresolved_file ON unresolved(file_id);
CREATE INDEX IF NOT EXISTS unresolved_caller ON unresolved(caller_id);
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
fn package(symbol: &str) -> Option<(&str, &str)> {
    if symbol.starts_with("local ") {
        return None;
    }
    let mut f = symbol.splitn(5, ' ');
    let (_, _, pkg, ver) = (f.next()?, f.next()?, f.next()?, f.next()?);
    Some((pkg, ver))
}

/// What a SCIP symbol is, from its last descriptor (`().` method, `#` type, `/` namespace, `.` term).
fn kind(symbol: &str) -> &'static str {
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
fn merge_macro_calls(docs: &mut [scip::Document], parsed: &[scip::Document]) {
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
        for o in p
            .occurrences
            .iter()
            .filter(|o| o.roles & scip::MACRO_ARG != 0)
        {
            let Some(target) = treesitter_target(&o.symbol).and_then(|k| defs.get(&k)) else {
                continue;
            };
            let doc = &mut docs[i];
            if doc
                .occurrences
                .iter()
                .any(|x| x.range[0] == o.range[0] && &x.symbol == target)
            {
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
fn merge_test_roles(docs: &mut [scip::Document], parsed: &[scip::Document]) {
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
fn treesitter_target(s: &str) -> Option<(String, i32, String)> {
    let (path, tail) = s.split_once(" . ")?.1.rsplit_once('/')?;
    let (name, line) = tail.split_once(':')?;
    let line = line
        .trim_end_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .ok()?;
    Some((path.to_string(), line, name.to_string()))
}

/// A file's object-member symbols (`…:`): the context `short_name` reads their counters from.
fn members(d: &scip::Document) -> HashSet<&str> {
    d.occurrences
        .iter()
        .map(|o| o.symbol.as_str())
        .filter(|s| s.ends_with(':'))
        .collect()
}

/// Last name in a SCIP symbol, for symbols the indexer gave no display name. `file` holds the `members` of its file.
fn short_name(symbol: &str, file: &HashSet<&str>) -> String {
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
fn member_name<'a>(m: &'a str, file: &HashSet<&str>) -> &'a str {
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
        if (0..n).all(|j| file.contains(format!("{name}{j}:").as_str())) {
            return name;
        }
    }
    &m[..m.len() - digits.min(1)]
}

fn contains(outer: [i32; 4], at: [i32; 4]) -> bool {
    (outer[0], outer[1]) <= (at[0], at[1]) && (at[2], at[3]) <= (outer[2], outer[3])
}

#[derive(Clone, Copy)]
struct DefSpan<'a> {
    sym: &'a str,
    span: [i32; 4],
    orig_idx: usize,
}

/// Pre-sorted definition spans of one file for `O((n + m) log m)` enclosing-caller lookups.
struct SpanIndex<'a> {
    by_start: Vec<DefSpan<'a>>,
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
fn size(start: i32, end: i32) -> i64 {
    i64::from(end) - i64::from(start)
}

/// The 1-based line of a 0-based SCIP line, exact for any `i32` (`i32::MAX` is line 2^31).
fn line_of(line: i32) -> i64 {
    i64::from(line) + 1
}

/// What to tell someone without the Rust indexer.
pub const INSTALL_INDEXER: &str = "Footnote Code needs rust-analyzer to read Rust projects: install it with `rustup component add rust-analyzer`";
const INSTALL_TS: &str = "Footnote Code needs scip-typescript to read TypeScript projects: install it with `npm install -g @sourcegraph/scip-typescript`";
const INSTALL_PY: &str = "Footnote Code needs scip-python to read Python projects: install it with `npm install -g @sourcegraph/scip-python`";

/// The compiler-grade indexer for a project, chosen from its marker files (#110). Footnote never writes into the project: a
/// TypeScript or JavaScript project needs its own tsconfig.json (scip-typescript's --infer-tsconfig would write one there).
struct Indexer {
    name: &'static str,
    program: &'static str,
    args: Vec<std::ffi::OsString>,
    install: &'static str,
}

/// The arguments that start scip-python through Node on Windows: the loader shim (#224), then the package's entry file beside the
/// npm launcher `shim`. `None` when that package is not there. Indexing and `version_probe` both start it this way.
fn scip_python_loader_args(shim: &Path) -> Option<Vec<std::ffi::OsString>> {
    let entry = shim
        .parent()?
        .join("node_modules/@sourcegraph/scip-python/index.js");
    entry.is_file().then(|| {
        vec![
            "-e".into(),
            include_str!("scip_python_windows.cjs").into(),
            entry.into_os_string(),
        ]
    })
}

/// The environment `name` runs in: scip-python gets a PATH without the Microsoft Store `python3` stub (#332).
fn apply_indexer_env(cmd: &mut std::process::Command, name: &str) {
    if let Some(path) = (name == "scip-python").then(without_python_stub).flatten() {
        cmd.env("PATH", path);
    }
}

/// The command that asks the indexer launcher `resolved` (found on PATH as `launcher`, e.g. `scip-python`) for its version, started
/// exactly as indexing starts it (same program, loader shim and environment), so `footnote status` reports an indexer usable
/// when `code-index` can run it. `None` when it cannot be started that way (Node or the scip-python package is missing).
#[must_use]
pub fn version_probe(launcher: &str, resolved: &Path) -> Option<std::process::Command> {
    let mut cmd = if launcher == "scip-python" && cfg!(windows) {
        let mut cmd = std::process::Command::new(deep::resolve_in_env("node", &[])?);
        cmd.args(scip_python_loader_args(resolved)?);
        cmd
    } else {
        std::process::Command::new(resolved)
    };
    apply_indexer_env(&mut cmd, launcher);
    cmd.arg("--version");
    Some(cmd)
}

#[cfg(test)]
mod version_probe_tests {
    use super::*;

    /// A npm-style install: a launcher that always fails when run bare (as scip-python does on Node 26, #403) and the package
    /// entry the loader shim runs, which succeeds when asked for `--version`.
    #[cfg(windows)]
    fn fake_scip_python(dir: &Path) -> PathBuf {
        let launcher = dir.join("scip-python.cmd");
        std::fs::write(
            &launcher,
            "@exit /b 1
",
        )
        .unwrap();
        let pkg = dir.join("node_modules/@sourcegraph/scip-python");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("index.js"),
            "process.exit(process.argv.includes('--version') ? 0 : 2);
",
        )
        .unwrap();
        launcher
    }

    #[cfg(windows)]
    #[test]
    fn scip_python_is_probed_through_the_loader_shim_like_indexing() {
        if deep::resolve_in_env("node", &[]).is_none() {
            eprintln!("Node not installed: skipped");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let launcher = fake_scip_python(t.path());
        let bare = std::process::Command::new(&launcher)
            .arg("--version")
            .output()
            .unwrap();
        assert!(!bare.status.success(), "the bare launcher must fail");
        let out = version_probe("scip-python", &launcher)
            .expect("a probe command")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    #[cfg(windows)]
    #[test]
    fn scip_python_without_its_package_cannot_be_probed() {
        let t = tempfile::tempdir().unwrap();
        let launcher = t.path().join("scip-python.cmd");
        std::fs::write(
            &launcher,
            "@exit /b 0
",
        )
        .unwrap();
        assert!(version_probe("scip-python", &launcher).is_none());
    }

    #[test]
    fn other_indexers_run_their_own_launcher() {
        let cmd = version_probe("rust-analyzer", Path::new("ra-launcher")).unwrap();
        assert_eq!(cmd.get_program(), "ra-launcher");
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["--version"]);
    }
}

fn indexer(root: &Path, out: &Path) -> Result<Indexer> {
    let has = |f: &str| root.join(f).is_file();
    if has("Cargo.toml") {
        return Ok(Indexer {
            name: "rust-analyzer scip",
            program: "rust-analyzer",
            args: vec!["scip".into(), root.into(), "--output".into(), out.into()],
            install: INSTALL_INDEXER,
        });
    }
    if has("tsconfig.json") {
        return Ok(Indexer {
            name: "scip-typescript",
            // On Windows npm installs a .cmd launcher; `deep::resolve_tool` finds it through PATHEXT.
            program: "scip-typescript",
            args: vec![
                "index".into(),
                "--no-progress-bar".into(),
                "--output".into(),
                out.into(),
            ],
            install: INSTALL_TS,
        });
    }
    if [
        "pyproject.toml",
        "setup.py",
        "setup.cfg",
        "requirements.txt",
    ]
    .iter()
    .any(|f| has(f))
    {
        let name = root
            .file_name()
            .map_or_else(|| "project".into(), |n| n.to_string_lossy().into_owned());
        let mut args = Vec::new();
        if cfg!(windows) {
            // Resolve the global npm package beside its PATH shim, never from the project being indexed.
            args = deep::resolve_in_env("scip-python", &[root])
                .and_then(|shim| scip_python_loader_args(&shim))
                .with_context(|| INSTALL_PY)?;
        }
        args.extend([
            "index".into(),
            ".".into(),
            "--project-name".into(),
            name.into(),
            // Without it scip-python asks git for a version and, outside a repository, crashes on the first module (#216).
            "--project-version".into(),
            "HEAD".into(),
            "--output".into(),
            out.into(),
        ]);
        return Ok(Indexer {
            name: "scip-python",
            program: if cfg!(windows) { "node" } else { "scip-python" },
            args,
            install: INSTALL_PY,
        });
    }
    if has("package.json") {
        bail!(
            "{}: a JavaScript project needs a tsconfig.json (with allowJs) for Footnote Code; Footnote never writes one into your project",
            root.display()
        );
    }
    bail!(
        "{}: no Cargo.toml, tsconfig.json or Python project file; Footnote Code reads Rust, TypeScript/JavaScript and Python",
        root.display()
    )
}

/// Build the graph of `root` into `db` (written beside it, then renamed: a reader never sees half a graph). The precise pass runs
/// when the project's compiler indexer is installed and succeeds; otherwise the tree-sitter base layer builds the graph and the
/// answer's `upgrade` says what would make it precise (CODE-GRAPH-DESIGN.md section 12). Waits for a running sync of the graph.
pub fn index(root: &Path, db: &Path) -> Result<Value> {
    let _lock = sync::lock(db)?;
    build_locked(root, db, Build::Auto)
}

/// Fast two-speed `code-index`: builds or syncs the parser graph immediately and reports whether a detached `--precise-upgrade`
/// should upgrade it to a compiler graph in the background. Keeps synchronous behavior for `FOOTNOTE_CODE_PARSER=1` and `FOOTNOTE_CODE_SCIP`.
pub fn index_fast(root: &Path, db: &Path) -> Result<(Value, bool)> {
    if std::env::var_os("FOOTNOTE_CODE_PARSER").is_some_and(|v| v == "1") {
        let _lock = sync::lock(db)?;
        return Ok((build_locked(root, db, Build::Parser)?, false));
    }
    if std::env::var_os("FOOTNOTE_CODE_SCIP").is_some() {
        let _lock = sync::lock(db)?;
        return Ok((build_locked(root, db, Build::Auto)?, false));
    }
    let started = Instant::now();
    let _lock = sync::lock(db)?;
    // A warm graph is patched, not rebuilt (#245): check the existing DB before walking the whole repo with
    // `Snapshot::take`. A compiler graph is patched while its indexer is still there, a parser graph always (its files
    // with a stored fact are not read again). `NEEDS_FULL` falls through to the full build below.
    if db.is_file()
        && let Some(warm_paths) = sync::warm_paths(db)
        && let Some(warm) = sync::warm_summary_paths(db, &warm_paths)
        && warm.tracked
    {
        let probe = precise_probe(root, &warm_paths);
        if (warm.origin == "resolved" || (warm.origin == "compiler" && probe.is_ok()))
            && let Ok(sync_res) = sync::sync_patch_locked(root, db)
            && sync_res["sync"] != sync::NEEDS_FULL
            && let Some(after_paths) = sync::warm_paths(db)
            && let Some(after) = sync::warm_summary_paths(db, &after_paths)
            && after.origin == warm.origin
        {
            let compiler = after.origin == "compiler";
            let need_precise = if compiler {
                after.reparsed > 0 || sync_res["changed"].as_u64().unwrap_or(0) > 0
            } else {
                probe.is_ok()
            };
            let mut out = json!({
                "root": root,
                "db": db,
                "indexer": if compiler { "compiler (synced)" } else { "tree-sitter (synced)" },
                "origin": after.origin,
                "also_parsed": 0,
                "files": after.files,
                "symbols": after.symbols,
                "references": after.references,
                "precise_upgrade": if need_precise { "background" } else { "up_to_date" },
                "total_ms": started.elapsed().as_millis(),
            });
            if !compiler && let Err(hint) = &probe {
                // As the full build answers: no compiler indexer, so the answer says what would make the graph precise.
                if let Some(o) = out.as_object_mut() {
                    o.remove("precise_upgrade");
                }
                out["upgrade"] = json!(hint);
            }
            // From the graph, not the sync: "nothing changed" and "stamps refreshed" read no file, yet the cut still holds.
            if let Some(why) = &after.truncated {
                out["truncated"] = json!(sync::truncated_note(why));
            } else if !sync_res["truncated"].is_null() {
                out["truncated"] = sync_res["truncated"].clone();
            }
            return Ok((out, need_precise));
        }
    }
    let snap = sync::Snapshot::take(root);
    let probe = precise_probe(root, &snap.all);
    let mut out = build_locked_with_snap(root, db, Build::Parser, Some(snap))?;
    match probe {
        Ok(()) => {
            out["precise_upgrade"] = json!("background");
            Ok((out, true))
        }
        Err(hint) => {
            out["upgrade"] = json!(hint);
            Ok((out, false))
        }
    }
}

/// Pass 2 of two-speed `code-index`: run compiler indexers without holding `<graph>.lock`, then merge fresh compiler
/// documents under a brief lock without reverting files modified while indexing ran.
pub fn upgrade_precise(root: &Path, db: &Path) -> Result<Value> {
    let Some(_plock) = sync::try_lock_precise(db)? else {
        return Ok(json!({"precise_upgrade": "already running"}));
    };
    if !root.is_dir() || !db.is_file() {
        return Ok(json!({"precise_upgrade": "skipped", "reason": "project or graph removed"}));
    }
    let started = Instant::now();
    let before_sha = sync::read_doc_shas(db);
    let snap_before_all = sync::warm_paths(db)
        .filter(|paths| !paths.is_empty())
        .unwrap_or_else(|| sync::Snapshot::take(root).all);
    let scip_file = std::path::absolute(unique_temp_path(db, "scip")?)?;
    let _scip_guard = TempFileGuard::new(scip_file.clone());
    let (name, scip_docs, report) = match precise(root, &snap_before_all, &scip_file) {
        Ok(res) => res,
        Err(e) => {
            return Ok(json!({"precise_upgrade": "skipped", "reason": format!("{e:#}")}));
        }
    };
    if !root.is_dir() || !db.is_file() {
        return Ok(json!({"precise_upgrade": "skipped", "reason": "project or graph removed"}));
    }
    let _lock = sync::lock(db)?;
    if !root.is_dir() || !db.is_file() {
        return Ok(json!({"precise_upgrade": "skipped", "reason": "project or graph removed"}));
    }
    sweep_temps(db);
    let project = project_name(root);
    let snap_after = sync::Snapshot::take(root);
    let mut store = sync::Store::open(db, false)?;
    let mut parsed = ts::index_with(root, &project, snap_after.all.clone(), &mut store)?;
    let ig = ts::load_footnote_ignore(root);
    let keep = |d: &scip::Document| {
        normalize_rel_path(&d.path).is_ok_and(|p| !ts::is_ignored_rel(&ig, &p))
    };
    let sha_after: HashMap<String, String> = parsed
        .seen
        .iter()
        .map(|s| (s.path.clone(), s.sha.clone()))
        .collect();
    let mut fresh_scip = Vec::new();
    let mut stale_scip = HashSet::new();
    for d in scip_docs.into_iter().filter(keep) {
        let Ok(norm) = normalize_rel_path(&d.path) else {
            continue;
        };
        let same_hash = match (before_sha.get(&norm), sha_after.get(&norm)) {
            (Some(b), Some(a)) => b == a,
            (None, Some(_)) => before_sha.is_empty(),
            _ => before_sha.is_empty() && root.join(&norm).is_file(),
        };
        if same_hash {
            fresh_scip.push(d);
        } else {
            stale_scip.insert(norm);
        }
    }
    if fresh_scip.is_empty() {
        return Ok(json!({
            "precise_upgrade": "skipped",
            "reason": "all compiler files changed during pass",
        }));
    }
    let extra = std::mem::take(&mut parsed.docs);
    let (split, digests) = merge_parser_overlay(&mut fresh_scip, extra, keep);
    let mut out = write_and_replace_locked(BuildWrite {
        root,
        db,
        started,
        snap: &snap_after,
        store: &mut store,
        name,
        docs: fresh_scip,
        origin: "compiler",
        split,
        upgrade: None,
        report,
        parsed: Some(parsed),
        digests,
        parser_failed: None,
        reparsed_paths: &stale_scip,
    })?;
    out["precise_upgrade"] = json!("done");
    Ok(out)
}

/// Fast PATH/marker probe before spawning `--precise-upgrade` (zero subprocesses).
fn precise_probe(root: &Path, files: &[String]) -> std::result::Result<(), String> {
    let all = roots_in(root, files);
    if all.is_empty() {
        return Err(indexer(root, Path::new("x")).err().map_or_else(
            || "no compiler indexer installed".to_string(),
            |e| format!("{e:#}"),
        ));
    }
    let mut first_err: Option<String> = None;
    for sub in all {
        let dir = if sub.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&sub)
        };
        match indexer(&dir, Path::new("x")) {
            Ok(ix) => {
                if deep::resolve_in_env(ix.program, &[&dir, root]).is_some() {
                    return Ok(());
                }
                first_err.get_or_insert_with(|| ix.install.to_string());
            }
            Err(e) => {
                first_err.get_or_insert_with(|| format!("{e:#}"));
            }
        }
    }
    Err(first_err.unwrap_or_else(|| "no compiler indexer installed".to_string()))
}

/// A parser-only build of `root` into `db`, even when a compiler indexer is installed: the reference a synced parser graph
/// must equal (#416), and what `FOOTNOTE_CODE_PARSER=1` makes `index` do.
pub fn index_parser(root: &Path, db: &Path) -> Result<Value> {
    let _lock = sync::lock(db)?;
    build_locked(root, db, Build::Parser)
}

/// Which passes a full build runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Build {
    /// The precise pass when it works, else the parser.
    Auto,
    /// The parser only.
    Parser,
}

/// The project's own package name in parser symbols: the root folder's name.
pub(crate) fn project_name(root: &Path) -> String {
    root.file_name().map_or_else(
        || "project".into(),
        |n| n.to_string_lossy().replace(' ', "_"),
    )
}

/// Rename a finished graph over the old one. Windows refuses while a reader has the old file open, so it retries for up to
/// two seconds (readers hold a graph for one query).
pub(crate) fn replace_db(building: &Path, db: &Path) -> Result<()> {
    let started = Instant::now();
    // Callers hold the graph's lock. A rollback journal left by a stamp refresh that died mid-write belongs to the old file:
    // SQLite would roll it back onto the new one at its next open, so it goes first.
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut p = db.as_os_str().to_owned();
        p.push(suffix);
        let p = PathBuf::from(p);
        if p.is_file() {
            let _ = std::fs::remove_file(p);
        }
    }
    loop {
        match std::fs::rename(building, db) {
            Ok(()) => return Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    && db.is_file()
                    && started.elapsed() < std::time::Duration::from_secs(2) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => return Err(e).with_context(|| format!("replace {}", db.display())),
        }
    }
}

/// `index` with the graph's lock already held (`sync` falls back to it).
pub(crate) fn build_locked(root: &Path, db: &Path, mode: Build) -> Result<Value> {
    build_locked_with_snap(root, db, mode, None)
}

fn build_locked_with_snap(
    root: &Path,
    db: &Path,
    mode: Build,
    pre_snap: Option<sync::Snapshot>,
) -> Result<Value> {
    let started = Instant::now();
    let parent = db.parent().context("database path")?;
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)?;
    }
    let mode = if mode == Build::Auto
        && std::env::var_os("FOOTNOTE_CODE_PARSER").is_some_and(|v| v == "1")
    {
        Build::Parser
    } else {
        mode
    };
    sweep_temps(db);
    let scip_file = std::path::absolute(unique_temp_path(db, "scip")?)?;
    let _scip_guard = TempFileGuard::new(scip_file.clone());
    let project = project_name(root);
    // Folders, candidate files and inputs are stamped before any source is read: a later change shows as out of date.
    let snap = pre_snap.unwrap_or_else(|| sync::Snapshot::take(root));
    let mut store = sync::Store::open(db, true)?;
    // Opt-in overlay: a SCIP index that is already there (rust-analyzer, scip-typescript, scip-python, scip-java) is read as the
    // compiler graph instead of running an indexer; the parser still fills the files it does not cover. A bad file is an error.
    let (ready, mut pre_parsed) = if mode == Build::Parser {
        (Err(anyhow::anyhow!("parser build")), None)
    } else if let Some(f) = std::env::var_os("FOOTNOTE_CODE_SCIP") {
        let bytes = read_index(Path::new(&f), deep::MAX_INDEX_BYTES)
            .with_context(|| format!("FOOTNOTE_CODE_SCIP {}", Path::new(&f).display()))?;
        (
            Ok((
                "existing SCIP index".to_string(),
                scip::read(&bytes)?,
                vec![],
            )),
            None,
        )
    } else {
        // Overlap compiler indexer subprocess (~2-4s) with tree-sitter parsing (~150-300ms).
        std::thread::scope(|scope| {
            let precise_job = scope.spawn(|| precise(root, &snap.all, &scip_file));
            let parsed_res = ts::index_with(root, &project, snap.all.clone(), &mut store);
            let precise_res = precise_job
                .join()
                .map_err(|_| anyhow::anyhow!("compiler indexer thread panicked"))
                .and_then(|r| r);
            (precise_res, Some(parsed_res))
        })
    };
    let ig = ts::load_footnote_ignore(root);
    let keep = |d: &scip::Document| {
        normalize_rel_path(&d.path).is_ok_and(|p| !ts::is_ignored_rel(&ig, &p))
    };
    let (name, mut docs, origin, upgrade, report, mut parsed) = match ready {
        Ok((name, docs, report)) => (name, docs, "compiler", None, report, None),
        Err(e) => {
            let mut p = match pre_parsed.take() {
                Some(res) => res?,
                None => ts::index_with(root, &project, snap.all.clone(), &mut store)?,
            };
            let docs = std::mem::take(&mut p.docs);
            let upgrade = (mode == Build::Auto).then(|| format!("{e:#}"));
            (
                "tree-sitter".into(),
                docs,
                "resolved",
                upgrade,
                vec![],
                Some(p),
            )
        }
    };
    docs.retain(keep);
    let mut parser_failed: Option<String> = None;
    // A mixed project: the precise indexer reads one language; the parser adds every other file, its links graded `resolved`.
    let mut split = docs.len();
    let mut digests = HashMap::new();
    if origin == "compiler" {
        let parsed_res = match pre_parsed.take() {
            Some(res) => res,
            None => ts::index_with(root, &project, snap.all.clone(), &mut store),
        };
        match parsed_res {
            Err(e) => parser_failed = Some(format!("{e:#}")),
            Ok(mut p) => {
                let extra = std::mem::take(&mut p.docs);
                (split, digests) = merge_parser_overlay(&mut docs, extra, keep);
                parsed = Some(p);
            }
        }
    }
    let no_reparsed = HashSet::new();
    write_and_replace_locked(BuildWrite {
        root,
        db,
        started,
        snap: &snap,
        store: &mut store,
        name,
        docs,
        origin,
        split,
        upgrade,
        report,
        parsed,
        digests,
        parser_failed,
        reparsed_paths: &no_reparsed,
    })
}

/// Fold parser documents (`merge_macro_calls`, `merge_test_roles`) onto SCIP-covered files and append uncovered files.
fn merge_parser_overlay(
    docs: &mut Vec<scip::Document>,
    mut extra: Vec<scip::Document>,
    keep: impl Fn(&scip::Document) -> bool,
) -> (usize, HashMap<String, String>) {
    let covered: HashSet<String> = docs
        .iter()
        .filter_map(|d| normalize_rel_path(&d.path).ok())
        .collect();
    extra.retain(keep);
    let digests = sync::digests(&extra);
    let (inside, outside): (Vec<_>, Vec<_>) =
        extra.into_iter().partition(|d| covered.contains(&d.path));
    merge_macro_calls(docs, &inside);
    merge_test_roles(docs, &inside);
    let split = docs.len();
    docs.extend(outside);
    (split, digests)
}

struct BuildWrite<'a> {
    root: &'a Path,
    db: &'a Path,
    started: Instant,
    snap: &'a sync::Snapshot,
    store: &'a mut sync::Store,
    name: String,
    docs: Vec<scip::Document>,
    origin: &'a str,
    split: usize,
    upgrade: Option<String>,
    report: Vec<Value>,
    parsed: Option<ts::Parsed>,
    digests: HashMap<String, String>,
    parser_failed: Option<String>,
    reparsed_paths: &'a HashSet<String>,
}

/// Write a built or precisely upgraded graph into a temp file, record sync metadata/compiler store, and atomically rename.
fn write_and_replace_locked(b: BuildWrite<'_>) -> Result<Value> {
    let also_parsed = b.docs.len() - b.split;
    let indexer_ms = b.started.elapsed().as_millis();
    let building = unique_temp_path(b.db, "building")?;
    let mut building_guard = TempFileGuard::new(building.clone());
    let flags: Vec<bool> = (0..b.docs.len())
        .map(|i| b.origin == "compiler" && i < b.split)
        .collect();
    let truncated = b.parsed.as_ref().and_then(|p| p.truncated);
    let known: HashMap<String, String> = b
        .parsed
        .as_ref()
        .map(|p| {
            p.seen
                .iter()
                .map(|s| (s.path.clone(), s.sha.clone()))
                .collect()
        })
        .unwrap_or_default();
    let counts = write_known(&building, b.root, &b.docs, b.origin, &flags, &known)?;
    // Change tracking needs the parser's view of every file; a compiler graph whose parser pass failed stays untracked.
    if let Some(p) = &b.parsed {
        let sha_of: HashMap<&str, &str> = p
            .seen
            .iter()
            .map(|s| (s.path.as_str(), s.sha.as_str()))
            .collect();
        let mut compiler_docs = Vec::new();
        let rows: Vec<sync::DocRow> = b
            .docs
            .iter()
            .zip(&flags)
            .map(|(d, &compiler)| {
                let path = normalize_rel_path(&d.path).unwrap_or_else(|_| d.path.clone());
                let sha = sha_of.get(path.as_str()).map_or_else(
                    || sync::hash_file(b.root, &path).unwrap_or_default(),
                    |s| (*s).to_string(),
                );
                if compiler {
                    compiler_docs.push((path.clone(), sha.clone(), d));
                }
                sync::DocRow {
                    digest: b.digests.get(&path).cloned().unwrap_or_default(),
                    kind: if compiler {
                        sync::DocKind::Compiler
                    } else if b.reparsed_paths.contains(&path) {
                        sync::DocKind::Reparsed
                    } else {
                        sync::DocKind::Parser
                    },
                    path,
                    sha,
                }
            })
            .collect();
        sync::record(
            &building,
            &sync::Record {
                snapshot: b.snap,
                seen: &p.seen,
                docs: rows,
                precise_at: (b.origin == "compiler").then(footnote_core::now_secs_i64),
                truncated,
            },
        )?;
        b.store.put_compiler(&compiler_docs)?;
        b.store.commit(&p.seen)?;
    } else if let Some(e) = &b.parser_failed {
        // Untracked: syncs back off for `sync::PARSER_RETRY_SECS` instead of rebuilding after every edit or query.
        let c = rusqlite::Connection::open(&building)?;
        c.execute(
            "INSERT OR REPLACE INTO meta VALUES('parser_failed_at', ?1)",
            [footnote_core::now_secs_i64().to_string()],
        )?;
        c.execute(
            "INSERT OR REPLACE INTO meta VALUES('parser_failed', ?1)",
            [e.as_str()],
        )?;
    }
    replace_db(&building, b.db)?;
    building_guard.disarm();
    sync::forget_check(b.db);
    let mut out = json!({"root": b.root, "db": b.db, "indexer": b.name, "origin": b.origin, "also_parsed": also_parsed, "files": counts.0, "symbols": counts.1,
        "references": counts.2, "indexer_ms": indexer_ms, "total_ms": b.started.elapsed().as_millis()});
    if b.store.global_hits() > 0 {
        out["facts_cache_hits"] = json!(b.store.global_hits());
    }
    if let Some(u) = b.upgrade {
        out["upgrade"] = json!(u);
    }
    if let Some(e) = b.parser_failed {
        out["untracked"] = json!(format!(
            "the parser pass failed, so this graph cannot be synced and edits show only as `stale`: {e}"
        ));
    }
    if !b.report.is_empty() {
        out["roots"] = json!(b.report);
    }
    if let Some(why) = truncated {
        out["truncated"] = json!(sync::truncated_note(why));
    }
    Ok(out)
}

/// Where compiler indexers run: the root when it has a marker file, plus every top-level Rust project in a subfolder (a Tauri
/// app's `src-tauri`, `crates/<name>`), so a project whose Rust is not at the top still gets a compiler graph (#218).
pub(crate) fn roots(root: &Path) -> Vec<String> {
    roots_in(root, &ts::candidates(root))
}

/// `roots` over a file list the caller already took (`ts::candidates(root)`), so a build walks the repository once.
pub(crate) fn roots_in(root: &Path, files: &[String]) -> Vec<String> {
    const VENDORED: &[&str] = &[
        "vendor",
        "third_party",
        "dependencies",
        "node_modules",
        "target",
    ];
    let mut cargo: Vec<String> = files
        .iter()
        .filter_map(|p| {
            Some(
                p.strip_suffix("Cargo.toml")?
                    .trim_end_matches('/')
                    .to_string(),
            )
        })
        .filter(|d| {
            d.split('/')
                .all(|s| !s.starts_with('.') && !VENDORED.contains(&s))
        })
        .collect();
    cargo.sort();
    let mut out: Vec<String> = Vec::new();
    for d in cargo {
        // Keep the topmost folder only: a workspace's member crates are indexed with it.
        if !out
            .iter()
            .any(|o| o.is_empty() || d.starts_with(&format!("{o}/")))
        {
            out.push(d);
        }
    }
    if !out.iter().any(String::is_empty) && indexer(root, Path::new("x")).is_ok() {
        out.insert(0, String::new());
    }
    out.truncate(8); // shortcut: 8 roots at most, each a full compiler run; raise when a monorepo needs more.
    out
}

/// The precise pass over every root: each indexer's documents, paths made relative to `root`. Fails only when no root worked.
fn precise(
    root: &Path,
    files: &[String],
    scip_file: &Path,
) -> Result<(String, Vec<scip::Document>, Vec<Value>)> {
    let (mut names, mut docs, mut report, mut first_err) =
        (Vec::new(), Vec::new(), Vec::new(), None);
    let all = roots_in(root, files);
    if all.is_empty() {
        indexer(root, scip_file)?; // no marker anywhere: its message says which files Footnote looks for
    }
    // An indexer that cannot start (not installed, or blocked by Windows Application Control: os error 4551) fails the same
    // way in every root. It is tried once: a blocked build raises one system alert, not one per root.
    let mut cannot_start: Vec<&str> = Vec::new();
    for sub in all {
        let dir = if sub.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&sub)
        };
        let ix = indexer(&dir, scip_file).ok();
        if let Some(ix) = &ix
            && cannot_start.contains(&ix.name)
        {
            report.push(json!({"root": sub, "error": format!("{} not run again: it could not start in an earlier root", ix.name)}));
            continue;
        }
        match precise_at(root, &dir, scip_file) {
            Ok((name, found)) => {
                report.push(json!({"root": sub, "indexer": name, "files": found.len()}));
                if !names.contains(&name) {
                    names.push(name);
                }
                docs.extend(found.into_iter().filter_map(|mut d| {
                    let norm = normalize_rel_path(&d.path).ok()?;
                    d.path = if sub.is_empty() {
                        norm
                    } else {
                        format!("{sub}/{norm}")
                    };
                    Some(d)
                }));
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if let Some(ix) = ix
                    && (msg == ix.install || msg.contains("os error 4551"))
                {
                    cannot_start.push(ix.name);
                }
                report.push(json!({"root": sub, "error": msg}));
                first_err.get_or_insert(e);
            }
        }
    }
    if names.is_empty() {
        return Err(first_err.unwrap_or_else(|| anyhow::anyhow!("no compiler indexer ran")));
    }
    Ok((names.join(" + "), docs, report))
}

/// scip-python asks for `python3` first, and on Windows that is often the Microsoft Store stub, which exits 9009 (#332). When it
/// does not run, the PATH for scip-python without the stub's folder, so it falls back to `python`; otherwise nothing changes.
fn without_python_stub() -> Option<std::ffi::OsString> {
    if !cfg!(windows) {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    let dirs: Vec<_> = std::env::split_paths(&path).collect();
    // Absolute entries only: a relative one would run a `python3.exe` from the project being indexed.
    let stub = dirs
        .iter()
        .find(|d| d.is_absolute() && d.join("python3.exe").is_file())?;
    let runs = deep::run_limited(
        std::process::Command::new(stub.join("python3.exe")).args(["-c", "pass"]),
        std::time::Duration::from_secs(30),
    )
    .is_ok_and(|o| o.status.success());
    (!runs).then(|| std::env::join_paths(dirs.iter().filter(|d| *d != stub)).ok())?
}

/// Ancestor directories from `root` up to `project` inclusive, never stepping above `project`.
fn ancestors_up_to(project: &Path, root: &Path) -> Vec<PathBuf> {
    let walk = |base: &Path, leaf: &Path| -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let mut cur = Some(leaf);
        while let Some(dir) = cur {
            dirs.push(dir.to_path_buf());
            if dir == base {
                break;
            }
            cur = dir.parent();
        }
        dirs
    };
    if root.starts_with(project) {
        return walk(project, root);
    }
    if let (Ok(canon_project), Ok(canon_root)) = (project.canonicalize(), root.canonicalize())
        && canon_root.starts_with(&canon_project)
    {
        return walk(&canon_project, &canon_root);
    }
    vec![root.to_path_buf()]
}

/// Whether a directory entry exists at `path` (without following symlinks, treating non-`NotFound` errors as present).
fn path_entry_exists(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// Remove `path` only when it is a plain non-symlink regular file (never touching directories, symlinks, or junctions).
fn remove_created_plain_file(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        let ft = meta.file_type();
        if !ft.is_symlink() && ft.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Isolation decisions for `rust-analyzer scip` Cargo artifacts (#616).
#[derive(Debug, Clone, PartialEq, Eq)]
struct CargoIsolationPlan {
    isolate_target: bool,
    isolate_lockfile: bool,
    fallback_lockfiles: Vec<PathBuf>,
}

impl CargoIsolationPlan {
    fn for_root(
        project: &Path,
        root: &Path,
        cargo_target_dir: Option<&std::ffi::OsStr>,
        cargo_lockfile_path: Option<&std::ffi::OsStr>,
    ) -> Self {
        let dirs = ancestors_up_to(project, root);
        let target_env_set = cargo_target_dir.is_some_and(|v| !v.is_empty());
        let lockfile_env_set = cargo_lockfile_path.is_some_and(|v| !v.is_empty());
        let has_target = dirs.iter().any(|d| d.join("target").is_dir());
        let has_lockfile = dirs
            .iter()
            .any(|d| path_entry_exists(&d.join("Cargo.lock")));
        let isolate_target = !target_env_set && !has_target;
        let isolate_lockfile = !lockfile_env_set && !has_lockfile;
        let fallback_lockfiles = if isolate_lockfile {
            dirs.into_iter().map(|d| d.join("Cargo.lock")).collect()
        } else {
            Vec::new()
        };
        Self {
            isolate_target,
            isolate_lockfile,
            fallback_lockfiles,
        }
    }
}

/// Temporary `CARGO_TARGET_DIR` / `CARGO_RESOLVER_LOCKFILE_PATH` environment and RAII fallback cleanup (#616).
struct CargoIsolationGuard {
    _temp_dir: Option<tempfile::TempDir>,
    target_dir: Option<PathBuf>,
    lockfile_path: Option<PathBuf>,
    fallback_lockfiles: Vec<PathBuf>,
}

impl CargoIsolationGuard {
    fn prepare(
        project: &Path,
        root: &Path,
        cargo_target_dir: Option<&std::ffi::OsStr>,
        cargo_lockfile_path: Option<&std::ffi::OsStr>,
    ) -> Result<Self> {
        let plan =
            CargoIsolationPlan::for_root(project, root, cargo_target_dir, cargo_lockfile_path);
        if !plan.isolate_target && !plan.isolate_lockfile {
            return Ok(Self {
                _temp_dir: None,
                target_dir: None,
                lockfile_path: None,
                fallback_lockfiles: Vec::new(),
            });
        }
        let temp_dir = tempfile::Builder::new()
            .prefix("footnote-ra-")
            .tempdir()
            .context("create temp dir for rust-analyzer")?;
        let target_dir = plan.isolate_target.then(|| temp_dir.path().join("target"));
        let lockfile_path = plan
            .isolate_lockfile
            .then(|| temp_dir.path().join("Cargo.lock"));
        Ok(Self {
            _temp_dir: Some(temp_dir),
            target_dir,
            lockfile_path,
            fallback_lockfiles: plan.fallback_lockfiles,
        })
    }

    fn apply(&self, cmd: &mut std::process::Command) {
        if let Some(target_dir) = &self.target_dir {
            cmd.env("CARGO_TARGET_DIR", target_dir);
        }
        if let Some(lockfile_path) = &self.lockfile_path {
            cmd.env("CARGO_RESOLVER_LOCKFILE_PATH", lockfile_path);
        }
    }
}

impl Drop for CargoIsolationGuard {
    fn drop(&mut self) {
        for path in &self.fallback_lockfiles {
            remove_created_plain_file(path);
        }
    }
}

/// One compiler indexer run in `root`, its SCIP output read back.
fn precise_at(
    project: &Path,
    root: &Path,
    scip_file: &Path,
) -> Result<(&'static str, Vec<scip::Document>)> {
    precise_at_with_cargo_env(
        project,
        root,
        scip_file,
        std::env::var_os("CARGO_TARGET_DIR").as_deref(),
        std::env::var_os("CARGO_RESOLVER_LOCKFILE_PATH").as_deref(),
    )
}

fn precise_at_with_cargo_env(
    project: &Path,
    root: &Path,
    scip_file: &Path,
    cargo_target_dir: Option<&std::ffi::OsStr>,
    cargo_lockfile_path: Option<&std::ffi::OsStr>,
) -> Result<(&'static str, Vec<scip::Document>)> {
    let _scip_cleanup = TempFileGuard::new(scip_file.to_path_buf());
    let ix = indexer(root, scip_file)?;
    // Resolved from PATH here, never by the OS from the project's folder (#272); a missing one is the "not installed" answer.
    let Some(program) = deep::resolve_in_env(ix.program, &[root, project]) else {
        bail!(ix.install);
    };
    let mut cmd = std::process::Command::new(program);
    cmd.args(&ix.args).current_dir(root);
    apply_indexer_env(&mut cmd, ix.name);
    let _cargo_isolation = if ix.name == "rust-analyzer scip" {
        let guard =
            CargoIsolationGuard::prepare(project, root, cargo_target_dir, cargo_lockfile_path)?;
        guard.apply(&mut cmd);
        Some(guard)
    } else {
        None
    };
    let out = deep::run_limited(&mut cmd, deep::timeout());
    let out = match out {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(ix.install),
        r => r.with_context(|| format!("run {}", ix.name))?,
    };
    // rustup's proxy exists but the component is missing: it exits with "Unknown binary 'rust-analyzer'".
    if !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("Unknown binary") {
        bail!(ix.install);
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = if err.trim().is_empty() {
            String::from_utf8_lossy(&out.stdout).into_owned()
        } else {
            err.into_owned()
        };
        bail!("{} failed: {}", ix.name, msg.trim());
    }
    // The index is data from another program: refuse a huge one, and a bad one is an error the caller reports (never a panic).
    let bytes = read_index(scip_file, deep::MAX_INDEX_BYTES)
        .with_context(|| format!("{} index {}", ix.name, scip_file.display()))?;
    Ok((ix.name, scip::read(&bytes)?))
}

/// The bytes of a SCIP index, read whole into memory, so refused over `max`. Only a regular file is opened (a FIFO would
/// block the open, `/dev/zero` never ends), a huge one is refused from its size without a read, and the read stops past
/// `max` should the file grow in between. The check and the open are two steps: a FIFO swapped in between would still
/// block the open.
fn read_index(path: &Path, max: u64) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        bail!("an index must be a regular file");
    }
    let size = meta.len();
    if size > max {
        bail!("an index of {size} bytes, over the {max} byte limit");
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    std::fs::File::open(path)?
        .take(max.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        bail!("an index over the {max} byte limit");
    }
    Ok(bytes)
}

/// `write_known` with nothing known: every file is checked and hashed again.
#[cfg(test)]
fn write(
    db: &Path,
    root: &Path,
    docs: &[scip::Document],
    origin: &str,
    compiler: &[bool], // per document: from the compiler's index; the others' links are graded `resolved`
) -> Result<(usize, usize, usize)> {
    write_known(db, root, docs, origin, compiler, &HashMap::new())
}

/// `write`, where `known` maps the files the parser has just read (through the same link and root checks) to their hash, so
/// they are not opened again.
fn write_known(
    db: &Path,
    root: &Path,
    docs: &[scip::Document],
    origin: &str,
    compiler: &[bool],
    known: &HashMap<String, String>,
) -> Result<(usize, usize, usize)> {
    let mut c = Connection::open(db)?;
    // `.building` is disposable and atomically renamed into `db` only after commit, so skip journal/fsync overhead.
    c.execute_batch(
        "PRAGMA synchronous = OFF; PRAGMA journal_mode = OFF; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -64000; PRAGMA locking_mode = EXCLUSIVE;",
    )?;
    let (tables_sql, indexes_sql): (Vec<&str>, Vec<&str>) = SCHEMA
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .partition(|s| !s.starts_with("CREATE INDEX"));
    c.execute_batch(&tables_sql.join(";"))?;
    let tx = c.transaction()?;
    tx.execute(
        "INSERT INTO meta VALUES('root', ?1)",
        [root.to_string_lossy()],
    )?;
    tx.execute("INSERT INTO meta VALUES('origin', ?1)", [origin])?;
    let mut names: HashMap<&str, (&str, &str)> = HashMap::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut valid_docs: Vec<(bool, &scip::Document, String, String)> = Vec::new();
    let canon_root = std::fs::canonicalize(root).ok();
    for (di, d) in docs.iter().enumerate() {
        let known = normalize_rel_path(&d.path)
            .ok()
            .and_then(|rel| known.get(&rel).map(|sha| (rel, sha.clone())));
        let Some((rel, sha)) =
            known.or_else(|| validate_scip_doc(root, canon_root.as_deref(), &d.path))
        else {
            continue;
        };
        if !seen_paths.insert(rel.clone()) {
            continue;
        }
        for s in &d.symbols {
            names.insert(&s.symbol, (&s.display_name, &s.signature));
        }
        valid_docs.push((compiler.get(di).copied().unwrap_or(false), d, rel, sha));
    }
    let (mut ids, mut file_ids) = (HashMap::<&str, i64>::new(), Vec::new());
    // Each file in `tests/` is its own crate, and rust-analyzer names its items without the file (`demo 0.1.0 run().`), so
    // two test files with a `fn run` define the same symbol (#197). Each definition is kept, per file, and a reference goes to
    // the one in its own file first.
    let mut own = HashMap::<(usize, &str), i64>::new();
    {
        let mut add_file = tx.prepare("INSERT INTO files(path, sha256) VALUES(?1, ?2)")?;
        let mut add_sym = tx.prepare(
            "INSERT INTO symbols(scip, name, kind, signature, file_id, line, end_line) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        )?;
        for (di, (_, d, rel, sha)) in valid_docs.iter().enumerate() {
            add_file.execute(params![rel, sha])?;
            let file = tx.last_insert_rowid();
            file_ids.push(file);
            let file_members = members(d);
            for o in d
                .occurrences
                .iter()
                .filter(|o| o.roles & scip::DEFINITION != 0 && !o.symbol.starts_with("local "))
            {
                if own.contains_key(&(di, o.symbol.as_str())) {
                    continue;
                }
                // Already defined in another file: stored again under a name that carries this file.
                let scip = if ids.contains_key(o.symbol.as_str()) {
                    format!("{} @{}", o.symbol, rel)
                } else {
                    o.symbol.clone()
                };
                let (display, signature) =
                    names.get(o.symbol.as_str()).copied().unwrap_or(("", ""));
                let name = if display.is_empty() {
                    short_name(&o.symbol, &file_members)
                } else {
                    display.to_string()
                };
                let sym_kind = if o.roles & scip::TEST != 0 {
                    "test"
                } else {
                    kind(&o.symbol)
                };
                let end = o.enclosing.unwrap_or(o.range)[2];
                add_sym.execute(params![
                    scip,
                    name,
                    sym_kind,
                    signature,
                    file,
                    line_of(o.range[0]),
                    line_of(end)
                ])?;
                let id = tx.last_insert_rowid();
                ids.entry(&o.symbol).or_insert(id);
                own.insert((di, &o.symbol), id);
            }
        }
    }
    let mut refs = 0;
    let ours: std::collections::HashSet<&str> =
        ids.keys().filter_map(|s| package(s).map(|p| p.0)).collect();
    let mut outside: HashMap<(i64, &str, &str), i64> = HashMap::new();
    {
        let mut add = tx.prepare("INSERT INTO refs VALUES(?1, ?2, ?3, ?4, ?5)")?;
        let mut guess = tx.prepare("INSERT INTO guesses VALUES(?1, ?2, ?3, ?4, ?5)")?;
        let mut miss = tx.prepare("INSERT INTO unresolved VALUES(?1, ?2, ?3, ?4, ?5)")?;
        for (i, ((from_base, d, _, _), &file)) in valid_docs.iter().zip(&file_ids).enumerate() {
            let origin = if *from_base { origin } else { "resolved" };
            // Items of this file that can hold a reference (not the module itself), innermost found by the smallest span.
            let items: Vec<(&str, [i32; 4])> = d
                .occurrences
                .iter()
                .filter(|o| {
                    o.roles & scip::DEFINITION != 0
                        && kind(&o.symbol) != "module"
                        && !o.symbol.starts_with("local ")
                })
                .filter_map(|o| o.enclosing.map(|e| (o.symbol.as_str(), e)))
                .collect();
            let span_index = SpanIndex::new(&items);
            let mut ref_occs = Vec::new();
            let mut ref_ranges = Vec::new();
            for o in d
                .occurrences
                .iter()
                .filter(|o| o.roles & scip::DEFINITION == 0)
            {
                let Some(&target) = own
                    .get(&(i, o.symbol.as_str()))
                    .or_else(|| ids.get(o.symbol.as_str()))
                else {
                    // A reference into another package (not a bare path to it): kept as a count for the architecture map.
                    if let Some((pkg, ver)) = package(&o.symbol)
                        .filter(|p| !ours.contains(p.0) && kind(&o.symbol) != "module")
                    {
                        *outside.entry((file, pkg, ver)).or_default() += 1;
                    }
                    continue;
                };
                ref_occs.push((o, target));
                ref_ranges.push(o.range);
            }
            let ref_callers = span_index.resolve_ranges(&ref_ranges);
            for ((o, target), caller_sym) in ref_occs.into_iter().zip(ref_callers) {
                let caller =
                    caller_sym.and_then(|s| own.get(&(i, s)).or_else(|| ids.get(s)).copied());
                // A lower-tier guess: stored apart, so every default query is unchanged by it.
                if o.roles & scip::GUESS != 0 {
                    guess.execute(params![target, file, line_of(o.range[0]), caller, o.rule])?;
                    continue;
                }
                // A call inside macro arguments came from the parser: graded `resolved` even in a compiler file (#197);
                // a dynamic COBOL literal assignment keeps its `propagated_literal` tag (#292).
                let origin = if o.roles & scip::MACRO_ARG != 0 {
                    "resolved"
                } else if o.roles & scip::PROPAGATED_LITERAL != 0 {
                    "propagated_literal"
                } else if o.roles & scip::WRITE_ACCESS != 0 {
                    "write"
                } else if o.roles & scip::READ_ACCESS != 0 {
                    "read"
                } else {
                    origin
                };
                add.execute(params![target, file, line_of(o.range[0]), caller, origin])?;
                refs += 1;
            }
            // Calls the parser could not resolve, each with the item that holds it (by line) and same-named project definitions.
            let unres_lines: Vec<i64> =
                d.unresolved.iter().map(|u| i64::from(u.line) - 1).collect();
            let unres_callers = span_index.resolve_lines(&unres_lines);
            for (u, caller_sym) in d.unresolved.iter().zip(unres_callers) {
                let caller =
                    caller_sym.and_then(|s| own.get(&(i, s)).or_else(|| ids.get(s)).copied());
                miss.execute(params![
                    file,
                    u.line,
                    caller,
                    u.name,
                    u.candidates.join(",")
                ])?;
            }
        }
    }
    {
        let mut add_out = tx.prepare("INSERT INTO outside VALUES(?1, ?2, ?3, ?4)")?;
        for ((file, pkg, ver), n) in outside {
            add_out.execute(params![file, pkg, ver, n])?;
        }
    }
    if !indexes_sql.is_empty() {
        tx.execute_batch(&indexes_sql.join(";"))?;
    }
    tx.commit()?;
    Ok((valid_docs.len(), ids.len(), refs))
}

/// A symbol's 1-based inclusive line span inside a file, used to annotate search matches (#382).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolSpan {
    pub name: String,
    pub kind: String,
    pub line: i64,
    pub end_line: i64,
}

/// Map normalized relative file paths to their non-module symbols (line-ordered) from an indexed code graph (#382).
/// Returns an empty map if the code graph does not exist or cannot be queried.
#[must_use]
pub fn enclosing_symbols(
    db: &Path,
    paths: &[String],
) -> std::collections::HashMap<String, Vec<SymbolSpan>> {
    let mut out = std::collections::HashMap::new();
    if paths.is_empty() || !db.is_file() {
        return out;
    }
    let Ok(c) = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return out;
    };
    let want: std::collections::BTreeSet<String> =
        paths.iter().map(|p| p.replace('\\', "/")).collect();
    // One query for all the paths; `s.id` last keeps same-line definitions in the order the per-path index scan gave them.
    let Ok(mut stmt) = c.prepare(
        "SELECT f.path, s.name, s.kind, s.line, s.end_line
         FROM files f
         JOIN symbols s ON s.file_id = f.id
         WHERE f.path IN (SELECT value FROM json_each(?1)) AND s.kind != 'module'
         ORDER BY f.path, s.line, s.id",
    ) else {
        return out;
    };
    let Ok(list) = serde_json::to_string(&want) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([&list], |r| {
        Ok((
            r.get::<_, String>(0)?,
            SymbolSpan {
                name: r.get(1)?,
                kind: r.get(2)?,
                line: r.get(3)?,
                end_line: r.get(4)?,
            },
        ))
    }) else {
        return out;
    };
    for (path, span) in rows.flatten() {
        out.entry(path).or_default().push(span);
    }
    out
}

/// A file's definitions in line order (see `outline_inner`), with the graph's `graph` block (#415).
pub fn outline(db: &Path, path: &str) -> Result<Value> {
    annotated(db, outline_inner(db, path))
}

/// A file's definitions in line order, each with kind, signature and line range (#240): what an agent reads before
/// opening a large file, so it can read one function instead of the whole file.
fn outline_inner(db: &Path, path: &str) -> Result<Value> {
    outline_in(&open_reader(db)?, path)
}

/// The graph at `db`, opened read-only once for several [`outline_in`] and [`lookup_in`] calls (what `footnote pack` makes
/// for each target file and symbol).
pub fn open_reader(db: &Path) -> Result<Connection> {
    let c = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| missing_graph_message(db))?;
    let _ = c.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA cache_size = -16000;");
    Ok(c)
}

/// The error for a query on a graph that does not exist yet, shared by every read-only open.
pub(crate) fn missing_graph_message(db: &Path) -> String {
    format!(
        "no code graph at {}; run `footnote code-index` first",
        db.display()
    )
}

/// [`outline`] on an open graph, without the `graph` block.
pub fn outline_in(c: &Connection, path: &str) -> Result<Value> {
    let path = path.replace('\\', "/");
    let mut s = c.prepare(
        "SELECT s.name, s.kind, s.signature, s.line, s.end_line FROM files f JOIN symbols s ON s.file_id = f.id
         WHERE f.path = ?1 AND s.kind != 'module' ORDER BY s.line",
    )?;
    let symbols: Vec<Value> = s
        .query_map([&path], |r| {
            Ok(json!({"name": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?,
                "signature": r.get::<_, String>(2)?, "lines": [r.get::<_, i64>(3)?, r.get::<_, i64>(4)?]}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({"path": path, "symbols": symbols}))
}

/// Distinct repo-relative file paths that reference any non-module symbol defined in `path` (#513).
pub fn file_dependents(db: &Path, path: &str, limit: usize) -> Result<Vec<String>> {
    if limit == 0 {
        return Ok(vec![]);
    }
    file_dependents_in(&open_reader(db)?, path, limit)
}

/// [`file_dependents`] on an already-open read-only code-graph connection.
pub fn file_dependents_in(c: &Connection, path: &str, limit: usize) -> Result<Vec<String>> {
    if limit == 0 {
        return Ok(vec![]);
    }
    let path = path.replace('\\', "/");
    let mut s = c.prepare_cached(
        "SELECT DISTINCT rf.path
         FROM files f
         JOIN symbols s ON s.file_id = f.id
         JOIN refs r ON r.symbol_id = s.id
         JOIN files rf ON rf.id = r.file_id
         WHERE f.path = ?1 AND rf.path != f.path AND s.kind != 'module'
         ORDER BY rf.path
         LIMIT ?2",
    )?;
    let rows = s.query_map(rusqlite::params![path, limit as i64], |r| {
        Ok(r.get::<_, String>(0)?.replace('\\', "/"))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LookupMode {
    Full,
    Targeted,
    Summary,
}

/// Definitions named `name`, each with signature, place, callers and callees. `stale` lists answer files changed since indexing.
pub fn lookup(db: &Path, name: &str, limit: usize) -> Result<Value> {
    annotated(db, lookup_symbols(db, name, limit, LookupMode::Full))
}

/// An answer with the graph's `graph` block: when it was built and what it does not show yet, even when no changed file is
/// in the answer (#415).
fn annotated(db: &Path, v: Result<Value>) -> Result<Value> {
    let mut v = v?;
    sync::annotate(db, &mut v);
    Ok(v)
}

/// The same candidates as a normal lookup, with qualified names and bounded edge previews.
pub fn lookup_targeted(db: &Path, name: &str, limit: usize) -> Result<Value> {
    annotated(db, lookup_symbols(db, name, limit, LookupMode::Targeted))
}

/// Lightweight definition summary (`kind`, `name`, `path`, `lines`, `signature`, `references`) without
/// querying `callers`, `callees`, `guesses`, or hashing source files on disk for `stale` (#209).
pub fn lookup_summary(db: &Path, name: &str, limit: usize) -> Result<Value> {
    lookup_symbols(db, name, limit, LookupMode::Summary)
}

fn lookup_symbols(db: &Path, name: &str, limit: usize, mode: LookupMode) -> Result<Value> {
    lookup_conn(
        &open_reader(db)?,
        name,
        limit,
        mode,
        mode != LookupMode::Summary,
    )
}

/// [`lookup`] on an open graph, without the `graph` block and without hashing answer files for `stale` (left empty): for
/// callers that read only the `symbols`.
pub fn lookup_in(c: &Connection, name: &str, limit: usize) -> Result<Value> {
    lookup_conn(c, name, limit, LookupMode::Full, false)
}

fn lookup_conn(
    c: &Connection,
    name: &str,
    limit: usize,
    mode: LookupMode,
    with_stale: bool,
) -> Result<Value> {
    let root: String = c.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0))?;
    let mut defs = c.prepare_cached(&format!(
        "SELECT {} FROM symbols s JOIN files f ON f.id = s.file_id
         WHERE s.name = ?1 AND s.kind != 'module' ORDER BY f.path, s.line LIMIT 10",
        lookup_shape::DEF_COLUMNS
    ))?;
    let mut paths = Vec::new();
    let mut found = Vec::new();
    for def in defs.query_map([name], lookup_shape::Def::from_row)? {
        let def = def?;
        if mode == LookupMode::Summary {
            found.push(json!({
                "name": def.name,
                "kind": def.kind,
                "signature": def.signature,
                "path": def.path,
                "lines": [def.line, def.end],
                "references": lookup_shape::ref_count(c, def.id)?,
            }));
            continue;
        }
        let (callers, callees) = lookup_shape::symbol_edges(c, def.id, limit)?;
        paths.push(def.path.clone());
        paths.extend(
            callers
                .iter()
                .filter_map(|v| v["path"].as_str().map(str::to_string)),
        );
        found.push(if mode == LookupMode::Targeted {
            lookup_shape::targeted_hit(&def, &callers, &callees)
        } else {
            lookup_shape::full_hit(c, &def, callers, callees, limit)?
        });
    }
    let mut stale = Vec::new();
    if with_stale {
        paths.sort();
        paths.dedup();
        // The same check as `read::lookup_with_stats`, with nothing read yet.
        let guard = read::GuardCtx::new(Path::new(&root));
        stale = read::stale_paths(c, &paths, &std::collections::BTreeMap::new(), &guard)?;
    }
    Ok(json!({"root": root, "origin": origin(c)?, "symbols": found, "stale": stale}))
}

/// Guessed callers of one symbol (the `guesses` table; empty when the graph was built without guesses or before they existed).
pub(crate) fn edges_rule(c: &Connection, id: i64, limit: usize) -> Vec<Value> {
    let Ok(mut q) = c.prepare_cached(
        "SELECT coalesce(s.name, ''), f.path, g.line, g.rule FROM guesses g JOIN files f ON f.id = g.file_id
         LEFT JOIN symbols s ON s.id = g.caller_id WHERE g.symbol_id = ?1 ORDER BY f.path, g.line LIMIT ?2",
    ) else {
        return vec![];
    };
    q.query_map(params![id, limit as i64], |r| {
        Ok(json!({"name": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?, "line": r.get::<_, i64>(2)?,
            "rule": r.get::<_, String>(3)?}))
    })
    .map(|rows| rows.flatten().collect())
    .unwrap_or_default()
}

/// Calls the parser could not resolve (see `unresolved_inner`), with the graph's `graph` block (#415).
pub fn unresolved(db: &Path, target: &str, limit: usize) -> Result<Value> {
    annotated(db, unresolved_inner(db, target, limit))
}

/// Calls the parser could not resolve, for a file (its path) or a symbol (the item holding the calls): the call site and the
/// project definitions with the same name, none when the callee lives outside the project. Where an agent falls back to grep.
fn unresolved_inner(db: &Path, target: &str, limit: usize) -> Result<Value> {
    let c = open_reader(db)?;
    let path = target.replace('\\', "/");
    let mut q = c
        .prepare(
            "SELECT path, line, name, caller, candidates FROM (
                SELECT u.rowid AS rid, f.path AS path, u.line AS line, u.name AS name, coalesce(s.name, '') AS caller, u.candidates AS candidates
                FROM files f
                JOIN unresolved u ON u.file_id = f.id
                LEFT JOIN symbols s ON s.id = u.caller_id
                WHERE f.path = ?1
                UNION
                SELECT u.rowid AS rid, f.path AS path, u.line AS line, u.name AS name, s.name AS caller, u.candidates AS candidates
                FROM symbols s
                JOIN unresolved u ON u.caller_id = s.id
                JOIN files f ON f.id = u.file_id
                WHERE s.name = ?2
             ) ORDER BY path, line LIMIT ?3",
        )
        .context("this graph has no unresolved-call report; run `footnote code-index` again")?;
    let total: i64 = c.query_row(
        "SELECT count(*) FROM (
            SELECT u.rowid FROM files f JOIN unresolved u ON u.file_id = f.id WHERE f.path = ?1
            UNION
            SELECT u.rowid FROM symbols s JOIN unresolved u ON u.caller_id = s.id WHERE s.name = ?2
         )",
        params![path, target],
        |r| r.get(0),
    )?;
    let calls: Vec<Value> = q
        .query_map(params![path, target, limit as i64], |r| {
            let cands: String = r.get(4)?;
            Ok(json!({"path": r.get::<_, String>(0)?, "line": r.get::<_, i64>(1)?, "name": r.get::<_, String>(2)?,
                "in": r.get::<_, String>(3)?,
                "candidates": cands.split(',').filter(|x| !x.is_empty()).collect::<Vec<_>>()}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(
        json!({"target": target, "origin": origin(&c)?, "total": total, "unresolved": calls,
        "note": "calls the graph could not link; `candidates` are project definitions with that name (grep them), none means the callee is outside the project"}),
    )
}

fn is_test_mod_segment(seg: &str) -> bool {
    matches!(seg, "test" | "tests") || seg.ends_with("_test") || seg.ends_with("_tests")
}

fn scip_has_test_module(scip: &str) -> bool {
    if scip.starts_with("treesitter ") {
        return false;
    }
    let Some(desc) = scip.splitn(5, ' ').nth(4) else {
        return false;
    };
    let desc = desc.split(" @").next().unwrap_or(desc);
    // Strip signature/method parens first so Java parameter types like `(Lcom/example/test/Config;)` do not match.
    let head = desc.split('(').next().unwrap_or(desc);
    let Some((prefix, _)) = head.rsplit_once('/') else {
        return false;
    };
    prefix
        .split('/')
        .map(|s| s.trim_matches('`'))
        .any(is_test_mod_segment)
}

fn is_test_caller(file: &str, name: &str, kind: &str, scip: Option<&str>) -> bool {
    kind == "test"
        || file
            .split('/')
            .any(|p| p == "tests" || p == "test" || p == "__tests__")
        || file.contains(".test.")
        || file.contains("_test.")
        || file.contains("_tests.")
        || name.starts_with("test_")
        || scip.is_some_and(scip_has_test_module)
}

struct ImpactCaller {
    level: usize,
    name: String,
    kind: String,
    path: String,
    line: i64,
    call_line: i64,
    origin: String,
    is_test: bool,
    seed_ids: Vec<i64>,
}

impl ImpactCaller {
    fn to_json(&self) -> Value {
        json!({
            "level": self.level,
            "name": self.name,
            "kind": self.kind,
            "path": self.path,
            "line": self.line,
            "call_line": self.call_line,
            "origin": self.origin,
        })
    }
}

/// One caller row of the impact walk: caller id, name, kind, file path, line, first call line, origin, file id, scip.
type ImpactRow = (
    Option<i64>,
    Option<String>,
    Option<String>,
    String,
    Option<i64>,
    i64,
    String,
    i64,
    Option<String>,
);

/// What the impact walk has seen so far, and what it keeps of each caller row.
struct ImpactWalk<'c> {
    mod_q: rusqlite::CachedStatement<'c>,
    rust_test_mod_spans: HashMap<i64, Vec<(i64, i64)>>,
    seen_syms: HashSet<i64>,
    caller_idx: HashMap<i64, usize>,
    file_ref_idx: HashMap<(i64, String), usize>,
    callers: Vec<ImpactCaller>,
    graded: (usize, usize),
}

impl ImpactWalk<'_> {
    /// Take one caller row found at `level`: a caller not seen before joins `callers` (and `next`, the next level's
    /// frontier); file-scoped references are kept once per file and origin.
    fn take(
        &mut self,
        level: usize,
        root_seed: i64,
        row: ImpactRow,
        next: &mut Vec<(i64, i64)>,
    ) -> Result<()> {
        let (caller_id, cs_name, cs_kind, path, cs_line, call_line, edge_origin, file_id, cs_scip) =
            row;
        let file = path.replace('\\', "/");
        let mut sym_key: Option<i64> = None;
        let mut file_key: Option<(i64, String)> = None;
        let (cname, ckind, line, is_test) =
            if let (Some(cid), Some(cname), Some(ckind)) = (caller_id, cs_name, cs_kind) {
                if !self.seen_syms.insert(cid) {
                    if let Some(&idx) = self.caller_idx.get(&cid)
                        && !self.callers[idx].seed_ids.contains(&root_seed)
                    {
                        self.callers[idx].seed_ids.push(root_seed);
                    }
                    return Ok(());
                }
                let line = cs_line.unwrap_or(call_line);
                let mut test = is_test_caller(&file, &cname, &ckind, cs_scip.as_deref());
                if !test && file.ends_with(".rs") {
                    let spans = match self.rust_test_mod_spans.entry(file_id) {
                        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::hash_map::Entry::Vacant(e) => {
                            let loaded = self
                                .mod_q
                                .query_map([file_id], |r| {
                                    Ok((
                                        r.get::<_, String>(0)?,
                                        r.get::<_, Option<i64>>(1)?,
                                        r.get::<_, Option<i64>>(2)?,
                                    ))
                                })?
                                .filter_map(|row| match row {
                                    Ok((name, Some(start), Some(end)))
                                        if is_test_mod_segment(&name) && start <= end =>
                                    {
                                        Some((start, end))
                                    }
                                    _ => None,
                                })
                                .collect::<Vec<_>>();
                            e.insert(loaded)
                        }
                    };
                    test = spans
                        .iter()
                        .any(|&(start, end)| start <= line && line <= end);
                }
                next.push((cid, root_seed));
                sym_key = Some(cid);
                (cname, ckind, line, test)
            } else {
                let key = (file_id, edge_origin.clone());
                if let Some(&idx) = self.file_ref_idx.get(&key) {
                    if !self.callers[idx].seed_ids.contains(&root_seed) {
                        self.callers[idx].seed_ids.push(root_seed);
                    }
                    return Ok(());
                }
                let test = is_test_caller(&file, "<top-level>", "file", None);
                file_key = Some(key);
                (
                    "<top-level>".to_string(),
                    "file".to_string(),
                    call_line,
                    test,
                )
            };
        if edge_origin == "compiler" {
            self.graded.0 += 1;
        } else {
            self.graded.1 += 1;
        }
        let idx = self.callers.len();
        self.callers.push(ImpactCaller {
            level,
            name: cname,
            kind: ckind,
            path: file,
            line,
            call_line,
            origin: edge_origin,
            is_test,
            seed_ids: vec![root_seed],
        });
        if let Some(cid) = sym_key {
            self.caller_idx.insert(cid, idx);
        }
        if let Some(key) = file_key {
            self.file_ref_idx.insert(key, idx);
        }
        Ok(())
    }
}

/// The caller columns of a row of the impact queries, from column `at`.
fn impact_row(r: &rusqlite::Row, at: usize) -> rusqlite::Result<ImpactRow> {
    Ok((
        r.get(at)?,
        r.get(at + 1)?,
        r.get(at + 2)?,
        r.get(at + 3)?,
        r.get(at + 4)?,
        r.get(at + 5)?,
        r.get(at + 6)?,
        r.get(at + 7)?,
        r.get(at + 8)?,
    ))
}

/// From this many symbols in a level's frontier, the impact walk asks for the whole level in one query. Below it, one probe
/// per symbol is as fast (measured: a three-symbol level was slower batched) and reads each row as it comes.
const BATCH_FRONTIER: usize = 8;

/// Walk `refs` outward from `seeds` up to `depth` hops, including file-scoped (`caller_id IS NULL`) references.
///
/// A narrow frontier is probed symbol by symbol; a wide one (a hub's callers, a few levels out) goes through one
/// `IN (...)` query per level instead of one per symbol. `symbol_id` leads that query's grouping and order, so each
/// symbol's rows come in exactly the order its own query gave them, and they are taken in frontier order: the walk finds,
/// grades and orders the same callers either way.
fn walk_impact_callers(
    c: &Connection,
    seeds: &[i64],
    depth: usize,
    limit: usize,
) -> Result<(Vec<ImpactCaller>, (usize, usize))> {
    walk_impact_callers_from(c, seeds, depth, limit, BATCH_FRONTIER)
}

/// [`walk_impact_callers`] with the frontier size from which a level is asked for in one query (tests pit both ways).
fn walk_impact_callers_from(
    c: &Connection,
    seeds: &[i64],
    depth: usize,
    limit: usize,
    batch_from: usize,
) -> Result<(Vec<ImpactCaller>, (usize, usize))> {
    walk_impact_callers_counted(c, seeds, depth, limit, batch_from)
        .map(|(callers, graded, _)| (callers, graded))
}

/// The caller query of one level: `test` picks the frontier, `own` names the callee column, `lead` and `symbol_col`
/// put `symbol_id` first in a batched query.
fn impact_level_sql(test: &str, own: &str, lead: &str, symbol_col: &str) -> String {
    format!(
        "SELECT {symbol_col}r.caller_id, cs.name, cs.kind, cf.path, cs.line, min(r.line), r.origin,
                COALESCE(cs.file_id, r.file_id), cs.scip
         FROM refs r
         LEFT JOIN symbols cs ON cs.id = r.caller_id
         JOIN files cf ON cf.id = COALESCE(cs.file_id, r.file_id)
         WHERE {test} AND (r.caller_id IS NULL OR r.caller_id != {own})
         GROUP BY {lead}r.caller_id, COALESCE(cs.file_id, r.file_id), r.origin
         ORDER BY {lead}cf.path, COALESCE(cs.line, min(r.line)), COALESCE(cs.name, '<top-level>'), r.origin,
                  COALESCE(r.caller_id, -1)"
    )
}

/// The per-symbol statements of the walk, prepared on first use: `limited` stops after `?2` rows, `all` reads the rest
/// of a symbol whose limited read was cut short.
#[derive(Default)]
struct ProbeQueries<'c> {
    limited: Option<rusqlite::CachedStatement<'c>>,
    all: Option<rusqlite::CachedStatement<'c>>,
}

impl ImpactWalk<'_> {
    /// Rows a read may have to skip before it adds `remaining` callers: every row past the already-seen callers and
    /// file references adds one, so a read that returns fewer rows than this plus one was not cut short.
    fn row_budget(&self, remaining: usize) -> usize {
        remaining
            .saturating_add(self.seen_syms.len())
            .saturating_add(self.file_ref_idx.len())
    }

    /// Probe `symbols` one by one in frontier order, reading only as many rows as can still matter, and stop as soon as
    /// the walk holds `max_walk` callers. Returns the rows read.
    fn probe<'c>(
        &mut self,
        c: &'c Connection,
        qs: &mut ProbeQueries<'c>,
        (level, max_walk): (usize, usize),
        symbols: &[(i64, i64)],
        next: &mut Vec<(i64, i64)>,
    ) -> Result<usize> {
        let mut rows_read = 0;
        for &(id, root_seed) in symbols {
            if self.callers.len() >= max_walk {
                break;
            }
            let row_limit = self
                .row_budget(max_walk - self.callers.len())
                .saturating_add(1);
            let q = match &mut qs.limited {
                Some(q) => q,
                None => qs.limited.insert(c.prepare_cached(&format!(
                    "{} LIMIT ?2",
                    impact_level_sql("r.symbol_id = ?1", "?1", "", "")
                ))?),
            };
            let mut sym_rows = 0;
            for row in q.query_map(params![id, row_limit as i64], |r| impact_row(r, 0))? {
                sym_rows += 1;
                rows_read += 1;
                self.take(level, root_seed, row?, next)?;
                if self.callers.len() >= max_walk {
                    break;
                }
            }
            // The limit cut this symbol's rows short before the walk was full (already-seen callers, both origins of
            // one caller): read the rest, so no caller is lost.
            if sym_rows == row_limit && self.callers.len() < max_walk {
                let q = match &mut qs.all {
                    Some(q) => q,
                    None => qs.all.insert(c.prepare_cached(&impact_level_sql(
                        "r.symbol_id = ?1",
                        "?1",
                        "",
                        "",
                    ))?),
                };
                for row in q.query_map([id], |r| impact_row(r, 0))?.skip(sym_rows) {
                    rows_read += 1;
                    self.take(level, root_seed, row?, next)?;
                    if self.callers.len() >= max_walk {
                        break;
                    }
                }
            }
        }
        Ok(rows_read)
    }
}

/// The largest frontier chunk the walk asks for in one `IN (...)` query.
const BATCH_CHUNK_MAX: usize = 64;

/// [`walk_impact_callers_from`], also counting the caller rows read from SQLite (tests check the walk stays bounded).
///
/// The walk stops at `4 * limit` callers, mid-level if need be. A wide level is asked for in chunks of frontier symbols
/// (8, doubling up to [`BATCH_CHUNK_MAX`]) with a row limit, since SQLite sorts a whole `IN (...)` query before its
/// `LIMIT` applies; a chunk whose limit was reached is probed symbol by symbol instead, which stops at the cap exactly.
fn walk_impact_callers_counted(
    c: &Connection,
    seeds: &[i64],
    depth: usize,
    limit: usize,
    batch_from: usize,
) -> Result<(Vec<ImpactCaller>, (usize, usize), usize)> {
    let mut qs = ProbeQueries::default();
    let mut walk = ImpactWalk {
        mod_q: c.prepare_cached(
            "SELECT name, line, end_line FROM symbols WHERE file_id = ?1 AND kind = 'module'",
        )?,
        rust_test_mod_spans: HashMap::new(),
        seen_syms: HashSet::new(),
        caller_idx: HashMap::new(),
        file_ref_idx: HashMap::new(),
        callers: Vec::new(),
        graded: (0, 0),
    };
    let mut frontier: Vec<(i64, i64)> = Vec::new();
    for &id in seeds {
        if walk.seen_syms.insert(id) {
            frontier.push((id, id));
        }
    }
    let max_walk = limit.max(1) * 4;
    let mut rows_read = 0;
    for level in 1..=depth.max(1) {
        let mut next = Vec::new();
        if frontier.len() < batch_from {
            rows_read += walk.probe(c, &mut qs, (level, max_walk), &frontier, &mut next)?;
        } else {
            let mut chunk_size = batch_from.max(BATCH_FRONTIER);
            let mut offset = 0;
            'chunks: while offset < frontier.len() {
                if walk.callers.len() >= max_walk {
                    break;
                }
                let chunk = &frontier[offset..(offset + chunk_size).min(frontier.len())];
                offset += chunk.len();
                if chunk.len() < batch_from {
                    rows_read += walk.probe(c, &mut qs, (level, max_walk), chunk, &mut next)?;
                    continue;
                }
                let wide_limit = walk
                    .row_budget(max_walk - walk.callers.len())
                    .max(max_walk)
                    .saturating_add(1);
                // The ids are our own integers, so they go into the statement text (a bound `json_each` list was no
                // faster).
                let list = chunk
                    .iter()
                    .map(|(id, _)| id.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let mut q = c.prepare(&format!(
                    "{} LIMIT ?1",
                    impact_level_sql(
                        &format!("r.symbol_id IN ({list})"),
                        "r.symbol_id",
                        "r.symbol_id, ",
                        "r.symbol_id, ",
                    )
                ))?;
                let mut by_symbol: HashMap<i64, Vec<ImpactRow>> =
                    HashMap::with_capacity(chunk.len());
                let mut chunk_rows = 0;
                for row in q.query_map(params![wide_limit as i64], |r| {
                    Ok((r.get::<_, i64>(0)?, impact_row(r, 1)?))
                })? {
                    let (symbol, row) = row?;
                    chunk_rows += 1;
                    by_symbol.entry(symbol).or_default().push(row);
                }
                rows_read += chunk_rows;
                if chunk_rows < wide_limit {
                    for &(id, root_seed) in chunk {
                        for row in by_symbol.remove(&id).unwrap_or_default() {
                            walk.take(level, root_seed, row, &mut next)?;
                            if walk.callers.len() >= max_walk {
                                break 'chunks;
                            }
                        }
                    }
                    chunk_size = (chunk_size * 2).min(BATCH_CHUNK_MAX);
                } else {
                    // Cut short: nothing was taken from it yet, so probe the chunk in frontier order instead.
                    rows_read += walk.probe(c, &mut qs, (level, max_walk), chunk, &mut next)?;
                }
            }
        }
        if next.is_empty() || walk.callers.len() >= max_walk {
            break;
        }
        frontier = next;
    }
    let (mut callers, graded) = (walk.callers, walk.graded);
    callers.sort_by(|a, b| {
        a.level
            .cmp(&b.level)
            .then(a.path.cmp(&b.path))
            .then(a.line.cmp(&b.line))
            .then(a.name.cmp(&b.name))
            .then(a.call_line.cmp(&b.call_line))
            .then(a.origin.cmp(&b.origin))
    });
    Ok((callers, graded, rows_read))
}

/// The callers of `name` up to `depth` levels (see `impact_inner`), with the graph's `graph` block (#415).
pub fn impact(db: &Path, name: &str, depth: usize, limit: usize) -> Result<Value> {
    annotated(db, impact_inner(db, name, depth, limit))
}

/// The impact radius of changing `name`: everything that calls it, then what calls those, up to `depth` levels, with the
/// call's line and how the link was made (`compiler` or `resolved`). Tests on the way (a caller in a test file, named
/// `test_*`, or marked as a test definition) are listed apart, and the affected files and blocks are counted, so an agent
/// sees what to re-check first.
fn impact_inner(db: &Path, name: &str, depth: usize, limit: usize) -> Result<Value> {
    let c = open_reader(db)?;
    let start: Vec<(i64, String, String)> = c
        .prepare(
            "SELECT s.id, s.kind, f.path FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND s.kind != 'module' ORDER BY f.path, s.line LIMIT 10",
        )?
        .query_map([name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let seeds: Vec<i64> = start.iter().map(|s| s.0).collect();
    let (callers, graded) = walk_impact_callers(&c, &seeds, depth, limit)?;
    let files: std::collections::BTreeSet<&str> = callers.iter().map(|c| c.path.as_str()).collect();
    let blocks: std::collections::BTreeSet<String> = files.iter().map(|f| block(f, 2)).collect();
    Ok(json!({
        "symbol": name,
        "found": start.iter().map(|s| json!({"kind": s.1, "path": s.2.replace('\\', "/")})).collect::<Vec<_>>(),
        "depth": depth.max(1),
        "callers": callers.iter().filter(|c| !c.is_test).take(limit).map(ImpactCaller::to_json).collect::<Vec<_>>(),
        "tests": callers.iter().filter(|c| c.is_test).take(limit).map(ImpactCaller::to_json).collect::<Vec<_>>(),
        "counts": {"callers": callers.iter().filter(|c| !c.is_test).count(), "tests": callers.iter().filter(|c| c.is_test).count(),
                   "files": files.len(), "compiler_links": graded.0, "resolved_links": graded.1},
        "files": files,
        "blocks": blocks,
        "origin": origin(&c)?,
    }))
}

/// Change kind of a file parsed from unified diff output (#85).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffStatus {
    Modified,
    Added,
    Deleted,
}

impl DiffStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Added => "added",
            Self::Deleted => "deleted",
        }
    }
}

/// One unified diff hunk header (`@@ -old_start,old_count +new_start,new_count @@`) (#85).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffHunk {
    pub old_start: i64,
    pub old_count: i64,
    pub new_start: i64,
    pub new_count: i64,
}

/// One changed file and its unified diff hunks (#85).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub status: DiffStatus,
    pub hunks: Vec<DiffHunk>,
    pub(crate) hunk_lines: Vec<String>,
}

const MAX_HUNK_LINES_PER_FILE: usize = 512;
const MAX_HUNK_LINE_BYTES: usize = 512;

fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_string();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_diff_header_path(raw: &str, prefix: &str) -> Option<String> {
    let raw = raw.trim_end_matches('\r');
    // Unquoted GNU/git diffs may carry a trailing tab timestamp; quoted paths keep spaces/tabs inside quotes.
    let raw = if raw.starts_with('"') {
        raw
    } else {
        raw.split('\t').next().unwrap_or(raw)
    };
    if raw == "/dev/null" {
        return None;
    }
    let unquoted = unquote_git_path(raw);
    let stripped = unquoted.strip_prefix(prefix).unwrap_or(&unquoted);
    let norm = stripped.replace('\\', "/");
    let norm = norm.trim_start_matches("./");
    (!norm.is_empty()).then(|| norm.to_string())
}

fn parse_hunk_range(spec: &str) -> Option<(i64, i64)> {
    if let Some((start, count)) = spec.split_once(',') {
        Some((start.parse().ok()?, count.parse().ok()?))
    } else {
        Some((spec.parse().ok()?, 1))
    }
}

fn parse_hunk_header(line: &str) -> Option<DiffHunk> {
    let rest = line.strip_prefix("@@ -")?;
    let end = rest.find(" @@")?;
    let body = &rest[..end];
    let (old_part, new_part) = body.split_once(' ')?;
    let new_part = new_part.strip_prefix('+')?;
    let (old_start, old_count) = parse_hunk_range(old_part)?;
    let (new_start, new_count) = parse_hunk_range(new_part)?;
    Some(DiffHunk {
        old_start,
        old_count,
        new_start,
        new_count,
    })
}

/// Parse `git diff --unified=0` output into deterministically sorted file entries and hunk ranges (#85).
#[must_use]
pub fn parse_unified_diff(diff: &str) -> Vec<DiffFile> {
    let mut by_path: std::collections::BTreeMap<String, DiffFile> =
        std::collections::BTreeMap::new();
    let mut old_path: Option<String> = None;
    let mut new_path: Option<String> = None;
    let mut saw_headers = false;
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut hunk_lines: Vec<String> = Vec::new();

    let flush = |by_path: &mut std::collections::BTreeMap<String, DiffFile>,
                 old_path: &mut Option<String>,
                 new_path: &mut Option<String>,
                 saw_headers: &mut bool,
                 hunks: &mut Vec<DiffHunk>,
                 hunk_lines: &mut Vec<String>| {
        if *saw_headers {
            let resolved = match (old_path.take(), new_path.take()) {
                (None, Some(new)) => Some((new, DiffStatus::Added)),
                (Some(old), None) => Some((old, DiffStatus::Deleted)),
                (Some(_), Some(new)) => Some((new, DiffStatus::Modified)),
                (None, None) => None,
            };
            if let Some((path, status)) = resolved {
                let entry = by_path.entry(path.clone()).or_insert_with(|| DiffFile {
                    path,
                    status,
                    hunks: Vec::new(),
                    hunk_lines: Vec::new(),
                });
                entry.status = status;
                entry.hunks.append(hunks);
                let remaining = MAX_HUNK_LINES_PER_FILE.saturating_sub(entry.hunk_lines.len());
                entry
                    .hunk_lines
                    .extend(hunk_lines.drain(..).take(remaining));
            }
        }
        *old_path = None;
        *new_path = None;
        *saw_headers = false;
        hunks.clear();
        hunk_lines.clear();
    };

    // Lines the current hunk header still owes: they are body, whatever their first characters are (#503).
    let (mut old_left, mut new_left) = (0_i64, 0_i64);

    for line in diff.lines() {
        if old_left > 0 || new_left > 0 {
            let body = if let Some(b) = line.strip_prefix('-').filter(|_| old_left > 0) {
                old_left -= 1;
                Some(b)
            } else if let Some(b) = line.strip_prefix('+').filter(|_| new_left > 0) {
                new_left -= 1;
                Some(b)
            } else if line.starts_with(' ') || line.is_empty() {
                old_left = (old_left - 1).max(0);
                new_left = (new_left - 1).max(0);
                Some("")
            } else if line.starts_with('\\') {
                // "\ No newline at end of file" belongs to the hunk but is not a line.
                continue;
            } else {
                // Counts disagree with the diff: stop trusting them and parse the line as a header.
                old_left = 0;
                new_left = 0;
                None
            };
            if let Some(body) = body {
                if hunk_lines.len() < MAX_HUNK_LINES_PER_FILE {
                    let trimmed = body.trim();
                    if !trimmed.is_empty() {
                        let end =
                            trimmed.floor_char_boundary(MAX_HUNK_LINE_BYTES.min(trimmed.len()));
                        hunk_lines.push(trimmed[..end].to_string());
                    }
                }
                continue;
            }
        }
        if line.starts_with("diff --git ") {
            flush(
                &mut by_path,
                &mut old_path,
                &mut new_path,
                &mut saw_headers,
                &mut hunks,
                &mut hunk_lines,
            );
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            // A non-git unified diff can start directly at `--- ` without a `diff --git ` banner.
            if saw_headers && (new_path.is_some() || !hunks.is_empty()) {
                flush(
                    &mut by_path,
                    &mut old_path,
                    &mut new_path,
                    &mut saw_headers,
                    &mut hunks,
                    &mut hunk_lines,
                );
            }
            old_path = parse_diff_header_path(rest, "a/");
            saw_headers = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            new_path = parse_diff_header_path(rest, "b/");
            saw_headers = true;
            continue;
        }
        if saw_headers && let Some(h) = parse_hunk_header(line) {
            old_left = h.old_count.max(0);
            new_left = h.new_count.max(0);
            hunks.push(h);
        }
    }
    flush(
        &mut by_path,
        &mut old_path,
        &mut new_path,
        &mut saw_headers,
        &mut hunks,
        &mut hunk_lines,
    );
    by_path.into_values().collect()
}

fn hunk_matches_symbol(start: i64, count: i64, line: i64, end_line: i64) -> bool {
    if count > 0 {
        let end = start + count - 1;
        line <= end && start <= end_line
    } else {
        start > 0 && line <= start && start < end_line
    }
}

fn hunk_contained_in_symbol(start: i64, count: i64, line: i64, end_line: i64) -> bool {
    if count > 0 {
        let end = start + count - 1;
        line <= start && end <= end_line
    } else {
        start > 0 && line <= start && start < end_line
    }
}

/// Indexes into `spans` (`(line, end_line)` of a file's definitions) of the definitions a hunk touches: each one it
/// overlaps, except a definition holding a tighter one that contains the whole hunk (#85, #417).
pub(crate) fn hunk_symbol_indexes(spans: &[(i64, i64)], start: i64, count: i64) -> Vec<usize> {
    let overlapping: Vec<usize> = (0..spans.len())
        .filter(|&i| hunk_matches_symbol(start, count, spans[i].0, spans[i].1))
        .collect();
    overlapping
        .iter()
        .copied()
        .filter(|&i| {
            let (line, end) = spans[i];
            !overlapping.iter().any(|&j| {
                let (inner_line, inner_end) = spans[j];
                line <= inner_line
                    && inner_end <= end
                    && (inner_end - inner_line) < (end - line)
                    && hunk_contained_in_symbol(start, count, inner_line, inner_end)
            })
        })
        .collect()
}

fn hunk_display_range(h: DiffHunk, status: DiffStatus) -> [i64; 2] {
    if status == DiffStatus::Deleted || (h.new_count == 0 && h.old_count > 0) {
        let end = if h.old_count > 0 {
            h.old_start + h.old_count - 1
        } else {
            h.old_start
        };
        [h.old_start, end]
    } else {
        let end = if h.new_count > 0 {
            h.new_start + h.new_count - 1
        } else {
            h.new_start
        };
        [h.new_start, end]
    }
}

/// `filter.<driver>.clean|smudge|process=` overrides for every driver the repository or user config
/// defines (#506). `git diff` against the working tree runs `clean` on each changed file, and the command
/// is chosen by the scanned repository's `.git/config`. An empty command makes git skip the filter.
/// shortcut: a failed config listing yields no overrides; the diff then runs as before, which only
/// matters for a repository that already defines a filter.
fn filter_driver_overrides(root: &Path) -> Vec<String> {
    let Ok(out) = footnote_core::git_command(root)
        .and_then(|mut cmd| cmd.args(["config", "--list", "--name-only", "-z"]).output())
    else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    String::from_utf8_lossy(&out.stdout)
        .split(' ')
        .filter_map(|name| {
            let (driver, var) = name.strip_prefix("filter.")?.rsplit_once('.')?;
            (!driver.is_empty() && matches!(var, "clean" | "smudge" | "process"))
                .then(|| format!("filter.{driver}.{var}="))
        })
        .filter(|ov| seen.insert(ov.clone()))
        .collect()
}

/// Run read-only `git diff --unified=0` inside `root` against `HEAD` (working tree) or `base`,
/// returning `(unified_diff, untracked_files)` (#85).
fn git_diff(root: &Path, base: Option<&str>) -> Result<(String, Vec<String>)> {
    if !root.is_dir() {
        bail!("{}: project folder does not exist", root.display());
    }
    let inside = footnote_core::git_command(root)
        .context("failed to locate git; ensure git is installed and on PATH")?
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .context("failed to run git; ensure git is installed and on PATH")?;
    if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        bail!(
            "{}: not a git repository; run inside a git checkout or pass a symbol name instead of --diff",
            root.display()
        );
    }
    let base = base.map(str::trim).filter(|s| !s.is_empty());
    if let Some(b) = base
        && (b.starts_with('-') || b.chars().any(char::is_control))
    {
        bail!("invalid git diff base ref {b:?}");
    }
    let mut cmd = footnote_core::git_command(root)?;
    for ov in filter_driver_overrides(root) {
        cmd.args(["-c", &ov]);
    }
    cmd.args([
        "-c",
        "core.quotepath=false",
        "-c",
        "diff.mnemonicPrefix=false",
        "-c",
        "diff.noprefix=false",
        "diff",
        "--unified=0",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--relative",
    ]);
    if let Some(b) = base {
        cmd.args([b, "--"]);
    } else {
        let has_head = footnote_core::git_command(root)
            .and_then(|mut cmd| {
                cmd.args(["rev-parse", "--verify", "--quiet", "HEAD"])
                    .output()
            })
            .is_ok_and(|o| o.status.success());
        if has_head {
            cmd.args(["HEAD", "--"]);
        } else {
            cmd.args(["--cached", "--"]);
        }
    }
    let out = cmd.output().context("failed to run git diff")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let target = base.unwrap_or("HEAD");
        bail!("git diff failed for {target:?}: {err}");
    }
    let mut untracked = Vec::new();
    if base.is_none()
        && let Ok(u) = footnote_core::git_command(root).and_then(|mut cmd| {
            cmd.args([
                "-c",
                "core.quotepath=false",
                "ls-files",
                "--others",
                "--exclude-standard",
            ])
            .output()
        })
        && u.status.success()
    {
        for line in String::from_utf8_lossy(&u.stdout).lines() {
            let p = unquote_git_path(line).replace('\\', "/");
            let p = p.trim_start_matches("./");
            if !p.is_empty() {
                untracked.push(p.to_string());
            }
        }
        untracked.sort();
        untracked.dedup();
    }
    Ok((String::from_utf8_lossy(&out.stdout).into_owned(), untracked))
}

/// Map parsed diff hunks to enclosing symbols in `db` and compute external callers outside the diff set (#85).
pub fn impact_from_diff(
    db: &Path,
    root: Option<&Path>,
    diff_files: &[DiffFile],
    base: Option<&str>,
    untracked_files: &[String],
    depth: usize,
    limit: usize,
) -> Result<Value> {
    let c = open_reader(db)?;
    let mut file_stmt = c.prepare("SELECT id, sha256 FROM files WHERE path = ?1")?;
    let mut sym_stmt = c.prepare(
        "SELECT id, name, kind, line, end_line
         FROM symbols
         WHERE file_id = ?1 AND kind != 'module'
         ORDER BY line, end_line, name, id",
    )?;

    #[derive(Clone)]
    struct IndexedSym {
        id: i64,
        name: String,
        kind: String,
        path: String,
        line: i64,
        end_line: i64,
    }

    let mut changed_files_json = Vec::new();
    let mut changed_syms: Vec<IndexedSym> = Vec::new();
    let mut changed_sym_seen: HashSet<i64> = HashSet::new();
    let mut stale: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    let guard = root.map(read::GuardCtx::new);
    for df in diff_files {
        let path = df.path.replace('\\', "/");
        let hunks_json: Vec<[i64; 2]> = df
            .hunks
            .iter()
            .map(|h| hunk_display_range(*h, df.status))
            .collect();
        let file_row: Option<(i64, String)> = file_stmt
            .query_row([&path], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let mut file_matched: Vec<IndexedSym> = Vec::new();
        if let Some((file_id, indexed_sha)) = file_row {
            let disk = guard
                .as_ref()
                .filter(|_| indexed_sha.len() == 64)
                .map(|g| g.read(&path));
            let changed = matches!(&disk, Some(Ok(now)) if now.sha256 != indexed_sha);
            // A deleted file is its diff status's to report. One the guarded read refuses (a link, over the size cap, not
            // text, outside the root) cannot be vouched for: stale, though nothing says its lines moved.
            let unverified = matches!(disk, Some(Err(reason)) if reason != GuardReason::Missing);
            if changed
                || unverified
                || (df.status == DiffStatus::Deleted && indexed_sha.len() == 64)
            {
                stale.insert(path.clone());
            }
            // When the graph was indexed before uncommitted working-tree edits, its line numbers match the old side of the diff.
            let use_old_ranges =
                df.status == DiffStatus::Deleted || (df.status == DiffStatus::Modified && changed);
            let syms: Vec<IndexedSym> = sym_stmt
                .query_map([file_id], |r| {
                    Ok(IndexedSym {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        kind: r.get(2)?,
                        path: path.clone(),
                        line: r.get(3)?,
                        end_line: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            let spans: Vec<(i64, i64)> = syms.iter().map(|s| (s.line, s.end_line)).collect();
            let mut matched_ids: HashSet<i64> = HashSet::new();
            for h in &df.hunks {
                let (start, count) = if use_old_ranges {
                    (h.old_start, h.old_count)
                } else {
                    (h.new_start, h.new_count)
                };
                for i in hunk_symbol_indexes(&spans, start, count) {
                    if matched_ids.insert(syms[i].id) {
                        file_matched.push(syms[i].clone());
                    }
                }
            }
            file_matched.sort_by(|a, b| {
                a.line
                    .cmp(&b.line)
                    .then(a.end_line.cmp(&b.end_line))
                    .then(a.name.cmp(&b.name))
                    .then(a.id.cmp(&b.id))
            });
            for sym in &file_matched {
                if changed_sym_seen.insert(sym.id) {
                    changed_syms.push(sym.clone());
                }
            }
        }
        changed_files_json.push(json!({
            "path": path,
            "status": df.status.as_str(),
            "hunks": hunks_json,
            "symbols": file_matched.iter().map(|s| json!({
                "name": s.name,
                "kind": s.kind,
                "lines": [s.line, s.end_line],
            })).collect::<Vec<_>>(),
        }));
    }

    changed_syms.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.line.cmp(&b.line))
            .then(a.end_line.cmp(&b.end_line))
            .then(a.name.cmp(&b.name))
            .then(a.id.cmp(&b.id))
    });

    // Seed BFS with every symbol in the diff so diff-internal callers are excluded from external blast radius.
    let seeds: Vec<i64> = changed_syms.iter().map(|s| s.id).collect();
    let (callers, graded) = walk_impact_callers(&c, &seeds, depth, limit)?;

    let files: std::collections::BTreeSet<&str> = callers.iter().map(|c| c.path.as_str()).collect();
    let blocks: std::collections::BTreeSet<String> = files.iter().map(|f| block(f, 2)).collect();
    let ext_callers: Vec<Value> = callers
        .iter()
        .filter(|c| !c.is_test)
        .take(limit)
        .map(ImpactCaller::to_json)
        .collect();
    let ext_tests: Vec<Value> = callers
        .iter()
        .filter(|c| c.is_test)
        .take(limit)
        .map(ImpactCaller::to_json)
        .collect();
    let caller_count = callers.iter().filter(|c| !c.is_test).count();
    let test_count = callers.iter().filter(|c| c.is_test).count();

    let sym_pkg_by_id: HashMap<i64, String> = changed_syms
        .iter()
        .map(|s| (s.id, stakes::package_root(&s.path)))
        .collect();
    let mut cross_crate_ids: HashSet<i64> = HashSet::new();
    for caller in callers.iter().filter(|c| !c.is_test) {
        let caller_pkg = stakes::package_root(&caller.path);
        for &seed_id in &caller.seed_ids {
            if let Some(sym_pkg) = sym_pkg_by_id.get(&seed_id)
                && caller_pkg != *sym_pkg
            {
                cross_crate_ids.insert(seed_id);
            }
        }
    }
    let changed_symbol_infos: Vec<stakes::ChangedSymbolInfo<'_>> = changed_syms
        .iter()
        .map(|s| stakes::ChangedSymbolInfo {
            name: &s.name,
            path: &s.path,
        })
        .collect();
    let cross_crate_symbols: Vec<stakes::ChangedSymbolInfo<'_>> = changed_syms
        .iter()
        .filter(|s| cross_crate_ids.contains(&s.id))
        .map(|s| stakes::ChangedSymbolInfo {
            name: &s.name,
            path: &s.path,
        })
        .collect();
    let high_stakes_all = stakes::classify_high_stakes(&stakes::StakesInput {
        root,
        diff_files,
        untracked_files,
        changed_symbols: &changed_symbol_infos,
        cross_crate_symbols: &cross_crate_symbols,
    });
    let high_stakes_cap = limit.min(stakes::MAX_HIGH_STAKES_ENTRIES);
    let high_stakes_bounded: Vec<Value> = high_stakes_all
        .iter()
        .take(high_stakes_cap)
        .map(stakes::HighStakesEntry::to_bounded_json)
        .collect();

    Ok(json!({
        "mode": "diff",
        "base": base,
        "depth": depth.max(1),
        "origin": origin(&c)?,
        "changed_files": changed_files_json,
        "changed_symbols": changed_syms.iter().map(|s| json!({
            "name": s.name,
            "kind": s.kind,
            "path": s.path,
            "lines": [s.line, s.end_line],
        })).collect::<Vec<_>>(),
        "callers": ext_callers,
        "tests": ext_tests,
        "files": files,
        "blocks": blocks,
        "untracked_files": untracked_files,
        "stale": stale,
        "needs_plan_review": !high_stakes_all.is_empty(),
        "high_stakes": high_stakes_bounded,
        "counts": {
            "changed_files": diff_files.len(),
            "changed_symbols": changed_syms.len(),
            "callers": caller_count,
            "tests": test_count,
            "files": files.len(),
            "compiler_links": graded.0,
            "resolved_links": graded.1,
            "high_stakes": high_stakes_all.len(),
        },
    }))
}

/// Blast-radius of pending git edits (`base = None` for working tree against HEAD, or a git ref/range) (#85).
pub fn impact_diff(
    db: &Path,
    root: &Path,
    base: Option<&str>,
    depth: usize,
    limit: usize,
) -> Result<Value> {
    let base = base.map(str::trim).filter(|s| !s.is_empty());
    let (diff_text, untracked) = git_diff(root, base)?;
    let diff_files = parse_unified_diff(&diff_text);
    annotated(
        db,
        impact_from_diff(db, Some(root), &diff_files, base, &untracked, depth, limit),
    )
}

/// What an outside package is for, from a hand-written list across Rust, JavaScript and Python; `None` when not listed.
/// `server` and `mcp` mean the project is called in (it serves HTTP or MCP); the other kinds are what it calls out to.
/// Names compare as Python packaging does (case and `_` against `-` ignored): scip-python reports `SQLAlchemy`, `PyYAML`,
/// and rust-analyzer gives one crate as both `hyper-util` and `hyper_util`. The list grows from indexed projects (#429).
fn class(package: &str) -> Option<&'static str> {
    let name = package.to_ascii_lowercase().replace('_', "-");
    Some(match name.as_str() {
        "rusqlite"
        | "sqlx"
        | "diesel"
        | "postgres"
        | "tokio-postgres"
        | "redis"
        | "mongodb"
        | "sled"
        | "rocksdb"
        | "duckdb"
        | "libsql"
        | "tantivy"
        | "qdrant-client"
        | "lancedb"
        | "sea-orm"
        | "pg"
        | "mysql2"
        | "better-sqlite3"
        | "sqlite3"
        | "@prisma/client"
        | "prisma"
        | "mongoose"
        | "ioredis"
        | "typeorm"
        | "drizzle-orm"
        | "knex"
        | "sqlalchemy"
        | "psycopg"
        | "psycopg2"
        | "pymongo"
        | "asyncpg"
        | "chromadb"
        | "pinecone"
        | "@supabase/supabase-js"
        | "firebase-admin"
        // A facade crate's types live in its parts: sqlx's in sqlx-core and the driver crates.
        | "sqlx-core"
        | "sqlx-sqlite"
        | "sqlx-postgres"
        | "sqlx-mysql"
        | "fjall"
        | "@redis/client"
        | "@clickhouse/client"
        | "@prisma/adapter-pg"
        | "@prisma/extension-read-replicas"
        | "alembic" => "database",
        "axum" | "actix-web" | "warp" | "rocket" | "poem" | "tonic" | "express" | "fastify"
        | "koa" | "hono" | "@nestjs/core" | "next" | "fastapi" | "flask" | "django"
        | "starlette" | "aiohttp" | "axum-core" | "tower-http" | "uvicorn" => "server",
        "rmcp" | "mcp-sdk" | "@modelcontextprotocol/sdk" | "@modelcontextprotocol/server" | "mcp"
        | "fastmcp" => "mcp",
        "reqwest" | "ureq" | "hyper" | "url" | "http" | "isahc" | "surf" | "tungstenite"
        | "tokio-tungstenite" | "iroh" | "axios" | "node-fetch" | "undici" | "got" | "ky"
        | "requests" | "httpx" | "urllib3" | "websockets" | "stripe" | "@aws-sdk/client-s3"
        | "boto3" | "googleapis" | "reqwest-middleware" | "hyper-util" | "hyper-tls"
        | "@modelcontextprotocol/client" | "kafkajs" | "paho-mqtt" | "apprise" | "curl-cffi" => {
            "network"
        }
        "async-openai" | "openai" | "anthropic" | "@anthropic-ai/sdk" | "ollama-rs" | "ollama"
        | "rig-core" | "genai" | "ort" | "llama-cpp-2" | "candle-core" | "tokenizers"
        | "mistralrs" | "langchain" | "@langchain/core" | "transformers" | "torch"
        | "onnxruntime" | "onnxruntime-node" | "ai" => "model",
        "windows-sys" | "windows" | "libc" | "nix" | "walkdir" | "notify" | "dirs" | "keyring"
        | "fs-extra" | "chokidar" | "watchdog" | "psutil" | "zstd" | "notify-types"
        | "notify-debouncer-full" | "fs-err" | "sysinfo" | "rustix" => "system",
        // scip-python files the Python standard library under `python-stdlib`, scip-typescript the built-in types
        // (`Array`, `Promise`) under `typescript`, and Node's modules come as `@types/node` or `node`.
        "std" | "core" | "alloc" | "python-stdlib" | "typescript" | "@types/node" | "node" => {
            "standard library"
        }
        _ => return None,
    })
}

/// The block a file belongs to: the first `depth` folders of its path (`.` for files at the root).
fn block(path: &str, depth: usize) -> String {
    let parts: Vec<&str> = path.split(['/', '\\']).collect();
    let dirs = &parts[..parts.len() - 1];
    if dirs.is_empty() {
        ".".into()
    } else {
        dirs[..depth.min(dirs.len())].join("/")
    }
}

/// What a block says it is, as its author wrote it: the `description` of the manifest in its folder (or, for a `src` or
/// `lib` folder, its parent's). `Cargo.toml` and `package.json` only; no model writes these.
fn block_description(guard: &read::GuardCtx<'_>, block: &str) -> Option<(String, String)> {
    // Repo-relative paths (`""` is the root) through the guarded read: block `.` is the root, never its parent, even
    // when the root folder itself is called `src`.
    let dir = if block == "." { "" } else { block };
    let up = match dir.rsplit_once('/') {
        Some((parent, "src" | "lib")) => Some(parent),
        None if matches!(dir, "src" | "lib") => Some(""),
        _ => None,
    };
    for d in std::iter::once(dir).chain(up) {
        let at = |name: &str| {
            if d.is_empty() {
                name.to_string()
            } else {
                format!("{d}/{name}")
            }
        };
        if let Ok(f) = guard.read(&at("Cargo.toml")) {
            // The `[package]` table's `description = "..."`, read by line: enough for the one string we show.
            let pkg = f
                .text
                .split("\n[")
                .find(|s| s.starts_with("package]") || s.trim_start().starts_with("[package]"));
            if let Some(v) = pkg.and_then(|p| {
                p.lines().find_map(|l| {
                    l.trim()
                        .strip_prefix("description")?
                        .trim()
                        .strip_prefix('=')
                })
            }) {
                let v = v.trim().trim_matches('"').trim();
                if !v.is_empty() {
                    return Some((v.to_string(), f.rel_path));
                }
            }
        }
        if let Ok(f) = guard.read(&at("package.json"))
            && let Some(v) = serde_json::from_str::<Value>(&f.text)
                .ok()
                .and_then(|j| j["description"].as_str().map(str::to_string))
            && !v.trim().is_empty()
        {
            return Some((v.trim().to_string(), f.rel_path));
        }
    }
    None
}

/// A file's own one-line description: the first sentence of its leading module doc (`//!` in Rust, a module docstring in
/// Python, a leading `/** */` in JavaScript and TypeScript), and its line count. A file the guarded read refuses or cannot
/// find has neither: no description, `0` lines.
fn file_doc(guard: &read::GuardCtx<'_>, rel: &str) -> (Option<String>, usize) {
    let Ok(f) = guard.read(rel) else {
        return (None, 0);
    };
    let lines = f.total_lines();
    let body = f.text.trim_start_matches('\u{feff}').trim_start();
    let text: String = if body.starts_with("//!") {
        body.lines()
            .take_while(|l| l.trim_start().starts_with("//!"))
            .map(|l| l.trim_start()[3..].trim())
            .collect::<Vec<_>>()
            .join(" ")
    } else if let Some(rest) = body
        .strip_prefix("\"\"\"")
        .or_else(|| body.strip_prefix("'''"))
    {
        rest.split(['"', '\''])
            .next()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    } else if let Some(rest) = body.strip_prefix("/**") {
        rest.split("*/")
            .next()
            .unwrap_or("")
            .lines()
            .map(|l| l.trim().trim_start_matches('*').trim())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        String::new()
    };
    let text = text.replace('`', "");
    let first = text.split_inclusive(". ").next().unwrap_or("").trim();
    let first = first.chars().take(200).collect::<String>();
    ((!first.is_empty()).then_some(first), lines)
}

/// How many symbol names the map lists per link.
const TOP_SYMBOLS: usize = 3;

/// The architecture map (see `map_inner`), with the graph's `graph` block (#415).
pub fn map(db: &Path, depth: usize, inside: Option<&str>) -> Result<Value> {
    annotated(db, map_inner(db, depth, inside))
}

/// The architecture map: blocks (folders, `depth` deep) with their symbols, links between blocks counted in
/// references with the symbol names they use most, and the outside packages each block uses. With `inside`, only the
/// files under that folder count and each file is its own block (the module level of one block, #504).
fn map_inner(db: &Path, depth: usize, inside: Option<&str>) -> Result<Value> {
    let c = open_reader(db)?;
    let has_outside: bool = c.query_row(
        "SELECT count(*) > 0 FROM sqlite_master WHERE name = 'outside'",
        [],
        |r| r.get(0),
    )?;
    if !has_outside {
        bail!(
            "this code graph was built before the architecture map; run `footnote code-index` again"
        );
    }
    let root: String = c.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0))?;
    let ig = ts::load_footnote_ignore(Path::new(&root));
    let inside = inside.map(|b| format!("{}/", b.replace('\\', "/").trim_matches('/')));
    let mut blocks: HashMap<i64, String> = HashMap::new();
    let mut file_paths: HashMap<i64, String> = HashMap::new();
    let mut file_to_block: HashMap<String, String> = HashMap::new();
    let mut q = c.prepare("SELECT id, path FROM files")?;
    for r in q.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (id, p) = r?;
        let norm = p.replace('\\', "/");
        if ts::is_ignored_rel(&ig, &norm) {
            continue;
        }
        match &inside {
            None => {
                let blk = block(&norm, depth);
                file_to_block.insert(norm.clone(), blk.clone());
                file_paths.insert(id, norm);
                blocks.insert(id, blk);
            }
            Some(pre) => {
                if norm.starts_with(pre.as_str()) {
                    file_to_block.insert(norm.clone(), norm.clone());
                    file_paths.insert(id, norm.clone());
                    blocks.insert(id, norm);
                }
            }
        }
    }
    if let Some(pre) = &inside
        && blocks.is_empty()
    {
        bail!("no indexed file under {pre}");
    }
    let rows = |sql: &str| -> Result<Vec<(i64, i64, i64)>> {
        Ok(c.prepare(sql)?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?)
    };
    let mut sizes: HashMap<&str, (i64, i64)> = HashMap::new(); // block -> (files, symbols)
    let mut block_langs: HashMap<&str, HashMap<&'static str, (i64, i64)>> = HashMap::new(); // block -> lang -> (files, symbols)
    for (file_id, b) in &blocks {
        sizes.entry(b).or_default().0 += 1;
        if let Some(lang) = file_paths.get(file_id).and_then(|p| ts::lang_name(p)) {
            block_langs.entry(b).or_default().entry(lang).or_default().0 += 1;
        }
    }
    for (file, n, _) in
        rows("SELECT file_id, count(*), 0 FROM symbols WHERE kind != 'module' GROUP BY file_id")?
    {
        if let Some(b) = blocks.get(&file) {
            sizes.entry(b).or_default().1 += n;
            if let Some(lang) = file_paths.get(&file).and_then(|p| ts::lang_name(p)) {
                block_langs.entry(b).or_default().entry(lang).or_default().1 += n;
            }
        }
    }
    type Names = HashMap<String, i64>; // symbol name -> references
    let mut links: HashMap<(&str, &str), (i64, Names)> = HashMap::new();
    let mut q = c.prepare(
        "SELECT r.file_id, s.file_id, s.name, count(*) FROM refs r JOIN symbols s ON s.id = r.symbol_id WHERE s.kind != 'module' GROUP BY 1, 2, 3",
    )?;
    let found = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    for r in found {
        let (from, to, name, n) = r?;
        let (Some(a), Some(b)) = (blocks.get(&from), blocks.get(&to)) else {
            continue;
        };
        let (a, b) = (a.as_str(), b.as_str());
        if a != b {
            let e = links.entry((a, b)).or_default();
            e.0 += n;
            *e.1.entry(name).or_default() += n;
        }
    }
    let mut outside: HashMap<(String, String), (i64, std::collections::BTreeSet<&str>)> =
        HashMap::new();
    let mut q = c.prepare("SELECT file_id, package, version, refs FROM outside")?;
    let found = q.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    for r in found {
        let (file, pkg, ver, n) = r?;
        let Some(b) = blocks.get(&file) else { continue };
        let e = outside.entry((pkg, ver)).or_default();
        e.0 += n;
        e.1.insert(b);
    }
    let mut blocks: Vec<_> = sizes.into_iter().collect();
    blocks.sort_by(|a, b| b.1.1.cmp(&a.1.1).then(a.0.cmp(b.0)));
    let mut links: Vec<_> = links.into_iter().collect();
    links.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
    let mut outside: Vec<_> = outside.into_iter().collect();
    outside.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
    let bridges = bridges::detect(Path::new(&root), &file_to_block);
    let guard = read::GuardCtx::new(Path::new(&root));
    Ok(json!({
        "root": root, "origin": origin(&c)?, "depth": depth, "block": inside.as_deref().map(|b| b.trim_end_matches('/')),
        // An entry block is one no other block references: where a run, a request or a test starts.
        // What each box says it is, from the project's own words: a manifest `description`, or a file's leading doc.
        "blocks": blocks.iter().map(|(b, (f, s))| {
            let mut langs: Vec<_> = block_langs
                .get(*b)
                .map(|m| m.iter().map(|(l, (lf, ls))| (*l, *lf, *ls)).collect::<Vec<_>>())
                .unwrap_or_default();
            langs.sort_by(|x, y| y.2.cmp(&x.2).then(y.1.cmp(&x.1)).then(x.0.cmp(y.0)));
            let primary_lang = langs.first().map(|x| x.0);
            let mut v = json!({
                "name": b,
                "files": f,
                "symbols": s,
                "entry": !links.iter().any(|((_, to), _)| to == b),
                "language": primary_lang,
                "languages": langs.iter().map(|(l, lf, ls)| json!({"name": l, "files": lf, "symbols": ls})).collect::<Vec<_>>(),
            });
            if inside.is_some() {
                let (doc, lines) = file_doc(&guard, b);
                v["lines"] = json!(lines);
                v["description"] = json!(doc);
            } else if let Some((d, from)) = block_description(&guard, b) {
                v["description"] = json!(d);
                v["described_in"] = json!(from);
            }
            v
        }).collect::<Vec<_>>(),
        // The names a link uses most, so a reader sees what crosses it; `other_symbols` counts the names left out.
        "links": links.iter().map(|((a, b), (n, names))| {
            let mut names: Vec<_> = names.iter().collect();
            names.sort_by(|x, y| y.1.cmp(x.1).then(x.0.cmp(y.0)));
            json!({"from": a, "to": b, "references": n,
                "symbols": names.iter().take(TOP_SYMBOLS).map(|(s, n)| json!({"name": s, "references": n})).collect::<Vec<_>>(),
                "other_symbols": names.len().saturating_sub(TOP_SYMBOLS)})
        }).collect::<Vec<_>>(),
        "bridges": bridges,
        "outside": outside.iter().map(|((p, v), (n, used))| json!({"package": p, "version": v, "references": n,
            "class": class(p), "used_by": used})).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scanned repository's own config must not run commands during `git_diff` (#506):
    /// `diff.*.textconv` and `filter.*.clean`/`smudge`/`process` are all repo-chosen.
    #[test]
    fn git_diff_does_not_run_repo_configured_commands() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let marker_dir = dir.path().join("markers");
        std::fs::create_dir_all(&marker_dir).unwrap();
        let marker = |name: &str| marker_dir.join(name).to_string_lossy().replace('\\', "/");
        let git = |args: &[&str]| {
            let out = footnote_core::git_command(&repo)
                .unwrap()
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(
            repo.join(".gitattributes"),
            "*.txt diff=evil\n*.dat filter=evil\n*.bin filter=proc\n",
        )
        .unwrap();
        for f in ["a.txt", "a.dat", "a.bin"] {
            std::fs::write(repo.join(f), "one\n").unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        git(&[
            "config",
            "diff.evil.textconv",
            &format!("sh -c 'echo x > {}; cat \"$1\"' --", marker("textconv")),
        ]);
        git(&[
            "config",
            "filter.evil.clean",
            &format!("sh -c 'echo x > {}; cat' --", marker("clean")),
        ]);
        git(&[
            "config",
            "filter.proc.process",
            &format!("sh -c 'echo x > {}' --", marker("process")),
        ]);
        git(&[
            "config",
            "diff.external",
            &format!("sh -c 'echo x > {}' --", marker("external")),
        ]);
        for f in ["a.txt", "a.dat", "a.bin"] {
            std::fs::write(repo.join(f), "two\n").unwrap();
        }
        std::fs::write(repo.join("new.rs"), "fn x() {}\n").unwrap();

        let (diff, untracked) = git_diff(&repo, None).unwrap();
        for m in ["textconv", "clean", "process", "external"] {
            assert!(!marker_dir.join(m).exists(), "{m} command ran");
        }
        assert!(diff.contains("a.txt"), "{diff}");
        assert_eq!(untracked, vec!["new.rs".to_string()]);
    }

    #[test]
    fn member_names_keep_their_own_digits() {
        // Symbols scip-typescript 0.6.2 wrote for `{ base64, retry2, spawnSession }`, `{ base64, spawnSession, x }`,
        // `{ x, retry2 }` and `{ x }` in one file: the counter runs per name across the file.
        let p = "scip-typescript npm app 1.0.0 src/`a.ts`/";
        let syms: Vec<String> = [
            "base640",
            "base641",
            "retry20",
            "retry21",
            "spawnSession0",
            "spawnSession1",
            "x0",
            "x1",
            "x2",
        ]
        .iter()
        .map(|m| format!("{p}{m}:"))
        .collect();
        let doc = scip::Document {
            occurrences: syms
                .iter()
                .map(|s| scip::Occurrence {
                    symbol: s.clone(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let file = members(&doc);
        let names: Vec<String> = syms.iter().map(|s| short_name(s, &file)).collect();
        assert_eq!(
            names,
            [
                "base64",
                "base64",
                "retry2",
                "retry2",
                "spawnSession",
                "spawnSession",
                "x",
                "x",
                "x"
            ]
        );
        // Eleven `x` members: the eleventh is `x10:`. Alone, `x10:` is the first member named `x1`.
        let many: Vec<String> = (0..=10).map(|n| format!("{p}x{n}:")).collect();
        let file: HashSet<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(short_name(&many[10], &file), "x");
        assert_eq!(member_name("x10", &HashSet::new()), "x1");
        assert_eq!(member_name("total", &HashSet::new()), "total");
    }

    #[test]
    fn member_name_bound_matches_the_full_scan() {
        // `member_name` without its `n > file.len()` cut-off (#337).
        fn full_scan<'a>(m: &'a str, file: &HashSet<&str>) -> &'a str {
            let digits = m.len() - m.trim_end_matches(|c: char| c.is_ascii_digit()).len();
            for k in (1..=digits).rev() {
                let (name, n) = m.split_at(m.len() - k);
                if n.len() > 1 && n.starts_with('0') {
                    continue;
                }
                let Ok(n) = n.parse::<u32>() else { continue };
                if (0..n).all(|j| file.contains(format!("{name}{j}:").as_str())) {
                    return name;
                }
            }
            &m[..m.len() - digits.min(1)]
        }
        for name in ["x", "a1"] {
            for size in 0..=12usize {
                let owned: Vec<String> = (0..size).map(|j| format!("{name}{j}:")).collect();
                let file: HashSet<&str> = owned.iter().map(String::as_str).collect();
                let counters =
                    [0, size.saturating_sub(1), size, size + 1, 2 * size].map(|n| n.to_string());
                for suffix in counters.iter().map(String::as_str).chain([
                    "4294967295",
                    "4294967296",
                    "99999999999",
                    "05",
                    "00",
                ]) {
                    let m = format!("{name}{suffix}");
                    assert_eq!(
                        member_name(&m, &file),
                        full_scan(&m, &file),
                        "{m} in {size}"
                    );
                }
            }
        }
        // The boundary: ten members `x0:`..`x9:` are enough for `x10` and one too few for `x11`.
        let ten: Vec<String> = (0..10).map(|j| format!("x{j}:")).collect();
        let file: HashSet<&str> = ten.iter().map(String::as_str).collect();
        assert_eq!(member_name("x10", &file), "x");
        assert_eq!(member_name("x11", &file), "x1");
        assert_eq!(member_name("x4294967295", &file), "x429496729");
    }

    #[test]
    fn outside_packages_get_their_kind() {
        // Seen unclassed in atuin (Rust), umami (TypeScript) and mealie (Python), one per kind added.
        assert_eq!(class("sqlx-sqlite"), Some("database"));
        assert_eq!(class("axum-core"), Some("server"));
        assert_eq!(class("@modelcontextprotocol/server"), Some("mcp"));
        assert_eq!(class("kafkajs"), Some("network"));
        assert_eq!(class("fs-err"), Some("system"));
        assert_eq!(class("python-stdlib"), Some("standard library"));
        // Names as the indexers spell them.
        assert_eq!(class("SQLAlchemy"), Some("database"));
        assert_eq!(class("hyper_util"), Some("network"));
        assert_eq!(class("serde_json"), None);
    }

    #[test]
    fn kinds_and_names_come_from_scip_descriptors() {
        let f = "rust-analyzer cargo footnote 0.1.0 app/run().";
        let none = HashSet::new();
        assert_eq!(
            (kind(f), short_name(f, &none).as_str()),
            ("function", "run")
        );
        let t = "rust-analyzer cargo footnote 0.1.0 store/Filters#";
        assert_eq!(
            (kind(t), short_name(t, &none).as_str()),
            ("type", "Filters")
        );
        let m = "scip-typescript npm app HEAD src/`ipc.ts`/spawnSession0:";
        assert_eq!(short_name(m, &none), "spawnSession");
        let l = "scip-typescript npm app HEAD src/`chart.tsx`/typeLiteral10:entry_date.";
        assert_eq!(short_name(l, &none), "entry_date");
        let j =
            "semanticdb maven com.example/app 1.0.0 com/example/Greeter#greet(Ljava/lang/String;).";
        assert_eq!(
            (kind(j), short_name(j, &none).as_str(), package(j)),
            ("function", "greet", Some(("com.example/app", "1.0.0")))
        );
        let jt = "semanticdb maven com.example/app 1.0.0 com/example/Greeter#";
        assert_eq!(
            (kind(jt), short_name(jt, &none).as_str()),
            ("type", "Greeter")
        );
        assert!(contains([1, 0, 9, 1], [4, 2, 4, 8]) && !contains([1, 0, 3, 1], [4, 2, 4, 8]));
        assert_eq!(
            package("rust-analyzer cargo serde_json 1.0.1 Value#"),
            Some(("serde_json", "1.0.1"))
        );
        assert_eq!(package("local 3"), None);
    }

    #[test]
    fn blocks_are_the_first_folders_of_a_path() {
        assert_eq!(block("crates\\code\\src\\lib.rs", 2), "crates/code");
        assert_eq!(block("src/app.rs", 2), "src");
        assert_eq!(block("build.rs", 2), ".");
        assert_eq!(block("crates/code/src/lib.rs", 1), "crates");
    }

    #[test]
    fn explain_query_plan_uses_indexes_without_table_scans() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("code.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', 'h1'), (2, 'src/b.rs', 'h2')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
             (1, 's1', 'alpha', 'function', 'fn alpha()', 1, 10, 20),
             (2, 's2', 'beta', 'function', 'fn beta()', 1, 25, 40),
             (3, 's3', 'gamma', 'module', 'mod gamma', 1, 1, 50),
             (4, 's4', 'delta', 'function', 'fn delta()', 2, 5, 15)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO unresolved(file_id, line, caller_id, name, candidates) VALUES
             (1, 12, 1, 'missing', 'src/b.rs:5'),
             (2, 8, 4, 'other', '')",
            [],
        )
        .unwrap();

        let plan = |sql: &str| -> Vec<String> {
            let mut s = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            s.query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };

        let assert_no_table_scan = |label: &str, lines: &[String]| {
            let joined = lines.join("\n");
            assert!(
                lines.iter().any(|l| l.contains("SEARCH")),
                "{label}: expected SEARCH in plan:\n{joined}"
            );
            for table in ["files", "symbols", "unresolved"] {
                let scan_pat = format!("SCAN {table}");
                assert!(
                    !lines.iter().any(|l| l.contains(&scan_pat)),
                    "{label}: unexpected `{scan_pat}` in plan:\n{joined}"
                );
            }
        };

        // enclosing_symbols & outline
        let enclosing_plan = plan(
            "SELECT s.name, s.kind, s.line, s.end_line
             FROM files f
             JOIN symbols s ON s.file_id = f.id
             WHERE f.path = 'src/a.rs' AND s.kind != 'module'
             ORDER BY s.line",
        );
        assert_no_table_scan("enclosing_symbols", &enclosing_plan);
        assert!(
            enclosing_plan
                .iter()
                .any(|l| l.contains("symbols_file_line")),
            "enclosing_symbols should use symbols_file_line:\n{}",
            enclosing_plan.join("\n")
        );

        let outline_plan = plan(
            "SELECT s.name, s.kind, s.signature, s.line, s.end_line
             FROM files f
             JOIN symbols s ON s.file_id = f.id
             WHERE f.path = 'src/a.rs' AND s.kind != 'module'
             ORDER BY s.line",
        );
        assert_no_table_scan("outline", &outline_plan);
        assert!(
            outline_plan.iter().any(|l| l.contains("symbols_file_line")),
            "outline should use symbols_file_line:\n{}",
            outline_plan.join("\n")
        );

        let unresolved_plan = plan(
            "SELECT path, line, name, caller, candidates FROM (
                SELECT u.rowid AS rid, f.path AS path, u.line AS line, u.name AS name, coalesce(s.name, '') AS caller, u.candidates AS candidates
                FROM files f
                JOIN unresolved u ON u.file_id = f.id
                LEFT JOIN symbols s ON s.id = u.caller_id
                WHERE f.path = 'src/a.rs'
                UNION
                SELECT u.rowid AS rid, f.path AS path, u.line AS line, u.name AS name, s.name AS caller, u.candidates AS candidates
                FROM symbols s
                JOIN unresolved u ON u.caller_id = s.id
                JOIN files f ON f.id = u.file_id
                WHERE s.name = 'alpha'
             ) ORDER BY path, line LIMIT 10",
        );
        assert_no_table_scan("unresolved", &unresolved_plan);

        drop(c);

        // Functional verification (including Windows backslash normalization on input).
        let enc = enclosing_symbols(&db, &["src\\a.rs".to_string()]);
        assert_eq!(enc.len(), 1);
        let spans = enc.get("src/a.rs").unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].name, "alpha");
        assert_eq!(spans[1].name, "beta");

        let out = outline(&db, "src\\a.rs").unwrap();
        assert_eq!(out["symbols"].as_array().unwrap().len(), 2);
        assert_eq!(out["symbols"][0]["name"], "alpha");

        let unr_file = unresolved(&db, "src\\a.rs", 10).unwrap();
        assert_eq!(unr_file["total"], 1);
        assert_eq!(unr_file["unresolved"][0]["name"], "missing");

        let unr_sym = unresolved(&db, "delta", 10).unwrap();
        assert_eq!(unr_sym["total"], 1);
        assert_eq!(unr_sym["unresolved"][0]["name"], "other");
    }

    #[test]
    fn file_dependents_lists_distinct_referencing_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("code.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
             CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
                 file_id INTEGER NOT NULL, line INTEGER NOT NULL, col INTEGER NOT NULL, end_line INTEGER NOT NULL,
                 signature TEXT NOT NULL, doc TEXT NOT NULL);
             CREATE TABLE refs(symbol_id INTEGER NOT NULL, file_id INTEGER NOT NULL, caller_id INTEGER, line INTEGER NOT NULL, origin TEXT NOT NULL);",
        )
        .unwrap();
        c.execute_batch(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', '1'), (2, 'src/b.rs', '2'), (3, 'tests/t.rs', '3');
             INSERT INTO symbols(id, scip, name, kind, file_id, line, col, end_line, signature, doc) VALUES
                 (10, 's10', 'alpha', 'function', 1, 1, 0, 5, 'fn alpha()', ''),
                 (11, 's11', 'mod_a', 'module', 1, 1, 0, 1, 'mod a', '');
             INSERT INTO refs(symbol_id, file_id, caller_id, line, origin) VALUES
                 (10, 1, 10, 2, 'compiler'),
                 (10, 2, NULL, 10, 'compiler'),
                 (10, 2, NULL, 12, 'compiler'),
                 (10, 3, NULL, 4, 'compiler'),
                 (11, 3, NULL, 1, 'compiler');",
        )
        .unwrap();
        drop(c);

        let deps = file_dependents(&db, "src\\a.rs", 5).unwrap();
        assert_eq!(deps, vec!["src/b.rs", "tests/t.rs"]);
        assert!(file_dependents(&db, "src/b.rs", 5).unwrap().is_empty());
        assert!(file_dependents(&db, "src/a.rs", 0).unwrap().is_empty());
    }

    #[test]
    fn parse_unified_diff_keeps_header_lookalike_body_lines_in_their_hunk() {
        // Removed SQL comment `-- migrate users` shows as `--- migrate users`; added `++ x` as `+++ x`.
        let diff = "\
diff --git a/db/schema.sql b/db/schema.sql
index 111..222 100644
--- a/db/schema.sql
+++ b/db/schema.sql
@@ -3 +2,0 @@
--- migrate users
@@ -10 +9,2 @@ create table t
-old
++++ b/not-a-path
++ x
\\ No newline at end of file
@@ -20,0 +21 @@
+tail
diff --git a/other.txt b/other.txt
--- a/other.txt
+++ b/other.txt
@@ -1 +1 @@
-a
+b
";
        let files = parse_unified_diff(diff);
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["db/schema.sql", "other.txt"]);
        assert_eq!(files[0].status, DiffStatus::Modified);
        assert_eq!(files[0].hunks.len(), 3);
        assert_eq!(files[0].hunks[2].new_start, 21);
        assert!(
            files[0]
                .hunk_lines
                .contains(&"-- migrate users".to_string())
        );
        assert!(files[0].hunk_lines.contains(&"+ x".to_string()));
        assert_eq!(files[1].hunks.len(), 1);
    }

    #[test]
    fn parse_unified_diff_handles_modifications_additions_deletions_and_quotes() {
        let diff = "\
diff --git a/src/z.rs b/src/z.rs
index 111..222 100644
--- a/src/z.rs
+++ b/src/z.rs
@@ -10 +10,2 @@ fn alpha() {
-old
+new1
+@@ -99 +99 @@ not a hunk header
@@ -20,0 +21 @@ fn beta() {
+inserted
@@ -30,2 +30,0 @@ fn gamma() {
-gone1
-gone2
diff --git a/src/new.rs b/src/new.rs
new file mode 100644
--- /dev/null
+++ b/src/new.rs
@@ -0,0 +1,4 @@
+pub fn fresh() {}
diff --git a/src/old.rs b/src/old.rs
deleted file mode 100644
--- a/src/old.rs
+++ /dev/null
@@ -1,3 +0,0 @@
-pub fn legacy() {}
diff --git \"a/src/a \\\"quoted\\\".rs\" \"b/src/a \\\"quoted\\\".rs\"
--- \"a/src/a \\\"quoted\\\".rs\"
+++ \"b/src/a \\\"quoted\\\".rs\"
@@ -5,1 +5,1 @@
-x
+y
";
        let files = parse_unified_diff(diff);
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "src/a \"quoted\".rs",
                "src/new.rs",
                "src/old.rs",
                "src/z.rs"
            ]
        );

        assert_eq!(files[0].status, DiffStatus::Modified);
        assert_eq!(
            files[0].hunks,
            vec![DiffHunk {
                old_start: 5,
                old_count: 1,
                new_start: 5,
                new_count: 1
            }]
        );

        assert_eq!(files[1].status, DiffStatus::Added);
        assert_eq!(
            files[1].hunks,
            vec![DiffHunk {
                old_start: 0,
                old_count: 0,
                new_start: 1,
                new_count: 4
            }]
        );

        assert_eq!(files[2].status, DiffStatus::Deleted);
        assert_eq!(
            files[2].hunks,
            vec![DiffHunk {
                old_start: 1,
                old_count: 3,
                new_start: 0,
                new_count: 0
            }]
        );

        assert_eq!(files[3].status, DiffStatus::Modified);
        assert_eq!(
            files[3].hunks,
            vec![
                DiffHunk {
                    old_start: 10,
                    old_count: 1,
                    new_start: 10,
                    new_count: 2
                },
                DiffHunk {
                    old_start: 20,
                    old_count: 0,
                    new_start: 21,
                    new_count: 1
                },
                DiffHunk {
                    old_start: 30,
                    old_count: 2,
                    new_start: 30,
                    new_count: 0
                },
            ]
        );
    }

    #[test]
    fn impact_from_diff_maps_enclosing_symbols_and_filters_diff_internal_callers() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("code.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute(
            "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
            [],
        )
        .unwrap();
        c.execute_batch(
            "INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/core.rs', 'h1'),
                (2, 'src/api.rs', 'h2'),
                (3, 'tests/api_test.rs', 'h3');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (10, 's10', 'Engine', 'type', 'struct Engine', 1, 1, 30),
                (11, 's11', 'helper', 'function', 'fn helper()', 1, 3, 10),
                (12, 's12', 'internal_caller', 'function', 'fn internal_caller()', 1, 12, 20),
                (13, 's13', 'untouched_sibling', 'function', 'fn untouched_sibling()', 1, 22, 28),
                (20, 's20', 'handle', 'function', 'fn handle()', 2, 1, 10),
                (21, 's21', 'entry', 'function', 'fn entry()', 2, 12, 20),
                (30, 's30', 'test_entry', 'function', 'fn test_entry()', 3, 1, 8);
             INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (11, 1, 15, 12, 'compiler'),
                (11, 1, 25, 13, 'compiler'),
                (12, 2, 5, 20, 'compiler'),
                (20, 2, 16, 21, 'compiler'),
                (21, 3, 4, 30, 'compiler');",
        )
        .unwrap();
        drop(c);

        // Edit inside `helper` (line 5) and `internal_caller` (line 15); both sit inside `Engine` (1..=30).
        let diff = parse_unified_diff(
            "\
diff --git a/src/core.rs b/src/core.rs
--- a/src/core.rs
+++ b/src/core.rs
@@ -5,1 +5,1 @@
-a
+b
@@ -15,1 +15,1 @@
-c
+d
",
        );
        let out = impact_from_diff(&db, None, &diff, Some("origin/main"), &[], 3, 50).unwrap();
        assert_eq!(out["mode"], "diff");
        assert_eq!(out["base"], "origin/main");

        // Innermost enclosing symbols only (`Engine` is NOT pulled in), in deterministic line order.
        let changed: Vec<&str> = out["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(changed, vec!["helper", "internal_caller"], "{out}");

        // `internal_caller` is in the diff set so it must NOT appear in external callers.
        let callers: Vec<(&str, u64)> = out["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["name"].as_str().unwrap(), c["level"].as_u64().unwrap()))
            .collect();
        assert_eq!(
            callers,
            vec![("handle", 1), ("untouched_sibling", 1), ("entry", 2)],
            "{out}"
        );
        let tests: Vec<(&str, u64)> = out["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["name"].as_str().unwrap(), c["level"].as_u64().unwrap()))
            .collect();
        assert_eq!(tests, vec![("test_entry", 3)], "{out}");

        // Depth=1 stops before `entry` and `test_entry`.
        let shallow = impact_from_diff(&db, None, &diff, None, &[], 1, 50).unwrap();
        let shallow_callers: Vec<&str> = shallow["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(shallow_callers, vec!["handle", "untouched_sibling"]);
        assert_eq!(shallow["tests"], json!([]));

        // Editing line 1 (class header of `Engine`) maps to `Engine` itself.
        let header_diff = parse_unified_diff(
            "\
diff --git a/src/core.rs b/src/core.rs
--- a/src/core.rs
+++ b/src/core.rs
@@ -1,1 +1,1 @@
-struct Engine {
+pub struct Engine {
",
        );
        let header_out = impact_from_diff(&db, None, &header_diff, None, &[], 3, 50).unwrap();
        let header_syms: Vec<&str> = header_out["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(header_syms, vec!["Engine"]);

        // Pure zero-count deletion right after `helper`'s closing line 10 must not falsely match `helper`.
        let boundary = vec![DiffFile {
            path: "src/core.rs".into(),
            status: DiffStatus::Modified,
            hunks: vec![DiffHunk {
                old_start: 11,
                old_count: 1,
                new_start: 10,
                new_count: 0,
            }],
            hunk_lines: Vec::new(),
        }];
        let boundary_out = impact_from_diff(&db, None, &boundary, None, &[], 3, 50).unwrap();
        let boundary_syms: Vec<&str> = boundary_out["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        // Line 10 is inside `Engine` (1..=30) between methods, not inside `helper` (3..=10).
        assert_eq!(boundary_syms, vec!["Engine"]);
    }

    #[test]
    fn impact_and_impact_from_diff_include_null_caller_js_test_refs() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("js_proj");
        let db = dir.path().join("code.db");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/math.js"),
            "export function helper(x) { return x + 1; }\nexport function wrap(x) { return helper(x) * 2; }\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("src/app.js"),
            "import { helper } from './math.js';\nconsole.log(helper(1));\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("foo.test.js"),
            "import { helper, wrap } from './src/math.js';\ntest('direct', () => {\n  helper(1);\n  helper(2);\n});\ntest('wrapped', () => wrap(3));\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("bar.test.js"),
            "import { helper } from './src/math.js';\ntest('other', () => helper(4));\n",
        )
        .unwrap();

        let built = index(&repo, &db).unwrap();
        assert_eq!(built["origin"], "resolved", "{built}");

        let assert_expected = |out: &Value| {
            let tests: Vec<(&str, &str, &str, u64, u64, u64)> = out["tests"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    (
                        c["path"].as_str().unwrap(),
                        c["name"].as_str().unwrap(),
                        c["kind"].as_str().unwrap(),
                        c["level"].as_u64().unwrap(),
                        c["line"].as_u64().unwrap(),
                        c["call_line"].as_u64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(
                tests,
                vec![
                    ("bar.test.js", "<top-level>", "file", 1, 2, 2),
                    ("foo.test.js", "<top-level>", "file", 1, 3, 3),
                ],
                "{out}"
            );

            let callers: Vec<(&str, &str, &str, u64)> = out["callers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    (
                        c["path"].as_str().unwrap(),
                        c["name"].as_str().unwrap(),
                        c["kind"].as_str().unwrap(),
                        c["level"].as_u64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(
                callers,
                vec![
                    ("src/app.js", "<top-level>", "file", 1),
                    ("src/math.js", "wrap", "function", 1),
                ],
                "{out}"
            );

            assert_eq!(out["counts"]["tests"], 2, "{out}");
            assert_eq!(out["counts"]["callers"], 2, "{out}");
            assert_eq!(
                out["files"],
                json!(["bar.test.js", "foo.test.js", "src/app.js", "src/math.js"]),
                "{out}"
            );
        };

        let sym_out = impact(&db, "helper", 3, 50).unwrap();
        assert_expected(&sym_out);

        let diff = parse_unified_diff(
            "\
diff --git a/src/math.js b/src/math.js
--- a/src/math.js
+++ b/src/math.js
@@ -1,1 +1,1 @@
-export function helper(x) { return x + 1; }
+export function helper(x) { return x + 2; }
",
        );
        let diff_out = impact_from_diff(&db, None, &diff, None, &[], 3, 50).unwrap();
        assert_expected(&diff_out);
    }

    #[test]
    fn typescript_constructor_calls_have_the_constructor_as_caller_and_new_x_calls_the_class() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("ts_proj");
        let db = dir.path().join("code.db");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let w = |p: &str, s: &str| std::fs::write(repo.join(p), s).unwrap();
        w(
            "src/util.ts",
            "export function wire() {}
",
        );
        w(
            "src/svc.ts",
            "import { wire } from './util';
export class Svc {
  constructor() {
    wire();
  }
}
",
        );
        w(
            "src/main.ts",
            "import { Svc } from './svc';
export function boot() {
  return new Svc();
}
",
        );
        index(&repo, &db).unwrap();
        let callers = |name: &str| -> Vec<(String, String)> {
            impact(&db, name, 1, 50).unwrap()["callers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    (
                        c["path"].as_str().unwrap().to_string(),
                        c["name"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        };
        assert_eq!(
            callers("wire"),
            [("src/svc.ts".to_string(), "constructor".to_string())]
        );
        assert_eq!(
            callers("Svc"),
            [("src/main.ts".to_string(), "boot".to_string())]
        );
    }

    #[test]
    fn impact_classifies_inline_rust_tests_without_misclassifying_prod_callers() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("rust_inline");
        let db = dir.path().join("code.db");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/foo.rs"),
            r#"pub fn helper() -> u32 { 1 }
pub fn prod_helper() -> u32 { helper() }
#[cfg(not(test))]
pub fn prod_only() -> u32 { helper() }
#[test]
fn top_level_check() { let _ = helper(); }
#[cfg(test)]
mod tests {
    use super::*;
    fn local_fixture() -> u32 { helper() }
    #[test]
    fn helper_works() { let _ = helper(); let _ = local_fixture(); }
    #[tokio::test]
    async fn async_helper_works() { let _ = helper(); }
}
#[cfg(test)]
mod custom_unit {
    use super::*;
    #[test]
    fn custom_behaves() { let _ = helper(); }
}
"#,
        )
        .unwrap();
        std::fs::write(
            repo.join("src/bar.rs"),
            "use crate::foo::helper;\npub fn run() -> u32 { helper() }\n",
        )
        .unwrap();

        let built = index(&repo, &db).unwrap();
        assert_eq!(built["origin"], "resolved", "{built}");

        let assert_expected = |out: &Value| {
            let mut tests: Vec<&str> = out["tests"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["name"].as_str().unwrap())
                .collect();
            tests.sort();
            assert_eq!(
                tests,
                vec![
                    "async_helper_works",
                    "custom_behaves",
                    "helper_works",
                    "local_fixture",
                    "top_level_check",
                ],
                "{out}"
            );

            let mut callers: Vec<(&str, &str)> = out["callers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| (c["path"].as_str().unwrap(), c["name"].as_str().unwrap()))
                .collect();
            callers.sort();
            assert_eq!(
                callers,
                vec![
                    ("src/bar.rs", "run"),
                    ("src/foo.rs", "prod_helper"),
                    ("src/foo.rs", "prod_only"),
                ],
                "{out}"
            );
        };

        let sym_out = impact(&db, "helper", 3, 50).unwrap();
        assert_expected(&sym_out);

        let diff = parse_unified_diff(
            "\
diff --git a/src/foo.rs b/src/foo.rs
--- a/src/foo.rs
+++ b/src/foo.rs
@@ -1,1 +1,1 @@
-pub fn helper() -> u32 { 1 }
+pub fn helper() -> u32 { 2 }
",
        );
        let diff_out = impact_from_diff(&db, None, &diff, None, &[], 3, 50).unwrap();
        assert_expected(&diff_out);
    }

    /// A hub with ten callers, each called from two places (one of them in an inline `tests` module, one file-scoped), in
    /// two files and with both origins: the walk finds the same callers, in the same order, whether a level is asked for
    /// symbol by symbol or in one query (#242).
    #[test]
    fn impact_walk_batches_a_wide_level_without_changing_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wide.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', 'h1'), (2, 'src/b.rs', 'h2');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 'rust-analyzer cargo demo 0.1.0 a/hub().', 'hub', 'function', 'fn hub()', 1, 1, 2),
                (50, 'rust-analyzer cargo demo 0.1.0 a/tests/', 'tests', 'module', 'mod tests', 2, 100, 200);",
        )
        .unwrap();
        for i in 0..10_i64 {
            let (id, file, line) = (10 + i, 1 + i % 2, 10 + 3 * i);
            c.execute(
                "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (?1, ?2, ?3, 'function', 'fn', ?4, ?5, ?6)",
                params![id, format!("rust-analyzer cargo demo 0.1.0 a/mid{i}()."), format!("mid{i}"), file, line, line + 2],
            )
            .unwrap();
            c.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (1, ?1, ?2, ?3, ?4)",
                params![file, line + 1, id, if i % 3 == 0 { "resolved" } else { "compiler" }],
            )
            .unwrap();
            // Two callers of each, a shared one among them (reached from several frontier symbols), one in the test module.
            for (n, caller) in [(0_i64, 30 + i), (1, 40)] {
                if caller == 40 && i == 0 {
                    c.execute(
                        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (40, 'rust-analyzer cargo demo 0.1.0 a/shared().', 'shared', 'function', 'fn', 1, 70, 72)",
                        [],
                    )
                    .unwrap();
                } else if caller != 40 {
                    c.execute(
                        "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (?1, ?2, ?3, 'function', 'fn', 2, ?4, ?4)",
                        params![caller, format!("rust-analyzer cargo demo 0.1.0 a/up{i}()."), format!("up{i}"), 110 + 2 * i],
                    )
                    .unwrap();
                }
                c.execute(
                    "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (?1, ?2, ?3, ?4, 'compiler')",
                    params![id, 1 + n, 5 + i + n, caller],
                )
                .unwrap();
            }
            // A file-scoped call of the middle symbol, in either file.
            c.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (?1, ?2, 3, NULL, 'resolved')",
                params![id, 1 + i % 2],
            )
            .unwrap();
        }
        let walk = |batch_from: usize, depth: usize| {
            let (callers, graded) =
                walk_impact_callers_from(&c, &[1], depth, 1000, batch_from).unwrap();
            let rows: Vec<_> = callers
                .into_iter()
                .map(|k| {
                    (
                        k.level,
                        k.name,
                        k.kind,
                        k.path,
                        k.line,
                        k.call_line,
                        k.origin,
                        k.is_test,
                    )
                })
                .collect();
            (rows, graded)
        };
        for depth in [1, 2, 3] {
            let (one_by_one, graded_one) = walk(usize::MAX, depth);
            let (batched, graded_batched) = walk(1, depth);
            assert_eq!(one_by_one, batched, "depth {depth}");
            assert_eq!(graded_one, graded_batched, "depth {depth}");
        }
        let (rows, _) = walk(usize::MAX, 3);
        assert!(
            rows.iter().any(|r| r.0 == 2),
            "the walk reached a second level: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.1 == "<top-level>"),
            "file-scoped calls are kept: {rows:?}"
        );
        // The default threshold (the frontier here is ten wide) is one of the two ways.
        let (callers, _) = walk_impact_callers(&c, &[1], 3, 1000).unwrap();
        assert_eq!(callers.len(), rows.len());
    }

    /// A code graph with `files` and the `symbols` (id, name, file, line) and `refs` (callee, file, line, caller, origin)
    /// given, for the bounded-walk tests (#509).
    fn walk_graph(
        files: &[(i64, &str)],
        symbols: &[(i64, String, i64, i64)],
        refs: &[(i64, i64, i64, Option<i64>, &str)],
    ) -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Connection::open(dir.path().join("walk.db")).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        let tx = c.transaction().unwrap();
        for (id, path) in files {
            tx.execute(
                "INSERT INTO files(id, path, sha256) VALUES (?1, ?2, 'h')",
                params![id, path],
            )
            .unwrap();
        }
        for (id, name, file, line) in symbols {
            tx.execute(
                "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES (?1, ?2, ?3, 'function', 'fn', ?4, ?5, ?5)",
                params![id, format!("s{id}"), name, file, line],
            )
            .unwrap();
        }
        for (callee, file, line, caller, origin) in refs {
            tx.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![callee, file, line, caller, origin],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        (dir, c)
    }

    /// A hub with 1,500 callers, probed symbol by symbol: the walk stops at `4 * limit` callers and reads about as many
    /// rows, not the whole level (#509).
    #[test]
    fn impact_walk_stops_a_narrow_level_at_the_cap() {
        let mut symbols = vec![(1, "hub".to_string(), 1, 1)];
        let mut refs = Vec::new();
        for i in 0..1500_i64 {
            symbols.push((1000 + i, format!("c{i}"), 1, 10 + i));
            refs.push((1, 1, 10 + i, Some(1000 + i), "compiler"));
        }
        let (_dir, c) = walk_graph(&[(1, "src/a.rs")], &symbols, &refs);
        let (limit, max_walk) = (20, 80);
        let (callers, _, rows_read) =
            walk_impact_callers_counted(&c, &[1], 3, limit, usize::MAX).unwrap();
        assert_eq!(callers.len(), max_walk);
        assert!(rows_read <= max_walk + 20, "read {rows_read} rows");
    }

    /// A hub with 20 callers, each called by 150 others (3,000 rows on the second level), asked for in batches: the walk
    /// stops at `4 * limit` callers without reading the whole second level (#509).
    #[test]
    fn impact_walk_stops_a_wide_level_at_the_cap() {
        let mut symbols = vec![(1, "hub".to_string(), 1, 1)];
        let mut refs = Vec::new();
        for i in 0..20_i64 {
            let mid = 10 + i;
            symbols.push((mid, format!("mid{i}"), 1, 10 + i));
            refs.push((1, 1, 10 + i, Some(mid), "compiler"));
            for j in 0..150_i64 {
                let up = 1000 + i * 150 + j;
                symbols.push((up, format!("up{i}_{j}"), 2, up));
                refs.push((mid, 2, up, Some(up), "compiler"));
            }
        }
        let (_dir, c) = walk_graph(&[(1, "src/a.rs"), (2, "src/b.rs")], &symbols, &refs);
        let (limit, max_walk) = (20, 80);
        let (callers, _, rows_read) =
            walk_impact_callers_counted(&c, &[1], 2, limit, BATCH_FRONTIER).unwrap();
        assert_eq!(callers.len(), max_walk);
        assert!(rows_read <= 4 * max_walk, "read {rows_read} rows");
    }

    /// A frontier symbol whose first rows are callers already seen (each with both origins), more of them than the walk
    /// has room left for, then new callers and file-scoped calls: the bounded walk still finds every caller an unbounded
    /// one finds, probed one by one or batched (#509).
    #[test]
    fn impact_walk_keeps_callers_past_already_seen_rows() {
        let mut symbols = vec![(1, "hub".to_string(), 1, 1)];
        let mut refs = Vec::new();
        // 45 callers of the hub; the first of them is called by the 44 others with both origins, and by the hub.
        for i in 0..45_i64 {
            symbols.push((10 + i, format!("a{i:02}"), 1, 10 + i));
            refs.push((1, 1, 10 + i, Some(10 + i), "compiler"));
            if i > 0 {
                refs.push((10, 1, 10 + i, Some(10 + i), "compiler"));
                refs.push((10, 1, 10 + i, Some(10 + i), "resolved"));
            }
        }
        refs.push((10, 1, 1, Some(1), "compiler"));
        // Then, in a file that sorts after, ten new callers with both origins and file-scoped calls.
        for i in 0..10_i64 {
            symbols.push((100 + i, format!("z{i}"), 2, 10 + i));
            refs.push((10, 2, 10 + i, Some(100 + i), "compiler"));
            refs.push((10, 2, 10 + i, Some(100 + i), "resolved"));
        }
        refs.push((10, 2, 1, None, "compiler"));
        refs.push((10, 2, 2, None, "resolved"));
        let (_dir, c) = walk_graph(&[(1, "src/a.rs"), (2, "src/z.rs")], &symbols, &refs);
        let walk = |limit: usize, batch_from: usize| {
            let (callers, graded, _) =
                walk_impact_callers_counted(&c, &[1], 2, limit, batch_from).unwrap();
            let rows: Vec<_> = callers
                .into_iter()
                .map(|k| (k.level, k.name, k.path, k.line, k.call_line, k.origin))
                .collect();
            (rows, graded)
        };
        let (unbounded, graded) = walk(10_000, usize::MAX);
        assert_eq!(unbounded.len(), 45 + 10 + 2, "{unbounded:?}");
        for batch_from in [usize::MAX, BATCH_FRONTIER] {
            assert_eq!(
                walk(20, batch_from),
                (unbounded.clone(), graded),
                "batch_from {batch_from}"
            );
            assert_eq!(
                walk(10_000, batch_from),
                (unbounded.clone(), graded),
                "batch_from {batch_from}"
            );
        }
    }

    /// The call sites of a caller stay in the order the links were written, with the covering `refs_symbol` too: the index
    /// holds them by line (#242).
    #[test]
    fn lookup_lists_call_lines_in_the_order_they_were_written() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("order.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(
            "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler');
             INSERT INTO files(id, path, sha256) VALUES (1, 'src/a.rs', 'h1');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 'rust-analyzer cargo demo 0.1.0 a/callee().', 'callee', 'function', 'fn callee()', 1, 1, 2),
                (2, 'rust-analyzer cargo demo 0.1.0 a/caller().', 'caller', 'function', 'fn caller()', 1, 10, 40);
             INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (1, 1, 25, 2, 'compiler'), (1, 1, 12, 2, 'compiler'), (1, 1, 30, 2, 'compiler'), (1, 1, 11, 2, 'compiler');",
        )
        .unwrap();
        drop(c);
        let v = lookup_symbols(&db, "callee", 10, LookupMode::Full).unwrap();
        assert_eq!(
            v["symbols"][0]["callers"][0]["lines"],
            json!([25, 12, 30, 11])
        );
    }

    #[test]
    fn impact_preserves_legacy_cached_db_compat_for_inline_rust_tests() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("legacy.db");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute(
            "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
            [],
        )
        .unwrap();
        c.execute_batch(
            "INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/foo.rs', 'h1'),
                (2, 'src/main/java/com/example/App.java', 'h2');
             INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 'rust-analyzer cargo demo 0.1.0 foo/helper().', 'helper', 'function', 'pub fn helper()', 1, 1, 3),
                (2, 'rust-analyzer cargo demo 0.1.0 foo/tests/helper_works().', 'helper_works', 'function', 'fn helper_works()', 1, 12, 15),
                (3, 'treesitter local demo . src/foo.rs/tests:10/', 'tests', 'module', 'mod tests', 1, 10, 20),
                (4, 'treesitter local demo . src/foo.rs/ts_inline_check:16().', 'ts_inline_check', 'function', 'fn ts_inline_check()', 1, 16, 19),
                (5, 'semanticdb maven com.example/app 1.0.0 com/example/App#run(Lcom/example/test/Config;).', 'run', 'function', 'void run(Config c)', 2, 1, 5),
                (6, 'rust-analyzer cargo demo 0.1.0 foo/prod_caller().', 'prod_caller', 'function', 'pub fn prod_caller()', 1, 4, 8);
             INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (1, 1, 13, 2, 'compiler'),
                (1, 1, 17, 4, 'resolved'),
                (1, 2, 3, 5, 'compiler'),
                (1, 1, 5, 6, 'compiler');",
        )
        .unwrap();

        let mut stmt = c
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT r.caller_id, cs.name, cs.kind, cf.path, cs.line, min(r.line), r.origin,
                        COALESCE(cs.file_id, r.file_id), cs.scip
                 FROM refs r
                 LEFT JOIN symbols cs ON cs.id = r.caller_id
                 JOIN files cf ON cf.id = COALESCE(cs.file_id, r.file_id)
                 WHERE r.symbol_id = 1 AND (r.caller_id IS NULL OR r.caller_id != 1)
                 GROUP BY r.caller_id, COALESCE(cs.file_id, r.file_id), r.origin",
            )
            .unwrap();
        let plan_lines: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let joined = plan_lines.join("\n");
        assert!(
            plan_lines.iter().any(|l| l.contains("refs_symbol")),
            "expected refs_symbol index in plan:\n{joined}"
        );
        for scan in ["SCAN refs", "SCAN symbols", "SCAN files"] {
            assert!(
                !plan_lines.iter().any(|l| l.contains(scan)),
                "unexpected {scan} in plan:\n{joined}"
            );
        }
        drop(stmt);
        drop(c);

        let out = impact(&db, "helper", 3, 50).unwrap();
        let mut tests: Vec<&str> = out["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        tests.sort();
        assert_eq!(tests, vec!["helper_works", "ts_inline_check"], "{out}");

        let mut callers: Vec<&str> = out["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        callers.sort();
        assert_eq!(callers, vec!["prod_caller", "run"], "{out}");
    }

    #[test]
    fn write_validates_scip_paths_rejects_traversal_and_symlinks_and_deduplicates() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(outside.join("secret.rs"), "pub fn secret() {}\n").unwrap();
        std::fs::write(repo.join("src/good.rs"), "pub fn good_fn() {}\n").unwrap();

        let linked_dir = repo.join("src").join("linked");
        let linked_ok = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&linked_dir)
                    .arg(&outside)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside, &linked_dir).is_ok()
            }
        };
        assert!(linked_ok);

        let sym_good = "rust-analyzer cargo demo 0.1.0 good/good_fn().";
        let sym_bad = "rust-analyzer cargo demo 0.1.0 secret/secret().";
        let make_doc = |path: &str, sym: &str, name: &str| scip::Document {
            path: path.into(),
            symbols: vec![scip::Symbol {
                symbol: sym.into(),
                display_name: name.into(),
                signature: format!("pub fn {name}()"),
            }],
            occurrences: vec![scip::Occurrence {
                range: [0, 7, 0, 14],
                symbol: sym.into(),
                roles: scip::DEFINITION,
                enclosing: Some([0, 0, 0, 20]),
                ..Default::default()
            }],
            ..Default::default()
        };

        let docs = vec![
            make_doc("../outside/secret.rs", sym_bad, "secret"),
            make_doc("/etc/passwd", sym_bad, "secret"),
            make_doc("C:\\Windows\\secret.rs", sym_bad, "secret"),
            make_doc("src/linked/secret.rs", sym_bad, "secret"),
            make_doc("src/good.rs", sym_good, "good_fn"),
            make_doc("./src\\good.rs", sym_good, "good_fn"),
        ];

        let db = dir.path().join("out.db");
        let (files, syms, _) =
            write(&db, &repo, &docs, "compiler", &vec![true; docs.len()]).unwrap();
        assert_eq!(files, 1);
        assert_eq!(syms, 1);

        let c = Connection::open(&db).unwrap();
        let stored_paths: Vec<String> = c
            .prepare("SELECT path FROM files ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(stored_paths, vec!["src/good.rs"]);
        let stored_syms: Vec<String> = c
            .prepare("SELECT name FROM symbols ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(stored_syms, vec!["good_fn"]);

        #[cfg(windows)]
        let _ = std::fs::remove_dir(&linked_dir);
    }

    /// Review of #419, finding 5: a rollback journal of the old graph never survives the rename of a new one over it.
    #[test]
    fn replace_db_drops_the_old_graphs_journal() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("g.db");
        let building = dir.path().join("g.building");
        std::fs::write(&db, b"old").unwrap();
        std::fs::write(&building, b"new").unwrap();
        let journal = dir.path().join("g.db-journal");
        std::fs::write(&journal, b"left by a stamp refresh that died").unwrap();
        replace_db(&building, &db).unwrap();
        assert!(!journal.exists());
        assert_eq!(std::fs::read(&db).unwrap(), b"new");
    }

    #[test]
    fn unique_temp_paths_and_concurrent_index_leave_no_temp_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let db = dir.path().join("graph/code.db");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/lib.js"),
            "export function alpha() { return 1; }\nexport function beta() { return alpha(); }\n",
        )
        .unwrap();

        let p1 = unique_temp_path(&db, "building").unwrap();
        let p2 = unique_temp_path(&db, "building").unwrap();
        assert_ne!(p1, p2);

        // Concurrent indexing into the same `db` path must never race on shared temp files.
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..4)
                .map(|_| s.spawn(|| index(&repo, &db).unwrap()))
                .collect();
            for h in handles {
                let res = h.join().unwrap();
                assert_eq!(res["files"], 1);
            }
        });

        let mut entries: Vec<String> = std::fs::read_dir(db.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        // The graph, its parser facts store, its lock (#416), and the shared L2 facts cache (#593); no temporary file.
        assert_eq!(
            entries,
            vec!["code.db", "code.facts", "code.lock", "shared.facts-cache"],
            "leftover temp files: {entries:?}"
        );

        // Guard cleans up temp file when a build fails before rename.
        let fail_db = dir.path().join("fail_target");
        std::fs::create_dir_all(&fail_db).unwrap();
        assert!(index(&repo, &fail_db).is_err());
        let root_entries: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !root_entries
                .iter()
                .any(|n| n.contains(".building") || n.contains(".scip")),
            "leftover temp files on error: {root_entries:?}"
        );
    }

    #[test]
    fn enclosing_caller_sweep_matches_linear_scan_on_nested_and_overlapping_spans() {
        let items = vec![
            ("outer_class", [0, 0, 50, 1]),
            ("outer_tie_a", [10, 0, 20, 10]),
            ("outer_tie_b", [10, 0, 20, 10]),
            ("inner_fn", [12, 4, 18, 5]),
            ("narrow_col", [14, 10, 14, 25]),
            ("later_fn", [30, 0, 35, 1]),
        ];
        let queries = vec![
            [14, 15, 14, 20], // inside narrow_col, inner_fn, ties, outer_class
            [14, 6, 14, 12],  // inside inner_fn (outside narrow_col)
            [11, 2, 11, 8],   // inside ties (ties must pick first in items order: outer_tie_a)
            [25, 0, 25, 5],   // inside outer_class only
            [32, 4, 32, 9],   // inside later_fn
            [2, 0, 2, 5],     // out-of-order earlier query inside outer_class
            [60, 0, 60, 5],   // outside all spans
        ];
        let idx = SpanIndex::new(&items);
        let fast_ranges = idx.resolve_ranges(&queries);
        let expected_ranges: Vec<Option<&str>> = queries
            .iter()
            .map(|q| {
                items
                    .iter()
                    .filter(|(_, e)| contains(*e, *q))
                    .min_by_key(|(_, e)| (e[2] - e[0], e[3] - e[1]))
                    .map(|&(s, _)| s)
            })
            .collect();
        assert_eq!(fast_ranges, expected_ranges);

        let lines = vec![14, 11, 32, 60, 2];
        let fast_lines = idx.resolve_lines(&lines);
        let expected_lines: Vec<Option<&str>> = lines
            .iter()
            .map(|&at| {
                items
                    .iter()
                    .filter(|(_, e)| i64::from(e[0]) <= at && at <= i64::from(e[2]))
                    .min_by_key(|(_, e)| e[2] - e[0])
                    .map(|&(s, _)| s)
            })
            .collect();
        assert_eq!(fast_lines, expected_lines);

        // Also confirm write() builds all secondary indexes after deferred creation.
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("a.rs"), "").unwrap();
        let db = dir.path().join("graph.db");
        write(
            &db,
            &repo,
            &[scip::Document {
                path: "a.rs".into(),
                symbols: vec![scip::Symbol {
                    symbol: "rust-analyzer cargo demo 0.1.0 f().".into(),
                    display_name: "f".into(),
                    signature: "fn f()".into(),
                }],
                occurrences: vec![scip::Occurrence {
                    range: [0, 0, 0, 1],
                    symbol: "rust-analyzer cargo demo 0.1.0 f().".into(),
                    roles: scip::DEFINITION,
                    enclosing: Some([0, 0, 2, 1]),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            "compiler",
            &[true],
        )
        .unwrap();
        let c = Connection::open(&db).unwrap();
        let mut indexes: Vec<String> = c
            .prepare("SELECT name FROM sqlite_master WHERE type='index' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        indexes.sort();
        assert_eq!(
            indexes,
            vec![
                "guesses_symbol",
                "refs_caller",
                "refs_symbol",
                "symbols_file_line",
                "symbols_name",
                "unresolved_caller",
                "unresolved_file",
                "unresolved_name",
            ]
        );
    }

    #[test]
    fn open_graph_reads_return_the_same_symbols_as_the_path_reads() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        let db = dir.path().join("code.db");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/math.js"),
            "export function targetFn(x) { return helper(x); }\nfunction helper(x) { return x + 1; }\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("src/use.js"),
            "import { targetFn } from './math.js';\nexport function caller() { return targetFn(2) + targetFn(3); }\n",
        )
        .unwrap();
        index(&repo, &db).unwrap();

        let c = open_reader(&db).unwrap();
        let by_path = lookup(&db, "targetFn", 6).unwrap();
        let by_conn = lookup_in(&c, "targetFn", 6).unwrap();
        assert!(!by_path["symbols"].as_array().unwrap().is_empty());
        assert_eq!(by_conn["symbols"], by_path["symbols"]);
        assert_eq!(
            outline_in(&c, "src/math.js").unwrap()["symbols"],
            outline(&db, "src/math.js").unwrap()["symbols"]
        );
    }

    #[test]
    fn lookup_summary_matches_lookup_fields_without_disk_reads() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        let db = dir.path().join("code.db");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/math.js"),
            "export function targetFn(x) { return helper(x); }\nfunction helper(x) { return x + 1; }\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("src/use.js"),
            "import { targetFn } from './math.js';\nexport function caller() { return targetFn(2) + targetFn(3); }\n",
        )
        .unwrap();

        index(&repo, &db).unwrap();
        let full = lookup(&db, "targetFn", 10).unwrap();
        // Delete source files on disk so any staleness disk check would report them stale.
        std::fs::remove_dir_all(&repo).unwrap();

        let summary = lookup_summary(&db, "targetFn", 10).unwrap();
        assert_eq!(summary["root"], full["root"]);
        assert_eq!(summary["origin"], full["origin"]);
        assert_eq!(summary["stale"], json!([]));
        let s_arr = summary["symbols"].as_array().unwrap();
        let f_arr = full["symbols"].as_array().unwrap();
        assert_eq!(s_arr.len(), 1);
        assert_eq!(s_arr.len(), f_arr.len());
        for key in ["name", "kind", "signature", "path", "lines", "references"] {
            assert_eq!(s_arr[0][key], f_arr[0][key], "mismatch on {key}");
        }
        assert!(s_arr[0].get("callers").is_none());
        assert!(s_arr[0].get("callees").is_none());
        assert!(s_arr[0].get("guessed_callers").is_none());
    }

    #[test]
    fn map_enforces_footnoteignore_on_existing_db_rows() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let db = dir.path().join("code.db");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("skills/demo")).unwrap();
        std::fs::create_dir_all(repo.join("bench")).unwrap();
        std::fs::write(repo.join("src/app.js"), "export function main() {}\n").unwrap();
        std::fs::write(
            repo.join("skills/demo/run.js"),
            "export function skillRun() {}\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("bench/eval.js"),
            "export function evalBench() {}\n",
        )
        .unwrap();

        // Build DB first before `.footnoteignore` exists (or via stale DB state) so skills & bench are indexed.
        index(&repo, &db).unwrap();
        let before = map(&db, 2, None).unwrap();
        let before_names: Vec<&str> = before["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["name"].as_str())
            .collect();
        assert!(before_names.contains(&"skills/demo"), "{before_names:?}");
        assert!(before_names.contains(&"bench"), "{before_names:?}");

        // Adding `.footnoteignore` must immediately filter ignored blocks out of `map()`, even on the existing DB.
        std::fs::write(repo.join(ts::IGNORE_FILE), "skills/\nbench/\n").unwrap();
        let after = map(&db, 2, None).unwrap();
        let after_names: Vec<&str> = after["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["name"].as_str())
            .collect();
        assert_eq!(after_names, vec!["src"], "{after_names:?}");
    }

    #[test]
    fn roots_over_a_taken_listing_equal_roots_that_walk() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        for p in [
            "crates/a/Cargo.toml",
            "crates/a/src/lib.rs",
            "skills/s/Cargo.toml",
            ".hidden/Cargo.toml",
            "vendor/v/Cargo.toml",
            "node_modules/n/Cargo.toml",
            "app/Cargo.toml",
        ] {
            let f = repo.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "").unwrap();
        }
        std::fs::write(
            repo.join(ts::IGNORE_FILE),
            "skills/
",
        )
        .unwrap();
        let listed = ts::candidates(repo);
        assert!(
            !listed.iter().any(|p| p.starts_with("skills/")),
            "{listed:?}"
        );
        let walked = roots(repo);
        assert_eq!(roots_in(repo, &listed), walked);
        for want in ["app", "crates/a"] {
            assert!(walked.iter().any(|r| r == want), "{walked:?}");
        }
        assert!(
            !walked.iter().any(|r| r.starts_with("skills")
                || r.starts_with(".hidden")
                || r.starts_with("vendor")
                || r.starts_with("node_modules")),
            "{walked:?}"
        );
    }

    #[test]
    fn scip_index_drops_footnoteignore_and_dot_folders_before_write() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let db = dir.path().join("code.db");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("skills/helper")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn prod() {}\n").unwrap();
        std::fs::write(repo.join("skills/helper/tool.rs"), "pub fn skill() {}\n").unwrap();
        std::fs::write(repo.join(ts::IGNORE_FILE), "skills/\n").unwrap();

        let make_doc = |rel: &str, sym: &str| scip::Document {
            path: rel.into(),
            symbols: vec![scip::Symbol {
                symbol: format!("rust-analyzer cargo repo 0.1.0 {sym}()."),
                display_name: sym.into(),
                signature: format!("fn {sym}()"),
            }],
            occurrences: vec![scip::Occurrence {
                range: [0, 0, 0, 1],
                symbol: format!("rust-analyzer cargo repo 0.1.0 {sym}()."),
                roles: scip::DEFINITION,
                enclosing: Some([0, 0, 1, 0]),
                ..Default::default()
            }],
            ..Default::default()
        };

        // Mirror `index()` compiler filtering on SCIP documents containing ignored paths.
        let mut docs = vec![
            make_doc("src/lib.rs", "prod"),
            make_doc("skills/helper/tool.rs", "skill"),
            make_doc(".venv/site/mod.rs", "hidden"),
        ];
        let ig = ts::load_footnote_ignore(&repo);
        docs.retain(|d| normalize_rel_path(&d.path).is_ok_and(|p| !ts::is_ignored_rel(&ig, &p)));
        write(&db, &repo, &docs, "compiler", &vec![true; docs.len()]).unwrap();

        let m = map(&db, 2, None).unwrap();
        let names: Vec<&str> = m["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["name"].as_str())
            .collect();
        assert_eq!(names, vec!["src"], "{names:?}");
    }

    /// A graph of `root` with one function per file (`in_<stem>`, lines 1-3), each file indexed with the given hash.
    fn graph(db: &Path, root: &Path, files: &[(&str, &str)]) {
        let c = Connection::open(db).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute(
            "INSERT INTO meta VALUES ('root', ?1), ('origin', 'compiler')",
            [root.to_string_lossy()],
        )
        .unwrap();
        for (id, (path, sha)) in (1i64..).zip(files) {
            let stem = Path::new(path).file_stem().unwrap().to_string_lossy();
            c.execute(
                "INSERT INTO files(id, path, sha256) VALUES (?1, ?2, ?3)",
                params![id, path, sha],
            )
            .unwrap();
            c.execute(
                "INSERT INTO symbols(scip, name, kind, signature, file_id, line, end_line)
                 VALUES (?1, ?2, 'function', '', ?3, 1, 3)",
                params![format!("s{id}"), format!("in_{stem}"), id],
            )
            .unwrap();
        }
    }

    /// A text file one byte over `safe_read_source`'s cap, and its hash: valid UTF-8 with no NUL, so only the size check
    /// can refuse it.
    fn oversized(path: &Path) -> String {
        let text = "a".repeat(MAX_SOURCE_FILE_BYTES as usize + 1);
        std::fs::write(path, &text).unwrap();
        footnote_core::hash(text.as_bytes())
    }

    #[test]
    fn lookup_counts_a_file_it_may_not_read_as_stale() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let text = "fn ok() {}\n";
        std::fs::write(repo.join("src/ok.rs"), text).unwrap();
        // Indexed with its real hash: a plain read finds it current, the guarded one will not read it.
        let big = oversized(&repo.join("src/big.rs"));
        let db = dir.path().join("code.db");
        let ok = footnote_core::hash(text.as_bytes());
        graph(&db, &repo, &[("src/big.rs", &big), ("src/ok.rs", &ok)]);
        let stale = |name: &str| lookup(&db, name, 10).unwrap()["stale"].clone();
        assert_eq!(stale("in_big"), json!(["src/big.rs"]));
        assert_eq!(stale("in_ok"), json!([]));
        #[cfg(unix)]
        {
            // The same bytes, now through a link to a file outside the project.
            let outside = dir.path().join("outside.rs");
            std::fs::write(&outside, text).unwrap();
            std::fs::remove_file(repo.join("src/ok.rs")).unwrap();
            std::os::unix::fs::symlink(&outside, repo.join("src/ok.rs")).unwrap();
            assert_eq!(stale("in_ok"), json!(["src/ok.rs"]));
        }
    }

    #[test]
    fn impact_from_diff_counts_a_file_it_may_not_read_as_stale() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let text = "fn ok() {}\n";
        std::fs::write(repo.join("src/ok.rs"), text).unwrap();
        // Outside the project, with the hash a hand-made `../outside.rs` row gives it.
        std::fs::write(dir.path().join("outside.rs"), text).unwrap();
        let big = oversized(&repo.join("src/big.rs"));
        let ok = footnote_core::hash(text.as_bytes());
        let db = dir.path().join("code.db");
        let paths = ["src/big.rs", "src/ok.rs", "../outside.rs", "src/gone.rs"];
        graph(
            &db,
            &repo,
            &[
                (paths[0], &big),
                (paths[1], &ok),
                (paths[2], &ok),
                (paths[3], &ok),
            ],
        );
        let diff: Vec<DiffFile> = paths
            .iter()
            .map(|p| DiffFile {
                path: (*p).into(),
                status: DiffStatus::Modified,
                hunks: vec![DiffHunk {
                    old_start: 2,
                    old_count: 1,
                    new_start: 2,
                    new_count: 1,
                }],
                hunk_lines: Vec::new(),
            })
            .collect();
        let stale = || {
            impact_from_diff(&db, Some(&repo), &diff, None, &[], 1, 10).unwrap()["stale"].clone()
        };
        // Refused (over the size cap, outside the root) is stale; a missing file is not, as before (its diff says it).
        assert_eq!(stale(), json!(["../outside.rs", "src/big.rs"]));
        #[cfg(unix)]
        {
            std::fs::remove_file(repo.join("src/ok.rs")).unwrap();
            std::os::unix::fs::symlink(dir.path().join("outside.rs"), repo.join("src/ok.rs"))
                .unwrap();
            assert_eq!(stale(), json!(["../outside.rs", "src/big.rs", "src/ok.rs"]));
        }
    }

    #[test]
    fn impact_from_diff_matches_a_file_it_may_not_read_on_the_new_side() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let big = oversized(&repo.join("src/big.rs"));
        let db = dir.path().join("code.db");
        graph(&db, &repo, &[("src/big.rs", &big)]);
        // 200 lines inserted at the top: nothing on the old side, lines 1-200 on the new one.
        let diff = [DiffFile {
            path: "src/big.rs".into(),
            status: DiffStatus::Modified,
            hunks: vec![DiffHunk {
                old_start: 0,
                old_count: 0,
                new_start: 1,
                new_count: 200,
            }],
            hunk_lines: Vec::new(),
        }];
        let out = impact_from_diff(&db, Some(&repo), &diff, None, &[], 1, 10).unwrap();
        // Not vouched for, so stale; but no hash said it changed, so its lines are this tree's (the new side).
        assert_eq!(out["stale"], json!(["src/big.rs"]), "{out}");
        assert_eq!(out["changed_symbols"][0]["name"], "in_big", "{out}");
    }

    #[cfg(unix)]
    #[test]
    fn map_reads_no_description_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("Cargo.toml"),
            "[package]\nname = \"x\"\ndescription = \"not this project\"\n",
        )
        .unwrap();
        std::fs::write(outside.join("lib.rs"), "//! Not this project.\n").unwrap();
        std::os::unix::fs::symlink(outside.join("Cargo.toml"), repo.join("Cargo.toml")).unwrap();
        std::os::unix::fs::symlink(outside.join("lib.rs"), repo.join("src/lib.rs")).unwrap();
        std::fs::write(repo.join("src/main.rs"), "//! The entry point.\n").unwrap();
        let db = dir.path().join("code.db");
        graph(&db, &repo, &[("src/lib.rs", ""), ("src/main.rs", "")]);
        let blocks = map(&db, 1, None).unwrap()["blocks"].clone();
        assert_eq!(blocks[0]["name"], "src", "{blocks}");
        assert!(blocks[0].get("description").is_none(), "{blocks}");
        let files = map(&db, 1, Some("src")).unwrap()["blocks"].clone();
        let doc = |name: &str| {
            files
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["name"] == name)
                .unwrap()["description"]
                .clone()
        };
        assert_eq!(doc("src/main.rs"), "The entry point.", "{files}");
        assert_eq!(doc("src/lib.rs"), Value::Null, "{files}");
    }

    #[test]
    fn read_index_refuses_an_index_over_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.scip");
        std::fs::write(&small, [0u8; 9]).unwrap();
        let err = read_index(&small, 8).unwrap_err();
        assert!(format!("{err:#}").contains("limit"), "{err:#}");
        assert_eq!(read_index(&small, 9).unwrap().len(), 9);
        // The real 512 MiB limit is tests/code_deep.rs's (a sparse file one byte over it).
        // Not a regular file, endless: refused before it is opened.
        #[cfg(unix)]
        assert!(read_index(Path::new("/dev/zero"), 8).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn read_index_refuses_a_fifo_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("index.scip");
        if !std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            eprintln!("skipped: mkfifo is not available");
            return;
        }
        // Opening a FIFO nobody writes to blocks: the answer must come without opening it.
        let (tx, rx) = std::sync::mpsc::channel();
        let path = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_index(&path, 8).is_err());
        });
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
    }

    #[test]
    fn span_sizes_stay_exact_on_extreme_scip_ranges() {
        // Sizes past `i32`: wrapped, the widest span looks the smallest (release) or the sum panics (debug).
        let items = vec![
            ("from_minus_one", [-1, 0, i32::MAX, 0]),
            ("tight", [0, 0, 10, 0]),
            ("from_min", [i32::MIN, 0, 20, 0]),
            ("wide_columns", [0, i32::MIN, 10, i32::MAX]),
        ];
        let idx = SpanIndex::new(&items);
        assert_eq!(idx.resolve_ranges(&[[5, 0, 5, 1]]), [Some("tight")]);
        assert_eq!(idx.resolve_lines(&[5]), [Some("tight")]);
    }

    #[test]
    fn write_stores_lines_of_extreme_scip_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("a.rs"), "").unwrap();
        let sym = "rust-analyzer cargo demo 0.1.0 f().";
        let at = |roles: i32, col: i32| scip::Occurrence {
            range: [i32::MAX, col, i32::MAX, col + 1],
            symbol: sym.into(),
            roles,
            ..Default::default()
        };
        let mut def = at(scip::DEFINITION, 0);
        def.enclosing = Some([-1, 0, i32::MAX, i32::MAX]);
        let doc = scip::Document {
            path: "a.rs".into(),
            occurrences: vec![def, at(0, 2), at(scip::GUESS, 4)],
            // A parser line is 1-based: the line before `i32::MIN` is past `i32` as well.
            unresolved: vec![scip::Unresolved {
                line: i32::MIN,
                name: "missing".into(),
                candidates: vec![],
            }],
            ..Default::default()
        };
        let db = dir.path().join("graph.db");
        write(&db, &repo, &[doc], "compiler", &[true]).unwrap();
        let c = Connection::open(&db).unwrap();
        let one = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        let line = i64::from(i32::MAX) + 1;
        assert_eq!(
            (
                one("SELECT line FROM symbols"),
                one("SELECT end_line FROM symbols")
            ),
            (line, line)
        );
        assert_eq!(one("SELECT line FROM refs"), line);
        assert_eq!(one("SELECT line FROM guesses"), line);
        assert_eq!(one("SELECT line FROM unresolved"), i64::from(i32::MIN));
        // The reference sits inside the definition's enclosing span, which a wrapped size would not rank.
        assert_eq!(
            one("SELECT caller_id FROM refs"),
            one("SELECT id FROM symbols")
        );
    }

    #[test]
    fn write_hashes_no_file_over_the_read_cap() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::File::create(repo.join("huge.rs"))
            .unwrap()
            .set_len(sync::MAX_READ + 1)
            .unwrap();
        std::fs::write(repo.join("small.rs"), "fn s() {}\n").unwrap();
        let docs: Vec<scip::Document> = ["huge.rs", "small.rs"]
            .iter()
            .map(|p| scip::Document {
                path: (*p).into(),
                ..Default::default()
            })
            .collect();
        let db = dir.path().join("graph.db");
        write(&db, &repo, &docs, "compiler", &[true, true]).unwrap();
        let c = Connection::open(&db).unwrap();
        let sha = |p: &str| {
            c.query_row("SELECT sha256 FROM files WHERE path = ?1", [p], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
        };
        // Unknown (`""`, the column's existing convention), never read whole.
        assert_eq!(sha("huge.rs"), "");
        assert_eq!(sha("small.rs"), footnote_core::hash(b"fn s() {}\n"));
    }

    #[test]
    fn cobol_dynamic_literal_edges_keep_propagated_origin_and_dynamic_unresolved() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("caller.cbl"),
            "       IDENTIFICATION DIVISION.
       PROGRAM-ID. MAINPGM.
       DATA DIVISION.
       WORKING-STORAGE SECTION.
       77 WS-TGT PIC X(8) VALUE 'SUBPGM'.
       PROCEDURE DIVISION.
       MAIN-PARA.
           CALL WS-TGT USING X.
           CALL WS-UNKNOWN USING X.
           GOBACK.
",
        )
        .unwrap();
        std::fs::write(
            repo.join("sub.cbl"),
            "       IDENTIFICATION DIVISION.
       PROGRAM-ID. SUBPGM.
       PROCEDURE DIVISION.
           GOBACK.
",
        )
        .unwrap();
        let db = dir.path().join("graph.db");
        index(&repo, &db).unwrap();
        let c = Connection::open(&db).unwrap();
        let origins: Vec<(String, String)> = c
            .prepare("SELECT s.name, r.origin FROM refs r JOIN symbols s ON s.id = r.symbol_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            origins,
            vec![("SUBPGM".to_string(), "propagated_literal".to_string())]
        );
        let unr = unresolved(&db, "caller.cbl", 10).unwrap();
        assert_eq!(unr["unresolved"][0]["name"], "dynamic:WS-UNKNOWN", "{unr}");
    }

    #[test]
    fn cargo_isolation_plan_isolates_clean_root_and_nested_crate() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("repo");
        let rust_crate = project.join("rust");
        std::fs::create_dir_all(&rust_crate).unwrap();

        let root_plan = CargoIsolationPlan::for_root(&project, &project, None, None);
        assert_eq!(
            root_plan,
            CargoIsolationPlan {
                isolate_target: true,
                isolate_lockfile: true,
                fallback_lockfiles: vec![project.join("Cargo.lock")],
            }
        );

        let nested_plan = CargoIsolationPlan::for_root(&project, &rust_crate, None, None);
        assert_eq!(
            nested_plan,
            CargoIsolationPlan {
                isolate_target: true,
                isolate_lockfile: true,
                fallback_lockfiles: vec![rust_crate.join("Cargo.lock"), project.join("Cargo.lock")],
            }
        );

        let empty_env_plan = CargoIsolationPlan::for_root(
            &project,
            &project,
            Some(std::ffi::OsStr::new("")),
            Some(std::ffi::OsStr::new("")),
        );
        assert_eq!(empty_env_plan, root_plan);
    }

    #[test]
    fn cargo_isolation_plan_preserves_existing_target_lockfile_and_caller_env() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("repo");
        let rust_crate = project.join("rust");
        std::fs::create_dir_all(&rust_crate).unwrap();

        // Artifacts above `project` must be ignored.
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("Cargo.lock"), "# outside\n").unwrap();
        let outside_ignored = CargoIsolationPlan::for_root(&project, &rust_crate, None, None);
        assert!(outside_ignored.isolate_target);
        assert!(outside_ignored.isolate_lockfile);

        // Existing `target/` in `project` (ancestor of `rust_crate`) preserves build cache.
        std::fs::create_dir_all(project.join("target")).unwrap();
        let with_target = CargoIsolationPlan::for_root(&project, &rust_crate, None, None);
        assert!(!with_target.isolate_target);
        assert!(with_target.isolate_lockfile);
        assert_eq!(
            with_target.fallback_lockfiles,
            vec![rust_crate.join("Cargo.lock"), project.join("Cargo.lock")]
        );

        // Existing `Cargo.lock` in `project` is never overridden or removed.
        std::fs::write(project.join("Cargo.lock"), "# pre-existing\n").unwrap();
        let with_lock = CargoIsolationPlan::for_root(&project, &rust_crate, None, None);
        assert!(!with_lock.isolate_target);
        assert!(!with_lock.isolate_lockfile);
        assert!(with_lock.fallback_lockfiles.is_empty());

        // Caller-supplied non-empty env vars take precedence even on a clean crate.
        let clean = dir.path().join("clean");
        std::fs::create_dir_all(&clean).unwrap();
        let env_target = CargoIsolationPlan::for_root(
            &clean,
            &clean,
            Some(std::ffi::OsStr::new("/tmp/custom-target")),
            None,
        );
        assert!(!env_target.isolate_target);
        assert!(env_target.isolate_lockfile);

        let env_lock = CargoIsolationPlan::for_root(
            &clean,
            &clean,
            None,
            Some(std::ffi::OsStr::new("/tmp/custom.lock")),
        );
        assert!(env_lock.isolate_target);
        assert!(!env_lock.isolate_lockfile);
        assert!(env_lock.fallback_lockfiles.is_empty());

        // A `root` outside `project` inspects only `[root]`.
        let orphan_parent = dir.path().join("orphan-parent");
        let orphan_crate = orphan_parent.join("crate");
        std::fs::create_dir_all(orphan_parent.join("target")).unwrap();
        std::fs::write(orphan_parent.join("Cargo.lock"), "# parent\n").unwrap();
        std::fs::create_dir_all(&orphan_crate).unwrap();
        let outside_project = CargoIsolationPlan::for_root(&clean, &orphan_crate, None, None);
        assert_eq!(
            outside_project,
            CargoIsolationPlan {
                isolate_target: true,
                isolate_lockfile: true,
                fallback_lockfiles: vec![orphan_crate.join("Cargo.lock")],
            }
        );
    }

    #[test]
    fn cargo_isolation_guard_cleans_temp_dir_and_fallback_lockfile_safely() {
        let dir = tempfile::tempdir().unwrap();

        // Temp dir creation, command env assignment, and cleanup on drop + plain Cargo.lock removal.
        let clean = dir.path().join("clean");
        std::fs::create_dir_all(&clean).unwrap();
        let temp_root = {
            let guard = CargoIsolationGuard::prepare(&clean, &clean, None, None).unwrap();
            let mut cmd = std::process::Command::new("rust-analyzer");
            guard.apply(&mut cmd);
            let envs: HashMap<_, _> = cmd
                .get_envs()
                .filter_map(|(k, v)| Some((k.to_os_string(), v?.to_os_string())))
                .collect();
            let expected_target = guard.target_dir.clone().unwrap();
            let expected_lock = guard.lockfile_path.clone().unwrap();
            assert_eq!(
                envs.get(std::ffi::OsStr::new("CARGO_TARGET_DIR"))
                    .map(|s| s.as_os_str()),
                Some(expected_target.as_os_str())
            );
            assert_eq!(
                envs.get(std::ffi::OsStr::new("CARGO_RESOLVER_LOCKFILE_PATH"))
                    .map(|s| s.as_os_str()),
                Some(expected_lock.as_os_str())
            );
            std::fs::write(clean.join("Cargo.lock"), "# created by old cargo\n").unwrap();
            expected_target.parent().unwrap().to_path_buf()
        };
        assert!(!temp_root.exists(), "temp dir must be removed on drop");
        assert!(
            !clean.join("Cargo.lock").exists(),
            "newly created plain Cargo.lock must be cleaned on drop"
        );

        // Pre-existing Cargo.lock is never deleted.
        let preexisting = dir.path().join("preexisting");
        std::fs::create_dir_all(&preexisting).unwrap();
        std::fs::write(preexisting.join("Cargo.lock"), "# keep me\n").unwrap();
        {
            let _guard =
                CargoIsolationGuard::prepare(&preexisting, &preexisting, None, None).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(preexisting.join("Cargo.lock")).unwrap(),
            "# keep me\n"
        );

        // Directory at Cargo.lock path is never deleted on drop.
        let lock_dir_repo = dir.path().join("lock-dir");
        std::fs::create_dir_all(&lock_dir_repo).unwrap();
        {
            let _guard =
                CargoIsolationGuard::prepare(&lock_dir_repo, &lock_dir_repo, None, None).unwrap();
            std::fs::create_dir(lock_dir_repo.join("Cargo.lock")).unwrap();
        }
        assert!(lock_dir_repo.join("Cargo.lock").is_dir());

        // Symlink / junction created at Cargo.lock path is never deleted on drop and its target remains intact.
        let symlink_repo = dir.path().join("symlink-repo");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&symlink_repo).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_lock = outside_dir.join("real.lock");
        std::fs::write(&outside_lock, "# real lock\n").unwrap();
        #[cfg(unix)]
        {
            let guard =
                CargoIsolationGuard::prepare(&symlink_repo, &symlink_repo, None, None).unwrap();
            std::os::unix::fs::symlink(&outside_lock, symlink_repo.join("Cargo.lock")).unwrap();
            drop(guard);
            assert!(
                std::fs::symlink_metadata(symlink_repo.join("Cargo.lock")).is_ok(),
                "symlink must not be removed"
            );
            assert_eq!(
                std::fs::read_to_string(&outside_lock).unwrap(),
                "# real lock\n"
            );
        }
        #[cfg(windows)]
        {
            // Junction at Cargo.lock (works without elevated symlink privilege).
            let guard =
                CargoIsolationGuard::prepare(&symlink_repo, &symlink_repo, None, None).unwrap();
            let junction = symlink_repo.join("Cargo.lock");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(&outside_dir)
                .output()
                .unwrap();
            assert!(status.status.success(), "{status:?}");
            drop(guard);
            assert!(std::fs::symlink_metadata(&junction).is_ok());
            assert_eq!(
                std::fs::read_to_string(&outside_lock).unwrap(),
                "# real lock\n"
            );

            // File symlink if Developer Mode / privilege permits.
            let file_sym_repo = dir.path().join("file-sym-repo");
            std::fs::create_dir_all(&file_sym_repo).unwrap();
            let guard2 =
                CargoIsolationGuard::prepare(&file_sym_repo, &file_sym_repo, None, None).unwrap();
            let sym_path = file_sym_repo.join("Cargo.lock");
            if std::os::windows::fs::symlink_file(&outside_lock, &sym_path).is_ok() {
                drop(guard2);
                assert!(std::fs::symlink_metadata(&sym_path).is_ok());
                assert_eq!(
                    std::fs::read_to_string(&outside_lock).unwrap(),
                    "# real lock\n"
                );
            }
        }
    }

    #[test]
    fn precise_at_isolates_clean_rust_crate_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let crate_dir = repo.join("rust");
        std::fs::create_dir_all(crate_dir.join("src")).unwrap();
        std::fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"clean_unit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            crate_dir.join("src/lib.rs"),
            "pub fn run() -> u32 {\n    helper() + 1\n}\n\nfn helper() -> u32 {\n    41\n}\n",
        )
        .unwrap();

        if !deep::is_present(&deep::RUST, &repo) {
            eprintln!("rust-analyzer not installed: skipped");
            return;
        }

        let scip_file = dir.path().join("out.scip");
        let (name, docs) =
            precise_at_with_cargo_env(&repo, &crate_dir, &scip_file, None, None).unwrap();
        assert_eq!(name, "rust-analyzer scip");
        assert!(
            docs.iter().any(|d| {
                d.symbols
                    .iter()
                    .any(|s| s.display_name == "helper" || s.symbol.contains("helper()."))
                    || d.occurrences.iter().any(|o| o.symbol.contains("helper()."))
            }),
            "expected `helper` symbol in SCIP docs: {docs:?}"
        );
        assert!(!crate_dir.join("target").exists());
        assert!(!crate_dir.join("Cargo.lock").exists());
        assert!(!repo.join("target").exists());
        assert!(!repo.join("Cargo.lock").exists());
    }
}
