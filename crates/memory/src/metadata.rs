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
/// `Default` is the empty set: rows built from it carry no tags and no origin.
#[derive(Default)]
pub struct Hydrated {
    pub(crate) tags: HashMap<i64, Vec<String>>,
    pub(crate) origins: HashMap<i64, String>,
}

impl Hydrated {
    /// An origin is only shown, so a failed origin lookup keeps the tags, which rank `locked` and `binding` rules.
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
                origins_for_ids_unchecked(c, ids).unwrap_or_default()
            } else {
                HashMap::new()
            },
        })
    }

    pub(crate) fn tags(&self, id: i64) -> Vec<String> {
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
    pub(crate) fn attach(&self, row: &mut Value) {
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
        &format!("c.id, m.kind, {MEMORY_SCOPE}, m.observed_at, m.session"),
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
    let guard = crate::scope::recall_guard_with_handoff(has_tags(c)?, has_handoff_context(c)?);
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
                &guard,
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
    // A failed tag/origin lookup (e.g. SQLITE_BUSY) keeps the rows, without tags or origin.
    let hydrated = Hydrated::load(c, &found_ids).unwrap_or_default();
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
pub fn prompt_tags(c: &Connection, prompt: &str, project: Option<&str>) -> Result<Vec<String>> {
    if !has_tags(c)? {
        return Ok(vec![]);
    }
    let padded = normalize_padded(prompt, true);
    let scope = project.map(normalize_scope).unwrap_or_default();
    let mut s = c.prepare_cached(&format!(
        "SELECT DISTINCT t.tag FROM memory_tags t JOIN memories m ON m.source_id=t.source_id
         JOIN sources s ON s.id=m.source_id WHERE {}
         AND t.tag NOT IN ({META_TAGS_SQL}) ORDER BY t.tag",
        crate::scope::recall_where_with_handoff(
            ScopeFilter::GlobalOr("?1"),
            true,
            has_handoff_context(c)?
        )
    ))?;
    let tags = s
        .query_map([scope], |r| r.get::<_, String>(0))?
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
#[derive(Clone)]
pub struct CandidatePool {
    /// Chunk ids recall may rank.
    pub ids: std::collections::HashSet<i64>,
    /// Newest `observed_at` among all live memories of the scope, whatever the tags.
    pub newest: Option<String>,
    /// Number of live memories of the scope, whatever the tags.
    pub memories: i64,
}

const MAX_CANDIDATE_POOLS: usize = 64;
const MAX_CONN_CHECKS: usize = 8;

const CANDIDATE_GEN_BASE_TRIGGERS: [&str; 9] = [
    "trg_cand_gen_mem_ins",
    "trg_cand_gen_mem_upd",
    "trg_cand_gen_mem_del",
    "trg_cand_gen_src_ins",
    "trg_cand_gen_src_upd",
    "trg_cand_gen_src_del",
    "trg_cand_gen_chk_ins",
    "trg_cand_gen_chk_upd",
    "trg_cand_gen_chk_del",
];

const CANDIDATE_GEN_TAG_TRIGGERS: [&str; 3] = [
    "trg_cand_gen_tag_ins",
    "trg_cand_gen_tag_upd",
    "trg_cand_gen_tag_del",
];

const CANDIDATE_GEN_BASE: &str = "\
CREATE TABLE IF NOT EXISTS memory_candidate_generation(id INTEGER PRIMARY KEY CHECK(id=1), gen INTEGER NOT NULL DEFAULT 0, instance_id INTEGER NOT NULL DEFAULT 0);
INSERT OR IGNORE INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,0,abs(random()));
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_mem_ins AFTER INSERT ON memories BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_mem_upd AFTER UPDATE OF scope,observed_at,kind,source_id ON memories BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_mem_del AFTER DELETE ON memories BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_src_ins AFTER INSERT ON sources BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_src_upd AFTER UPDATE OF status ON sources BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_src_del AFTER DELETE ON sources BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_chk_ins AFTER INSERT ON chunks BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_chk_upd AFTER UPDATE OF source_id ON chunks BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_chk_del AFTER DELETE ON chunks BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;";

const CANDIDATE_GEN_TAGS: &str = "\
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_tag_ins AFTER INSERT ON memory_tags BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_tag_upd AFTER UPDATE OF source_id,tag ON memory_tags BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS trg_cand_gen_tag_del AFTER DELETE ON memory_tags BEGIN
    INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) ON CONFLICT(id) DO UPDATE SET gen=gen+1;
END;";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CandidateCacheKey {
    db_path: String,
    app_id: i64,
    scope: Option<String>,
    tags: Vec<String>,
}

