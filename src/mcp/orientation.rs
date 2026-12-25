//! Compact architectural orientation over MCP (`footnote_code(op="orientation")`, #657).

use super::{Path, Result, Value, app, json, json_len, pop_sized};
use rusqlite::Connection;
use std::collections::{BTreeMap, BTreeSet};

/// Hard serialized JSON byte budget for `op="orientation"` (8 KiB).
pub(super) const ORIENTATION_MAX_BYTES: usize = 8_192;

/// Default maximum items per orientation section before byte-budget trimming.
pub(super) const DEFAULT_SECTION_LIMIT: usize = 10;

/// Maximum characters kept for block descriptions and memory snippets.
const MAX_SNIPPET_CHARS: usize = 200;

/// Read-only probe result for the local Code Graph, aligned with V1-B (`src/hook/index_offer.rs`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum GraphStatus {
    Disabled,
    Present,
    Empty,
    Inaccessible(String),
    Absent,
}

/// Entry point for `footnote_code(op="orientation")`.
pub(super) fn orientation_tool(root: &Path, depth: usize, limit: usize) -> Result<Value> {
    let state = crate::state::state_dir()?;
    orientation_in(&state, root, depth, limit)
}

/// Testable core of `op="orientation"` with an explicit `state` directory.
pub(super) fn orientation_in(
    state: &Path,
    root: &Path,
    depth: usize,
    limit: usize,
) -> Result<Value> {
    let main_root = app::worktree_main_root(root).unwrap_or_else(|| root.to_path_buf());
    match probe_graph_status(state, &main_root, root) {
        GraphStatus::Disabled => {
            return Ok(absent_payload(
                "disabled",
                root,
                None,
                "Code Graph is disabled in Footnote settings.",
            ));
        }
        GraphStatus::Absent => {
            return Ok(absent_payload(
                "absent",
                root,
                None,
                "Ask the user for confirmation before running `footnote code-index` (human confirmation required; never run automatically).",
            ));
        }
        GraphStatus::Empty => {
            return Ok(absent_payload(
                "empty",
                root,
                None,
                "Code Graph exists but has 0 indexed files; ask the user for confirmation before running `footnote code-index`.",
            ));
        }
        GraphStatus::Inaccessible(reason) => {
            return Ok(absent_payload(
                "inaccessible",
                root,
                Some(&reason),
                "Check permissions or run `footnote doctor` (do not run `footnote code-index` without human confirmation).",
            ));
        }
        GraphStatus::Present => {}
    }

    let db = app::resolve_code_db_in(state, root)?;
    if !db.is_file() {
        return Ok(absent_payload(
            "absent",
            root,
            None,
            "Ask the user for confirmation before running `footnote code-index` (human confirmation required; never run automatically).",
        ));
    }

    // The probe above left its reader in the pool: the map and every query below share it.
    crate::code_pool::global_pool().with_conn(&db, |conn| {
        present_payload(conn, &db, state, root, depth, limit)
    })
}

