//! Anchor lookups and error-signature matching against stored memories.

use super::{
    AnchorKind, Connection, Context, HashMap, HashSet, Hydrated, MAX_ANCHORS, MEMORY_SCOPE, Result,
    ScopeFilter, Value, anchors_for_ids, bail, classify_anchor, extract_error_signatures,
    fts_probe_tokens_for_tier1, has_anchors, has_table, hydrate_chunked, json, normalize_scope,
    origins_for_ids, params, side_tables, sig_specificity, tags_for_ids,
};
use crate::hot_index::HotAnchored;

/// One anchor: a path or a symbol, at most 300 characters on one line; `\` becomes `/` and a leading `./` is dropped, so
/// `src\usage.rs` and `./src/usage.rs` are the same anchor.
#[must_use]
pub fn anchor(a: &str) -> Option<String> {
    let a = a.trim().replace('\\', "/");
    let a = a.trim_start_matches("./");
    (!a.is_empty() && a.chars().count() <= 300 && !a.chars().any(char::is_control))
        .then(|| a.to_string())
}

pub(crate) fn anchor_list(v: &Value) -> Result<Vec<String>> {
    if v.is_null() {
        return Ok(vec![]);
    }
    let mut out: Vec<String> = v
        .as_array()
        .context("`code` must be an array of file paths or symbol names")?
        .iter()
        .map(|a| {
            a.as_str()
                .and_then(anchor)
                .context("each `code` entry is a file path or symbol name of 1 to 300 characters")
        })
        .collect::<Result<_>>()?;
    out.sort_unstable();
    out.dedup();
    if out.len() > MAX_ANCHORS {
        bail!("at most {MAX_ANCHORS} `code` anchors per memory");
    }
    Ok(out)
}

enum NormalizedAnchors {
    Single(String),
    Multi(Vec<String>),
}

fn normalize_anchors(anchors: &[String]) -> Option<NormalizedAnchors> {
    if let [raw] = anchors {
        return anchor(raw).map(NormalizedAnchors::Single);
    }
    let mut normalized: Vec<String> = anchors.iter().filter_map(|a| anchor(a)).collect();
    normalized.sort_unstable();
    normalized.dedup();
    match normalized.len() {
        0 => None,
        1 => normalized.pop().map(NormalizedAnchors::Single),
        _ => Some(NormalizedAnchors::Multi(normalized)),
    }
}

fn load_hydrated(c: &Connection, ids: &[i64], has_t: bool, has_o: bool) -> Result<Hydrated> {
    if ids.is_empty() || (!has_t && !has_o) {
        return Ok(Hydrated::default());
    }
    if let Some(hot) = crate::hot_index::get(c) {
        return Ok(Hydrated::from_hot(&hot, ids));
    }
    Hydrated::from_db(c, ids, has_t, has_o)
}

const ANCHORED_FROM_SQL: &str = "FROM memory_anchors a
         CROSS JOIN sources s ON s.id=a.source_id
         CROSS JOIN memories m ON m.source_id=s.id
         CROSS JOIN chunks ch ON ch.source_id=s.id";

fn anchored_sql(single: bool, tagged: bool, has_handoff_context: bool) -> String {
    let where_clause =
        crate::scope::recall_where_with_handoff(ScopeFilter::Any, tagged, has_handoff_context);
    if single {
        format!(
            "SELECT ch.id, ch.text, m.observed_at {ANCHORED_FROM_SQL}
             WHERE {where_clause} AND a.anchor = ?1
             ORDER BY m.observed_at DESC, ch.id DESC LIMIT ?2"
        )
    } else {
        format!(
            "SELECT DISTINCT ch.id, ch.text, m.observed_at {ANCHORED_FROM_SQL}
             WHERE {where_clause} AND a.anchor IN (SELECT value FROM json_each(?1))
             ORDER BY m.observed_at DESC, ch.id DESC LIMIT ?2"
        )
    }
}

fn anchored_in_scope_sql(single: bool, tagged: bool, has_handoff_context: bool) -> String {
    let where_clause = crate::scope::recall_where_with_handoff(
        ScopeFilter::GlobalOrOptional("?1"),
        tagged,
        has_handoff_context,
    );
    if single {
        format!(
            "SELECT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text
             {ANCHORED_FROM_SQL}
             WHERE {where_clause}
               AND a.anchor = ?2
             ORDER BY CASE WHEN m.kind='fix' THEN 0 ELSE 1 END, m.observed_at DESC, ch.id DESC
             LIMIT ?3"
        )
    } else {
        format!(
            "SELECT DISTINCT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text
             {ANCHORED_FROM_SQL}
             WHERE {where_clause}
               AND a.anchor IN (SELECT value FROM json_each(?2))
             ORDER BY CASE WHEN m.kind='fix' THEN 0 ELSE 1 END, m.observed_at DESC, ch.id DESC
             LIMIT ?3"
        )
    }
}

fn anchored_in_scope_with_anchor_sql(
    single: bool,
    tagged: bool,
    has_handoff_context: bool,
) -> String {
    let where_clause = crate::scope::recall_where_with_handoff(
        ScopeFilter::GlobalOrOptional("?1"),
        tagged,
        has_handoff_context,
    );
    if single {
        format!(
            "SELECT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text, a.anchor AS matched_anchor
             {ANCHORED_FROM_SQL}
             WHERE {where_clause}
               AND a.anchor = ?2
             ORDER BY CASE WHEN m.kind='fix' THEN 0 ELSE 1 END, m.observed_at DESC, ch.id DESC
             LIMIT ?3"
        )
    } else {
        format!(
            "SELECT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text, MIN(a.anchor) AS matched_anchor
             {ANCHORED_FROM_SQL}
             WHERE {where_clause}
               AND a.anchor IN (SELECT value FROM json_each(?2))
             GROUP BY ch.id
             ORDER BY CASE WHEN m.kind='fix' THEN 0 ELSE 1 END, m.observed_at DESC, ch.id DESC
             LIMIT ?3"
        )
    }
}

fn anchor_candidates_sql(single: bool, tagged: bool, has_handoff_context: bool) -> String {
    let where_clause = crate::scope::recall_where_with_handoff(
        ScopeFilter::GlobalOrOptional("?1"),
        tagged,
        has_handoff_context,
    );
    let anchor_pred = if single {
        "a.anchor = ?2"
    } else {
        "a.anchor IN (SELECT value FROM json_each(?2))"
    };
    format!(
        "SELECT ch.id, a.source_id, m.kind, {MEMORY_SCOPE}, m.observed_at, a.anchor
         {ANCHORED_FROM_SQL}
         WHERE {where_clause}
           AND m.kind IN ('fix','fact')
           AND {anchor_pred}"
    )
}

fn anchored_under_count_sql(scope: &str, root_filter: Option<&str>) -> String {
    if let Some(filter) = root_filter {
        format!(
            "SELECT count(DISTINCT s.id)
             FROM memory_anchors a
             CROSS JOIN sources s ON s.id=a.source_id
             CROSS JOIN memories m ON m.source_id=s.id
             WHERE {scope} AND EXISTS(SELECT 1 FROM chunks ch WHERE ch.source_id=s.id) AND {filter}"
        )
    } else {
        // UNION guarantees index seeks on both exact and NOCASE range branches (even without ANALYZE)
        // and deduplicates source_id so count(s.id) needs no temp B-tree.
        format!(
            "SELECT count(s.id)
             FROM (
                 SELECT a.source_id FROM memory_anchors a WHERE a.anchor = ?2
                 UNION
                 SELECT a.source_id FROM memory_anchors a
                 WHERE a.anchor COLLATE NOCASE >= ?3 AND a.anchor COLLATE NOCASE < ?4
             ) a
             CROSS JOIN sources s ON s.id=a.source_id
             CROSS JOIN memories m ON m.source_id=s.id
             WHERE {scope} AND EXISTS(SELECT 1 FROM chunks ch WHERE ch.source_id=s.id)"
        )
    }
}

