//! Tags, origins and anchors loaded in batches, and tag-driven recall candidates.

use super::{
    Connection, Context, HashMap, MAX_TAGS, MEMORY_SCOPE, Result, ScopeFilter, TAGS, ToSql, Value,
    agent_memory_source, bail, json, live_where, memory_source, normalize_padded, normalize_scope,
    params,
};

/// A tag is one short lowercase word or hyphenated phrase: `rust`, `windows`, `bugfix`, `daemon`, `resolved`.
pub(crate) fn tag(t: &str) -> Result<&str> {
    let ok = (1..=32).contains(&t.len())
        && t.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && t.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !ok {
        bail!("tag {t:?}: 1 to 32 characters, lowercase letters, digits and hyphens");
    }
    Ok(t)
}

pub(crate) fn tag_list(v: &Value) -> Result<Vec<&str>> {
    let Some(a) = v.as_array() else {
        return if v.is_null() {
            Ok(vec![])
        } else {
            bail!("`tags` must be an array of strings")
        };
    };
    let mut out: Vec<&str> = a
        .iter()
        .map(|t| {
            t.as_str()
                .context("`tags` must be an array of strings")
                .and_then(tag)
        })
        .collect::<Result<_>>()?;
    out.sort_unstable();
    out.dedup();
    if out.len() > MAX_TAGS {
        bail!("at most {MAX_TAGS} tags per memory");
    }
    Ok(out)
}

pub(crate) fn has_table(c: &Connection, name: &str) -> Result<bool> {
    let mut s = c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
    )?;
    Ok(s.query_row([name], |r| r.get(0))?)
}

pub(crate) fn has_tags(c: &Connection) -> Result<bool> {
    has_table(c, "memory_tags")
}

pub(crate) fn has_anchors(c: &Connection) -> Result<bool> {
    has_table(c, "memory_anchors")
}

pub(crate) fn has_handoff_context(c: &Connection) -> Result<bool> {
    has_table(c, "memory_handoff_context")
}

fn has_origins(c: &Connection) -> Result<bool> {
    has_table(c, "memory_origin")
}

fn has_tags_and_origins(c: &Connection) -> Result<(bool, bool)> {
    let mut s = c.prepare_cached(
        "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('memory_tags','memory_origin')",
    )?;
    let (mut tags, mut origins) = (false, false);
    for name in s.query_map([], |r| r.get::<_, String>(0))? {
        match name?.as_str() {
            "memory_tags" => tags = true,
            "memory_origin" => origins = true,
            _ => {}
        }
    }
    Ok((tags, origins))
}

/// Who wrote each memory (#207): `mcp` (an agent through the MCP tools) or `cli` (a person at the command line). Kept in its
/// own table, created on first write, so older databases need no migration and simply show no origin.
pub(crate) const ORIGINS: &str = "CREATE TABLE IF NOT EXISTS memory_origin(source_id INTEGER PRIMARY KEY REFERENCES sources(id),origin TEXT NOT NULL)";

pub(crate) trait JsonKey {
    fn write_json(&self, out: &mut String) -> Result<()>;
}

impl JsonKey for i64 {
    fn write_json(&self, out: &mut String) -> Result<()> {
        use std::fmt::Write;
        write!(out, "{self}")?;
        Ok(())
    }
}

impl JsonKey for String {
    fn write_json(&self, out: &mut String) -> Result<()> {
        out.push_str(&serde_json::to_string(self)?);
        Ok(())
    }
}

/// Run the query `sql(subquery)` once for all `keys` (#668, #692): `lead` binds first as `?1`, `?2`, ..., `keys`
/// binds as a JSON array at the next parameter via `json_each(?N)` (keeping a single cached statement regardless of
/// batch length), and `each` reads every row.
pub(crate) fn hydrate_chunked<K: JsonKey>(
    c: &Connection,
    lead: &[&dyn ToSql],
    keys: &[K],
    sql: impl Fn(&str) -> String,
    mut each: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<()>,
) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut json_keys = String::with_capacity(keys.len() * 6 + 2);
    json_keys.push('[');
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            json_keys.push(',');
        }
        k.write_json(&mut json_keys)?;
    }
    json_keys.push(']');
    let placeholder = format!("SELECT value FROM json_each(?{})", lead.len() + 1);
    let mut s = c.prepare_cached(&sql(&placeholder))?;
    let params: Vec<&dyn ToSql> = lead
        .iter()
        .copied()
        .chain(std::iter::once(&json_keys as &dyn ToSql))
        .collect();
    let mut rows = s.query(params.as_slice())?;
    while let Some(r) = rows.next()? {
        each(r)?;
    }
    Ok(())
}