struct CandidateCacheEntry {
    used: u64,
    instance_id: i64,
    generation: i64,
    conn_checks: Vec<(u32, i64, i64, u64)>,
    pool: std::sync::Arc<CandidatePool>,
}

#[derive(Default)]
struct CandidateCache {
    tick: u64,
    entries: HashMap<CandidateCacheKey, CandidateCacheEntry>,
}

static CANDIDATE_CACHE: std::sync::OnceLock<std::sync::Mutex<CandidateCache>> =
    std::sync::OnceLock::new();
static NEXT_CONN_TOKEN: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0x4000_0001);

fn candidate_cache() -> &'static std::sync::Mutex<CandidateCache> {
    CANDIDATE_CACHE.get_or_init(|| std::sync::Mutex::new(CandidateCache::default()))
}

fn next_conn_token() -> u32 {
    use std::sync::atomic::Ordering;
    loop {
        let cur = NEXT_CONN_TOKEN.load(Ordering::Relaxed);
        let next = if !(0x4000_0001..0x7fff_fffe).contains(&cur) {
            0x4000_0001
        } else {
            cur + 1
        };
        if NEXT_CONN_TOKEN
            .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return cur;
        }
    }
}

fn conn_state_key(c: &Connection) -> Result<(u32, i64, i64, u64)> {
    let raw: i64 = c.query_row("PRAGMA analysis_limit", [], |r| r.get(0))?;
    let token = if raw > 0 {
        raw as u32
    } else {
        let t = next_conn_token();
        c.pragma_update(None, "analysis_limit", i64::from(t))?;
        t
    };
    let data_version: i64 = c.query_row("PRAGMA data_version", [], |r| r.get(0))?;
    let schema_version: i64 = c.query_row("PRAGMA schema_version", [], |r| r.get(0))?;
    Ok((token, data_version, schema_version, c.total_changes()))
}

fn candidate_gen_status(c: &Connection) -> Result<(bool, bool, bool)> {
    let mut stmt = c.prepare_cached(
        "SELECT type, name FROM sqlite_master \
         WHERE (type='table' AND name IN ('memory_candidate_generation','memory_tags')) \
            OR (type='trigger' AND name IN (\
                'trg_cand_gen_mem_ins','trg_cand_gen_mem_upd','trg_cand_gen_mem_del',\
                'trg_cand_gen_src_ins','trg_cand_gen_src_upd','trg_cand_gen_src_del',\
                'trg_cand_gen_chk_ins','trg_cand_gen_chk_upd','trg_cand_gen_chk_del',\
                'trg_cand_gen_tag_ins','trg_cand_gen_tag_upd','trg_cand_gen_tag_del'\
            ))",
    )?;
    let mut has_gen_table = false;
    let mut has_tags_table = false;
    let mut base_count = 0usize;
    let mut tag_count = 0usize;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (typ, name) = row?;
        match (typ.as_str(), name.as_str()) {
            ("table", "memory_candidate_generation") => has_gen_table = true,
            ("table", "memory_tags") => has_tags_table = true,
            ("trigger", n) if CANDIDATE_GEN_BASE_TRIGGERS.contains(&n) => base_count += 1,
            ("trigger", n) if CANDIDATE_GEN_TAG_TRIGGERS.contains(&n) => tag_count += 1,
            _ => {}
        }
    }
    let base_ready = has_gen_table && base_count == CANDIDATE_GEN_BASE_TRIGGERS.len();
    let tags_ready = !has_tags_table || tag_count == CANDIDATE_GEN_TAG_TRIGGERS.len();
    Ok((base_ready, has_tags_table, tags_ready))
}

fn has_candidate_generation_ready(c: &Connection) -> bool {
    matches!(candidate_gen_status(c), Ok((true, _, true)))
}