fn present_payload(
    conn: &Connection,
    db: &Path,
    state: &Path,
    root: &Path,
    depth: usize,
    limit: usize,
) -> Result<Value> {
    let mut map = footnote_code::map_in(conn, db, depth, None)?;
    let (total_files, total_symbols) = graph_counts(conn)?;

    let mut truncated: BTreeSet<&'static str> = BTreeSet::new();

    // 1. Dominant blocks (already sorted deterministically by symbols DESC, name ASC in `map`).
    let raw_blocks = map["blocks"].as_array().cloned().unwrap_or_default();
    let total_blocks = raw_blocks.len();
    if total_blocks > limit {
        truncated.insert("blocks");
    }
    let blocks: Vec<Value> = raw_blocks.iter().take(limit).map(compact_block).collect();

    // 2. Evidence-backed entry points: verified symbols vs connectivity heuristics.
    let (verified, verified_trunc) = query_verified_entry_points(conn, depth, limit)?;
    if verified_trunc {
        truncated.insert("entry_points.verified");
    }
    let (heuristics, heur_trunc) = heuristic_entry_points(conn, &raw_blocks, depth, limit)?;
    if heur_trunc {
        truncated.insert("entry_points.heuristics");
    }

    // 3. Inter-block dependencies (already sorted by references DESC, from ASC, to ASC in `map`).
    let raw_links = map["links"].as_array().cloned().unwrap_or_default();
    if raw_links.len() > limit {
        truncated.insert("dependencies");
    }
    let dependencies: Vec<Value> = raw_links.iter().take(limit).map(compact_link).collect();

    // 4. Coupling hotspots (high cross-file fan-in symbols with verifiable file/line refs).
    let (hotspots, hotspots_trunc) = query_coupling_hotspots(conn, depth, limit)?;
    if hotspots_trunc {
        truncated.insert("hotspots");
    }

    // 5. Bounded anchored architectural memories (project/global only, zero personal leaks).
    let top_block_names: Vec<String> = raw_blocks
        .iter()
        .take(6)
        .filter_map(|b| b["name"].as_str().map(str::to_string))
        .collect();
    let (memories, mem_trunc) = query_anchored_memories(state, root, &top_block_names, limit);
    if mem_trunc {
        truncated.insert("memories");
    }

    let graph_meta = map.get_mut("graph").map(Value::take).unwrap_or(Value::Null);
    let origin = map["origin"].as_str().unwrap_or("compiler");

    let mut payload = json!({
        "status": "present",
        "root": root.display().to_string(),
        "graph": graph_meta,
        "summary": {
            "files": total_files,
            "blocks": total_blocks,
            "symbols": total_symbols,
            "origin": origin,
            "depth": depth,
        },
        "blocks": blocks,
        "entry_points": {
            "verified": verified,
            "heuristics": heuristics,
        },
        "dependencies": dependencies,
        "hotspots": hotspots,
        "memories": memories,
        "truncated": [],
    });

    enforce_byte_budget(&mut payload, &mut truncated)?;
    Ok(payload)
}

fn absent_payload(status: &str, root: &Path, reason: Option<&str>, action: &str) -> Value {
    let mut v = json!({
        "status": status,
        "root": root.display().to_string(),
        "indexing_triggered": false,
        "action": action,
    });
    if let Some(r) = reason {
        v["reason"] = json!(r);
    }
    v
}

#[cfg(feature = "memory")]
fn probe_graph_status(state: &Path, main_root: &Path, cwd: &Path) -> GraphStatus {
    use crate::hook::index_offer::{CodeGraphStatus, probe_code_graph_status_with};
    match probe_code_graph_status_with(state, main_root, cwd, probe_pooled) {
        CodeGraphStatus::Disabled => GraphStatus::Disabled,
        CodeGraphStatus::Present(_) => GraphStatus::Present,
        CodeGraphStatus::Empty => GraphStatus::Empty,
        CodeGraphStatus::Inaccessible(r) => GraphStatus::Inaccessible(r),
        CodeGraphStatus::Absent => GraphStatus::Absent,
    }
}

/// Presence of the graph at `db`, through the pooled reader the rest of the orientation reuses.
#[cfg(feature = "memory")]
fn probe_pooled(db: &Path) -> crate::hook::index_offer::CodeGraphStatus {
    use crate::hook::index_offer::{
        CodeGraphStatus, classify_open_error, code_db_file_status, probe_code_db_presence_in,
    };
    if let Some(status) = code_db_file_status(db) {
        return status;
    }
    crate::code_pool::global_pool()
        .with_conn(db, |c| Ok(probe_code_db_presence_in(c)))
        .unwrap_or_else(|e| CodeGraphStatus::Inaccessible(classify_open_error(&e).to_string()))
}

