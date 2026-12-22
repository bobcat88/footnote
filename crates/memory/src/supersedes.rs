//! Save-time `possible_supersedes` hints and small date helpers.

use super::{
    Connection, HashMap, HashSet, MAX_HINT_EXCERPT_CHARS, MAX_SUPERSESSION_HINTS, MEMORY_SCOPE,
    PUBLIC_MEMORY, Result, ScopeFilter, Value, bail, hydrate_chunked, json, normalize_scope,
    semantic,
};

pub(crate) fn field<'a>(m: &'a Value, k: &str, max: usize) -> Result<Option<&'a str>> {
    match &m[k] {
        Value::Null => Ok(None),
        // Only the memory text may span lines.
        Value::String(s)
            if !s.trim().is_empty()
                && s.chars().count() <= max
                && (k == "text"
                    || (if k == "scope" { s.trim() } else { s })
                        .chars()
                        .all(|ch| !ch.is_control())) =>
        {
            Ok(Some(s))
        }
        _ => bail!("`{k}` must be a non-empty string of at most {max} characters"),
    }
}

fn hint_excerpt(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(MAX_HINT_EXCERPT_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn round_similarity(cos: f64) -> f64 {
    (cos.clamp(-1.0, 1.0) * 1000.0).round() / 1000.0
}

/// A hint carries an excerpt, so a handoff, which may belong to another thread, is never one.
fn same_scope_candidates_sql(is_global: bool, tagged: bool, has_handoff_context: bool) -> String {
    let where_clause = if is_global {
        format!(
            "s.status='indexed' AND {PUBLIC_MEMORY} AND {MEMORY_SCOPE} IN ('global','user'){}",
            crate::scope::recall_guard_with_handoff(tagged, has_handoff_context)
        )
    } else {
        crate::scope::recall_where_with_handoff(
            ScopeFilter::Exact("?1"),
            tagged,
            has_handoff_context,
        )
    };
    format!(
        "SELECT c.id
         FROM memories m
         CROSS JOIN sources s ON s.id=m.source_id
         CROSS JOIN chunks c ON c.source_id=s.id
         WHERE {where_clause}"
    )
}

/// Active public memories in one exact scope (`global` matches only `global`/`user`;
/// a project matches only that exact project; `personal` is always refused).
fn same_scope_candidates(
    c: &Connection,
    scope: &str,
    exclude_ids: &HashSet<i64>,
) -> Result<HashSet<i64>> {
    let scope = normalize_scope(scope);
    if scope.is_empty() || scope == "personal" {
        return Ok(HashSet::new());
    }
    let is_global = scope == "global";
    let mut stmt = c.prepare_cached(&same_scope_candidates_sql(
        is_global,
        crate::has_tags(c)?,
        crate::has_handoff_context(c)?,
    ))?;
    let mut out = HashSet::new();
    let mut rows = if is_global {
        stmt.query([])?
    } else {
        stmt.query([scope.as_str()])?
    };
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        if exclude_ids.contains(&id) {
            continue;
        }
        out.insert(id);
    }
    Ok(out)
}

fn candidate_details_sql(ph: &str) -> String {
    crate::metadata::live_chunks_by_ids_sql(
        "c.id,m.observed_at,c.text",
        ph,
        ScopeFilter::ExactWithLegacyUser("?1"),
        "",
    )
}

fn candidate_details(
    c: &Connection,
    scope: &str,
    ids: &HashSet<i64>,
) -> Result<HashMap<i64, (String, String)>> {
    let mut out = HashMap::new();
    let ids: Vec<i64> = ids.iter().copied().collect();
    hydrate_chunked(c, &[&scope], &ids, candidate_details_sql, |r| {
        out.insert(r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?));
        Ok(())
    })?;
    Ok(out)
}