/// Batch-load `(chunk id, value)` rows of a per-memory side table for `ids`, in the order `sql` gives.
fn side_values_for_ids(
    c: &Connection,
    ids: &[i64],
    sql: impl Fn(&str) -> String,
    mut add: impl FnMut(i64, String),
) -> Result<()> {
    hydrate_chunked(c, &[], ids, sql, |r| {
        add(r.get(0)?, r.get(1)?);
        Ok(())
    })
}

/// Batch-load tags for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn tags_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
    if ids.is_empty() || !has_tags(c)? {
        return Ok(HashMap::new());
    }
    tags_for_ids_unchecked(c, ids)
}

fn tags_for_ids_unchecked(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    side_values_for_ids(
        c,
        ids,
        |ph| {
            format!(
                "SELECT c.id, t.tag FROM memory_tags t JOIN chunks c ON c.source_id=t.source_id WHERE c.id IN ({ph}) ORDER BY c.id, t.tag"
            )
        },
        |id, tag| out.entry(id).or_default().push(tag),
    )?;
    Ok(out)
}

/// Batch-load code anchors for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn anchors_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    if ids.is_empty() || !has_anchors(c)? {
        return Ok(out);
    }
    side_values_for_ids(
        c,
        ids,
        |ph| {
            format!(
                "SELECT c.id, a.anchor FROM memory_anchors a JOIN chunks c ON c.source_id=a.source_id WHERE c.id IN ({ph}) ORDER BY c.id, a.anchor"
            )
        },
        |id, anchor| out.entry(id).or_default().push(anchor),
    )?;
    Ok(out)
}

/// Batch-load origins for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn origins_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, String>> {
    if ids.is_empty() || !has_origins(c)? {
        return Ok(HashMap::new());
    }
    origins_for_ids_unchecked(c, ids)
}

fn origins_for_ids_unchecked(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let mut out: HashMap<i64, String> = HashMap::new();
    side_values_for_ids(
        c,
        ids,
        |ph| {
            format!(
                "SELECT c.id, o.origin FROM memory_origin o JOIN chunks c ON c.source_id=o.source_id WHERE c.id IN ({ph})"
            )
        },
        |id, origin| {
            out.insert(id, origin);
        },
    )?;
    Ok(out)
}

/// Tags and origins of a set of memories, loaded in batches, and the memory JSON results share.
pub struct Hydrated {
    pub tags: HashMap<i64, Vec<String>>,
    pub origins: HashMap<i64, String>,
}

impl Hydrated {
    pub fn load(c: &Connection, ids: &[i64]) -> Result<Self> {
        if ids.is_empty() {
            return Ok(Self {
                tags: HashMap::new(),
                origins: HashMap::new(),
            });
        }
        let (has_t, has_o) = has_tags_and_origins(c)?;
        Ok(Self {
            tags: if has_t {
                tags_for_ids_unchecked(c, ids)?
            } else {
                HashMap::new()
            },
            origins: if has_o {
                origins_for_ids_unchecked(c, ids)?
            } else {
                HashMap::new()
            },
        })
    }

    pub fn tags(&self, id: i64) -> Vec<String> {
        self.tags.get(&id).cloned().unwrap_or_default()
    }

    /// `{id, kind, scope, observed_at, tags, origin, text}`; callers add their own fields after these.
    pub fn entry(&self, id: i64, kind: &str, scope: &str, observed_at: &str, text: Value) -> Value {
        json!({
            "id": id,
            "kind": kind,
            "scope": scope,
            "observed_at": observed_at,
            "tags": self.tags(id),
            "origin": self.origins.get(&id).cloned(),
            "text": text,
        })
    }