#[cfg(not(feature = "memory"))]
fn probe_graph_status(state: &Path, _main_root: &Path, cwd: &Path) -> GraphStatus {
    let enabled = footnote_core::config::policy_bool_switch(state, "code.enabled", true);
    if !enabled {
        return GraphStatus::Disabled;
    }
    let Ok(db) = app::resolve_code_db_in(state, cwd) else {
        return GraphStatus::Absent;
    };
    let meta = match std::fs::symlink_metadata(&db) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return GraphStatus::Absent,
        Err(e) => return GraphStatus::Inaccessible(format!("inaccessible ({})", e.kind())),
    };
    if footnote_core::no_links(&db).is_err() || !meta.is_file() {
        return GraphStatus::Inaccessible("inaccessible (symlink or non-file)".to_string());
    }
    let count = crate::code_pool::global_pool().with_conn(&db, |c| {
        Ok(c.query_row("SELECT count(*) FROM files", [], |r| r.get::<_, i64>(0)))
    });
    match count {
        Ok(Ok(0)) => GraphStatus::Empty,
        Ok(Ok(_)) => GraphStatus::Present,
        Ok(Err(e)) => GraphStatus::Inaccessible(e.to_string()),
        Err(_) => GraphStatus::Inaccessible("unreadable sqlite database".to_string()),
    }
}

fn graph_counts(conn: &Connection) -> Result<(usize, usize)> {
    let files: i64 = conn.query_row("SELECT count(*) FROM files", [], |r| r.get(0))?;
    let symbols: i64 = conn.query_row(
        "SELECT count(*) FROM symbols WHERE kind != 'module'",
        [],
        |r| r.get(0),
    )?;
    Ok((
        usize::try_from(files).unwrap_or(0),
        usize::try_from(symbols).unwrap_or(0),
    ))
}

fn block_of(path: &str, depth: usize) -> String {
    let norm = path.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').collect();
    let dirs = &parts[..parts.len().saturating_sub(1)];
    if dirs.is_empty() {
        ".".to_string()
    } else {
        dirs[..depth.min(dirs.len())].join("/")
    }
}

fn is_test_path(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    norm.starts_with("tests/")
        || norm.contains("/tests/")
        || norm.ends_with("_test.rs")
        || norm.ends_with("_test.go")
        || norm.ends_with(".test.ts")
        || norm.ends_with(".test.js")
        || norm.ends_with(".spec.ts")
        || norm.ends_with(".spec.js")
}

fn compact_block(b: &Value) -> Value {
    let mut out = json!({
        "name": b["name"],
        "files": b["files"],
        "symbols": b["symbols"],
        "language": b["language"],
    });
    if let Some(desc) = b["description"].as_str() {
        out["description"] = json!(super::truncate_chars(desc, MAX_SNIPPET_CHARS));
    }
    if let Some(from) = b["described_in"].as_str() {
        out["described_in"] = json!(from);
    }
    out
}

fn compact_link(l: &Value) -> Value {
    let top_symbols: Vec<&str> = l["symbols"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["name"].as_str())
        .collect();
    json!({
        "from": l["from"],
        "to": l["to"],
        "references": l["references"],
        "top_symbols": top_symbols,
    })
}

fn query_verified_entry_points(
    conn: &Connection,
    depth: usize,
    limit: usize,
) -> Result<(Vec<Value>, bool)> {
    let mut stmt = conn.prepare(
        "SELECT s.name, f.path, s.line
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE s.name IN ('main', '__main__')
           AND s.kind IN ('function', 'method')
         ORDER BY f.path ASC, s.line ASC",
    )?;
    let mut rows: Vec<(bool, String, String, i64)> = stmt
        .query_map([], |r| {
            let name: String = r.get(0)?;
            let path: String = r.get(1)?;
            let line: i64 = r.get(2)?;
            Ok((is_test_path(&path), path, name, line))
        })?
        .collect::<rusqlite::Result<_>>()?;
    rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.3.cmp(&b.3)));
    let truncated = rows.len() > limit;
    let entries = rows
        .into_iter()
        .take(limit)
        .map(|(_, path, name, line)| {
            json!({
                "kind": "verified",
                "evidence": "symbol_main",
                "file": path,
                "symbol": name,
                "line": line,
                "block": block_of(&path, depth),
            })
        })
        .collect();
    Ok((entries, truncated))
}

