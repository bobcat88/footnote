//! The shape of one lookup hit, shared by [`crate::lookup`] and [`crate::read::lookup_with_stats`] (#512): a definition
//! row, its callers and callees, and the targeted or full hit JSON built from them.

use anyhow::Result;
use rusqlite::{Connection, Row, params};
use serde_json::{Value, json};

/// The columns every definition query selects, in this order.
pub(crate) const DEF_COLUMNS: &str =
    "s.id, s.name, s.kind, s.signature, f.path, s.line, s.end_line, s.scip";

/// One definition row from `symbols` joined with its file.
pub(crate) struct Def {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub signature: String,
    pub path: String,
    pub line: i64,
    pub end: i64,
    pub scip: String,
}

impl Def {
    /// Maps a row that selects [`DEF_COLUMNS`].
    pub(crate) fn from_row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            name: r.get(1)?,
            kind: r.get(2)?,
            signature: r.get(3)?,
            path: r.get(4)?,
            line: r.get(5)?,
            end: r.get(6)?,
            scip: r.get(7)?,
        })
    }
}

/// How many references point at symbol `id`.
pub(crate) fn ref_count(c: &Connection, id: i64) -> Result<i64> {
    let mut q = c.prepare_cached("SELECT count(*) FROM refs WHERE symbol_id = ?1")?;
    Ok(q.query_row([id], |r| r.get(0))?)
}

/// Callers and callees of symbol `id`, at most `limit` of each.
pub(crate) fn symbol_edges(
    c: &Connection,
    id: i64,
    limit: usize,
) -> Result<(Vec<Value>, Vec<Value>)> {
    // Callers: items whose body holds a reference to this one; the lines are the call sites, in the order the links were
    // written (`rowid`: what a scan of the table gave, and what a covering `refs_symbol` would otherwise reorder by line).
    let callers = edges(
        c,
        "SELECT s.name, s.kind, f.path, group_concat(r.line ORDER BY r.rowid) FROM refs r JOIN symbols s ON s.id = r.caller_id
         JOIN files f ON f.id = r.file_id WHERE r.symbol_id = ?1 AND r.caller_id != ?1
         GROUP BY r.caller_id, r.file_id ORDER BY f.path LIMIT ?2",
        id,
        limit,
    )?;
    // Callees: what its body references, defined in this project; the lines are where it refers to them.
    let callees = edges(
        c,
        "SELECT s.name, s.kind, f.path, group_concat(r.line) FROM refs r JOIN symbols s ON s.id = r.symbol_id
         JOIN files f ON f.id = s.file_id WHERE r.caller_id = ?1 AND r.symbol_id != ?1 AND s.kind != 'module'
         GROUP BY r.symbol_id ORDER BY s.name LIMIT ?2",
        id,
        limit,
    )?;
    Ok((callers, callees))
}

/// Edge rows `(name, kind, path, "1,2,3")` as JSON objects with a `lines` array.
fn edges(c: &Connection, sql: &str, id: i64, limit: usize) -> Result<Vec<Value>> {
    let mut q = c.prepare_cached(sql)?;
    let rows = q.query_map(params![id, limit as i64], |r| {
        Ok(json!({"name": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "path": r.get::<_, String>(2)?,
            "lines": r.get::<_, String>(3)?.split(',').filter_map(|l| l.parse::<i64>().ok()).collect::<Vec<_>>()}))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The targeted hit: qualified name and at most two edges each way, other-file edges first, with `more_*` flags when
/// some were left out.
pub(crate) fn targeted_hit(def: &Def, callers: &[Value], callees: &[Value]) -> Value {
    let qualified = def.scip.splitn(5, ' ').nth(4).unwrap_or(&def.scip);
    let preview_edges = |edges: &[Value], line_key: &str| {
        edges
            .iter()
            .filter(|edge| edge["path"] != def.path)
            .chain(edges.iter().filter(|edge| edge["path"] == def.path))
            .take(2)
            .map(|edge| json!({"name": edge["name"], "path": edge["path"], (line_key): edge["lines"][0]}))
            .collect::<Vec<_>>()
    };
    let mut hit = json!({
        "name": def.name, "qualified": qualified, "signature": def.signature,
        "path": def.path, "lines": [def.line, def.end],
        "callers": preview_edges(callers, "line"),
        "callees": preview_edges(callees, "call_site_line"),
    });
    if callers.len() > 2 {
        hit["more_callers"] = true.into();
    }
    if callees.len() > 2 {
        hit["more_callees"] = true.into();
    }
    hit
}

/// The full hit: kind, reference count, every edge, and guessed callers when the graph has any.
pub(crate) fn full_hit(
    c: &Connection,
    def: &Def,
    callers: Vec<Value>,
    callees: Vec<Value>,
    limit: usize,
) -> Result<Value> {
    let references = ref_count(c, def.id)?;
    // Lower-tier guesses (graphs built with FOOTNOTE_CODE_GUESSES=1 only): listed apart, each with its rule.
    let guessed = crate::edges_rule(c, def.id, limit);
    let mut hit = json!({"name": def.name, "kind": def.kind, "signature": def.signature, "path": def.path,
        "lines": [def.line, def.end], "references": references, "callers": callers, "callees": callees});
    if !guessed.is_empty() {
        hit["guessed_callers"] = json!(guessed);
    }
    Ok(hit)
}