fn anchored_under_rows_sql(scope: &str, root_filter: Option<&str>, limit_param: usize) -> String {
    if let Some(filter) = root_filter {
        format!(
            "SELECT DISTINCT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text
             {ANCHORED_FROM_SQL}
             WHERE {scope} AND {filter}
             ORDER BY m.observed_at DESC, ch.id DESC LIMIT ?{limit_param}"
        )
    } else {
        format!(
            "SELECT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text
             FROM (
                 SELECT a.source_id FROM memory_anchors a WHERE a.anchor = ?2
                 UNION
                 SELECT a.source_id FROM memory_anchors a
                 WHERE a.anchor COLLATE NOCASE >= ?3 AND a.anchor COLLATE NOCASE < ?4
             ) a
             CROSS JOIN sources s ON s.id=a.source_id
             CROSS JOIN memories m ON m.source_id=s.id
             CROSS JOIN chunks ch ON ch.source_id=s.id
             WHERE {scope}
             ORDER BY m.observed_at DESC, ch.id DESC LIMIT ?{limit_param}"
        )
    }
}

/// Live memories anchored to any of `anchors` (a symbol's name, its file), newest first, as chunk id and text.
pub fn anchored(c: &Connection, anchors: &[String], limit: usize) -> Result<Vec<Value>> {
    if anchors.is_empty() {
        return Ok(vec![]);
    }
    let flags = side_tables(c)?;
    if !flags.anchors() {
        return Ok(vec![]);
    }
    // The SQL returns public rows only, so these rows need no `scope` to be masked.
    let map_row = |r: &rusqlite::Row<'_>| {
        let mut row = json!({
            "id": r.get::<_, i64>(0)?,
            "text": r.get::<_, String>(1)?,
            "observed_at": r.get::<_, String>(2)?,
        });
        crate::mask_row(&mut row);
        Ok(row)
    };
    if let [single] = anchors {
        let mut s = c.prepare_cached(&anchored_sql(true, flags.tags(), flags.handoff_context()))?;
        let rows = s.query_map(params![single, limit as i64], map_row)?;
        return Ok(rows.collect::<rusqlite::Result<_>>()?);
    }
    let mut s = c.prepare_cached(&anchored_sql(false, flags.tags(), flags.handoff_context()))?;
    let rows = s.query_map(
        params![serde_json::to_string(anchors)?, limit as i64],
        map_row,
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Memories of an anchored lookup picked and ordered by the hot index (#983); SQLite only supplies their text.
/// `None` when no index matches the database or a row's text vanished, so the caller runs its SQL.
fn hot_anchored_rows(
    c: &Connection,
    anchors: &NormalizedAnchors,
    scope: Option<&str>,
    limit: usize,
) -> Option<Vec<(HotAnchored, String)>> {
    let hot = crate::hot_index::get(c)?;
    let list: &[String] = match anchors {
        NormalizedAnchors::Single(single) => std::slice::from_ref(single),
        NormalizedAnchors::Multi(many) => many,
    };
    let rows = hot.anchored_in_scope(list, scope, limit);
    if rows.is_empty() {
        return Some(rows.into_iter().map(|r| (r, String::new())).collect());
    }
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let mut texts: HashMap<i64, String> = HashMap::with_capacity(ids.len());
    hydrate_chunked(
        c,
        &[],
        &ids,
        |ph| format!("SELECT c.id, c.text FROM chunks c WHERE c.id IN ({ph})"),
        |r| {
            texts.insert(r.get(0)?, r.get(1)?);
            Ok(())
        },
    )
    .ok()?;
    rows.into_iter()
        .map(|r| texts.remove(&r.id).map(|text| (r, text)))
        .collect()
}

/// Live memories anchored to any of `anchors`, scoped to `global` plus `project` (or every scope when `None`),
/// preferring `fix` memories first ("last time this broke, the cause was...") and ordered deterministically (#241).
pub fn anchored_in_scope(
    c: &Connection,
    anchors: &[String],
    project: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>> {
    if anchors.is_empty() || limit == 0 {
        return Ok(vec![]);
    }
    let Some(norm_anchors) = normalize_anchors(anchors) else {
        return Ok(vec![]);
    };
    if let Some(rows) = hot_anchored_rows(
        c,
        &norm_anchors,
        project.map(normalize_scope).as_deref(),
        limit,
    ) {
        if rows.is_empty() {
            return Ok(vec![]);
        }
        let row_ids: Vec<i64> = rows.iter().map(|(r, _)| r.id).collect();
        // A failed tag/origin lookup (e.g. SQLITE_BUSY) keeps the rows, without tags or origin.
        let mut hydrated = load_hydrated(c, &row_ids, true, true).unwrap_or_default();
        return Ok(rows
            .into_iter()
            .map(|(r, text)| {
                let mut v = hydrated.into_entry(r.id, r.kind.into(), r.scope, r.observed_at, text);
                v["match"] = json!("anchor");
                crate::mask_row(&mut v);
                v
            })
            .collect());
    }
    let flags = side_tables(c)?;
    if !flags.anchors() {
        return Ok(vec![]);
    }

    let scoped_project = project.map(normalize_scope);
    let map_row = |r: &rusqlite::Row<'_>| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    };
    let rows = match norm_anchors {
        NormalizedAnchors::Single(single) => {
            let mut s = c.prepare_cached(&anchored_in_scope_sql(
                true,
                flags.tags(),
                flags.handoff_context(),
            ))?;
            s.query_map(params![scoped_project, single, limit as i64], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        NormalizedAnchors::Multi(normalized) => {
            let mut s = c.prepare_cached(&anchored_in_scope_sql(
                false,
                flags.tags(),
                flags.handoff_context(),
            ))?;
            s.query_map(
                params![
                    scoped_project,
                    serde_json::to_string(&normalized)?,
                    limit as i64
                ],
                map_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        }
    };

    if rows.is_empty() {
        return Ok(vec![]);
    }
    let row_ids: Vec<i64> = rows.iter().map(|(id, ..)| *id).collect();
    // A failed tag/origin lookup (e.g. SQLITE_BUSY) keeps the rows, without tags or origin.
    let mut hydrated =
        load_hydrated(c, &row_ids, flags.tags(), flags.origins()).unwrap_or_default();
    Ok(rows
        .into_iter()
        .map(|(id, kind, sc, date, text)| {
            let mut v = hydrated.into_entry(id, kind, sc, date, text);
            v["match"] = json!("anchor");
            crate::mask_row(&mut v);
            v
        })
        .collect())
}

/// Like [`anchored_in_scope`], but records one matching anchor in `matched_anchor` on each returned memory
/// in a single SQL query (`GROUP BY ch.id` for multi-anchor lookups) so callers can explain indirect matches without
/// extra round-trips.
pub fn anchored_in_scope_with_anchor(
    c: &Connection,
    anchors: &[String],
    project: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>> {
    if anchors.is_empty() || limit == 0 {
        return Ok(vec![]);
    }
    let Some(norm_anchors) = normalize_anchors(anchors) else {
        return Ok(vec![]);
    };
    if let Some(rows) = hot_anchored_rows(
        c,
        &norm_anchors,
        project.map(normalize_scope).as_deref(),
        limit,
    ) {
        if rows.is_empty() {
            return Ok(vec![]);
        }
        let row_ids: Vec<i64> = rows.iter().map(|(r, _)| r.id).collect();
        // A failed tag/origin lookup (e.g. SQLITE_BUSY) keeps the rows, without tags or origin.
        let mut hydrated = load_hydrated(c, &row_ids, true, true).unwrap_or_default();
        return Ok(rows
            .into_iter()
            .map(|(r, text)| {
                let mut v = hydrated.into_entry(r.id, r.kind.into(), r.scope, r.observed_at, text);
                v["match"] = json!("anchor");
                v["matched_anchor"] = json!(r.anchor);
                crate::mask_row(&mut v);
                v
            })
            .collect());
    }
    let flags = side_tables(c)?;
    if !flags.anchors() {
        return Ok(vec![]);
    }

    let scoped_project = project.map(normalize_scope);
    let map_row = |r: &rusqlite::Row<'_>| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    };
    let rows = match norm_anchors {
        NormalizedAnchors::Single(single) => {
            let mut s = c.prepare_cached(&anchored_in_scope_with_anchor_sql(
                true,
                flags.tags(),
                flags.handoff_context(),
            ))?;
            s.query_map(params![scoped_project, single, limit as i64], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
        NormalizedAnchors::Multi(normalized) => {
            let mut s = c.prepare_cached(&anchored_in_scope_with_anchor_sql(
                false,
                flags.tags(),
                flags.handoff_context(),
            ))?;
            s.query_map(
                params![
                    scoped_project,
                    serde_json::to_string(&normalized)?,
                    limit as i64
                ],
                map_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        }
    };

    if rows.is_empty() {
        return Ok(vec![]);
    }
    let row_ids: Vec<i64> = rows.iter().map(|(id, ..)| *id).collect();
    // A failed tag/origin lookup (e.g. SQLITE_BUSY) keeps the rows, without tags or origin.
    let mut hydrated =
        load_hydrated(c, &row_ids, flags.tags(), flags.origins()).unwrap_or_default();
    Ok(rows
        .into_iter()
        .map(|(id, kind, sc, date, text, matched)| {
            let mut v = hydrated.into_entry(id, kind, sc, date, text);
            v["match"] = json!("anchor");
            v["matched_anchor"] = json!(matched);
            crate::mask_row(&mut v);
            v
        })
        .collect())
}

/// Fast, deterministic lookup of active `fix` (and tagged `gotcha`/`locked`/`decision` on strong
/// Tier-1 signatures) memories matching normalized failure signatures (#84).
///
/// Strictly enforces `scope = global OR scope = project` with zero `personal` leaks, ranks `fix`
/// memories first by signature specificity + corroborating context anchors, rejects conflicting
/// generic fallback hits, and uses a bounded FTS5 fallback only when indexed anchors return no hits
/// on legacy un-backfilled databases.
pub fn match_error_signatures(
    c: &Connection,
    signatures: &[String],
    context_anchors: &[String],
    project: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>> {
    if signatures.is_empty() || limit == 0 {
        return Ok(vec![]);
    }
    let scoped_project = match project {
        Some(p) => {
            let norm = normalize_scope(p);
            if norm.is_empty() || norm == "personal" {
                return Ok(vec![]);
            }
            Some(norm)
        }
        None => None,
    };
    let Some(query) = SignatureQuery::parse(signatures, context_anchors) else {
        return Ok(vec![]);
    };
    let candidates = anchor_candidates(c, &query, scoped_project.as_deref())?;
    let ranked = rank_anchor_candidates(c, &query, candidates, limit)?;
    if !ranked.is_empty() {
        return Ok(ranked);
    }
    fts_fallback(c, signatures, &query, scoped_project.as_deref(), limit)
}

/// The normalized failure signatures and context anchors of one error query.
struct SignatureQuery {
    sig_weights: HashMap<String, u32>,
    /// Signature and failing test anchors queried first (never mixed with hot context files).
    sig_anchors: Vec<String>,
    test_symbols: HashSet<String>,
    /// Context anchors probed only for matched signature candidates to compute corroboration.
    context_anchors: Vec<String>,
    has_code_or_exc: bool,
    composite_exc_classes: HashSet<String>,
}

impl SignatureQuery {
    /// Normalize and weigh the signatures; `None` when none of them carries weight.
    fn parse(signatures: &[String], context_anchors: &[String]) -> Option<Self> {
        let mut sig_weights: HashMap<String, u32> = HashMap::new();
        let mut sig_anchors: Vec<String> = Vec::new();
        let mut sig_seen: HashSet<String> = HashSet::new();
        let mut test_symbols: HashSet<String> = HashSet::new();
        let mut query_has_code_or_exc = false;
        let mut query_composite_exc_classes: HashSet<String> = HashSet::new();

        for raw in signatures {
            let Some(norm) = anchor(raw) else {
                continue;
            };
            let w = sig_specificity(&norm);
            if w == 0 {
                continue;
            }
            if norm.starts_with("err:code:")
                || norm.starts_with("err:lint:")
                || norm.starts_with("err:exc:")
            {
                query_has_code_or_exc = true;
            }
            if let Some(rest) = norm.strip_prefix("err:exc:")
                && let Some((cls, _)) = rest.split_once(':')
            {
                query_composite_exc_classes.insert(cls.to_string());
            }
            if let Some(test_name) = norm.strip_prefix("err:test:")
                && test_name.len() >= 4
            {
                test_symbols.insert(test_name.to_string());
                if sig_seen.insert(test_name.to_string()) {
                    sig_anchors.push(test_name.to_string());
                }
            }
            sig_weights.insert(norm.clone(), w);
            if sig_seen.insert(norm.clone()) {
                sig_anchors.push(norm);
            }
        }
        if sig_weights.is_empty() {
            return None;
        }

        let mut context_list: Vec<String> = Vec::new();
        let mut context_seen: HashSet<String> = HashSet::new();
        for raw in context_anchors {
            if let Some(norm) = anchor(raw)
                && !sig_weights.contains_key(&norm)
                && !test_symbols.contains(&norm)
                && context_seen.insert(norm.clone())
            {
                context_list.push(norm);
            }
        }
        Some(Self {
            sig_weights,
            sig_anchors,
            test_symbols,
            context_anchors: context_list,
            has_code_or_exc: query_has_code_or_exc,
            composite_exc_classes: query_composite_exc_classes,
        })
    }
}

/// A memory whose indexed anchors matched the query, with what it matched.
struct Candidate {
    id: i64,
    source_id: i64,
    kind: String,
    scope: String,
    observed_at: String,
    matched_sigs: Vec<String>,
    best_sig_weight: u32,
    sig_score: u32,
    corroboration: u32,
    has_tier1: bool,
    only_cmd_match: bool,
    only_bare_exc_classes: Vec<String>,
}

/// Primary lookup: live `fix`/`fact` memories in scope whose indexed anchors match a failure signature or test symbol,
/// scored. Context anchors are probed only for matched candidates so hot files never allocate/discard rows.
fn anchor_candidates(
    c: &Connection,
    query: &SignatureQuery,
    scoped_project: Option<&str>,
) -> Result<HashMap<i64, Candidate>> {
    let mut candidates: HashMap<i64, Candidate> = HashMap::new();
    let flags = side_tables(c)?;
    if !flags.anchors() || query.sig_anchors.is_empty() {
        return Ok(candidates);
    }
    let rows: Vec<(i64, i64, String, String, String, String)> = match query.sig_anchors.as_slice() {
        [single] => {
            let mut s = c.prepare_cached(&anchor_candidates_sql(
                true,
                flags.tags(),
                flags.handoff_context(),
            ))?;
            s.query_map(params![scoped_project, single], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        }
        many => {
            let mut s = c.prepare_cached(&anchor_candidates_sql(
                false,
                flags.tags(),
                flags.handoff_context(),
            ))?;
            s.query_map(params![scoped_project, serde_json::to_string(many)?], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        }
    };
    for (id, source_id, kind, sc, observed_at, matched_anchor) in rows {
        let (w, is_test_sym) = if let Some(&sig_w) = query.sig_weights.get(&matched_anchor) {
            (sig_w, false)
        } else if kind == "fix" && query.test_symbols.contains(&matched_anchor) {
            // Exact failing test symbol match on a `fix` memory (e.g. backticked Rust test name).
            (85, true)
        } else {
            continue;
        };
        let entry = candidates.entry(id).or_insert_with(|| Candidate {
            id,
            source_id,
            kind,
            scope: sc,
            observed_at,
            matched_sigs: Vec::new(),
            best_sig_weight: 0,
            sig_score: 0,
            corroboration: 0,
            has_tier1: false,
            only_cmd_match: true,
            only_bare_exc_classes: Vec::new(),
        });
        if !entry.matched_sigs.contains(&matched_anchor) {
            if is_test_sym {
                entry.has_tier1 = true;
                entry.only_cmd_match = false;
            } else {
                if w >= 90 {
                    entry.has_tier1 = true;
                }
                if !matched_anchor.starts_with("err:cmd:") {
                    entry.only_cmd_match = false;
                }
                if let Some(rest) = matched_anchor.strip_prefix("err:exc:")
                    && !rest.contains(':')
                {
                    entry.only_bare_exc_classes.push(rest.to_string());
                }
            }
            entry.matched_sigs.push(matched_anchor);
            entry.sig_score = entry.sig_score.saturating_add(w);
            if w > entry.best_sig_weight {
                entry.best_sig_weight = w;
            }
        }
    }

    if !candidates.is_empty() && !query.context_anchors.is_empty() {
        let mut source_to_cands: HashMap<i64, Vec<i64>> = HashMap::new();
        for cand in candidates.values() {
            source_to_cands
                .entry(cand.source_id)
                .or_default()
                .push(cand.id);
        }
        let source_ids: Vec<i64> = source_to_cands.keys().copied().collect();
        let src_json = serde_json::to_string(&source_ids)?;
        let mut bump = |source_id: i64| {
            if let Some(cids) = source_to_cands.get(&source_id) {
                for &cid in cids {
                    if let Some(entry) = candidates.get_mut(&cid) {
                        entry.corroboration = (entry.corroboration + 20).min(40);
                    }
                }
            }
        };
        match query.context_anchors.as_slice() {
            [single_ctx] => {
                let mut s = c.prepare_cached(
                    "SELECT a.source_id FROM memory_anchors a
                     WHERE a.source_id IN (SELECT value FROM json_each(?1))
                       AND a.anchor = ?2",
                )?;
                for row in s.query_map(params![src_json, single_ctx], |r| r.get::<_, i64>(0))? {
                    bump(row?);
                }
            }
            many_ctx => {
                let ctx_json = serde_json::to_string(many_ctx)?;
                let mut s = c.prepare_cached(
                    "SELECT a.source_id FROM memory_anchors a
                     WHERE a.source_id IN (SELECT value FROM json_each(?1))
                       AND a.anchor IN (SELECT value FROM json_each(?2))",
                )?;
                for row in s.query_map(params![src_json, ctx_json], |r| r.get::<_, i64>(0))? {
                    bump(row?);
                }
            }
        }
    }

    Ok(candidates)
}

fn chunk_texts_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let mut out = HashMap::new();
    hydrate_chunked(
        c,
        &[],
        ids,
        |ph| format!("SELECT c.id, c.text FROM chunks c WHERE c.id IN ({ph})"),
        |r| {
            out.insert(r.get(0)?, r.get(1)?);
            Ok(())
        },
    )?;
    Ok(out)
}

/// Hydrate the candidates, gate non-`fix` kinds, apply the Tier-2 conflict guard, and rank: `fix` first, then score,
/// newest, highest id. `ch.text` and `origins` are loaded only for the final `limit` winners.
fn rank_anchor_candidates(
    c: &Connection,
    query: &SignatureQuery,
    candidates: HashMap<i64, Candidate>,
    limit: usize,
) -> Result<Vec<Value>> {
    if candidates.is_empty() || limit == 0 {
        return Ok(vec![]);
    }
    let cand_ids: Vec<i64> = candidates.keys().copied().collect();
    let tags = tags_for_ids(c, &cand_ids)?;
    let tier2_ids: Vec<i64> = candidates
        .values()
        .filter(|cand| {
            cand.kind == "fix"
                && !cand.has_tier1
                && ((cand.only_cmd_match && query.has_code_or_exc)
                    || cand
                        .only_bare_exc_classes
                        .iter()
                        .any(|cls| query.composite_exc_classes.contains(cls)))
        })
        .map(|cand| cand.id)
        .collect();
    let tier2_anchors = anchors_for_ids(c, &tier2_ids)?;

    struct RankedWinner {
        is_non_fix: bool,
        total_score: u32,
        observed_at: String,
        id: i64,
        kind: String,
        scope: String,
        matched_sigs: Vec<String>,
    }

    let mut ranked: Vec<RankedWinner> = Vec::new();
    for cand in candidates.into_values() {
        let mem_tags = tags.get(&cand.id).map_or(&[][..], Vec::as_slice);
        if cand.kind != "fix" {
            let tagged_decision_or_gotcha = mem_tags
                .iter()
                .any(|t| matches!(t.as_str(), "gotcha" | "locked" | "decision"));
            if !cand.has_tier1 || !tagged_decision_or_gotcha {
                continue;
            }
        }

        // Conflict guard for Tier-2-only matches so a generic `err:cmd:*` or bare `err:exc:*`
        // never surfaces a fix anchored to a different error code or stack frame.
        if !cand.has_tier1
            && let Some(own_anchors) = tier2_anchors.get(&cand.id)
        {
            if cand.only_cmd_match
                && query.has_code_or_exc
                && own_anchors.iter().any(|a| {
                    a.starts_with("err:code:")
                        || a.starts_with("err:lint:")
                        || a.starts_with("err:exc:")
                })
            {
                continue;
            }
            if !cand.only_bare_exc_classes.is_empty()
                && cand.only_bare_exc_classes.iter().any(|cls| {
                    query.composite_exc_classes.contains(cls)
                        && own_anchors.iter().any(|a| {
                            a.strip_prefix("err:exc:")
                                .and_then(|r| r.strip_prefix(cls.as_str()))
                                .is_some_and(|r| r.starts_with(':'))
                        })
                })
            {
                continue;
            }
        }

        let mut matched_sigs = cand.matched_sigs;
        matched_sigs.sort_unstable();
        let total_score = cand.sig_score.saturating_add(cand.corroboration);
        let is_non_fix = cand.kind != "fix";
        ranked.push(RankedWinner {
            is_non_fix,
            total_score,
            observed_at: cand.observed_at,
            id: cand.id,
            kind: cand.kind,
            scope: cand.scope,
            matched_sigs,
        });
    }

    ranked.sort_by(|a, b| {
        a.is_non_fix
            .cmp(&b.is_non_fix)
            .then_with(|| b.total_score.cmp(&a.total_score))
            .then_with(|| b.observed_at.cmp(&a.observed_at))
            .then_with(|| b.id.cmp(&a.id))
    });
    ranked.truncate(limit);
    if ranked.is_empty() {
        return Ok(vec![]);
    }
    let winner_ids: Vec<i64> = ranked.iter().map(|w| w.id).collect();
    let origins = origins_for_ids(c, &winner_ids).unwrap_or_default(); // only shown: never worth losing the rows
    let texts = chunk_texts_for_ids(c, &winner_ids)?;
    Ok(ranked
        .into_iter()
        .map(|w| {
            let mut row = json!({
                "id": w.id,
                "kind": w.kind,
                "scope": w.scope,
                "observed_at": w.observed_at,
                "tags": tags.get(&w.id).cloned().unwrap_or_default(),
                "origin": origins.get(&w.id).cloned(),
                "text": texts.get(&w.id).map_or("", String::as_str),
                "match": "error_signature",
                "matched_signatures": w.matched_sigs,
            });
            crate::mask_row(&mut row);
            row
        })
        .collect())
}

/// Legacy un-backfilled DB fallback: only if indexed anchors returned nothing AND query has
/// Tier-1 signatures. Probes FTS5 strictly on Tier-1 diagnostic tokens and verifies exact
/// normalized signature overlap so zero noise is ever injected.
fn fts_fallback(
    c: &Connection,
    signatures: &[String],
    query: &SignatureQuery,
    scoped_project: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>> {
    if limit == 0 {
        return Ok(vec![]);
    }
    let fts_tokens = fts_probe_tokens_for_tier1(signatures);
    if fts_tokens.is_empty() || !has_table(c, "search_fts")? {
        return Ok(vec![]);
    }
    let fts_query = fts_tokens
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(" OR ");
    let flags = side_tables(c)?;
    let mut stmt = c.prepare_cached(&format!(
        "SELECT ch.id, m.kind, {MEMORY_SCOPE}, m.observed_at, ch.text
         FROM search_fts
         JOIN chunks ch ON ch.id=search_fts.rowid
         JOIN sources s ON s.id=ch.source_id
         JOIN memories m ON m.source_id=s.id
         WHERE search_fts MATCH ?1
           AND {}
           AND m.kind='fix'
         ORDER BY m.observed_at DESC, ch.id DESC",
        crate::scope::recall_where_with_handoff(
            ScopeFilter::GlobalOrOptional("?2"),
            flags.tags(),
            flags.handoff_context(),
        )
    ))?;
    struct FallbackHit {
        score: u32,
        observed_at: String,
        id: i64,
        kind: String,
        scope: String,
        text: String,
        overlap: Vec<String>,
    }
    let mut verified: Vec<FallbackHit> = Vec::with_capacity(limit.min(64));
    let mut rows = stmt.query(params![fts_query, scoped_project])?;
    while let Some(r) = rows.next()? {
        let text: String = r.get(4)?;
        let mem_sigs = extract_error_signatures(&text);
        let mut overlap = Vec::new();
        let mut score = 0u32;
        let mut has_tier1 = false;
        for s in mem_sigs {
            if let Some(&w) = query.sig_weights.get(&s) {
                score = score.saturating_add(w);
                if w >= 90 {
                    has_tier1 = true;
                }
                overlap.push(s);
            }
        }
        if !has_tier1 {
            continue;
        }
        let observed_at: String = r.get(3)?;
        let id: i64 = r.get(0)?;
        if verified.len() == limit {
            let worst = &verified[limit - 1];
            if (score, observed_at.as_str(), id)
                <= (worst.score, worst.observed_at.as_str(), worst.id)
            {
                continue;
            }
        }
        overlap.sort_unstable();
        overlap.dedup();
        let hit = FallbackHit {
            score,
            observed_at,
            id,
            kind: r.get(1)?,
            scope: r.get(2)?,
            text,
            overlap,
        };
        let pos = verified.partition_point(|a| {
            (a.score, a.observed_at.as_str(), a.id) > (hit.score, hit.observed_at.as_str(), hit.id)
        });
        if pos < limit {
            if verified.len() == limit {
                verified.pop();
            }
            verified.insert(pos, hit);
        }
    }
    if verified.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<i64> = verified.iter().map(|v| v.id).collect();
    // A failed tag/origin lookup (e.g. SQLITE_BUSY) keeps the rows, without tags or origin.
    let mut hydrated = load_hydrated(c, &ids, flags.tags(), flags.origins()).unwrap_or_default();
    Ok(verified
        .into_iter()
        .map(|hit| {
            let mut v = hydrated.into_entry(hit.id, hit.kind, hit.scope, hit.observed_at, hit.text);
            v["match"] = json!("error_signature");
            v["matched_signatures"] = json!(hit.overlap);
            crate::mask_row(&mut v);
            v
        })
        .collect())
}

/// Live memories anchored to a file under folder `under` (or to `under` itself): their count and the newest `limit`, for
/// the architecture map's memory pills, scoped to `global` plus `project` (every scope when `None`) like the other
/// anchored lookups (#473). `.` (the project root) matches file anchors without a folder, never `err:` signatures or
/// dotted symbols.
pub fn anchored_under(
    c: &Connection,
    under: &str,
    project: Option<&str>,
    limit: usize,
) -> Result<(i64, Vec<Value>)> {
    let under_raw = under.trim().replace('\\', "/");
    if under_raw.is_empty() {
        return Ok((0, vec![]));
    }
    let under_trimmed = under_raw.trim_start_matches("./").trim_end_matches('/');
    let under_norm = if under_raw == "./" || under_trimmed == "." {
        "."
    } else if under_trimmed.is_empty() {
        return Ok((0, vec![]));
    } else {
        under_trimmed
    };
    if !has_anchors(c)? {
        return Ok((0, vec![]));
    }
    let project = project.map(normalize_scope);
    let scope = crate::scope::recall_where_with_handoff(
        ScopeFilter::GlobalOrOptional("?1"),
        crate::has_tags(c)?,
        crate::has_handoff_context(c)?,
    );
    let (root_filter, mut args): (Option<&str>, Vec<rusqlite::types::Value>) = if under_norm == "."
    {
        // SQL cannot tell `Cargo.toml` or `Makefile` from `Pool.new`; the sweep's classifier can, on the few distinct candidates.
        let mut q = c.prepare_cached(&format!(
            "SELECT DISTINCT a.anchor
             FROM memory_anchors a
             CROSS JOIN sources s ON s.id=a.source_id
             CROSS JOIN memories m ON m.source_id=s.id
             WHERE {scope}
               AND EXISTS(SELECT 1 FROM chunks ch WHERE ch.source_id=s.id)
               AND a.anchor NOT LIKE '%/%' AND a.anchor NOT LIKE 'err:%'"
        ))?;
        let files: Vec<String> = q
            .query_map(params![project], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|a| classify_anchor(a) == AnchorKind::Path)
            .collect();
        if files.is_empty() {
            return Ok((0, vec![]));
        }
        (
            Some("a.anchor IN (SELECT value FROM json_each(?2))"),
            vec![serde_json::to_string(&files)?.into()],
        )
    } else {
        // [under/, under0) keeps LIKE's ASCII case folding for descendants and can seek the NOCASE index.
        (
            None,
            vec![
                under_norm.to_string().into(),
                format!("{under_norm}/").into(),
                format!("{under_norm}0").into(),
            ],
        )
    };
    args.insert(0, project.into());
    let n: i64 = c
        .prepare_cached(&anchored_under_count_sql(&scope, root_filter))?
        .query_row(rusqlite::params_from_iter(&args), |r| r.get(0))?;
    if n == 0 || limit == 0 {
        return Ok((n, vec![]));
    }
    args.push((limit as i64).into());
    let mut q = c.prepare_cached(&anchored_under_rows_sql(&scope, root_filter, args.len()))?;
    let rows = q
        .query_map(rusqlite::params_from_iter(&args), |r| {
            let mut row = crate::pack::row(r)?;
            crate::mask_row(&mut row);
            Ok(row)
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((n, rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::remember;

    #[test]
    fn anchored_under_range_wildcards_root_and_empty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        let res = remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "exact folder"},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "nested `a_b/c.rs`"},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "false wildcard `axb/c.rs`"},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "percent `100%/mod.rs`"},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "root `Cargo.toml`"},
            ]),
            &[],
            "cli",
        )?;
        let first_chunk_id = res["stored"][0]["id"].as_i64().unwrap();
        let pct_chunk_id = res["stored"][3]["id"].as_i64().unwrap();
        c.execute(
            "INSERT OR IGNORE INTO memory_anchors(source_id, anchor)
             SELECT source_id, 'a_b' FROM chunks WHERE id=?1",
            [first_chunk_id],
        )?;
        c.execute(
            "INSERT OR IGNORE INTO memory_anchors(source_id, anchor)
             SELECT source_id, '100%/mod.rs' FROM chunks WHERE id=?1",
            [pct_chunk_id],
        )?;

        let (n, rows) = anchored_under(&c, "a_b", None, 10)?;
        assert_eq!(n, 2);
        assert_eq!(rows.len(), 2);

        let (n_upper, rows_upper) = anchored_under(&c, "A_B", None, 10)?;
        assert_eq!(n_upper, 1);
        assert_eq!(rows_upper[0]["text"], "nested `a_b/c.rs`");

        let (n_pct, rows_pct) = anchored_under(&c, "100%", None, 10)?;
        assert_eq!(n_pct, 1);
        assert_eq!(rows_pct.len(), 1);

        let (n_root, rows_root) = anchored_under(&c, ".", None, 10)?;
        assert_eq!(n_root, 1);
        assert_eq!(rows_root[0]["text"], "root `Cargo.toml`");

        let (n_empty, rows_empty) = anchored_under(&c, "missing", None, 10)?;
        assert_eq!(n_empty, 0);
        assert!(rows_empty.is_empty());
        Ok(())
    }

    #[test]
    fn anchored_under_root_includes_extensionless_project_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        let res = remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "root `Cargo.toml`"},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "build targets in `Makefile`"},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "container recipe in `Dockerfile`"},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "symbol `Pool.new` only"},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-03", "text": "nested `src/main.rs`"},
            ]),
            &[],
            "cli",
        )?;
        let sym_chunk_id = res["stored"][3]["id"].as_i64().unwrap();
        c.execute(
            "INSERT OR IGNORE INTO memory_anchors(source_id, anchor)
             SELECT source_id, 'err:E0001' FROM chunks WHERE id=?1",
            [sym_chunk_id],
        )?;

        let (n, rows) = anchored_under(&c, ".", Some("proj"), 10)?;
        assert_eq!(n, 3);
        let texts: Vec<&str> = rows
            .iter()
            .map(|r| r["text"].as_str().unwrap_or(""))
            .collect();
        assert!(texts.contains(&"root `Cargo.toml`"), "{texts:?}");
        assert!(texts.contains(&"build targets in `Makefile`"), "{texts:?}");
        assert!(
            texts.contains(&"container recipe in `Dockerfile`"),
            "{texts:?}"
        );
        assert!(!texts.contains(&"symbol `Pool.new` only"), "{texts:?}");
        assert!(!texts.contains(&"nested `src/main.rs`"), "{texts:?}");
        Ok(())
    }

    #[test]
    fn memories_anchored_to_code_are_found_by_symbol_or_file_and_forgotten_excluded() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        let stored = remember(
            &mut c,
            &json!([
                {
                    "text": "The usage reader counts Codex limits.",
                    "kind": "fact",
                    "scope": "footnote",
                    "observed_at": "2026-11-17",
                    "code": ["src\\usage.rs", "./claude_line"]
                },
                {
                    "text": "Unanchored note.",
                    "kind": "fact",
                    "scope": "footnote",
                    "observed_at": "2026-11-17"
                }
            ]),
            &[],
            "cli",
        )?;
        assert_eq!(
            stored["stored"][0]["code"],
            json!(["claude_line", "src/usage.rs"])
        );
        let by = |c: &Connection, anchors: &[&str]| {
            let anchors: Vec<String> = anchors.iter().map(|s| s.to_string()).collect();
            anchored(c, &anchors, 5).unwrap()
        };
        assert_eq!(by(&c, &["src/usage.rs"]).len(), 1);
        assert_eq!(by(&c, &["claude_line", "src/usage.rs"]).len(), 1);
        assert!(by(&c, &["src/find.rs"]).is_empty());
        let under = |f: &str| anchored_under(&c, f, None, 5).unwrap().0;
        assert_eq!(
            (
                under("src"),
                under("sr"),
                under("src/usage.rs"),
                under("crates")
            ),
            (1, 0, 1, 0)
        );
        let id = stored["stored"][0]["id"].as_i64().unwrap();
        crate::forget(&mut c, id)?;
        assert!(
            by(&c, &["src/usage.rs"]).is_empty(),
            "a forgotten memory is not returned"
        );
        let bad = remember(
            &mut c,
            &json!([{
                "text": "x",
                "kind": "fact",
                "scope": "footnote",
                "observed_at": "2026-11-17",
                "code": "src/usage.rs"
            }]),
            &[],
            "cli",
        );
        assert!(
            bad.unwrap_err()
                .to_string()
                .contains("`code` must be an array")
        );
        Ok(())
    }

    #[test]
    fn anchored_in_scope_respects_project_boundaries_and_prefers_fixes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        remember(
            &mut c,
            &json!([
                {"text": "Fact about main entrypoint.", "kind": "fact", "scope": "footnote", "observed_at": "2026-11-18", "code": ["src/main.rs"]},
                {"text": "Fix: moved 8MB stack thread to main.", "kind": "fix", "scope": "footnote", "observed_at": "2026-11-17", "code": ["src/main.rs"]},
                {"text": "Global fix on shared helper.", "kind": "fix", "scope": "global", "observed_at": "2026-11-16", "code": ["src/main.rs"]},
                {"text": "Other project crash in main.", "kind": "fix", "scope": "other-repo", "observed_at": "2026-11-20", "code": ["src/main.rs"]},
            ]),
            &[],
            "cli",
        )?;
        let hits = anchored_in_scope(&c, &["./src\\main.rs".into()], Some("footnote"), 10)?;
        assert_eq!(hits.len(), 3, "{hits:?}");
        assert!(hits.iter().all(|h| h["scope"] != "other-repo"), "{hits:?}");
        assert_eq!(hits[0]["kind"], "fix", "{hits:?}");
        assert_eq!(hits[1]["kind"], "fix", "{hits:?}");
        assert_eq!(hits[2]["kind"], "fact", "{hits:?}");
        assert_eq!(hits[0]["match"], "anchor", "{hits:?}");
        Ok(())
    }

    #[test]
    fn anchored_under_normalizes_trailing_slash_dot_slash_and_backslash() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        remember(
            &mut c,
            &json!([
                {"text": "Memory in src/main.rs.", "kind": "fact", "scope": "proj", "observed_at": "2026-12-01", "code": ["src/main.rs"]},
                {"text": "Memory in root Cargo.toml.", "kind": "fact", "scope": "proj", "observed_at": "2026-12-01", "code": ["Cargo.toml"]},
            ]),
            &[],
            "cli",
        )?;
        for q in ["src", "src/", "./src", "./src/", "src\\", ".\\src\\"] {
            let (n, hits) = anchored_under(&c, q, Some("proj"), 10)?;
            assert_eq!(n, 1, "query {q:?} should match src/main.rs");
            assert_eq!(hits.len(), 1, "query {q:?}");
        }
        let (n_root, root_hits) = anchored_under(&c, "./", Some("proj"), 10)?;
        assert_eq!(n_root, 1);
        assert_eq!(root_hits.len(), 1);
        Ok(())
    }

    #[test]
    fn fts_fallback_does_not_drop_tier1_match_past_20_non_tier1_hits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        let mut items = vec![json!({
            "text": "Fixed clippy::unwrap_used in parser",
            "kind": "fix",
            "scope": "proj",
            "observed_at": "2026-11-01",
        })];
        for i in 0..25 {
            items.push(json!({
                "text": format!("Fix #{i}: avoid unwrap_used in handler"),
                "kind": "fix",
                "scope": "proj",
                "observed_at": "2026-12-01",
            }));
        }
        remember(&mut c, &Value::Array(items), &[], "cli")?;
        // Force un-backfilled legacy path by clearing memory_anchors.
        c.execute("DELETE FROM memory_anchors", [])?;
        let hits = match_error_signatures(
            &c,
            &["err:lint:clippy::unwrap_used".to_string()],
            &[],
            Some("proj"),
            5,
        )?;
        assert_eq!(
            hits.len(),
            1,
            "expected older Tier-1 match to survive past 20 non-Tier-1 FTS hits: {hits:?}"
        );
        assert!(
            hits[0]["text"]
                .as_str()
                .unwrap()
                .contains("clippy::unwrap_used")
        );
        Ok(())
    }

    /// The table stays, so the origin lookup runs and fails, as a locked or broken read would.
    fn break_origin_lookup(c: &Connection) -> Result<()> {
        c.execute_batch("ALTER TABLE memory_origin RENAME COLUMN origin TO origin_gone")?;
        Ok(())
    }

    fn assert_kept_without_metadata(hits: &[Value], text: &str) {
        assert_eq!(
            hits.len(),
            1,
            "rows must survive a failed tag/origin lookup: {hits:?}"
        );
        assert!(hits[0]["text"].as_str().unwrap().contains(text), "{hits:?}");
        assert_eq!(hits[0]["tags"], json!(["rust"]), "{hits:?}");
        assert_eq!(hits[0]["origin"], Value::Null, "{hits:?}");
    }

    #[test]
    fn anchored_in_scope_keeps_rows_when_hydration_fails() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        remember(
            &mut c,
            &json!([{"text": "Fix on main.", "kind": "fix", "scope": "proj", "observed_at": "2026-12-01", "code": ["src/main.rs"], "tags": ["rust"]}]),
            &[],
            "mcp",
        )?;
        break_origin_lookup(&c)?;
        let hits = anchored_in_scope(&c, &["src/main.rs".into()], Some("proj"), 10)?;
        assert_kept_without_metadata(&hits, "Fix on main.");
        assert_eq!(hits[0]["match"], "anchor");
        Ok(())
    }

    #[test]
    fn anchored_in_scope_with_anchor_keeps_rows_when_hydration_fails() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        remember(
            &mut c,
            &json!([{"text": "Fix on lib.", "kind": "fix", "scope": "proj", "observed_at": "2026-12-01", "code": ["src/lib.rs"], "tags": ["rust"]}]),
            &[],
            "mcp",
        )?;
        break_origin_lookup(&c)?;
        let hits = anchored_in_scope_with_anchor(&c, &["src/lib.rs".into()], Some("proj"), 10)?;
        assert_kept_without_metadata(&hits, "Fix on lib.");
        assert_eq!(hits[0]["matched_anchor"], "src/lib.rs");
        Ok(())
    }

    #[test]
    fn fts_fallback_keeps_rows_when_hydration_fails() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        remember(
            &mut c,
            &json!([{"text": "Fixed clippy::unwrap_used in parser", "kind": "fix", "scope": "proj", "observed_at": "2026-12-01", "tags": ["rust"]}]),
            &[],
            "mcp",
        )?;
        // Force the un-backfilled legacy path, then break the origin lookup.
        c.execute("DELETE FROM memory_anchors", [])?;
        break_origin_lookup(&c)?;
        let hits = match_error_signatures(
            &c,
            &["err:lint:clippy::unwrap_used".to_string()],
            &[],
            Some("proj"),
            5,
        )?;
        assert_kept_without_metadata(&hits, "clippy::unwrap_used");
        assert_eq!(hits[0]["match"], "error_signature");
        Ok(())
    }

    #[test]
    fn anchored_in_scope_and_under_allocation_ceilings_and_index_plans() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        let items: Vec<Value> = (0..12)
            .map(|i| {
                let path = match i % 4 {
                    0 => "src/main.rs",
                    1 => "src/lib.rs",
                    2 => "src/util.rs",
                    _ => "docs/guide.md",
                };
                json!({
                    "kind": if i % 3 == 0 { "fix" } else { "fact" },
                    "scope": if i % 5 == 0 { "global" } else { "proj" },
                    "observed_at": format!("2026-12-{:02}", 10 + i),
                    "text": format!("Anchored memory {i} touching `{path}`."),
                    "code": [path],
                    "tags": ["rust"],
                })
            })
            .collect();
        remember(&mut c, &Value::Array(items), &[], "cli")?;

        // Verify EXPLAIN QUERY PLAN for all anchored lookups (never scanning source_status or memory_anchors).
        let tagged = crate::has_tags(&c)?;
        let has_hc = crate::has_handoff_context(&c)?;
        let scope_where = crate::scope::recall_where_with_handoff(
            ScopeFilter::GlobalOrOptional("?1"),
            tagged,
            has_hc,
        );
        let explain = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Result<Vec<String>> {
            let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let rows = stmt
                .query_map(params, |r| r.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        };

        let assert_uses_anchor_index = |label: &str, plan: &[String]| {
            assert!(
                !plan.iter().any(|d| d.contains("SCAN memory_anchors")
                    || d.contains("SCAN a ")
                    || d.ends_with("SCAN a")),
                "{label}: unexpected full scan of memory_anchors: {plan:?}"
            );
            assert!(
                !plan.first().is_some_and(|d| d.contains("source_status"))
                    && !plan.iter().any(|d| d.contains("source_status (status=?)")),
                "{label}: unexpected source_status outer scan: {plan:?}"
            );
            assert!(
                plan.first().is_some_and(|d| d.contains("SEARCH a USING")),
                "{label}: expected outer index seek on memory_anchors (`SEARCH a USING`), got: {plan:?}"
            );
        };

        let anchored_single_plan = explain(
            &anchored_sql(true, tagged, has_hc),
            &[&"src/main.rs", &10_i64],
        )?;
        assert_uses_anchor_index("anchored(single)", &anchored_single_plan);
        let anchored_multi_plan = explain(
            &anchored_sql(false, tagged, has_hc),
            &[&"[\"src/main.rs\",\"src/lib.rs\"]", &10_i64],
        )?;
        assert_uses_anchor_index("anchored(multi)", &anchored_multi_plan);

        let single_plan = explain(
            &anchored_in_scope_sql(true, tagged, has_hc),
            &[&Some("proj"), &"src/main.rs", &10_i64],
        )?;
        assert_uses_anchor_index("anchored_in_scope(single)", &single_plan);
        assert!(
            single_plan
                .iter()
                .any(|d| d.contains("memory_anchors_by_anchor")),
            "anchored_in_scope(single) expected memory_anchors_by_anchor index, got: {single_plan:?}"
        );

        let multi_plan = explain(
            &anchored_in_scope_sql(false, tagged, has_hc),
            &[&Some("proj"), &"[\"src/main.rs\",\"src/lib.rs\"]", &10_i64],
        )?;
        assert_uses_anchor_index("anchored_in_scope(multi)", &multi_plan);

        let with_anchor_single_plan = explain(
            &anchored_in_scope_with_anchor_sql(true, tagged, has_hc),
            &[&Some("proj"), &"src/main.rs", &10_i64],
        )?;
        assert_uses_anchor_index(
            "anchored_in_scope_with_anchor(single)",
            &with_anchor_single_plan,
        );
        assert!(
            !with_anchor_single_plan
                .iter()
                .any(|d| d.contains("GROUP BY")),
            "anchored_in_scope_with_anchor(single) should not use GROUP BY: {with_anchor_single_plan:?}"
        );

        let with_anchor_multi_plan = explain(
            &anchored_in_scope_with_anchor_sql(false, tagged, has_hc),
            &[&Some("proj"), &"[\"src/main.rs\",\"src/lib.rs\"]", &10_i64],
        )?;
        assert_uses_anchor_index(
            "anchored_in_scope_with_anchor(multi)",
            &with_anchor_multi_plan,
        );

        let cand_single_plan = explain(
            &anchor_candidates_sql(true, tagged, has_hc),
            &[&Some("proj"), &"err:code:E0382"],
        )?;
        assert_uses_anchor_index("anchor_candidates(single)", &cand_single_plan);

        let cand_multi_plan = explain(
            &anchor_candidates_sql(false, tagged, has_hc),
            &[&Some("proj"), &"[\"err:code:E0382\",\"err:code:E0502\"]"],
        )?;
        assert_uses_anchor_index("anchor_candidates(multi)", &cand_multi_plan);

        let assert_uses_anchor_union_index = |label: &str, plan: &[String]| {
            assert!(
                !plan
                    .iter()
                    .any(|d| d.contains("SCAN memory_anchors") || d.contains("SCAN a USING")),
                "{label}: unexpected full scan of memory_anchors: {plan:?}"
            );
            assert!(
                !plan.first().is_some_and(|d| d.contains("source_status"))
                    && !plan.iter().any(|d| d.contains("source_status (status=?)")),
                "{label}: unexpected source_status outer scan: {plan:?}"
            );
            assert!(
                plan.iter()
                    .any(|d| d.contains("SEARCH a USING COVERING INDEX memory_anchors_by_anchor (")),
                "{label}: expected exact index seek on memory_anchors_by_anchor, got: {plan:?}"
            );
            assert!(
                plan.iter()
                    .any(|d| d.contains("memory_anchors_by_anchor_nocase")),
                "{label}: expected range index seek on memory_anchors_by_anchor_nocase, got: {plan:?}"
            );
        };

        let under_count_plan = explain(
            &anchored_under_count_sql(&scope_where, None),
            &[&Some("proj"), &"src", &"src/", &"src0"],
        )?;
        assert_uses_anchor_union_index("anchored_under(count)", &under_count_plan);

        let under_rows_plan = explain(
            &anchored_under_rows_sql(&scope_where, None, 5),
            &[&Some("proj"), &"src", &"src/", &"src0", &10_i64],
        )?;
        assert_uses_anchor_union_index("anchored_under(rows)", &under_rows_plan);

        // Warm prepared statements before counting per-call Rust heap allocations.
        let single_arg = vec!["src/main.rs".to_string()];
        let warm_scope = anchored_in_scope(&c, &single_arg, Some("proj"), 10)?;
        assert_eq!(warm_scope.len(), 3);
        let (warm_n, warm_under) = anchored_under(&c, "src", Some("proj"), 10)?;
        assert_eq!(warm_n, 9);
        assert_eq!(warm_under.len(), 9);

        let (hits, scope_allocs) = crate::test_alloc::count_allocs(|| {
            anchored_in_scope(&c, &single_arg, Some("proj"), 10).unwrap()
        });
        assert_eq!(hits.len(), 3);

        let ((n, rows), under_allocs) = crate::test_alloc::count_allocs(|| {
            anchored_under(&c, "src", Some("proj"), 10).unwrap()
        });
        assert_eq!(n, 9);
        assert_eq!(rows.len(), 9);

        // Calibrated on 043edd09: anchored_in_scope(single)=122, anchored_under(non-root)=162.
        assert!(
            scope_allocs <= 150,
            "anchored_in_scope(single) allocs={scope_allocs} exceeded ceiling 150"
        );
        assert!(
            under_allocs <= 200,
            "anchored_under(non-root) allocs={under_allocs} exceeded ceiling 200"
        );
        Ok(())
    }

    #[test]
    fn fts_fallback_streams_and_ranks_top_limit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true)?;
        let saved = crate::write::remember(
            &mut c,
            &json!([
                {"kind": "fix", "scope": "proj", "observed_at": "2026-12-01", "text": "Handled error E0425 by importing Foo."},
                {"kind": "fix", "scope": "proj", "observed_at": "2026-12-03", "text": "Handled error E0425 and E0308 with explicit type."},
                {"kind": "fix", "scope": "proj", "observed_at": "2026-12-02", "text": "Handled error E0425 in retry loop."},
                {"kind": "fix", "scope": "proj", "observed_at": "2026-12-04", "text": "Noise mentioning E0425 only loosely? No, also exact."}
            ]),
            &[],
            "cli",
        )?;
        let ids: Vec<i64> = saved["stored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_i64().unwrap())
            .collect();
        // Force the FTS fallback path by dropping indexed error anchors.
        c.execute("DELETE FROM memory_anchors WHERE anchor LIKE 'err:%'", [])?;
        let prompt =
            "rustc failed: error[E0425] cannot find value and error[E0308] mismatched types";
        let sigs = extract_error_signatures(prompt);
        let query = SignatureQuery::parse(&sigs, &[]).unwrap();

        let hits = fts_fallback(&c, &sigs, &query, Some("proj"), 2)?;
        assert_eq!(hits.len(), 2);
        // Double-signature match ranks first regardless of date.
        assert_eq!(hits[0]["id"].as_i64(), Some(ids[1]));
        // Among single-signature ties, newest date wins.
        assert_eq!(hits[1]["id"].as_i64(), Some(ids[3]));
        assert!(fts_fallback(&c, &sigs, &query, Some("proj"), 0)?.is_empty());
        Ok(())
    }
}

#[cfg(test)]
mod bench;