fn heuristic_entry_points(
    conn: &Connection,
    raw_blocks: &[Value],
    depth: usize,
    limit: usize,
) -> Result<(Vec<Value>, bool)> {
    let mut rep_file: BTreeMap<String, String> = BTreeMap::new();
    let mut stmt = conn.prepare("SELECT path FROM files ORDER BY path ASC")?;
    for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
        let path = row?;
        let blk = block_of(&path, depth);
        rep_file.entry(blk).or_insert(path);
    }

    let mut candidates: Vec<(bool, i64, String, String)> = Vec::new();
    for b in raw_blocks {
        if b["entry"].as_bool() != Some(true) {
            continue;
        }
        let Some(name) = b["name"].as_str() else {
            continue;
        };
        let Some(file) = rep_file.get(name) else {
            continue;
        };
        let syms = b["symbols"].as_i64().unwrap_or(0);
        let test_like = name == "tests"
            || name.starts_with("tests/")
            || name.starts_with("bench")
            || is_test_path(file);
        candidates.push((test_like, syms, name.to_string(), file.clone()));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    let truncated = candidates.len() > limit;
    let items = candidates
        .into_iter()
        .take(limit)
        .map(|(_, _, block, file)| {
            json!({
                "kind": "heuristic",
                "evidence": "zero_incoming_block_refs",
                "block": block,
                "file": file,
                "uncertainty": "no incoming cross-block refs in graph; may be an entry point, test root, or unreferenced module",
            })
        })
        .collect();
    Ok((items, truncated))
}