    /// Add `tags` and `origin` to a row that already holds its `id`.
    pub fn attach(&self, row: &mut Value) {
        let id = row["id"].as_i64().unwrap_or(0);
        row["tags"] = json!(self.tags(id));
        row["origin"] = json!(self.origins.get(&id).cloned());
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MemoryMeta {
    pub(crate) kind: String,
    pub(crate) scope: String,
    pub(crate) observed_at: String,
    pub(crate) session: Option<String>,
    pub(crate) supersedes: Option<i64>,
}

/// Build a `CROSS JOIN`-pinned live-chunk hydration query keyed on `chunks c` primary key.
/// Keeping `chunks c` as the outer table prevents SQLite from choosing `source_status` as the outer loop.
pub(crate) fn live_chunks_by_ids_sql(
    select: &str,
    ph: &str,
    filter: ScopeFilter<'_>,
    tail: &str,
) -> String {
    format!(
        "SELECT {select}
         FROM chunks c
         CROSS JOIN sources s ON s.id=c.source_id
         CROSS JOIN memories m ON m.source_id=s.id
         WHERE c.id IN ({ph}) AND {}{tail}",
        live_where(filter)
    )
}

fn metadata_for_ids_sql(ph: &str) -> String {
    live_chunks_by_ids_sql(
        &format!("c.id, m.kind, {MEMORY_SCOPE}, m.observed_at, m.session, m.supersedes"),
        ph,
        ScopeFilter::Any,
        "",
    )
}

/// Batch-load active public memories for `ids` with `tags` and `origin` attached via [`Hydrated`],
/// ordered newest first (`observed_at DESC, id DESC`).
pub fn active_public_memories(c: &Connection, ids: &[i64]) -> Result<Vec<Value>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut raw: Vec<(i64, String, String, String, String)> = Vec::new();
    hydrate_chunked(
        c,
        &[],
        ids,
        |ph| {
            live_chunks_by_ids_sql(
                &format!("c.id, m.kind, {MEMORY_SCOPE}, m.observed_at, c.text"),
                ph,
                ScopeFilter::Any,
                "",
            )
        },
        |r| {
            raw.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?));
            Ok(())
        },
    )?;
    raw.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| b.0.cmp(&a.0)));
    raw.dedup_by_key(|r| r.0);
    let found_ids: Vec<i64> = raw.iter().map(|r| r.0).collect();
    let hydrated = Hydrated::load(c, &found_ids)?;
    Ok(raw
        .into_iter()
        .map(|(id, kind, scope, observed_at, text)| {
            hydrated.entry(id, &kind, &scope, &observed_at, json!(text))
        })
        .collect())
}

/// Batch-load active public memory metadata for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn metadata_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, MemoryMeta>> {
    let mut out: HashMap<i64, MemoryMeta> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    hydrate_chunked(c, &[], ids, metadata_for_ids_sql, |r| {
        out.insert(
            r.get(0)?,
            MemoryMeta {
                kind: r.get(1)?,
                scope: r.get(2)?,
                observed_at: r.get(3)?,
                session: r.get(4)?,
                supersedes: r.get(5)?,
            },
        );
        Ok(())
    })?;
    Ok(out)
}