/// Ensure the persisted candidate-generation table and triggers exist in `tx`.
/// Performs a read-only `sqlite_master` check first so hot writes execute zero DDL when already installed.
/// Never creates `memory_tags` when absent.
pub(crate) fn ensure_candidate_generation(tx: &Connection) -> Result<()> {
    let (base_ready, has_tags_table, tags_ready) = candidate_gen_status(tx)?;
    if !base_ready {
        tx.execute_batch(CANDIDATE_GEN_BASE)?;
    }
    if has_tags_table && !tags_ready {
        tx.execute_batch(CANDIDATE_GEN_TAGS)?;
    }
    Ok(())
}

fn read_candidate_generation(c: &Connection) -> Result<Option<(i64, i64)>> {
    use rusqlite::OptionalExtension;
    let mut stmt =
        c.prepare_cached("SELECT gen, instance_id FROM memory_candidate_generation WHERE id=1")?;
    Ok(stmt
        .query_row([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
        .optional()?)
}

fn normalize_tags_key(tags: &[String]) -> Vec<String> {
    let mut norm = tags.to_vec();
    norm.sort_unstable();
    norm.dedup();
    norm
}

/// Clear all in-process cached [`CandidatePool`] entries.
pub fn clear_candidate_cache() {
    let mut cache = candidate_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.entries.clear();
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

/// Uncached [`candidate_pool`] scan over live memories matching `scope` and `tags`.
pub fn candidate_pool_uncached(
    c: &Connection,
    scope: Option<&str>,
    tags: &[String],
) -> Result<CandidatePool> {
    let tagged = has_tags(c)?;
    let has_tag_filter = !tags.is_empty() && tagged;
    let use_explicit_placeholders = has_tag_filter && tags.len() <= MAX_TAGS;
    let first_tag_param = if scope.is_some() { 2 } else { 1 };
    let by_tag = if use_explicit_placeholders {
        let mut placeholders = String::new();
        for idx in 0..tags.len() {
            if idx > 0 {
                placeholders.push(',');
            }
            use std::fmt::Write;
            write!(&mut placeholders, "?{}", idx + first_tag_param)?;
        }
        format!(
            "(NOT EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=m.source_id AND t.tag NOT IN ({META_TAGS_SQL}))
               OR EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=m.source_id AND t.tag IN ({placeholders})))"
        )
    } else if has_tag_filter {
        format!(
            "(NOT EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=m.source_id AND t.tag NOT IN ({META_TAGS_SQL}))
               OR EXISTS(SELECT 1 FROM memory_tags t WHERE t.source_id=m.source_id AND t.tag IN (SELECT value FROM json_each(?{first_tag_param}))))"
        )
    } else {
        "1".to_string()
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
    let mut s = c.prepare_cached(&format!(
        "SELECT m.source_id, c.id, m.observed_at, {by_tag}
         FROM memories m {join} sources s ON s.id=m.source_id LEFT JOIN chunks c ON c.source_id=s.id WHERE {}",
        crate::scope::recall_where_with_handoff(filter, tagged, has_handoff_context(c)?)
    ))?;
    let norm_scope = scope.map(normalize_scope);
    let mut bind_values: Vec<&dyn ToSql> = Vec::with_capacity(1 + tags.len().max(1));
    if scope.is_some() {
        bind_values.push(&norm_scope);
    }
    let tags_json = if has_tag_filter && !use_explicit_placeholders {
        Some(serde_json::to_string(tags)?)
    } else {
        None
    };
    if use_explicit_placeholders {
        for t in tags {
            bind_values.push(t);
        }
    } else if let Some(ref j) = tags_json {
        bind_values.push(j);
    }
    let mut rows = s.query(rusqlite::params_from_iter(bind_values))?;
    let mut seen_sources = rustc_hash::FxHashSet::default();
    let mut pool = CandidatePool {
        ids: Default::default(),
        newest: None,
        memories: 0,
    };
    while let Some(r) = rows.next()? {
        let source_id: i64 = r.get(0)?;
        let observed = r.get_ref(2)?.as_str()?;
        if pool.newest.as_deref().is_none_or(|n| observed > n) {
            pool.newest = Some(observed.to_string());
        }
        if seen_sources.insert(source_id) {
            pool.memories += 1;
        }
        if r.get::<_, bool>(3)?
            && let Some(id) = r.get::<_, Option<i64>>(1)?
        {
            pool.ids.insert(id);
        }
    }
    Ok(pool)
}

/// [`candidates`] together with the newest date and the count of every live memory in scope, read in one pass
/// and reused across calls via a generation-keyed LRU cache (#738).
pub fn candidate_pool(
    c: &Connection,
    scope: Option<&str>,
    tags: &[String],
) -> Result<CandidatePool> {
    let db_path = c.path().unwrap_or_default();
    if db_path.is_empty() || !c.is_autocommit() {
        return candidate_pool_uncached(c, scope, tags);
    }
    let app_id: i64 = c.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let norm_scope = scope.map(normalize_scope);
    let norm_tags = normalize_tags_key(tags);
    let key = CandidateCacheKey {
        db_path: db_path.to_owned(),
        app_id,
        scope: norm_scope.clone(),
        tags: norm_tags.clone(),
    };
    let conn_check = conn_state_key(c)?;

    // Fast path: connection-local token/data_version/schema_version/total_changes already verified for this entry.
    {
        let mut cache = candidate_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        if let Some(entry) = cache.entries.get_mut(&key)
            && entry.conn_checks.contains(&conn_check)
        {
            entry.used = tick;
            return Ok((*entry.pool).clone());
        }
    }

    // Slow path: verify generation table/triggers are intact before consulting persisted generation.
    if !has_candidate_generation_ready(c) {
        return candidate_pool_uncached(c, scope, &norm_tags);
    }

    // Check persisted generation + instance_id across connections and OS processes.
    let Some((generation, instance_id)) = read_candidate_generation(c)? else {
        return candidate_pool_uncached(c, scope, &norm_tags);
    };
    {
        let mut cache = candidate_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        if let Some(entry) = cache.entries.get_mut(&key)
            && entry.instance_id == instance_id
            && entry.generation == generation
        {
            if entry.conn_checks.len() >= MAX_CONN_CHECKS {
                entry.conn_checks.remove(0);
            }
            entry.conn_checks.push(conn_check);
            entry.used = tick;
            return Ok((*entry.pool).clone());
        }
    }

    // Cache miss: compute pool and verify generation did not change mid-scan.
    let pool = candidate_pool_uncached(c, norm_scope.as_deref(), &norm_tags)?;
    let post_gen = read_candidate_generation(c)?;
    if post_gen != Some((generation, instance_id)) {
        return Ok(pool);
    }
    let post_check = conn_state_key(c)?;
    let arc_pool = std::sync::Arc::new(pool.clone());
    {
        let mut cache = candidate_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.entries.retain(|k, v| {
            !(k.db_path == key.db_path
                && k.app_id == key.app_id
                && (v.instance_id != instance_id || v.generation != generation))
        });
        if cache.entries.len() >= MAX_CANDIDATE_POOLS
            && !cache.entries.contains_key(&key)
            && let Some(evict_key) = cache
                .entries
                .iter()
                .min_by_key(|(_, v)| v.used)
                .map(|(k, _)| k.clone())
        {
            cache.entries.remove(&evict_key);
        }
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.insert(
            key,
            CandidateCacheEntry {
                used: tick,
                instance_id,
                generation,
                conn_checks: vec![post_check],
                pool: arc_pool,
            },
        );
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
    if add.iter().any(|t| t == "handoff") {
        anyhow::ensure!(
            has_handoff_context(&tx)? && tx.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM memories m JOIN memory_handoff_context h ON h.source_id=m.source_id
                           WHERE m.source_id=?1 AND m.kind='session' AND {MEMORY_SCOPE}!='global')"),
                [source], |r| r.get::<_, bool>(0),
            )?,
            "save a session handoff from its workspace with remember"
        );
    }
    if remove.iter().any(|t| t == "handoff") {
        let keyed = has_handoff_context(&tx)?
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_handoff_context WHERE source_id=?1)",
                [source],
                |r| r.get::<_, bool>(0),
            )?;
        anyhow::ensure!(
            !keyed,
            "cannot remove the handoff tag from a thread-isolated handoff"
        );
    }
    tx.execute_batch(TAGS)?;
    ensure_candidate_generation(&tx)?;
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

    #[test]
    fn active_public_memories_keeps_rows_when_hydration_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        let saved = crate::write::remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-01", "text": "kept row", "tags": ["rust"]},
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
        // The table stays, so the origin lookup runs and fails, as a locked or broken read would.
        c.execute_batch("ALTER TABLE memory_origin RENAME COLUMN origin TO origin_gone")
            .unwrap();
        let out = active_public_memories(&c, &ids).unwrap();
        assert_eq!(out.len(), 1, "rows must survive a failed tag/origin lookup");
        assert_eq!(out[0]["text"], "kept row");
        assert_eq!(out[0]["tags"], json!(["rust"]));
        assert_eq!(out[0]["origin"], Value::Null);
    }

    #[test]
    fn retag_refuses_removing_handoff_from_keyed_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        let legacy = crate::write::remember_in_context(
            &mut c,
            &json!([{
                "kind": "session",
                "scope": "proj",
                "observed_at": "2026-12-20",
                "text": "Legacy unkeyed handoff for proj.",
                "tags": ["handoff"]
            }]),
            &[],
            "cli",
            Some("proj"),
            None,
        )
        .unwrap();
        let legacy_id = legacy["stored"][0]["id"].as_i64().unwrap();

        let keyed = crate::write::remember_in_context(
            &mut c,
            &json!([{
                "kind": "session",
                "scope": "proj",
                "observed_at": "2026-12-21",
                "text": "Keyed handoff for thread wt-a.",
                "tags": ["handoff"]
            }]),
            &[],
            "cli",
            Some("proj"),
            Some("wt-a"),
        )
        .unwrap();
        let keyed_id = keyed["stored"][0]["id"].as_i64().unwrap();

        let err = retag(&mut c, keyed_id, &[], &["handoff".into()], false).unwrap_err();
        assert!(format!("{err:#}").contains("handoff"), "{err:#}");

        // Even re-adding handoff in the same call must not bypass the remove guard.
        let err_both = retag(
            &mut c,
            keyed_id,
            &["handoff".into()],
            &["handoff".into()],
            false,
        )
        .unwrap_err();
        assert!(format!("{err_both:#}").contains("handoff"), "{err_both:#}");

        // Handoff tag and context remain intact on the keyed row.
        assert_eq!(tags_of(&c, keyed_id).unwrap(), vec!["handoff"]);
        let ctx: String = c
            .query_row(
                "SELECT h.context FROM memory_handoff_context h JOIN chunks ch ON ch.source_id=h.source_id WHERE ch.id=?1",
                [keyed_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ctx, "wt-a");

        // Regular tags on a keyed handoff can still be updated via CLI.
        let updated = retag(&mut c, keyed_id, &["deploy".into()], &[], false).unwrap();
        assert_eq!(updated["tags"], json!(["deploy", "handoff"]));

        // Removing handoff from a legacy unkeyed handoff (no memory_handoff_context row) still works via CLI.
        let legacy_updated = retag(&mut c, legacy_id, &[], &["handoff".into()], false).unwrap();
        assert_eq!(legacy_updated["tags"], json!([]));
    }

    #[test]
    fn candidate_pool_warm_hit_allocation_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        let items: Vec<Value> = (0..8)
            .map(|i| {
                json!({
                    "kind": "fact",
                    "scope": if i % 2 == 0 { "proj" } else { "global" },
                    "observed_at": format!("2026-12-{:02}", 10 + i),
                    "text": format!("Warm candidate pool fixture memory {i} about sqlite."),
                    "tags": ["rust", "sqlite"],
                })
            })
            .collect();
        crate::write::remember(&mut c, &Value::Array(items), &[], "cli").unwrap();
        // Warm candidate cache, conn_state_key token, and prepared statements.
        let warm = candidate_pool(&c, Some("proj"), &[]).unwrap();
        assert_eq!(warm.ids.len(), 8);

        let (hit, allocs) =
            crate::test_alloc::count_allocs(|| candidate_pool(&c, Some("proj"), &[]).unwrap());
        assert_eq!(hit.ids, warm.ids);
        assert_eq!(hit.memories, warm.memories);
        assert_eq!(hit.newest, warm.newest);
        // Calibrated on 043edd09: warm candidate_pool hit = 5 allocs.
        assert!(
            allocs <= 10,
            "candidate_pool warm hit allocs={allocs} exceeded ceiling 10"
        );
    }
}