fn query_coupling_hotspots(
    conn: &Connection,
    depth: usize,
    limit: usize,
) -> Result<(Vec<Value>, bool)> {
    let fetch = limit.saturating_add(1) as i64;
    let mut stmt = conn.prepare(
        "SELECT s.name, f.path, s.line,
                count(*) AS refs,
                count(DISTINCT r.file_id) AS caller_files
         FROM refs r
         JOIN symbols s ON s.id = r.symbol_id
         JOIN files f ON f.id = s.file_id
         WHERE s.kind != 'module' AND r.file_id != s.file_id
         GROUP BY s.id
         ORDER BY caller_files DESC, refs DESC, f.path ASC, s.line ASC
         LIMIT ?1",
    )?;
    let mut rows: Vec<Value> = stmt
        .query_map([fetch], |r| {
            let symbol: String = r.get(0)?;
            let path: String = r.get(1)?;
            let line: i64 = r.get(2)?;
            let refs: i64 = r.get(3)?;
            let caller_files: i64 = r.get(4)?;
            Ok(json!({
                "kind": "high_fan_in_symbol",
                "file": path,
                "symbol": symbol,
                "line": line,
                "block": block_of(&path, depth),
                "caller_files": caller_files,
                "references": refs,
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let truncated = rows.len() > limit;
    rows.truncate(limit);
    Ok((rows, truncated))
}

#[cfg(feature = "memory")]
fn query_anchored_memories(
    state: &Path,
    root: &Path,
    top_blocks: &[String],
    limit: usize,
) -> (Vec<Value>, bool) {
    let enabled = footnote_core::config::policy_bool_switch(state, "memory.enabled", true);
    if !enabled {
        return (Vec::new(), false);
    }
    let project =
        footnote_memory::normalize_scope(&crate::hook::project_of(&root.to_string_lossy()));
    if project.is_empty() || project == "personal" {
        return (Vec::new(), false);
    }
    let Some(conn) = crate::status::memory_db(state)
        .ok()
        .filter(|db| db.exists())
        .and_then(|db| app::open(&db, false).ok())
    else {
        return (Vec::new(), false);
    };

    let mut anchors: Vec<String> = vec![".".to_string()];
    for b in top_blocks {
        if b != "." && !anchors.contains(b) {
            anchors.push(b.clone());
        }
    }

    let mut seen: BTreeMap<i64, (u8, String, i64, Value)> = BTreeMap::new();
    for anchor in &anchors {
        let Ok((_, rows)) = footnote_memory::anchored_under(&conn, anchor, Some(&project), 4)
        else {
            continue;
        };
        for m in rows {
            let scope = m["scope"].as_str().unwrap_or("");
            if scope == "personal" || scope.is_empty() {
                continue;
            }
            let Some(id) = m["id"].as_i64() else {
                continue;
            };
            let kind = m["kind"].as_str().unwrap_or("note");
            let priority = match kind {
                "decision" | "architecture" | "rule" => 2,
                "fix" => 1,
                _ => 0,
            };
            let observed = m["observed_at"].as_str().unwrap_or("").to_string();
            let mut item = json!({
                "id": id,
                "kind": kind,
                "scope": scope,
                "observed_at": observed,
                "anchor": anchor,
                "text": super::truncate_chars(m["text"].as_str().unwrap_or(""), MAX_SNIPPET_CHARS),
            });
            footnote_memory::carry_external_origin(&m, &mut item);
            seen.entry(id).or_insert((priority, observed, id, item));
        }
    }

    let mut ordered: Vec<(u8, String, i64, Value)> = seen.into_values().collect();
    ordered.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)));
    let truncated = ordered.len() > limit;
    let items = ordered.into_iter().take(limit).map(|x| x.3).collect();
    (items, truncated)
}

#[cfg(not(feature = "memory"))]
fn query_anchored_memories(
    _state: &Path,
    _root: &Path,
    _top_blocks: &[String],
    _limit: usize,
) -> (Vec<Value>, bool) {
    (Vec::new(), false)
}

fn sync_truncated(payload: &mut Value, truncated: &BTreeSet<&'static str>) {
    payload["truncated"] = json!(truncated.iter().copied().collect::<Vec<_>>());
}

fn pop_array_item(slot: &mut Value) -> Option<usize> {
    slot.as_array_mut().and_then(pop_sized)
}

fn enforce_byte_budget(payload: &mut Value, truncated: &mut BTreeSet<&'static str>) -> Result<()> {
    sync_truncated(payload, truncated);
    // Serialized once: every trim below subtracts what it removes.
    let mut size = json_len(payload);
    if size <= ORIENTATION_MAX_BYTES {
        return Ok(());
    }

    loop {
        let section = if let Some(removed) = pop_array_item(&mut payload["memories"]) {
            size -= removed;
            "memories"
        } else if let Some(removed) = pop_array_item(&mut payload["hotspots"]) {
            size -= removed;
            "hotspots"
        } else if let Some(removed) = pop_array_item(&mut payload["dependencies"]) {
            size -= removed;
            "dependencies"
        } else if let Some(removed) = pop_array_item(&mut payload["entry_points"]["heuristics"]) {
            size -= removed;
            "entry_points.heuristics"
        } else if let Some(removed) = pop_array_item(&mut payload["blocks"]) {
            size -= removed;
            "blocks"
        } else if let Some(removed) = pop_array_item(&mut payload["entry_points"]["verified"]) {
            size -= removed;
            "entry_points.verified"
        } else if payload["graph"]["reparsed_files"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
        {
            size = size + "[]".len() - json_len(&payload["graph"]["reparsed_files"]);
            payload["graph"]["reparsed_files"] = json!([]);
            "graph"
        } else if payload["graph"].is_object() {
            size = size + "null".len() - json_len(&payload["graph"]);
            payload["graph"] = Value::Null;
            "graph"
        } else {
            break;
        };
        if truncated.insert(section) {
            let before = json_len(&payload["truncated"]);
            sync_truncated(payload, truncated);
            size = size + json_len(&payload["truncated"]) - before;
        }
        if size <= ORIENTATION_MAX_BYTES {
            return Ok(());
        }
    }

    if let Some(r) = payload["root"].as_str().map(str::to_string) {
        let short = super::truncate_chars(&r, 120);
        payload["root"] = json!(short);
        truncated.insert("root");
        sync_truncated(payload, truncated);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn seed_synthetic_graph(
        db: &Path,
        root: &Path,
        num_blocks: usize,
        files_per_block: usize,
        syms_per_file: usize,
    ) {
        if let Some(parent) = db.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut conn = Connection::open(db).unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, sha256 TEXT NOT NULL);
             CREATE TABLE symbols(id INTEGER PRIMARY KEY, scip TEXT NOT NULL UNIQUE, name TEXT NOT NULL, kind TEXT NOT NULL,
               signature TEXT NOT NULL, file_id INTEGER REFERENCES files(id), line INTEGER, end_line INTEGER);
             CREATE TABLE refs(symbol_id INTEGER NOT NULL, file_id INTEGER NOT NULL,
               line INTEGER NOT NULL, caller_id INTEGER, origin TEXT NOT NULL);
             CREATE TABLE guesses(symbol_id INTEGER NOT NULL, file_id INTEGER NOT NULL,
               line INTEGER NOT NULL, caller_id INTEGER, rule TEXT NOT NULL);
             CREATE TABLE unresolved(file_id INTEGER NOT NULL, line INTEGER NOT NULL, caller_id INTEGER,
               name TEXT NOT NULL, candidates TEXT NOT NULL);
             CREATE TABLE outside(file_id INTEGER NOT NULL, package TEXT NOT NULL, version TEXT NOT NULL,
               refs INTEGER NOT NULL);",
        )
        .unwrap();
        tx.execute(
            "INSERT INTO meta(key, value) VALUES ('root', ?1), ('origin', 'compiler'), ('indexed_at', '2026-12-15T00:00:00Z')",
            [root.to_string_lossy().as_ref()],
        )
        .unwrap();

        let mut file_id = 1i64;
        let mut sym_id = 1i64;
        let mut first_sym_by_block: Vec<i64> = Vec::new();
        let mut first_file_by_block: Vec<i64> = Vec::new();

        {
            let mut insert_file = tx
                .prepare_cached("INSERT INTO files(id, path, sha256) VALUES (?1, ?2, 'abc')")
                .unwrap();
            let mut insert_sym = tx
                .prepare_cached(
                    "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
                     VALUES (?1, ?2, ?3, 'function', 'pub fn x()', ?4, ?5, ?6)",
                )
                .unwrap();
            let mut insert_ref = tx
                .prepare_cached(
                    "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin) VALUES (?1, ?2, ?3, NULL, 'compiler')",
                )
                .unwrap();

            for b in 0..num_blocks {
                let block_dir = if b == 0 {
                    "src/entry".to_string()
                } else {
                    format!("crates/mod_{b:03}")
                };
                for f in 0..files_per_block {
                    let path = if b == 0 && f == 0 {
                        format!("{block_dir}/main.rs")
                    } else {
                        format!("{block_dir}/file_{f:03}.rs")
                    };
                    insert_file
                        .execute(rusqlite::params![file_id, path])
                        .unwrap();
                    if f == 0 {
                        first_file_by_block.push(file_id);
                    }
                    for s in 0..syms_per_file {
                        let name = if b == 0 && f == 0 && s == 0 {
                            "main".to_string()
                        } else {
                            format!("sym_b{b}_f{f}_s{s}")
                        };
                        let scip = format!("scip {b}/{f}/{s}");
                        let line = (s as i64) * 5 + 1;
                        insert_sym
                            .execute(rusqlite::params![
                                sym_id,
                                scip,
                                name,
                                file_id,
                                line,
                                line + 3
                            ])
                            .unwrap();
                        if f == 0 && s == 0 {
                            first_sym_by_block.push(sym_id);
                        }
                        sym_id += 1;
                    }
                    file_id += 1;
                }
            }

            // Cross-block references: block b references block (b + 1), leaving block 0 with 0 incoming refs,
            // and block 1..num_blocks referenced heavily by multiple files to create hotspots.
            for b in 0..num_blocks.saturating_sub(1) {
                let target_sym = first_sym_by_block[b + 1];
                let caller_file = first_file_by_block[b];
                insert_ref
                    .execute(rusqlite::params![target_sym, caller_file, 10i64])
                    .unwrap();
            }
            // Extra fan-in to block 1's first symbol from many files.
            if num_blocks >= 2 {
                let hotspot_sym = first_sym_by_block[1];
                for fid in 1..file_id {
                    if fid != first_file_by_block[1] {
                        insert_ref
                            .execute(rusqlite::params![hotspot_sym, fid, 12i64])
                            .unwrap();
                    }
                }
            }
        }
        tx.commit().unwrap();
    }

    #[test]
    fn orientation_distinguishes_verified_and_heuristic_entry_points_and_is_deterministic() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let db = app::code_db_in(&state, &repo).unwrap();
        seed_synthetic_graph(&db, &repo, 4, 2, 3);

        let a = orientation_in(&state, &repo, 2, 10).unwrap();
        let b = orientation_in(&state, &repo, 2, 10).unwrap();
        assert_eq!(a, b, "orientation output must be deterministic");
        assert_eq!(a["status"], "present");

        let verified = a["entry_points"]["verified"].as_array().unwrap();
        assert_eq!(verified.len(), 1);
        assert_eq!(verified[0]["kind"], "verified");
        assert_eq!(verified[0]["evidence"], "symbol_main");
        assert_eq!(verified[0]["file"], "src/entry/main.rs");
        assert_eq!(verified[0]["symbol"], "main");

        let heuristics = a["entry_points"]["heuristics"].as_array().unwrap();
        assert!(!heuristics.is_empty());
        assert_eq!(heuristics[0]["kind"], "heuristic");
        assert_eq!(heuristics[0]["evidence"], "zero_incoming_block_refs");
        assert!(
            heuristics[0]["uncertainty"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert!(
            heuristics[0]["file"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );

        let hotspots = a["hotspots"].as_array().unwrap();
        assert!(!hotspots.is_empty());
        assert_eq!(hotspots[0]["symbol"], "sym_b1_f0_s0");
        assert!(hotspots[0]["caller_files"].as_i64().unwrap() >= 2);
    }

    #[test]
    fn orientation_enforces_8kib_cap_and_flags_truncated_sections_across_sizes() {
        let sizes = [
            ("small", 3, 2, 3),
            ("medium", 16, 4, 8),
            ("large", 45, 6, 15),
        ];
        for (label, blocks, files, syms) in sizes {
            let tmp = tempfile::tempdir().unwrap();
            let state = tmp.path().join("state");
            let repo = tmp.path().join(label);
            std::fs::create_dir_all(&repo).unwrap();
            let db = app::code_db_in(&state, &repo).unwrap();
            seed_synthetic_graph(&db, &repo, blocks, files, syms);

            let t0 = Instant::now();
            let out = orientation_in(&state, &repo, 2, 20).unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let bytes = serde_json::to_vec(&out).unwrap().len();
            eprintln!("orientation[{label}]: {bytes} bytes in {elapsed_ms:.2} ms");
            assert!(
                bytes <= ORIENTATION_MAX_BYTES,
                "{label} payload exceeded 8 KiB: {bytes} bytes"
            );
            if label == "large" {
                let trunc = out["truncated"].as_array().unwrap();
                assert!(
                    !trunc.is_empty(),
                    "large graph must flag truncated sections"
                );
            }
        }
    }

    #[test]
    fn orientation_absent_disabled_and_empty_never_trigger_indexing() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("lib.rs"), "pub fn x() {}\n").unwrap();

        // Absent
        let absent = orientation_in(&state, &repo, 2, 10).unwrap();
        assert_eq!(absent["status"], "absent");
        assert_eq!(absent["indexing_triggered"], false);
        assert!(!app::code_db_in(&state, &repo).unwrap().exists());

        // Disabled
        footnote_core::state::ensure_private_dir(&state).unwrap();
        std::fs::write(state.join("code.json"), r#"{"enabled":false}"#).unwrap();
        let disabled = orientation_in(&state, &repo, 2, 10).unwrap();
        assert_eq!(disabled["status"], "disabled");
        assert_eq!(disabled["indexing_triggered"], false);
    }

    #[cfg(feature = "memory")]
    #[test]
    fn orientation_never_leaks_personal_memories() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let repo = tmp.path().join("demo-proj");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = footnote_core::git_command(&repo)
                .unwrap()
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://example.com/org/demo-proj.git",
        ]);
        let db = app::code_db_in(&state, &repo).unwrap();
        seed_synthetic_graph(&db, &repo, 2, 2, 2);

        footnote_core::state::ensure_private_dir(&state).unwrap();
        let mem_db = state.join("memory.db");
        let mut conn = app::open(&mem_db, true).unwrap();
        footnote_memory::remember(
            &mut conn,
            &json!([
                {
                    "text": "Personal secret on `src/entry`",
                    "kind": "fact",
                    "scope": "personal",
                    "observed_at": "2026-12-15",
                    "code": ["src/entry"]
                },
                {
                    "text": "Architecture decision for `src/entry`",
                    "kind": "fact",
                    "scope": "demo-proj",
                    "observed_at": "2026-12-15",
                    "code": ["src/entry"]
                }
            ]),
            &[],
            "mcp",
        )
        .unwrap();

        let out = orientation_in(&state, &repo, 2, 10).unwrap();
        let mems = out["memories"].as_array().unwrap();
        assert!(
            mems.iter().all(|m| m["scope"] != "personal"),
            "personal memory leaked: {mems:?}"
        );
        assert!(
            !serde_json::to_string(&out)
                .unwrap()
                .contains("Personal secret"),
            "personal memory text leaked"
        );
        assert_eq!(mems.len(), 1);
        assert_eq!(mems[0]["kind"], "fact");
        assert_eq!(mems[0]["scope"], "demo-proj");
    }
}