/// Tags of the memory behind a chunk id (empty when the database has none).
pub(crate) fn tags_of(c: &Connection, chunk: i64) -> Result<Vec<String>> {
    if !has_tags(c)? {
        return Ok(vec![]);
    }
    let mut s = c.prepare_cached(
        "SELECT t.tag FROM memory_tags t JOIN chunks c ON c.source_id=t.source_id WHERE c.id=?1 ORDER BY t.tag",
    )?;
    Ok(s.query_map([chunk], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) const META_TAGS: &[&str] =
    &["locked", "binding", "project-context", "handoff", "guarded"];
pub(crate) const META_TAGS_SQL: &str = "'locked','binding','project-context','handoff','guarded'";

pub(crate) fn is_meta_tag(t: &str) -> bool {
    META_TAGS.contains(&t)
}

/// Tag engine: the existing tags that appear as whole words in a prompt (`t3-code` matches "T3 Code"). No tag word, no filter.
/// shortcut: exact English words only (a French prompt saying "démon" does not name `daemon`); add per-tag synonyms if the
/// review shows French prompts lose the filter's benefit.
pub fn prompt_tags(c: &Connection, prompt: &str) -> Result<Vec<String>> {
    if !has_tags(c)? {
        return Ok(vec![]);
    }
    let padded = normalize_padded(prompt, true);
    let mut s = c.prepare_cached(&format!(
        "SELECT DISTINCT t.tag FROM memory_tags t JOIN memories m ON m.source_id=t.source_id
         JOIN sources s ON s.id=m.source_id WHERE {}
         AND t.tag NOT IN ({META_TAGS_SQL}) ORDER BY t.tag",
        live_where(ScopeFilter::Any)
    ))?;
    let tags = s
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut needle = String::new();
    Ok(tags
        .into_iter()
        .filter(|t| {
            needle.clear();
            needle.push(' ');
            needle.extend(t.chars().map(|ch| if ch == '-' { ' ' } else { ch }));
            needle.push(' ');
            padded.contains(needle.as_str())
        })
        .take(MAX_TAGS)
        .collect())
}

/// What one pass over the live memories of a scope yields: the chunk ids recall may rank (see [`candidates`]) plus the
/// scope-wide facts recall scores with, so recall does not scan the same rows again (#477).
pub struct CandidatePool {
    /// Chunk ids recall may rank.
    pub ids: std::collections::HashSet<i64>,
    /// Newest `observed_at` among all live memories of the scope, whatever the tags.
    pub newest: Option<String>,
    /// Number of live memories of the scope, whatever the tags.
    pub memories: i64,
}

/// Chunk ids recall may rank, chosen before ranking: live memories of `scope` (global ones plus that project; None: every
/// scope) and, when `tags` are given, memories sharing one of them or carrying no tag at all (an untagged memory is unknown,
/// not excluded, so incomplete tagging never hides a relevant memory).
pub fn candidates(
    c: &Connection,
    scope: Option<&str>,
    tags: &[String],
) -> Result<std::collections::HashSet<i64>> {
    Ok(candidate_pool(c, scope, tags)?.ids)
}

/// [`candidates`] together with the newest date and the count of every live memory in scope, read in one pass.
pub fn candidate_pool(
    c: &Connection,
    scope: Option<&str>,
    tags: &[String],
) -> Result<CandidatePool> {
    let by_tag = if !tags.is_empty() && has_tags(c)? {
        format!(
            "(NOT EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=m.source_id AND t.tag NOT IN ({META_TAGS_SQL}))
               OR EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=m.source_id AND t.tag IN (SELECT value FROM json_each(?2))))"
        )
    } else {
        "?2 IS NOT NULL".to_string()
    };
    // Same rows as `GlobalOrOptional`, but SQLite only searches `memory_scope_norm` when no `?1 IS NULL` branch
    // sits beside the scope terms (#475). With `source_status` on `sources(status)`, `CROSS JOIN` keeps
    // `memories` outer when a scope is given so SQLite drives from `memory_scope_norm` instead of scanning
    // every indexed source across all projects.
    let (filter, join) = if scope.is_some() {
        (ScopeFilter::GlobalOr("?1"), "CROSS JOIN")
    } else {
        (ScopeFilter::Any, "JOIN")
    };
    // One row per chunk (a memory without chunks gives one row with a NULL id); `first` marks one row per memory so the
    // memories are counted once, `keep` the rows the tag filter lets through.
    let mut s = c.prepare_cached(&format!(
        "SELECT c.id, m.observed_at,
                c.id IS NULL OR NOT EXISTS(SELECT 1 FROM chunks c2 WHERE c2.source_id=m.source_id AND c2.id<c.id),
                {by_tag}
         FROM memories m {join} sources s ON s.id=m.source_id LEFT JOIN chunks c ON c.source_id=s.id WHERE {}",
        live_where(filter)
    ))?;
    let tags_param = if tags.is_empty() {
        String::new()
    } else {
        serde_json::to_string(tags)?
    };
    let mut rows = s.query(params![scope.map(normalize_scope), tags_param])?;
    let mut pool = CandidatePool {
        ids: Default::default(),
        newest: None,
        memories: 0,
    };
    while let Some(r) = rows.next()? {
        let observed = r.get_ref(1)?.as_str()?;
        if pool.newest.as_deref().is_none_or(|n| observed > n) {
            pool.newest = Some(observed.to_string());
        }
        if r.get::<_, bool>(2)? {
            pool.memories += 1;
        }
        if r.get::<_, bool>(3)?
            && let Some(id) = r.get::<_, Option<i64>>(0)?
        {
            pool.ids.insert(id);
        }
    }
    Ok(pool)
}

/// Add and remove tags on one memory (ids are those recall and `memory-list` show). Tags can change as a memory turns out to
/// apply more widely (a fix later confirmed on Linux gains `linux`).
pub fn retag(
    c: &mut Connection,
    id: i64,
    add: &[String],
    remove: &[String],
    agent: bool,
) -> Result<Value> {
    retag_inner(c, id, add, remove, agent, None)
}

/// `retag` for an agent session: only a live (`indexed`), public memory that is global or belongs to `project` (#690),
/// and never modifying any tag in [`META_TAGS`].
pub fn retag_for_agent(
    c: &mut Connection,
    id: i64,
    add: &[String],
    remove: &[String],
    project: Option<&str>,
) -> Result<Value> {
    retag_inner(c, id, add, remove, true, project)
}

