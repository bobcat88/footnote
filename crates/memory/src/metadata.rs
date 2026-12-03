//! Tags, origins and anchors loaded in batches, and tag-driven recall candidates.

use super::{
    Connection, Context, HashMap, MAX_TAGS, MEMORY_SCOPE, PUBLIC_MEMORY, Result, TAGS, ToSql,
    Value, bail, json, memory_source, normalize_padded, normalize_scope, params,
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

pub(crate) const HYDRATE_CHUNK: usize = 200;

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

fn has_origins(c: &Connection) -> Result<bool> {
    has_table(c, "memory_origin")
}

pub(crate) fn in_placeholders(start: usize, count: usize) -> String {
    (start..start + count)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Who wrote each memory (#207): `mcp` (an agent through the MCP tools) or `cli` (a person at the command line). Kept in its
/// own table, created on first write, so older databases need no migration and simply show no origin.
pub(crate) const ORIGINS: &str = "CREATE TABLE IF NOT EXISTS memory_origin(source_id INTEGER PRIMARY KEY REFERENCES sources(id),origin TEXT NOT NULL)";

/// Batch-load tags for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn tags_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    if ids.is_empty() || !has_tags(c)? {
        return Ok(out);
    }
    for chunk in ids.chunks(HYDRATE_CHUNK) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT c.id, t.tag FROM memory_tags t JOIN chunks c ON c.source_id=t.source_id WHERE c.id IN ({ph}) ORDER BY c.id, t.tag"
        );
        let mut s = c.prepare_cached(&sql)?;
        let params: Vec<&dyn ToSql> = chunk.iter().map(|id| id as &dyn ToSql).collect();
        let rows = s.query_map(params.as_slice(), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, tag) = row?;
            out.entry(id).or_default().push(tag);
        }
    }
    Ok(out)
}

/// Batch-load code anchors for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn anchors_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    if ids.is_empty() || !has_anchors(c)? {
        return Ok(out);
    }
    for chunk in ids.chunks(HYDRATE_CHUNK) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT c.id, a.anchor FROM memory_anchors a JOIN chunks c ON c.source_id=a.source_id WHERE c.id IN ({ph}) ORDER BY c.id, a.anchor"
        );
        let mut s = c.prepare_cached(&sql)?;
        let params: Vec<&dyn ToSql> = chunk.iter().map(|id| id as &dyn ToSql).collect();
        let rows = s.query_map(params.as_slice(), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, anchor) = row?;
            out.entry(id).or_default().push(anchor);
        }
    }
    Ok(out)
}

/// Batch-load origins for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn origins_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let mut out: HashMap<i64, String> = HashMap::new();
    if ids.is_empty() || !has_origins(c)? {
        return Ok(out);
    }
    for chunk in ids.chunks(HYDRATE_CHUNK) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT c.id, o.origin FROM memory_origin o JOIN chunks c ON c.source_id=o.source_id WHERE c.id IN ({ph})"
        );
        let mut s = c.prepare_cached(&sql)?;
        let params: Vec<&dyn ToSql> = chunk.iter().map(|id| id as &dyn ToSql).collect();
        let rows = s.query_map(params.as_slice(), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, origin) = row?;
            out.insert(id, origin);
        }
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub(crate) struct MemoryMeta {
    pub(crate) kind: String,
    pub(crate) scope: String,
    pub(crate) observed_at: String,
    pub(crate) session: Option<String>,
    pub(crate) supersedes: Option<i64>,
}

/// Batch-load active public memory metadata for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn metadata_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, MemoryMeta>> {
    let mut out: HashMap<i64, MemoryMeta> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    for chunk in ids.chunks(HYDRATE_CHUNK) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT c.id, m.kind, {MEMORY_SCOPE}, m.observed_at, m.session, m.supersedes
             FROM memories m
             JOIN sources s ON s.id=m.source_id
             JOIN chunks c ON c.source_id=m.source_id
             WHERE c.id IN ({ph}) AND s.status='indexed' AND {PUBLIC_MEMORY}"
        );
        let mut s = c.prepare_cached(&sql)?;
        let params: Vec<&dyn ToSql> = chunk.iter().map(|id| id as &dyn ToSql).collect();
        let rows = s.query_map(params.as_slice(), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                MemoryMeta {
                    kind: r.get(1)?,
                    scope: r.get(2)?,
                    observed_at: r.get(3)?,
                    session: r.get(4)?,
                    supersedes: r.get(5)?,
                },
            ))
        })?;
        for row in rows {
            let (id, meta) = row?;
            out.insert(id, meta);
        }
    }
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
         JOIN sources s ON s.id=m.source_id WHERE s.status='indexed' AND {PUBLIC_MEMORY}
         AND t.tag NOT IN ({META_TAGS_SQL}) ORDER BY t.tag"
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

/// Chunk ids recall may rank, chosen before ranking: live memories of `scope` (global ones plus that project; None: every
/// scope) and, when `tags` are given, memories sharing one of them or carrying no tag at all (an untagged memory is unknown,
/// not excluded, so incomplete tagging never hides a relevant memory).
pub fn candidates(
    c: &Connection,
    scope: Option<&str>,
    tags: &[String],
) -> Result<std::collections::HashSet<i64>> {
    let by_tag = if !tags.is_empty() && has_tags(c)? {
        format!(
            " AND (NOT EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=m.source_id AND t.tag NOT IN ({META_TAGS_SQL}))
               OR EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=m.source_id AND t.tag IN (SELECT value FROM json_each(?2))))"
        )
    } else {
        " AND ?2 IS NOT NULL".to_string()
    };
    let mut s = c.prepare_cached(&format!(
        "SELECT c.id FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks c ON c.source_id=s.id WHERE s.status='indexed' AND {PUBLIC_MEMORY} AND (?1 IS NULL OR {MEMORY_SCOPE}='global' OR {MEMORY_SCOPE}=?1){by_tag}"
    ))?;
    Ok(s.query_map(
        params![scope.map(normalize_scope), serde_json::to_string(tags)?],
        |r| r.get(0),
    )?
    .collect::<rusqlite::Result<_>>()?)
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
    for t in add.iter().chain(remove) {
        tag(t)?;
        anyhow::ensure!(
            !agent || t != "binding",
            "set the binding tag with footnote memory-tag"
        );
    }
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (source, _) = memory_source(&tx, id, agent)?;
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