#[cfg(all(test, not(feature = "memory")))]
mod policy_fail_closed_tests {
    use super::{GraphStatus, probe_graph_status};

    #[test]
    fn probe_graph_status_fails_closed_on_policy_and_user_errors() {
        const CHILD: &str = "FOOTNOTE_ORIENTATION_POLICY_FAIL_CLOSED_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let t = tempfile::tempdir().unwrap();
            let state = t.path().join("state");
            std::fs::create_dir_all(&state).unwrap();
            let policy = t.path().join("policy.json");
            // SAFETY: isolated child process with no concurrent env readers.
            unsafe { std::env::set_var("FOOTNOTE_POLICY_FILE", &policy) };

            std::fs::write(&policy, "{}").unwrap();
            assert!(!matches!(
                probe_graph_status(&state, t.path(), t.path()),
                GraphStatus::Disabled
            ));

            std::fs::write(&policy, r#"{"options":{"code.enabled":{"value":false}}}"#).unwrap();
            std::fs::write(state.join("code.json"), "{broken").unwrap();
            assert!(matches!(
                probe_graph_status(&state, t.path(), t.path()),
                GraphStatus::Disabled
            ));

            std::fs::remove_file(state.join("code.json")).unwrap();
            std::fs::write(&policy, "{bad").unwrap();
            assert!(matches!(
                probe_graph_status(&state, t.path(), t.path()),
                GraphStatus::Disabled
            ));
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mcp::orientation::policy_fail_closed_tests::probe_graph_status_fails_closed_on_policy_and_user_errors",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }
}
