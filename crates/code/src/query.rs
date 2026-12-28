use super::{lookup_shape, origin, read, sync};
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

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
    let Ok(c) = open_read_only(db) else {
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
pub(crate) fn outline_inner(db: &Path, path: &str) -> Result<Value> {
    outline_in(&open_reader(db)?, path)
}

/// The graph at `db`, opened read-only once for several [`outline_in`] and [`lookup_in`] calls (what `footnote pack` makes
/// for each target file and symbol).
pub fn open_reader(db: &Path) -> Result<Connection> {
    footnote_core::no_links(db)?;
    open_graph_with_flags_checked(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| missing_graph_message(db))
}

pub(crate) fn open_read_only(db: &Path) -> rusqlite::Result<Connection> {
    open_graph_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

pub(crate) fn open_graph_with_flags(db: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    footnote_core::no_links(db).map_err(|e| {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some(e.to_string()),
        )
    })?;
    open_graph_with_flags_checked(db, flags)
}

fn open_graph_with_flags_checked(db: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(db, flags)?;
    c.busy_timeout(sync::INLINE_BUSY)?;
    tune(&c);
    Ok(c)
}

/// `mmap_size` of code graph and facts connections. They are never encrypted.
const MMAP_BYTES: i64 = 64 * 1024 * 1024;

/// Statement cache and read pragmas of code graph and facts connections. Best effort: a connection works without them.
pub(crate) fn tune(c: &Connection) {
    c.set_prepared_statement_cache_capacity(64);
    let _ = c.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA cache_size = -16000;");
    let _ = c.pragma_update(None, "mmap_size", MMAP_BYTES);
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
    let rows = s.query_map(
        rusqlite::params![path, i64::try_from(limit).unwrap_or(i64::MAX)],
        |r| Ok(r.get::<_, String>(0)?.replace('\\', "/")),
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LookupMode {
    Full,
    FullWithoutGuesses,
    Targeted,
    Summary,
}

/// Definitions named `name`, each with signature, place, callers and callees. `stale` lists answer files changed since indexing.
pub fn lookup(db: &Path, name: &str, limit: usize) -> Result<Value> {
    annotated(db, lookup_symbols(db, name, limit, LookupMode::Full))
}

/// An answer with the graph's `graph` block: when it was built and what it does not show yet, even when no changed file is
/// in the answer (#415).
pub(crate) fn annotated(db: &Path, v: Result<Value>) -> Result<Value> {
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

/// [`lookup_summary`] on an open graph, without the `graph` block: the same fields, for callers that hold a (pooled)
/// connection (#955).
pub fn lookup_summary_in(c: &Connection, name: &str, limit: usize) -> Result<Value> {
    lookup_conn(c, name, limit, LookupMode::Summary, false)
}

pub(crate) fn lookup_symbols(
    db: &Path,
    name: &str,
    limit: usize,
    mode: LookupMode,
) -> Result<Value> {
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

/// Like [`lookup_in`], skipping the `guesses` table query (`guessed_callers` is omitted): for callers such as
/// `footnote pack` that only consume exact callers, callees, and reference counts.
pub fn lookup_in_without_guesses(c: &Connection, name: &str, limit: usize) -> Result<Value> {
    lookup_conn(c, name, limit, LookupMode::FullWithoutGuesses, false)
}

pub(crate) fn lookup_conn(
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
        let edges = lookup_shape::symbol_edges(c, &def, limit)?;
        paths.push(def.path.clone());
        paths.extend(
            edges
                .callers
                .iter()
                .filter_map(|v| v["path"].as_str().map(str::to_string)),
        );
        found.push(match mode {
            LookupMode::Targeted => lookup_shape::targeted_hit(&def, &edges),
            LookupMode::Full => lookup_shape::full_hit(c, &def, edges, limit)?,
            LookupMode::FullWithoutGuesses => {
                lookup_shape::full_hit_with_guesses(c, &def, edges, limit, false)?
            }
            LookupMode::Summary => unreachable!("summary returns above"),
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
    q.query_map(params![id, i64::try_from(limit).unwrap_or(i64::MAX)], |r| {
        Ok(json!({"name": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?, "line": r.get::<_, i64>(2)?,
            "rule": r.get::<_, String>(3)?}))
    })
    .map(|rows| rows.flatten().collect())
    .unwrap_or_default()
}

/// Calls the parser could not resolve (see `unresolved_conn`), with the graph's `graph` block (#415).
pub fn unresolved(db: &Path, target: &str, limit: usize) -> Result<Value> {
    unresolved_in(&open_reader(db)?, db, target, limit)
}

/// [`unresolved`] on an already-open graph reader (for connection pooling).
pub fn unresolved_in(c: &Connection, db: &Path, target: &str, limit: usize) -> Result<Value> {
    annotated(db, unresolved_conn(c, target, limit))
}

/// Calls the parser could not resolve, for a file (its path) or a symbol (the item holding the calls): the call site and the
/// project definitions with the same name, none when the callee lives outside the project. Where an agent falls back to grep.
/// `unresolved` is a table with inline `candidates` in older graphs and a view over interned lists in newer ones (see
/// `SCHEMA`); both have the columns and the `rowid` read here.
pub(crate) fn unresolved_conn(c: &Connection, target: &str, limit: usize) -> Result<Value> {
    let path = target.replace('\\', "/");
    // One pass over the UNION: the window count is taken before LIMIT, so it is the total. At least one row is asked
    // for, so a zero limit still learns it.
    let mut q = c
        .prepare(
            "SELECT path, line, name, caller, candidates, count(*) OVER () FROM (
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
             ) ORDER BY path, line, rid LIMIT ?3",
        )
        .context("this graph has no unresolved-call report; run `footnote code-index` again")?;
    let mut total = 0i64;
    let mut calls: Vec<Value> = q
        .query_map(
            params![path, target, i64::try_from(limit.max(1)).unwrap_or(i64::MAX)],
            |r| {
            total = r.get(5)?;
            let cands: String = r.get(4)?;
            Ok(json!({"path": r.get::<_, String>(0)?, "line": r.get::<_, i64>(1)?, "name": r.get::<_, String>(2)?,
                "in": r.get::<_, String>(3)?,
                "candidates": cands.split(',').filter(|x| !x.is_empty()).collect::<Vec<_>>()}))
        })?
        .collect::<rusqlite::Result<_>>()?;
    calls.truncate(limit);
    Ok(
        json!({"target": target, "origin": origin(c)?, "total": total, "unresolved": calls,
        "note": "calls the graph could not link; `candidates` are project definitions with that name (grep them), none means the callee is outside the project"}),
    )
}

pub(crate) fn is_test_mod_segment(seg: &str) -> bool {
    matches!(seg, "test" | "tests") || seg.ends_with("_test") || seg.ends_with("_tests")
}

pub(crate) fn scip_has_test_module(scip: &str) -> bool {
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

pub(crate) fn is_test_caller(file: &str, name: &str, kind: &str, scip: Option<&str>) -> bool {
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

pub(crate) struct ImpactCaller {
    pub(crate) level: usize,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) path: String,
    pub(crate) line: i64,
    pub(crate) call_line: i64,
    pub(crate) origin: String,
    pub(crate) is_test: bool,
    pub(crate) seed_ids: Vec<i64>,
}

impl ImpactCaller {
    pub(crate) fn to_json(&self) -> Value {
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
pub(crate) type ImpactRow = (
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
pub(crate) struct ImpactWalk<'c> {
    pub(crate) mod_q: rusqlite::CachedStatement<'c>,
    pub(crate) rust_test_mod_spans: HashMap<i64, Vec<(i64, i64)>>,
    pub(crate) seen_syms: HashSet<i64>,
    pub(crate) caller_idx: HashMap<i64, usize>,
    pub(crate) file_ref_idx: HashMap<(i64, String), usize>,
    pub(crate) callers: Vec<ImpactCaller>,
    pub(crate) graded: (usize, usize),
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
                        next.push((cid, root_seed));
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
pub(crate) fn impact_row(r: &rusqlite::Row, at: usize) -> rusqlite::Result<ImpactRow> {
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
pub(crate) const BATCH_FRONTIER: usize = 8;

/// Walk `refs` outward from `seeds` up to `depth` hops, including file-scoped (`caller_id IS NULL`) references.
///
/// A narrow frontier is probed symbol by symbol; a wide one (a hub's callers, a few levels out) goes through one
/// `IN (...)` query per level instead of one per symbol. `symbol_id` leads that query's grouping and order, so each
/// symbol's rows come in exactly the order its own query gave them, and they are taken in frontier order: the walk finds,
/// grades and orders the same callers either way.
pub(crate) fn walk_impact_callers(
    c: &Connection,
    seeds: &[i64],
    depth: usize,
    limit: usize,
) -> Result<(Vec<ImpactCaller>, (usize, usize))> {
    walk_impact_callers_from(c, seeds, depth, limit, BATCH_FRONTIER)
}

/// [`walk_impact_callers`] with the frontier size from which a level is asked for in one query (tests pit both ways).
pub(crate) fn walk_impact_callers_from(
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
pub(crate) fn impact_level_sql(test: &str, own: &str, lead: &str, symbol_col: &str) -> String {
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
pub(crate) struct ProbeQueries<'c> {
    pub(crate) limited: Option<rusqlite::CachedStatement<'c>>,
    pub(crate) all: Option<rusqlite::CachedStatement<'c>>,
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
            for row in q.query_map(
                params![id, i64::try_from(row_limit).unwrap_or(i64::MAX)],
                |r| impact_row(r, 0),
            )? {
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
pub(crate) const BATCH_CHUNK_MAX: usize = 64;

/// Maximum callers collected by [`walk_impact_callers`] before stopping.
pub(crate) fn impact_walk_cap(limit: usize) -> usize {
    limit.max(1).saturating_mul(4)
}

/// [`walk_impact_callers_from`], also counting the caller rows read from SQLite (tests check the walk stays bounded).
///
/// The walk stops at `4 * limit` callers, mid-level if need be. A wide level is asked for in chunks of frontier symbols
/// (8, doubling up to [`BATCH_CHUNK_MAX`]) with a row limit, since SQLite sorts a whole `IN (...)` query before its
/// `LIMIT` applies; a chunk whose limit was reached is probed symbol by symbol instead, which stops at the cap exactly.
pub(crate) fn walk_impact_callers_counted(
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
    let max_walk = impact_walk_cap(limit);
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
                for row in q.query_map(
                    params![i64::try_from(wide_limit).unwrap_or(i64::MAX)],
                    |r| Ok((r.get::<_, i64>(0)?, impact_row(r, 1)?)),
                )? {
                    let (symbol, row) = row?;
                    chunk_rows += 1;
                    by_symbol.entry(symbol).or_default().push(row);
                }
                rows_read += chunk_rows;
                if chunk_rows < wide_limit {
                    for &(id, root_seed) in chunk {
                        if let Some(rows) = by_symbol.get(&id) {
                            for row in rows {
                                walk.take(level, root_seed, row.clone(), &mut next)?;
                                if walk.callers.len() >= max_walk {
                                    break 'chunks;
                                }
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

/// The callers of `name` up to `depth` levels (see `impact_conn`), with the graph's `graph` block (#415).
pub fn impact(db: &Path, name: &str, depth: usize, limit: usize) -> Result<Value> {
    impact_in(&open_reader(db)?, db, name, depth, limit)
}

/// [`impact`] on an already-open graph reader (for connection pooling).
pub fn impact_in(
    c: &Connection,
    db: &Path,
    name: &str,
    depth: usize,
    limit: usize,
) -> Result<Value> {
    annotated(db, impact_conn(c, name, depth, limit))
}

const MAX_IMPACT_SEEDS: usize = 10;

type ImpactSeed = (i64, String, String);

fn resolve_impact_seeds(
    c: &Connection,
    sym_name: &str,
    qualifier: Option<&str>,
    file_filter: Option<&str>,
) -> Result<(Vec<ImpactSeed>, usize)> {
    if let Some(fpath) = file_filter {
        if let Some(qual) = qualifier {
            let mut stmt = c.prepare(
                "SELECT s.id, s.kind, f.path, s.signature, s.scip FROM symbols s JOIN files f ON f.id = s.file_id
                 WHERE s.name = ?1 AND f.path = ?2 AND s.kind != 'module'
                 ORDER BY f.path, s.line",
            )?;
            let rows = stmt.query_map(params![sym_name, fpath], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                ))
            })?;
            let mut start = Vec::new();
            let mut total = 0usize;
            for row in rows {
                let (id, kind, path, signature, scip) = row?;
                if read::owner_matches(qual, &signature, &scip) {
                    total += 1;
                    if start.len() < MAX_IMPACT_SEEDS {
                        start.push((id, kind, path));
                    }
                }
            }
            return Ok((start, total));
        }
        let total: usize = c.query_row(
            "SELECT COUNT(*) FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND f.path = ?2 AND s.kind != 'module'",
            params![sym_name, fpath],
            |r| r.get::<_, i64>(0),
        )? as usize;
        let start = c
            .prepare(
                "SELECT s.id, s.kind, f.path FROM symbols s JOIN files f ON f.id = s.file_id
                 WHERE s.name = ?1 AND f.path = ?2 AND s.kind != 'module'
                 ORDER BY f.path, s.line LIMIT ?3",
            )?
            .query_map(params![sym_name, fpath, MAX_IMPACT_SEEDS as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        return Ok((start, total));
    }
    if let Some(qual) = qualifier {
        let mut stmt = c.prepare(
            "SELECT s.id, s.kind, f.path, s.signature, s.scip FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND s.kind != 'module'
             ORDER BY f.path, s.line",
        )?;
        let rows = stmt.query_map([sym_name], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            ))
        })?;
        let mut start = Vec::new();
        let mut total = 0usize;
        for row in rows {
            let (id, kind, path, signature, scip) = row?;
            if read::qualifier_matches(qual, &path, &signature, &scip) {
                total += 1;
                if start.len() < MAX_IMPACT_SEEDS {
                    start.push((id, kind, path));
                }
            }
        }
        return Ok((start, total));
    }
    let total: usize = c.query_row(
        "SELECT COUNT(*) FROM symbols s
         WHERE s.name = ?1 AND s.kind != 'module'",
        [sym_name],
        |r| r.get::<_, i64>(0),
    )? as usize;
    let start = c
        .prepare(
            "SELECT s.id, s.kind, f.path FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name = ?1 AND s.kind != 'module'
             ORDER BY f.path, s.line LIMIT ?2",
        )?
        .query_map(params![sym_name, MAX_IMPACT_SEEDS as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((start, total))
}

/// The impact radius of changing `name`: everything that calls it, then what calls those, up to `depth` levels, with the
/// call's line and how the link was made (`compiler` or `resolved`). Tests on the way (a caller in a test file, named
/// `test_*`, or marked as a test definition) are listed apart, and the affected files and blocks are counted, so an agent
/// sees what to re-check first. Accepts qualified targets (`path::name`, `path:name`, `Owner::name`, `Owner.name`).
pub(crate) fn impact_conn(c: &Connection, name: &str, depth: usize, limit: usize) -> Result<Value> {
    let (sym_name, qualifier, file_filter) = match read::parse_symbol_query(name) {
        read::ReadTarget::Symbol {
            name: parsed,
            qualifier,
            file_filter,
        } => (parsed, qualifier, file_filter),
        _ => (name.trim().to_string(), None, None),
    };
    let (start, found_total) =
        resolve_impact_seeds(c, &sym_name, qualifier.as_deref(), file_filter.as_deref())?;
    let seeds: Vec<i64> = start.iter().map(|s| s.0).collect();
    let (callers, graded) = walk_impact_callers(c, &seeds, depth, limit)?;
    let max_walk = impact_walk_cap(limit);
    let caller_count = callers.iter().filter(|c| !c.is_test).count();
    let test_count = callers.iter().filter(|c| c.is_test).count();
    let truncated = found_total > start.len()
        || callers.len() >= max_walk
        || caller_count > limit
        || test_count > limit;
    let files: std::collections::BTreeSet<&str> = callers.iter().map(|c| c.path.as_str()).collect();
    let blocks: std::collections::BTreeSet<String> = files
        .iter()
        .map(|f| crate::modules::module_block(f, 2))
        .collect();
    Ok(json!({
        "symbol": name,
        "found": start.iter().map(|s| json!({"kind": s.1, "path": s.2.replace('\\', "/")})).collect::<Vec<_>>(),
        "found_total": found_total,
        "truncated": truncated,
        "depth": depth.max(1),
        "callers": callers.iter().filter(|c| !c.is_test).take(limit).map(ImpactCaller::to_json).collect::<Vec<_>>(),
        "tests": callers.iter().filter(|c| c.is_test).take(limit).map(ImpactCaller::to_json).collect::<Vec<_>>(),
        "counts": {"callers": caller_count, "tests": test_count,
                   "files": files.len(), "compiler_links": graded.0, "resolved_links": graded.1},
        "files": files,
        "blocks": blocks,
        "origin": origin(c)?,
    }))
}

/// The bare name and the graph ids of the definitions an impact query targets, resolved as [`impact_conn`] resolves them.
pub(crate) fn impact_target(c: &Connection, name: &str) -> Result<(String, Vec<i64>)> {
    let (sym_name, qualifier, file_filter) = match read::parse_symbol_query(name) {
        read::ReadTarget::Symbol {
            name: parsed,
            qualifier,
            file_filter,
        } => (parsed, qualifier, file_filter),
        _ => (name.trim().to_string(), None, None),
    };
    let (start, _) =
        resolve_impact_seeds(c, &sym_name, qualifier.as_deref(), file_filter.as_deref())?;
    Ok((sym_name, start.into_iter().map(|s| s.0).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impact_walk_propagates_seed_ids_across_diamond_call_graph() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'crates/a/src/lib.rs', 'h1'),
                (2, 'crates/b/src/lib.rs', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_a', 'seed_a', 'function', 'fn seed_a()', 1, 1, 3),
                (2, 's_b', 'seed_b', 'function', 'fn seed_b()', 2, 1, 3),
                (3, 's_mid', 'mid', 'function', 'fn mid()', 1, 5, 8),
                (4, 's_top', 'top', 'function', 'fn top()', 2, 5, 8);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (2, 1, 6, 3, 'compiler'),
                (1, 1, 7, 3, 'compiler'),
                (3, 2, 6, 4, 'compiler');
            ",
        )
        .unwrap();

        let (callers, _) = walk_impact_callers(&c, &[1, 2], 4, 20).unwrap();
        let top = callers.iter().find(|c| c.name == "top").unwrap();
        assert!(
            top.seed_ids.contains(&1) && top.seed_ids.contains(&2),
            "expected top.seed_ids to contain both 1 and 2, got {:?}",
            top.seed_ids
        );
    }

    #[test]
    fn walk_impact_callers_propagates_both_seeds_in_batched_frontier() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/lib.rs', 'h1')",
            [],
        )
        .unwrap();
        // Seeds 1 and 2 both call into a frontier of 10 mids (3..=12), which all call top (13).
        c.execute_batch(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_a', 'seed_a', 'function', 'fn seed_a()', 1, 1, 1),
                (2, 's_b', 'seed_b', 'function', 'fn seed_b()', 1, 2, 2),
                (13, 's_top', 'top', 'function', 'fn top()', 1, 30, 30);",
        )
        .unwrap();
        for i in 0..10 {
            let mid = 3 + i;
            let line = 10 + i;
            c.execute(
                "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
                 VALUES (?1, ?2, ?3, 'function', 'fn m()', 1, ?4, ?4)",
                params![mid, format!("s_m{i}"), format!("mid_{i}"), line],
            )
            .unwrap();
            c.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (1, 1, ?1, ?2, 'compiler')",
                params![line, mid],
            )
            .unwrap();
            c.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (2, 1, ?1, ?2, 'compiler')",
                params![line, mid],
            )
            .unwrap();
            c.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (?1, 1, 30, 13, 'compiler')",
                params![mid],
            )
            .unwrap();
        }

        let (batched, _) = walk_impact_callers_from(&c, &[1, 2], 3, 50, BATCH_FRONTIER).unwrap();
        let (single, _) = walk_impact_callers_from(&c, &[1, 2], 3, 50, usize::MAX).unwrap();

        assert_eq!(batched.len(), single.len());
        for (b, s) in batched.iter().zip(single.iter()) {
            assert_eq!(b.name, s.name);
            assert_eq!(
                b.seed_ids, s.seed_ids,
                "seed_ids mismatch for {}: batched={:?} single={:?}",
                b.name, b.seed_ids, s.seed_ids
            );
        }
        let top = batched.iter().find(|c| c.name == "top").unwrap();
        assert!(
            top.seed_ids.contains(&1) && top.seed_ids.contains(&2),
            "expected top.seed_ids to contain both 1 and 2, got {:?}",
            top.seed_ids
        );
    }

    #[test]
    fn impact_marks_truncated_when_walk_hits_cap_and_false_when_complete() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute(
            "INSERT INTO files(id, path, sha256) VALUES (1, 'src/hub.rs', 'h1')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
             VALUES (1, 's_hub', 'hub', 'function', 'fn hub()', 1, 1, 1)",
            [],
        )
        .unwrap();
        for i in 0..10 {
            let id = 2 + i;
            let line = 2 + i;
            c.execute(
                "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
                 VALUES (?1, ?2, ?3, 'function', 'fn c()', 1, ?4, ?4)",
                params![id, format!("s_c{i}"), format!("caller_{i}"), line],
            )
            .unwrap();
            c.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin)
                 VALUES (1, 1, ?1, ?2, 'compiler')",
                params![line, id],
            )
            .unwrap();
        }

        // Hub exceeds 4 * limit (4 * 2 = 8 < 10 callers).
        let capped = impact_conn(&c, "hub", 2, 2).unwrap();
        assert_eq!(capped["truncated"], true, "{capped}");
        assert_eq!(capped["callers"].as_array().unwrap().len(), 2);

        // Complete result stays truncated: false.
        let complete = impact_conn(&c, "hub", 2, 20).unwrap();
        assert_eq!(complete["truncated"], false, "{complete}");
        assert_eq!(complete["callers"].as_array().unwrap().len(), 10);
    }

    #[test]
    fn impact_reports_found_total_and_truncated_past_ten_defs() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        for i in 0..12 {
            let id = i + 1;
            let path = format!("src/m{i:02}.rs");
            let scip = format!("scip/dup_{i}");
            let hash = format!("h{i}");
            c.execute(
                "INSERT INTO files(id, path, sha256) VALUES (?1, ?2, ?3)",
                params![id, path, hash],
            )
            .unwrap();
            c.execute(
                "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
                 VALUES (?1, ?2, 'dup', 'function', 'fn dup()', ?1, 1, 3)",
                params![id, scip],
            )
            .unwrap();
        }

        let v = impact_conn(&c, "dup", 2, 20).unwrap();
        assert_eq!(v["found"].as_array().unwrap().len(), 10);
        assert_eq!(v["found_total"], 12);
        assert_eq!(v["truncated"], true);
    }

    #[test]
    fn impact_accepts_owner_qualified_target_to_narrow_seeds() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/alpha.rs', 'h1'),
                (2, 'src/beta.rs', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 'rust-analyzer crate alpha Alpha#new().', 'new', 'function', 'impl Alpha { pub fn new() -> Self }', 1, 1, 3),
                (2, 'rust-analyzer crate beta Beta#new().', 'new', 'function', 'impl Beta { pub fn new() -> Self }', 2, 1, 3),
                (3, 'rust-analyzer crate alpha alpha_caller().', 'alpha_caller', 'function', 'fn alpha_caller()', 1, 5, 8),
                (4, 'rust-analyzer crate beta beta_caller().', 'beta_caller', 'function', 'fn beta_caller()', 2, 5, 8);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (1, 1, 6, 3, 'compiler'),
                (2, 2, 6, 4, 'compiler');
            ",
        )
        .unwrap();

        for target in [
            "Alpha::new",
            "Alpha.new",
            "src/alpha.rs::new",
            "src/alpha.rs:new",
        ] {
            let v = impact_conn(&c, target, 2, 20).unwrap();
            assert_eq!(v["found"].as_array().unwrap().len(), 1, "target={target}");
            assert_eq!(v["found"][0]["path"], "src/alpha.rs", "target={target}");
            assert_eq!(v["found_total"], 1, "target={target}");
            assert_eq!(v["truncated"], false, "target={target}");
            let names: Vec<&str> = v["callers"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|c| c["name"].as_str())
                .collect();
            assert_eq!(names, vec!["alpha_caller"], "target={target}");
        }
    }

    #[test]
    fn lookup_summary_in_matches_lookup_summary_on_an_open_graph() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        let db = dir.path().join("code.db");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("a.js"),
            "export function targetFn(x) { return x; }\nexport function caller() { return targetFn(1); }\n",
        )
        .unwrap();
        crate::index(&repo, &db).unwrap();
        let by_path = lookup_summary(&db, "targetFn", 10).unwrap();
        let by_conn = lookup_summary_in(&open_reader(&db).unwrap(), "targetFn", 10).unwrap();
        assert_eq!(by_conn, by_path);
        assert_eq!(by_conn["symbols"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn graph_readers_get_the_read_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("code.db");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(crate::SCHEMA)
            .unwrap();
        let c = open_read_only(&db).unwrap();
        let pragma =
            |name: &str| -> i64 { c.pragma_query_value(None, name, |r| r.get(0)).unwrap() };
        assert_eq!(pragma("temp_store"), 2);
        assert_eq!(pragma("cache_size"), -16000);
        assert_eq!(pragma("mmap_size"), MMAP_BYTES);
    }

    #[test]
    fn lookup_in_without_guesses_skips_guesses_query_and_preserves_other_fields() {
        use rusqlite::trace::{TraceEvent, TraceEventCodes};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO meta(key, value) VALUES ('root', '/repo'), ('origin', 'parser');
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/a.rs', 'h1'),
                (2, 'src/b.rs', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (1, 's_target', 'target_fn', 'function', 'fn target_fn()', 1, 1, 5),
                (2, 's_caller', 'caller_fn', 'function', 'fn caller_fn()', 2, 1, 4),
                (3, 's_callee', 'callee_fn', 'function', 'fn callee_fn()', 1, 7, 9);
            INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES
                (1, 2, 2, 2, 'parser'),
                (3, 1, 3, 1, 'parser');
            INSERT INTO guesses(symbol_id, file_id, line, caller_id, rule) VALUES
                (1, 2, 3, 2, 'guess_member_unique');
            ",
        )
        .unwrap();

        let with_guesses = lookup_in(&c, "target_fn", 6).unwrap();
        assert_eq!(
            with_guesses["symbols"][0]["guessed_callers"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );

        let guess_queries = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&guess_queries);
        c.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |e: TraceEvent<'_>| {
                if let TraceEvent::Stmt(_, sql) = e
                    && sql.contains("guesses")
                {
                    seen.fetch_add(1, Ordering::Relaxed);
                }
            }),
        )
        .unwrap();
        let without_guesses = lookup_in_without_guesses(&c, "target_fn", 6).unwrap();
        c.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();

        assert_eq!(
            guess_queries.load(Ordering::Relaxed),
            0,
            "lookup_in_without_guesses must never query the guesses table"
        );
        assert!(
            without_guesses["symbols"][0]
                .get("guessed_callers")
                .is_none()
        );

        let mut expected = with_guesses;
        expected["symbols"][0]
            .as_object_mut()
            .unwrap()
            .remove("guessed_callers");
        assert_eq!(without_guesses, expected);
    }

    #[test]
    fn linked_or_junctioned_code_graph_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("proj");
        let real_dir = dir.path().join("real");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::write(
            repo.join("a.js"),
            "export function targetFn(x) { return x; }\n",
        )
        .unwrap();
        let real_db = real_dir.join("code.db");
        crate::index(&repo, &real_db).unwrap();
        assert!(open_reader(&real_db).is_ok());

        let link_dir = dir.path().join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_dir)
                .arg(&real_dir)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }

        let linked_db = link_dir.join("code.db");
        for err in [
            open_graph_with_flags(&linked_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap_err()
                .to_string(),
            open_read_only(&linked_db).unwrap_err().to_string(),
            open_reader(&linked_db).unwrap_err().to_string(),
            lookup_summary(&linked_db, "targetFn", 10)
                .unwrap_err()
                .to_string(),
        ] {
            assert!(
                err.contains("link") || err.contains("reparse"),
                "expected link/reparse error, got: {err}"
            );
        }

        let sym_db = dir.path().join("sym.db");
        #[cfg(unix)]
        let file_linked = std::os::unix::fs::symlink(&real_db, &sym_db).is_ok();
        #[cfg(windows)]
        let file_linked = std::os::windows::fs::symlink_file(&real_db, &sym_db).is_ok();
        if file_linked {
            for err in [
                open_graph_with_flags(&sym_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .unwrap_err()
                    .to_string(),
                open_read_only(&sym_db).unwrap_err().to_string(),
                open_reader(&sym_db).unwrap_err().to_string(),
            ] {
                assert!(
                    err.contains("link") || err.contains("reparse"),
                    "expected link/reparse error, got: {err}"
                );
            }
        }
    }

    #[test]
    fn impact_target_filters_by_both_file_and_owner_qualifier() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES
                (1, 'src/a.rs', 'h1'),
                (2, 'src/b.rs', 'h2');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (10, 'scip:Other#bar().', 'bar', 'method', 'fn bar(&self)', 1, 1, 2),
                (11, 'scip:Foo#bar().', 'bar', 'method', 'fn bar(&self)', 1, 5, 6),
                (12, 'scip:Foo#bar().', 'bar', 'method', 'fn bar(&self)', 2, 1, 2);
            ",
        )
        .unwrap();

        let (name, ids) = impact_target(&c, "src/a.rs::Foo::bar").unwrap();
        assert_eq!(name, "bar");
        assert_eq!(ids, vec![11]);

        let resp = impact_conn(&c, "src/a.rs::Foo::bar", 2, 10).unwrap();
        assert_eq!(resp["found_total"], 1);
        assert_eq!(resp["found"][0]["path"], "src/a.rs");
    }

    #[test]
    fn impact_target_owner_filter_not_defeated_by_filename_or_module_case() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute_batch(
            "
            INSERT INTO files(id, path, sha256) VALUES (1, 'src/parser.rs', 'h1');
            INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line) VALUES
                (10, 'scip:parser/Lexer#new().', 'new', 'method', 'pub fn new() -> Lexer', 1, 1, 3),
                (11, 'scip:parser/Parser#new().', 'new', 'method', 'pub fn new() -> Parser', 1, 5, 7);
            ",
        )
        .unwrap();

        let (name, ids) = impact_target(&c, "src/parser.rs::Parser::new").unwrap();
        assert_eq!(name, "new");
        assert_eq!(ids, vec![11]);

        let resp = impact_conn(&c, "src/parser.rs::Parser::new", 2, 10).unwrap();
        assert_eq!(resp["found_total"], 1);
        assert_eq!(resp["found"][0]["path"], "src/parser.rs");
        assert_eq!(resp["found"][0]["kind"], "method");
    }
}
