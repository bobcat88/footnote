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

/// Bounded callers and callees for one definition alongside their exact untruncated totals.
pub(crate) struct SymbolEdges {
    pub callers: Vec<Value>,
    pub callees: Vec<Value>,
    pub total_callers: usize,
    pub total_callees: usize,
}

/// Callers and callees of `def`, at most `limit` of each, ordering cross-file callers before same-file callers.
pub(crate) fn symbol_edges(c: &Connection, def: &Def, limit: usize) -> Result<SymbolEdges> {
    let probe_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    // Callers: items whose body holds a reference to this one; the lines are the call sites, in the order the links were
    // written (`rowid`: what a scan of the table gave, and what a covering `refs_symbol` would otherwise reorder by line).
    // Cross-file callers sort ahead of same-file callers (`f.path = ?3` is 0 vs 1) so heavy files do not crowd out external impact.
    let mut callers = edges(
        c,
        "SELECT s.name, s.kind, f.path, group_concat(r.line ORDER BY r.rowid) FROM refs r JOIN symbols s ON s.id = r.caller_id
         JOIN files f ON f.id = r.file_id WHERE r.symbol_id = ?1 AND r.caller_id != ?1
         GROUP BY r.caller_id, r.file_id ORDER BY (f.path = ?3), f.path LIMIT ?2",
        params![def.id, probe_limit, def.path.as_str()],
    )?;
    let total_callers = if callers.len() > limit {
        callers.truncate(limit);
        count_edges(
            c,
            "SELECT count(*) FROM (SELECT 1 FROM refs r JOIN symbols s ON s.id = r.caller_id
             JOIN files f ON f.id = r.file_id WHERE r.symbol_id = ?1 AND r.caller_id != ?1
             GROUP BY r.caller_id, r.file_id)",
            def.id,
        )?
    } else {
        callers.len()
    };

    // Callees: what its body references, defined in this project; the lines are where it refers to them.
    let mut callees = edges(
        c,
        "SELECT s.name, s.kind, f.path, group_concat(r.line) FROM refs r JOIN symbols s ON s.id = r.symbol_id
         JOIN files f ON f.id = s.file_id WHERE r.caller_id = ?1 AND r.symbol_id != ?1 AND s.kind != 'module'
         GROUP BY r.symbol_id ORDER BY s.name LIMIT ?2",
        params![def.id, probe_limit],
    )?;
    let total_callees = if callees.len() > limit {
        callees.truncate(limit);
        count_edges(
            c,
            "SELECT count(*) FROM (SELECT 1 FROM refs r JOIN symbols s ON s.id = r.symbol_id
             JOIN files f ON f.id = s.file_id WHERE r.caller_id = ?1 AND r.symbol_id != ?1 AND s.kind != 'module'
             GROUP BY r.symbol_id)",
            def.id,
        )?
    } else {
        callees.len()
    };

    Ok(SymbolEdges {
        callers,
        callees,
        total_callers,
        total_callees,
    })
}

/// Edge rows `(name, kind, path, "1,2,3")` as JSON objects with a `lines` array.
fn edges(c: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut q = c.prepare_cached(sql)?;
    let rows = q.query_map(args, |r| {
        Ok(json!({"name": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "path": r.get::<_, String>(2)?,
            "lines": r.get::<_, String>(3)?.split(',').filter_map(|l| l.parse::<i64>().ok()).collect::<Vec<_>>()}))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Exact count of distinct grouped edge rows when `symbol_edges` truncated past `limit`.
fn count_edges(c: &Connection, sql: &str, id: i64) -> Result<usize> {
    let mut q = c.prepare_cached(sql)?;
    let count: i64 = q.query_row([id], |r| r.get(0))?;
    Ok(usize::try_from(count).unwrap_or(0))
}

fn set_truncation(hit: &mut Value, more_key: &str, total_key: &str, shown: usize, total: usize) {
    if total > shown {
        hit[more_key] = true.into();
        hit[total_key] = json!(total);
    }
}

/// The targeted hit: qualified name and at most two edges each way, other-file edges first, with `more_*` and `total_*`
/// fields when truncated.
pub(crate) fn targeted_hit(def: &Def, edges: &SymbolEdges) -> Value {
    let qualified = def.scip.splitn(5, ' ').nth(4).unwrap_or(&def.scip);
    let preview_edges = |list: &[Value], line_key: &str| {
        list.iter()
            .filter(|edge| edge["path"] != def.path)
            .chain(list.iter().filter(|edge| edge["path"] == def.path))
            .take(2)
            .map(|edge| json!({"name": edge["name"], "path": edge["path"], (line_key): edge["lines"][0]}))
            .collect::<Vec<_>>()
    };
    let callers_preview = preview_edges(&edges.callers, "line");
    let callees_preview = preview_edges(&edges.callees, "call_site_line");
    let shown_callers = callers_preview.len();
    let shown_callees = callees_preview.len();
    let mut hit = json!({
        "name": def.name, "qualified": qualified, "signature": def.signature,
        "path": def.path, "lines": [def.line, def.end],
        "callers": callers_preview,
        "callees": callees_preview,
    });
    set_truncation(
        &mut hit,
        "more_callers",
        "total_callers",
        shown_callers,
        edges.total_callers,
    );
    set_truncation(
        &mut hit,
        "more_callees",
        "total_callees",
        shown_callees,
        edges.total_callees,
    );
    hit
}

/// The full hit: kind, reference count, every edge, truncation hints when capped, and guessed callers when present.
pub(crate) fn full_hit(
    c: &Connection,
    def: &Def,
    edges: SymbolEdges,
    limit: usize,
) -> Result<Value> {
    full_hit_with_guesses(c, def, edges, limit, true)
}

/// Like [`full_hit`], optionally skipping the `guesses` table query when the caller does not read `guessed_callers`.
pub(crate) fn full_hit_with_guesses(
    c: &Connection,
    def: &Def,
    edges: SymbolEdges,
    limit: usize,
    include_guesses: bool,
) -> Result<Value> {
    let references = ref_count(c, def.id)?;
    let shown_callers = edges.callers.len();
    let shown_callees = edges.callees.len();
    let mut hit = json!({"name": def.name, "kind": def.kind, "signature": def.signature, "path": def.path,
        "lines": [def.line, def.end], "references": references, "callers": edges.callers, "callees": edges.callees});
    set_truncation(
        &mut hit,
        "more_callers",
        "total_callers",
        shown_callers,
        edges.total_callers,
    );
    set_truncation(
        &mut hit,
        "more_callees",
        "total_callees",
        shown_callees,
        edges.total_callees,
    );
    if include_guesses {
        // Lower-tier guesses (graphs built with FOOTNOTE_CODE_GUESSES=1 only): listed apart, each with its rule.
        let guessed = crate::edges_rule(c, def.id, limit);
        if !guessed.is_empty() {
            hit["guessed_callers"] = json!(guessed);
        }
    }
    Ok(hit)
}