fn retag_inner(
    c: &mut Connection,
    id: i64,
    add: &[String],
    remove: &[String],
    agent: bool,
    project: Option<&str>,
) -> Result<Value> {
    for t in add.iter().chain(remove) {
        tag(t)?;
        anyhow::ensure!(
            !agent || !is_meta_tag(t),
            "set the {t} tag with footnote memory-tag"
        );
    }
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let source = if agent {
        agent_memory_source(&tx, id, project)?
    } else {
        memory_source(&tx, id, false)?.0
    };
    tx.execute_batch(TAGS)?;
    for t in remove {
        tx.execute(
            "DELETE FROM memory_tags WHERE source_id=?1 AND tag=?2",
            params![source, t],
        )?;
    }
    for t in add {
        tx.execute(
            "INSERT OR IGNORE INTO memory_tags VALUES(?1,?2)",
            params![source, t],
        )?;
    }
    if add.iter().any(|t| t == "guarded") {
        crate::recurrence::sync_guarded_marker(&tx, source, true)?;
    } else if remove.iter().any(|t| t == "guarded") {
        crate::recurrence::sync_guarded_marker(&tx, source, false)?;
    }
    let n: i64 = tx.query_row(
        "SELECT count(*) FROM memory_tags WHERE source_id=?1",
        [source],
        |r| r.get(0),
    )?;
    if n > MAX_TAGS as i64 {
        bail!("at most {MAX_TAGS} tags per memory (this change would leave {n})");
    }
    tx.commit()?;
    Ok(json!({"id": id, "tags": tags_of(c, id)?}))
}

pub fn has_files(c: &Connection) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sources WHERE path NOT LIKE 'memory:%')",
        [],
        |r| r.get(0),
    )?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn tag_list_rejects_bad_shape_and_more_than_ten_tags() {
        let bad = json!(["Not Valid"]);
        assert!(
            tag_list(&bad)
                .unwrap_err()
                .to_string()
                .contains("lowercase")
        );
        let eleven = json!((0..11).map(|i| format!("t{i}")).collect::<Vec<_>>());
        assert!(
            tag_list(&eleven)
                .unwrap_err()
                .to_string()
                .contains("at most 10")
        );
    }

    #[test]
    fn metadata_for_ids_explain_pins_chunks_outer() {
        let dir = tempfile::tempdir().unwrap();
        let c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        let sql = format!(
            "EXPLAIN QUERY PLAN {}",
            metadata_for_ids_sql("SELECT value FROM json_each(?1)")
        );
        let mut stmt = c.prepare(&sql).unwrap();
        let details: Vec<String> = stmt
            .query_map(["[1,2]"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            details
                .first()
                .is_some_and(|d| d.contains("SEARCH c USING INTEGER PRIMARY KEY")),
            "expected chunks c as outer PK search, got: {details:?}"
        );
    }

    #[test]
    fn active_public_memories_explain_pins_chunks_outer() {
        let dir = tempfile::tempdir().unwrap();
        let c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        let sql = format!(
            "EXPLAIN QUERY PLAN {}",
            live_chunks_by_ids_sql(
                &format!("c.id, m.kind, {MEMORY_SCOPE}, m.observed_at, c.text"),
                "SELECT value FROM json_each(?1)",
                ScopeFilter::Any,
                " ORDER BY m.observed_at DESC, c.id DESC",
            )
        );
        let mut stmt = c.prepare(&sql).unwrap();
        let details: Vec<String> = stmt
            .query_map(["[1,2]"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            details
                .first()
                .is_some_and(|d| d.contains("SEARCH c USING INTEGER PRIMARY KEY"))
                && !details.iter().any(|d| d.contains("source_status")),
            "expected chunks c as outer PK search without source_status, got: {details:?}"
        );
    }

    #[test]
    fn active_public_memories_filters_personal_and_hydrates_tags_and_origin() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        let saved = crate::write::remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-01", "text": "older public", "tags": ["rust"]},
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-02", "text": "newer public", "tags": ["sql", "rust"]},
                {"kind": "fact", "scope": "personal", "observed_at": "2026-12-03", "text": "secret personal"},
            ]),
            &[],
            "mcp",
        )
        .unwrap();
        let ids: Vec<i64> = saved["stored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect();
        let mut ids_with_dups = ids.clone();
        ids_with_dups.extend_from_slice(&ids);
        let out = active_public_memories(&c, &ids_with_dups).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["text"], "newer public");
        assert_eq!(out[0]["origin"], "mcp");
        assert_eq!(out[0]["tags"], json!(["rust", "sql"]));
        assert_eq!(out[1]["text"], "older public");
        assert_eq!(out[1]["origin"], "mcp");
        assert_eq!(out[1]["tags"], json!(["rust"]));
    }
}