/// Find active same-scope memories whose stored embeddings exceed `min_cosine` against `target_ids`.
/// Never crosses project/global boundaries and never inspects or returns `personal` records (#82).
pub fn possible_supersedes(
    c: &Connection,
    scope: &str,
    target_ids: &[i64],
    exclude_ids: &HashSet<i64>,
    model_identities: &[String],
    min_cosine: f64,
) -> Result<HashMap<i64, Vec<Value>>> {
    possible_supersedes_inner(
        c,
        scope,
        target_ids,
        exclude_ids,
        true,
        model_identities,
        min_cosine,
    )
}

/// Like [`possible_supersedes`], with `exclude_targets_from_each_other` controlling whether
/// `target_ids` are added to the shared exclusion set (`true` for a single save batch; `false`
/// for independent chunks drained together that should still be able to hint against each other
/// while `similar_chunks` skips each target's own self-match).
pub(crate) fn possible_supersedes_inner(
    c: &Connection,
    scope: &str,
    target_ids: &[i64],
    exclude_ids: &HashSet<i64>,
    exclude_targets_from_each_other: bool,
    model_identities: &[String],
    min_cosine: f64,
) -> Result<HashMap<i64, Vec<Value>>> {
    let scope = normalize_scope(scope);
    if scope.is_empty()
        || scope == "personal"
        || target_ids.is_empty()
        || model_identities.is_empty()
    {
        return Ok(HashMap::new());
    }
    let candidates = if exclude_targets_from_each_other {
        let mut excluded = exclude_ids.clone();
        excluded.extend(target_ids.iter().copied());
        same_scope_candidates(c, &scope, &excluded)?
    } else {
        same_scope_candidates(c, &scope, exclude_ids)?
    };
    if candidates.is_empty() {
        return Ok(HashMap::new());
    }
    let matches = semantic::similar_chunks(
        c,
        model_identities,
        target_ids,
        &candidates,
        min_cosine,
        MAX_SUPERSESSION_HINTS,
    )?;
    let matched_ids: HashSet<i64> = matches.values().flatten().map(|(id, _)| *id).collect();
    let details = candidate_details(c, &scope, &matched_ids)?;
    let mut out = HashMap::new();
    for (tid, hits) in matches {
        let items: Vec<Value> = hits
            .into_iter()
            .filter_map(|(cid, cos)| {
                let (observed_at, text) = details.get(&cid)?;
                Some(json!({
                    "id": cid,
                    "excerpt": hint_excerpt(text),
                    "observed_at": observed_at,
                    "similarity": round_similarity(cos),
                }))
            })
            .collect();
        if !items.is_empty() {
            out.insert(tid, items);
        }
    }
    Ok(out)
}

pub(crate) fn attach_possible_supersedes(
    c: &Connection,
    stored: &mut [Value],
    active_saved: &[(usize, i64, String)],
    exclude_ids: &HashSet<i64>,
    model_identities: &[String],
    min_cosine: f64,
) -> Result<()> {
    let mut by_scope: std::collections::BTreeMap<&str, Vec<(usize, i64)>> =
        std::collections::BTreeMap::new();
    for (idx, chunk_id, scope) in active_saved {
        if scope != "personal" {
            by_scope
                .entry(scope.as_str())
                .or_default()
                .push((*idx, *chunk_id));
        }
    }
    for (scope, entries) in by_scope {
        let targets: Vec<i64> = entries.iter().map(|(_, id)| *id).collect();
        let hints = possible_supersedes(
            c,
            scope,
            &targets,
            exclude_ids,
            model_identities,
            min_cosine,
        )?;
        for (row_idx, chunk_id) in entries {
            if let Some(items) = hints.get(&chunk_id)
                && !items.is_empty()
            {
                stored[row_idx]["possible_supersedes"] = Value::Array(items.clone());
            }
        }
    }
    Ok(())
}

