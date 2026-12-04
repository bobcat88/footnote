//! Save-time `possible_supersedes` hints and small date helpers.

use super::{
    Connection, Context, HashMap, HashSet, MAX_HINT_EXCERPT_CHARS, MAX_SUPERSESSION_HINTS,
    MEMORY_SCOPE, OptionalExtension, PUBLIC_MEMORY, Result, Value, bail, json, normalize_scope,
    params, semantic,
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
pub(crate) fn date(s: &str) -> Result<()> {
    let b = s.as_bytes();
    if b.len() != 10
        || b[4] != b'-'
        || b[7] != b'-'
        || !s
            .chars()
            .enumerate()
            .all(|(i, ch)| i == 4 || i == 7 || ch.is_ascii_digit())
    {
        bail!("`observed_at` must be a date YYYY-MM-DD");
    }
    Ok(())
}
/// Source id of a live memory, from the chunk id that search returned.
pub(crate) fn memory_source(c: &Connection, chunk: i64, agent: bool) -> Result<(i64, bool)> {
    c.query_row(
        &format!("SELECT m.source_id, NOT ({PUBLIC_MEMORY}) FROM chunks c JOIN memories m ON m.source_id=c.source_id
                  WHERE c.id=?1 AND (NOT ?2 OR {PUBLIC_MEMORY})"),
        params![chunk, agent],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?
    .with_context(|| format!("no agent memory with id {chunk}"))
}
pub(crate) fn retire(c: &Connection, source: i64, status: &str) -> Result<()> {
    c.prepare_cached("UPDATE sources SET status=?2,revision=revision+1 WHERE id=?1")?
        .execute(params![source, status])?;
    c.prepare_cached(
        "DELETE FROM search_fts WHERE rowid IN (SELECT id FROM chunks WHERE source_id=?1)",
    )?
    .execute([source])?;
    Ok(())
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
    let scope_clause = if scope == "global" {
        format!("({MEMORY_SCOPE}='global' OR {MEMORY_SCOPE}='user')")
    } else {
        format!("{MEMORY_SCOPE}=?1")
    };
    let sql = format!(
        "SELECT c.id
         FROM memories m
         JOIN sources s ON s.id=m.source_id
         JOIN chunks c ON c.source_id=s.id
         WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND {scope_clause}"
    );
    let mut stmt = c.prepare(&sql)?;
    let mut out = HashSet::new();
    let mut rows = if scope == "global" {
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

fn candidate_details(
    c: &Connection,
    scope: &str,
    ids: &HashSet<i64>,
) -> Result<HashMap<i64, (String, String)>> {
    let scope_clause = if scope == "global" {
        format!("({MEMORY_SCOPE}='global' OR {MEMORY_SCOPE}='user')")
    } else {
        format!("{MEMORY_SCOPE}=?1")
    };
    let mut out = HashMap::new();
    let ids: Vec<i64> = ids.iter().copied().collect();
    for batch in ids.chunks(900) {
        let placeholders = (1..=batch.len())
            .map(|n| format!("?{}", n + usize::from(scope != "global")))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT c.id,m.observed_at,c.text FROM memories m
             JOIN sources s ON s.id=m.source_id JOIN chunks c ON c.source_id=s.id
             WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND {scope_clause}
               AND c.id IN ({placeholders})"
        );
        let mut stmt = c.prepare_cached(&sql)?;
        let mut values = Vec::with_capacity(batch.len() + usize::from(scope != "global"));
        if scope != "global" {
            values.push(rusqlite::types::Value::Text(scope.to_owned()));
        }
        values.extend(batch.iter().copied().map(rusqlite::types::Value::Integer));
        let rows = stmt.query_map(rusqlite::params_from_iter(values), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, observed, text) = row?;
            out.insert(id, (observed, text));
        }
    }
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
    let scope = normalize_scope(scope);
    if scope.is_empty()
        || scope == "personal"
        || target_ids.is_empty()
        || model_identities.is_empty()
    {
        return Ok(HashMap::new());
    }
    let mut excluded = exclude_ids.clone();
    excluded.extend(target_ids.iter().copied());
    let candidates = same_scope_candidates(c, &scope, &excluded)?;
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

pub(crate) fn format_days(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

pub(crate) fn current_utc_date() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format_days((secs / 86_400) as i64)
}

pub(crate) fn has_ascii_word(lower: &str, word: &str) -> bool {
    let bytes = lower.as_bytes();
    let w = word.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut from = 0;
    while let Some(pos) = lower[from..].find(word) {
        let start = from + pos;
        let end = start + w.len();
        let left_ok = start == 0 || !is_word(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_word(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        from = start + 1;
    }
    false
}
