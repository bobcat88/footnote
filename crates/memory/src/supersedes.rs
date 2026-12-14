//! Save-time `possible_supersedes` hints and small date helpers.

use super::{
    Connection, HashMap, HashSet, MAX_HINT_EXCERPT_CHARS, MAX_SUPERSESSION_HINTS, Result,
    ScopeFilter, Value, bail, hydrate_chunked, json, live_where, normalize_scope, semantic,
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
    let sql = format!(
        "SELECT c.id
         FROM memories m
         JOIN sources s ON s.id=m.source_id
         JOIN chunks c ON c.source_id=s.id
         WHERE {}",
        live_where(ScopeFilter::ExactWithLegacyUser("?1"))
    );
    let mut stmt = c.prepare(&sql)?;
    let mut out = HashSet::new();
    let mut rows = stmt.query([scope.as_str()])?;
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
    let mut out = HashMap::new();
    let ids: Vec<i64> = ids.iter().copied().collect();
    hydrate_chunked(
        c,
        &[&scope],
        &ids,
        |ph| {
            format!(
                "SELECT c.id,m.observed_at,c.text FROM memories m
             JOIN sources s ON s.id=m.source_id JOIN chunks c ON c.source_id=s.id
             WHERE {}
               AND c.id IN ({ph})",
                live_where(ScopeFilter::ExactWithLegacyUser("?1"))
            )
        },
        |r| {
            out.insert(r.get::<_, i64>(0)?, (r.get(1)?, r.get(2)?));
            Ok(())
        },
    )?;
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