/// An identifier byte: ASCII letter, digit or `_`. The word-boundary test shared by every scanner.
pub(crate) fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Whether `word` occurs in `text` bounded on both sides by non-identifier bytes (or the text edge).
/// The one word-boundary scan for sweep, text extraction and the sensitive-content detector; an empty
/// `word` never matches. Pass lowercased text for a case-insensitive match.
pub(crate) fn has_ascii_word(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(pos) = text[from..].find(word) {
        let start = from + pos;
        let end = start + word.len();
        let left_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_word_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        // Resume one character on, so overlapping candidates are still seen.
        from = start + word.chars().next().map_or(1, char::len_utf8);
    }
    false
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn explain(c: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Vec<String> {
        let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map(params, |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn supersedes_queries_pin_outer_tables() {
        let dir = tempfile::tempdir().unwrap();
        let c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        // The handoff guard (with the tag table) must not change the driving index,
        // and neither project nor global scope should fall back to MULTI-INDEX OR.
        for tagged in [false, true] {
            if tagged {
                c.execute_batch(crate::TAGS).unwrap();
            }
            let has_hc = crate::has_handoff_context(&c).unwrap();
            let d1_proj = explain(
                &c,
                &same_scope_candidates_sql(false, tagged, has_hc),
                &[&"proj"],
            );
            assert!(
                d1_proj
                    .first()
                    .is_some_and(|d| d.contains("memory_scope_norm"))
                    && !d1_proj.iter().any(|d| d.contains("MULTI-INDEX OR")),
                "project same_scope_candidates should drive from memory_scope_norm without MULTI-INDEX OR, got: {d1_proj:?}"
            );
            let d1_global = explain(&c, &same_scope_candidates_sql(true, tagged, has_hc), &[]);
            assert!(
                d1_global
                    .first()
                    .is_some_and(|d| d.contains("memory_scope_norm"))
                    && !d1_global.iter().any(|d| d.contains("MULTI-INDEX OR")),
                "global same_scope_candidates should drive from memory_scope_norm without MULTI-INDEX OR, got: {d1_global:?}"
            );
        }

        let cand_sql = candidate_details_sql("SELECT value FROM json_each(?2)");
        let d2 = explain(&c, &cand_sql, &[&"proj", &"[1,2]"]);
        assert!(
            d2.first()
                .is_some_and(|d| d.contains("SEARCH c USING INTEGER PRIMARY KEY")),
            "candidate_details should drive from chunks c PK, got: {d2:?}"
        );
    }

    #[test]
    fn same_scope_candidates_excludes_keyed_handoff_context() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("sup932.db"), true).unwrap();
        let saved = crate::remember_in_context(
            &mut c,
            &serde_json::json!([{
                "kind": "session",
                "scope": "proj",
                "observed_at": "2026-12-22",
                "text": "Private handoff candidate for supersede exclusion test.",
                "tags": ["handoff"],
            }]),
            &[],
            "cli",
            Some("proj"),
            Some("wt-sup"),
        )
        .unwrap();
        let keyed_id = saved["stored"][0]["id"].as_i64().unwrap();
        let src_id: i64 = c
            .query_row(
                "SELECT source_id FROM chunks WHERE id=?1",
                [keyed_id],
                |r| r.get(0),
            )
            .unwrap();
        c.execute(
            "DELETE FROM memory_tags WHERE source_id=?1 AND tag='handoff'",
            [src_id],
        )
        .unwrap();
        c.execute(
            "UPDATE memories SET kind='fact' WHERE source_id=?1",
            [src_id],
        )
        .unwrap();

        assert!(
            !same_scope_candidates(&c, "proj", &HashSet::new())
                .unwrap()
                .contains(&keyed_id)
        );
        // Legacy DB without `memory_handoff_context` still works.
        c.execute_batch("DROP TABLE memory_handoff_context;")
            .unwrap();
        assert!(
            same_scope_candidates(&c, "proj", &HashSet::new())
                .unwrap()
                .contains(&keyed_id)
        );
    }
}
