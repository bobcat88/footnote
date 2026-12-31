//! Tags, origins and anchors loaded in batches, and tag-driven recall candidates.

use super::{
    Connection, Context, HashMap, MAX_TAGS, MEMORY_SCOPE, Result, ScopeFilter, TAGS, ToSql, Value,
    agent_memory_source, bail, json, live_where, memory_source, normalize_padded, normalize_scope,
    params,
};
use footnote_search::IdSet;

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

/// Which lazily created side tables a database has, as bitflags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SideTables(u8);

impl SideTables {
    const TAGS: u8 = 1;
    const ANCHORS: u8 = 2;
    const HANDOFF_CONTEXT: u8 = 4;
    const ORIGINS: u8 = 8;

    fn bit(table: &str) -> Option<u8> {
        match table {
            "memory_tags" => Some(Self::TAGS),
            "memory_anchors" => Some(Self::ANCHORS),
            "memory_handoff_context" => Some(Self::HANDOFF_CONTEXT),
            "memory_origin" => Some(Self::ORIGINS),
            _ => None,
        }
    }

    pub(crate) fn tags(self) -> bool {
        self.0 & Self::TAGS != 0
    }

    pub(crate) fn anchors(self) -> bool {
        self.0 & Self::ANCHORS != 0
    }

    pub(crate) fn handoff_context(self) -> bool {
        self.0 & Self::HANDOFF_CONTEXT != 0
    }

    pub(crate) fn origins(self) -> bool {
        self.0 & Self::ORIGINS != 0
    }
}

pub(crate) fn side_tables(c: &Connection) -> Result<SideTables> {
    Ok(schema_probe(c)?.tables)
}

pub(crate) fn has_table(c: &Connection, name: &str) -> Result<bool> {
    // Where no probe may be kept (a transaction, an encrypted database), one name is cheaper than a whole probe.
    if let Some(bit) = SideTables::bit(name)
        && let Some(key) = schema_probe_key(c)
    {
        return Ok(cached_schema_probe(c, key)?.tables.0 & bit != 0);
    }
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

/// Who wrote each memory (#207): `mcp` (an agent through the MCP tools) or `cli` (a person at the command line). Kept in its
/// own table, created on first write, so older databases need no migration and simply show no origin.
pub(crate) const ORIGINS: &str = "CREATE TABLE IF NOT EXISTS memory_origin(source_id INTEGER PRIMARY KEY REFERENCES sources(id),origin TEXT NOT NULL)";

/// How an `mcp` origin continues when the writing session read external content or could not be verified (#988):
/// `mcp, after <source>` or `mcp, unverified`.
pub(crate) const EXTERNAL_ORIGIN: &str = "mcp, ";

/// The origin of a memory that must be shown with its label, from a row's `origin` field.
pub fn external_origin(origin: &Value) -> Option<&str> {
    origin.as_str().filter(|o| o.starts_with(EXTERNAL_ORIGIN))
}

/// Copy the label of a hydrated memory row into a smaller row built from it; other origins stay out.
pub fn carry_external_origin(from: &Value, into: &mut Value) {
    if let Some(origin) = external_origin(&from["origin"]) {
        into["origin"] = json!(origin);
    }
}

/// Set `origin` on the search hits (keyed by chunk id) that must be shown with their label. Search hits come from the
/// corpus reader, which knows no origin. A failed lookup leaves the rows as they are.
pub fn label_external(c: &Connection, hits: &mut [Value]) {
    let ids: Vec<i64> = hits.iter().filter_map(|h| h["id"].as_i64()).collect();
    let Ok(origins) = origins_for_ids(c, &ids) else {
        return;
    };
    for hit in hits {
        if let Some(origin) = hit["id"]
            .as_i64()
            .and_then(|id| origins.get(&id))
            .filter(|o| o.starts_with(EXTERNAL_ORIGIN))
        {
            hit["origin"] = json!(origin);
        }
    }
}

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
        use std::fmt::Write;
        out.push('"');
        for ch in self.chars() {
            match ch {
                '"' | '\\' => {
                    out.push('\\');
                    out.push(ch);
                }
                c if c < ' ' => write!(out, "\\u{:04x}", u32::from(c))?,
                c => out.push(c),
            }
        }
        out.push('"');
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
    each: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<()>,
) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    query_json_keys(c, lead, &encode_json_keys(keys)?, sql, each)
}

/// `keys` as the JSON array `json_each` reads.
pub(crate) fn encode_json_keys<K: JsonKey>(keys: &[K]) -> Result<String> {
    let mut json_keys = String::with_capacity(keys.len() * 6 + 2);
    json_keys.push('[');
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            json_keys.push(',');
        }
        k.write_json(&mut json_keys)?;
    }
    json_keys.push(']');
    Ok(json_keys)
}

/// [`hydrate_chunked`] over keys already encoded by [`encode_json_keys`].
fn query_json_keys(
    c: &Connection,
    lead: &[&dyn ToSql],
    json_keys: &str,
    sql: impl Fn(&str) -> String,
    mut each: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<()>,
) -> Result<()> {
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
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    if let Some(hot) = crate::hot_index::get(c) {
        return Ok(hot.tags_for_ids(ids));
    }
    if !has_tags(c)? {
        return Ok(HashMap::new());
    }
    tags_for_ids_unchecked(c, ids)
}

pub(crate) fn tags_for_ids_unchecked(
    c: &Connection,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<String>>> {
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    side_values_for_ids(c, ids, tags_for_ids_sql, |id, tag| {
        out.entry(id).or_default().push(tag);
    })?;
    Ok(out)
}

fn tags_for_ids_sql(ph: &str) -> String {
    format!(
        "SELECT c.id, t.tag FROM memory_tags t JOIN chunks c ON c.source_id=t.source_id WHERE c.id IN ({ph}) ORDER BY c.id, t.tag"
    )
}

/// Batch-load code anchors for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn anchors_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    if let Some(hot) = crate::hot_index::get(c) {
        return Ok(hot.anchors_for_ids(ids));
    }
    if !has_anchors(c)? {
        return Ok(out);
    }
    anchors_for_ids_sql(c, ids, &mut out)?;
    Ok(out)
}

/// The SQL read behind [`anchors_for_ids`], filling `out`.
pub(crate) fn anchors_for_ids_sql(
    c: &Connection,
    ids: &[i64],
    out: &mut HashMap<i64, Vec<String>>,
) -> Result<()> {
    side_values_for_ids(
        c,
        ids,
        |ph| {
            format!(
                "SELECT c.id, a.anchor FROM memory_anchors a JOIN chunks c ON c.source_id=a.source_id WHERE c.id IN ({ph}) ORDER BY c.id, a.anchor"
            )
        },
        |id, anchor| out.entry(id).or_default().push(anchor),
    )
}

/// Batch-load origins for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn origins_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    if let Some(hot) = crate::hot_index::get(c) {
        return Ok(hot.origins_for_ids(ids));
    }
    if !has_origins(c)? {
        return Ok(HashMap::new());
    }
    origins_for_ids_unchecked(c, ids)
}

pub(crate) fn origins_for_ids_unchecked(
    c: &Connection,
    ids: &[i64],
) -> Result<HashMap<i64, String>> {
    let mut out: HashMap<i64, String> = HashMap::new();
    side_values_for_ids(c, ids, origins_for_ids_sql, |id, origin| {
        out.insert(id, origin);
    })?;
    Ok(out)
}

fn origins_for_ids_sql(ph: &str) -> String {
    format!(
        "SELECT c.id, o.origin FROM memory_origin o JOIN chunks c ON c.source_id=o.source_id WHERE c.id IN ({ph})"
    )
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
        if let Some(hot) = crate::hot_index::get(c) {
            return Ok(Self::from_hot(&hot, ids));
        }
        let tables = side_tables(c)?;
        Self::from_db(c, ids, tables.tags(), tables.origins())
    }

    /// [`Hydrated::load`] for a caller that already probed the side tables.
    pub(crate) fn load_with(c: &Connection, ids: &[i64], tables: SideTables) -> Result<Self> {
        if ids.is_empty() {
            return Ok(Self::default());
        }
        if let Some(hot) = crate::hot_index::get(c) {
            return Ok(Self::from_hot(&hot, ids));
        }
        Self::from_db(c, ids, tables.tags(), tables.origins())
    }

    pub(crate) fn from_hot(hot: &crate::hot_index::MemoryHotIndex, ids: &[i64]) -> Self {
        Self {
            tags: hot.tags_for_ids(ids),
            origins: hot.origins_for_ids(ids),
        }
    }

    /// The SQL reads: two statements over one encoding of `ids`.
    pub(crate) fn from_db(c: &Connection, ids: &[i64], has_t: bool, has_o: bool) -> Result<Self> {
        let mut out = Self::default();
        if ids.is_empty() || (!has_t && !has_o) {
            return Ok(out);
        }
        let keys = encode_json_keys(ids)?;
        if has_t {
            query_json_keys(c, &[], &keys, tags_for_ids_sql, |r| {
                out.tags.entry(r.get(0)?).or_default().push(r.get(1)?);
                Ok(())
            })?;
        }
        if has_o {
            let read = query_json_keys(c, &[], &keys, origins_for_ids_sql, |r| {
                out.origins.insert(r.get(0)?, r.get(1)?);
                Ok(())
            });
            if read.is_err() {
                out.origins.clear();
            }
        }
        Ok(out)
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

    /// [`Hydrated::entry`] for a caller that owns the fields and asks for each id once: nothing is cloned.
    #[allow(
        clippy::wrong_self_convention,
        reason = "it moves one row's values out of the set, which stays usable for the others"
    )]
    pub(crate) fn into_entry(
        &mut self,
        id: i64,
        kind: String,
        scope: String,
        observed_at: String,
        text: String,
    ) -> Value {
        let mut row = serde_json::Map::new();
        row.insert("id".into(), id.into());
        row.insert("kind".into(), kind.into());
        row.insert("scope".into(), scope.into());
        row.insert("observed_at".into(), observed_at.into());
        let mut row = Value::Object(row);
        self.take_into(id, &mut row);
        row["text"] = Value::String(text);
        row
    }

    fn take_into(&mut self, id: i64, row: &mut Value) {
        row["tags"] = self.tags.remove(&id).unwrap_or_default().into();
        row["origin"] = self.origins.remove(&id).map_or(Value::Null, Value::String);
    }

    /// Add `origin` to rows that already hold their `id`.
    pub(crate) fn attach_origins(&self, rows: &mut [Value]) {
        for row in rows {
            let id = row["id"].as_i64().unwrap_or(0);
            row["origin"] = json!(self.origins.get(&id).cloned());
        }
    }

    /// Move `tags` and `origin` into a row that already holds its `id`; ask for each id once.
    pub(crate) fn attach_take(&mut self, row: &mut Value) {
        let id = row["id"].as_i64().unwrap_or(0);
        self.take_into(id, row);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MemoryMeta {
    pub(crate) source_id: i64,
    pub(crate) supersedes: Option<i64>,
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
        &format!(
            "c.id, m.kind, {MEMORY_SCOPE}, m.observed_at, m.session, m.source_id, m.supersedes"
        ),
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
    let tables = side_tables(c)?;
    let guard = crate::scope::recall_guard_with_handoff(tables.tags(), tables.handoff_context());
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
    let mut hydrated = Hydrated::load_with(c, &found_ids, tables).unwrap_or_default();
    Ok(raw
        .into_iter()
        .map(|(id, kind, scope, observed_at, text)| {
            let mut row = hydrated.into_entry(id, kind, scope, observed_at, text);
            crate::mask_row(&mut row);
            row
        })
        .collect())
}

/// Batch-load active public memory metadata for `ids` using chunked `WHERE c.id IN (...)` queries (#668).
pub(crate) fn metadata_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, MemoryMeta>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    if let Some(hot) = crate::hot_index::get(c) {
        return Ok(hot.metadata_for_ids(ids));
    }
    metadata_for_ids_from_db(c, ids)
}

/// The SQL read behind [`metadata_for_ids`].
pub(crate) fn metadata_for_ids_from_db(
    c: &Connection,
    ids: &[i64],
) -> Result<HashMap<i64, MemoryMeta>> {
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
                source_id: r.get(5)?,
                supersedes: r.get(6)?,
            },
        );
        Ok(())
    })?;
    Ok(out)
}

/// Metadata by chunk id, and tags by chunk id.
type MetaAndTags = (HashMap<i64, MemoryMeta>, HashMap<i64, Vec<String>>);

fn metadata_and_tags_sql(ph: &str) -> String {
    format!(
        "SELECT c.id, m.kind, {MEMORY_SCOPE}, m.observed_at, m.session, m.source_id, m.supersedes, t.tag
         FROM chunks c
         CROSS JOIN sources s ON s.id=c.source_id
         CROSS JOIN memories m ON m.source_id=s.id
         LEFT JOIN memory_tags t ON t.source_id=c.source_id
         WHERE c.id IN ({ph}) AND {}",
        live_where(ScopeFilter::Any)
    )
}

/// [`metadata_for_ids`] and [`tags_for_ids`] in one read. Only ids with live public metadata carry tags.
pub(crate) fn metadata_and_tags_for_ids(
    c: &Connection,
    ids: &[i64],
    tables: SideTables,
) -> Result<MetaAndTags> {
    let mut meta: HashMap<i64, MemoryMeta> = HashMap::new();
    let mut tags: HashMap<i64, Vec<String>> = HashMap::new();
    if ids.is_empty() {
        return Ok((meta, tags));
    }
    if let Some(hot) = crate::hot_index::get(c) {
        return Ok((hot.metadata_for_ids(ids), hot.tags_for_ids(ids)));
    }
    if !tables.tags() {
        return Ok((metadata_for_ids_from_db(c, ids)?, tags));
    }
    hydrate_chunked(c, &[], ids, metadata_and_tags_sql, |r| {
        let id: i64 = r.get(0)?;
        if let std::collections::hash_map::Entry::Vacant(slot) = meta.entry(id) {
            slot.insert(MemoryMeta {
                kind: r.get(1)?,
                scope: r.get(2)?,
                observed_at: r.get(3)?,
                session: r.get(4)?,
                source_id: r.get(5)?,
                supersedes: r.get(6)?,
            });
        }
        if let Some(tag) = r.get::<_, Option<String>>(7)? {
            tags.entry(id).or_default().push(tag);
        }
        Ok(())
    })?;
    for list in tags.values_mut() {
        list.sort_unstable();
    }
    Ok((meta, tags))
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

const MAX_TAG_LEN: usize = 32;
const PROMPT_TAG_MAX_NGRAMS: usize = 128;

fn prompt_tag_ngrams(trimmed: &str) -> Option<Vec<String>> {
    let words: Vec<&str> = trimmed.split(' ').filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return Some(Vec::new());
    }
    let mut seen: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
    let mut buf = String::with_capacity(MAX_TAG_LEN);
    for i in 0..words.len() {
        if words[i].len() > MAX_TAG_LEN {
            continue;
        }
        buf.clear();
        buf.push_str(words[i]);
        if !is_meta_tag(&buf) && seen.insert(buf.clone()) && seen.len() > PROMPT_TAG_MAX_NGRAMS {
            return None;
        }
        for word in &words[i + 1..] {
            if buf.len() + 1 + word.len() > MAX_TAG_LEN {
                break;
            }
            buf.push('-');
            buf.push_str(word);
            if !is_meta_tag(&buf) && seen.insert(buf.clone()) && seen.len() > PROMPT_TAG_MAX_NGRAMS
            {
                return None;
            }
        }
    }
    let mut ngrams: Vec<String> = seen.into_iter().collect();
    ngrams.sort_unstable();
    Some(ngrams)
}

fn prompt_tags_ngram_sql(has_handoff_context: bool) -> String {
    let recall_cond = crate::scope::recall_where_with_handoff(
        ScopeFilter::GlobalOr("?1"),
        true,
        has_handoff_context,
    )
    .replacen("s.status='indexed'", "+s.status='indexed'", 1);
    format!(
        "SELECT dt.value
         FROM (SELECT DISTINCT value FROM json_each(?2)) dt
         WHERE dt.value NOT IN ({META_TAGS_SQL})
           AND EXISTS (
               SELECT 1
               FROM memory_tags t
               CROSS JOIN memories m ON m.source_id=t.source_id
               CROSS JOIN sources s ON s.id=m.source_id
               WHERE t.tag=dt.value AND {recall_cond}
           )
         ORDER BY dt.value
         LIMIT {MAX_TAGS}"
    )
}

fn prompt_tags_fallback_sql(has_handoff_context: bool) -> String {
    let recall_cond = crate::scope::recall_where_with_handoff(
        ScopeFilter::GlobalOr("?1"),
        true,
        has_handoff_context,
    )
    .replacen("s.status='indexed'", "+s.status='indexed'", 1);
    format!(
        "SELECT DISTINCT t.tag
         FROM memories m
         CROSS JOIN sources s ON s.id=m.source_id
         CROSS JOIN memory_tags t ON t.source_id=m.source_id
         WHERE {recall_cond}
           AND t.tag NOT IN ({META_TAGS_SQL})
         ORDER BY t.tag"
    )
}

/// Tag engine: the existing tags that appear as whole words in a prompt (`t3-code` matches "T3 Code"). No tag word, no filter.
/// shortcut: exact English words only (a French prompt saying "démon" does not name `daemon`); add per-tag synonyms if the
/// review shows French prompts lose the filter's benefit.
pub fn prompt_tags(c: &Connection, prompt: &str, project: Option<&str>) -> Result<Vec<String>> {
    let padded = normalize_padded(prompt, true);
    let trimmed = padded.trim();
    if trimmed.is_empty() {
        return Ok(vec![]);
    }
    let hot = crate::hot_index::observe(c);
    let tables = if hot.is_none() {
        let tables = side_tables(c)?;
        if !tables.tags() {
            return Ok(vec![]);
        }
        Some(tables)
    } else {
        None
    };
    let scope = project.map(normalize_scope).unwrap_or_default();
    let ngrams = prompt_tag_ngrams(trimmed);
    if ngrams.as_ref().is_some_and(Vec::is_empty) {
        return Ok(vec![]);
    }
    if let Some(hot) = hot {
        return Ok(match ngrams {
            Some(ngrams) => hot.prompt_tags_by_ngrams(&scope, &ngrams),
            None => tags_named_in_prompt(hot.prompt_tags_in_scope(&scope), &padded),
        });
    }
    let has_hc = match tables {
        Some(tables) => tables.handoff_context(),
        None => has_handoff_context(c)?,
    };
    prompt_tags_query(c, &padded, &scope, ngrams, has_hc)
}

/// [`prompt_tags_query`] after probing for the handoff table, for the hot index parity tests.
#[cfg(test)]
pub(crate) fn prompt_tags_from_db(
    c: &Connection,
    padded: &str,
    scope: &str,
    ngrams: Option<Vec<String>>,
) -> Result<Vec<String>> {
    prompt_tags_query(c, padded, scope, ngrams, has_handoff_context(c)?)
}

/// The SQL read behind [`prompt_tags`]; `ngrams` is `None` when the prompt has too many candidate tags (#781).
fn prompt_tags_query(
    c: &Connection,
    padded: &str,
    scope: &str,
    ngrams: Option<Vec<String>>,
    has_hc: bool,
) -> Result<Vec<String>> {
    if let Some(ngrams) = ngrams {
        if ngrams.is_empty() {
            return Ok(vec![]);
        }
        let ngrams_json = serde_json::to_string(&ngrams)?;
        let mut s = c.prepare_cached(&prompt_tags_ngram_sql(has_hc))?;
        return Ok(s
            .query_map(params![scope, ngrams_json], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?);
    }
    let mut s = c.prepare_cached(&prompt_tags_fallback_sql(has_hc))?;
    let tags = s
        .query_map([scope], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(tags_named_in_prompt(tags, padded))
}

/// The tags (sorted) whose words all appear in the padded prompt, at most [`MAX_TAGS`].
pub(crate) fn tags_named_in_prompt(tags: Vec<String>, padded: &str) -> Vec<String> {
    let mut needle = String::new();
    tags.into_iter()
        .filter(|t| {
            needle.clear();
            needle.push(' ');
            needle.extend(t.chars().map(|ch| if ch == '-' { ' ' } else { ch }));
            needle.push(' ');
            padded.contains(needle.as_str())
        })
        .take(MAX_TAGS)
        .collect()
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
/// Ids retained across all cached pools (#868): 64 pools of a large scope would otherwise hold hundreds of MiB.
const MAX_CANDIDATE_IDS: usize = 2_000_000;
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

/// One persisted-generation trigger bump, shared by the extra trigger sets below.
macro_rules! gen_trigger {
    ($name:literal, $when:literal, $table:literal) => {
        concat!(
            "CREATE TRIGGER IF NOT EXISTS ",
            $name,
            " AFTER ",
            $when,
            " ON ",
            $table,
            " BEGIN INSERT INTO memory_candidate_generation(id,gen,instance_id) VALUES(1,1,abs(random())) \
             ON CONFLICT(id) DO UPDATE SET gen=gen+1; END;"
        )
    };
}

/// A set of generation triggers on one lazily created side table (#983). The hot index mirrors these tables, so it is
/// only built while every set whose table exists is installed; the candidate-pool cache keeps its older, smaller
/// requirement, so databases that predate these triggers keep their cached pools.
struct GenTriggerGroup {
    table: &'static str,
    names: &'static [&'static str],
    sql: &'static str,
}

const CANDIDATE_GEN_EXTRA_GROUPS: [GenTriggerGroup; 4] = [
    GenTriggerGroup {
        table: "memories",
        names: &["trg_cand_gen_mem_ses", "trg_cand_gen_mem_sup"],
        sql: concat!(
            gen_trigger!("trg_cand_gen_mem_ses", "UPDATE OF session", "memories"),
            gen_trigger!("trg_cand_gen_mem_sup", "UPDATE OF supersedes", "memories"),
        ),
    },
    GenTriggerGroup {
        table: "memory_anchors",
        names: &[
            "trg_cand_gen_anc_ins",
            "trg_cand_gen_anc_upd",
            "trg_cand_gen_anc_del",
        ],
        sql: concat!(
            gen_trigger!("trg_cand_gen_anc_ins", "INSERT", "memory_anchors"),
            gen_trigger!(
                "trg_cand_gen_anc_upd",
                "UPDATE OF source_id,anchor",
                "memory_anchors"
            ),
            gen_trigger!("trg_cand_gen_anc_del", "DELETE", "memory_anchors"),
        ),
    },
    GenTriggerGroup {
        table: "memory_handoff_context",
        names: &[
            "trg_cand_gen_hc_ins",
            "trg_cand_gen_hc_upd",
            "trg_cand_gen_hc_del",
        ],
        sql: concat!(
            gen_trigger!("trg_cand_gen_hc_ins", "INSERT", "memory_handoff_context"),
            gen_trigger!(
                "trg_cand_gen_hc_upd",
                "UPDATE OF source_id,context",
                "memory_handoff_context"
            ),
            gen_trigger!("trg_cand_gen_hc_del", "DELETE", "memory_handoff_context"),
        ),
    },
    GenTriggerGroup {
        table: "memory_origin",
        names: &[
            "trg_cand_gen_org_ins",
            "trg_cand_gen_org_upd",
            "trg_cand_gen_org_del",
        ],
        sql: concat!(
            gen_trigger!("trg_cand_gen_org_ins", "INSERT", "memory_origin"),
            gen_trigger!(
                "trg_cand_gen_org_upd",
                "UPDATE OF source_id,origin",
                "memory_origin"
            ),
            gen_trigger!("trg_cand_gen_org_del", "DELETE", "memory_origin"),
        ),
    },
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
    /// `pool.ids` packed once, so a warm recall neither copies nor repacks them (#971).
    ids: std::sync::Arc<IdSet>,
}

#[derive(Default)]
struct CandidateCache {
    tick: u64,
    /// Sum of `pool.ids.len()` over `entries`; entries are only added or dropped through the methods below.
    total_ids: usize,
    entries: HashMap<CandidateCacheKey, CandidateCacheEntry>,
}

impl CandidateCache {
    /// Add or replace `key` as the most recently used entry, first evicting least recently used ones until both
    /// [`MAX_CANDIDATE_POOLS`] and `max_ids` hold. A pool larger than `max_ids` on its own is kept alone, so warm
    /// recall of a very large scope still shares it, and the next insert evicts it.
    fn insert(&mut self, key: CandidateCacheKey, mut entry: CandidateCacheEntry, max_ids: usize) {
        self.remove(&key);
        let incoming = entry.pool.ids.len();
        while self.entries.len() >= MAX_CANDIDATE_POOLS
            || self.total_ids.saturating_add(incoming) > max_ids
        {
            let Some(lru) = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&lru);
        }
        self.tick = self.tick.wrapping_add(1);
        entry.used = self.tick;
        self.total_ids += incoming;
        self.entries.insert(key, entry);
    }

    fn remove(&mut self, key: &CandidateCacheKey) {
        if let Some(old) = self.entries.remove(key) {
            self.total_ids -= old.pool.ids.len();
        }
    }

    fn retain(&mut self, keep: impl Fn(&CandidateCacheKey, &CandidateCacheEntry) -> bool) {
        let total_ids = &mut self.total_ids;
        self.entries.retain(|k, v| {
            let kept = keep(k, v);
            if !kept {
                *total_ids -= v.pool.ids.len();
            }
            kept
        });
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_ids = 0;
    }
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

/// Connection-local freshness token: `(token, data_version, schema_version, total_changes)`. The statements are
/// cached so a warm check allocates nothing.
pub(crate) fn conn_state_key(c: &Connection) -> Result<(u32, i64, i64, u64)> {
    let token = conn_token(c)?;
    let data_version: i64 = c
        .prepare_cached("PRAGMA data_version")?
        .query_row([], |r| r.get(0))?;
    Ok((token, data_version, schema_version(c)?, c.total_changes()))
}

fn schema_version(c: &Connection) -> Result<i64> {
    Ok(c.prepare_cached("PRAGMA schema_version")?
        .query_row([], |r| r.get(0))?)
}

/// The id this process gave `c`, kept in its `analysis_limit`.
fn conn_token(c: &Connection) -> Result<u32> {
    let raw: i64 = c
        .prepare_cached("PRAGMA analysis_limit")?
        .query_row([], |r| r.get(0))?;
    let token = if raw > 0 {
        raw as u32
    } else {
        let t = next_conn_token();
        c.pragma_update(None, "analysis_limit", i64::from(t))?;
        t
    };
    Ok(token)
}

/// What the generation machinery of a database has installed.
#[derive(Clone, Copy)]
struct CandidateGenStatus {
    base_ready: bool,
    has_tags_table: bool,
    tags_ready: bool,
    /// Bit `i` set: [`CANDIDATE_GEN_EXTRA_GROUPS`]`[i]`'s table exists but its triggers are incomplete.
    extras_missing: u8,
}

fn candidate_gen_status_sql() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        let quoted = |names: &mut dyn Iterator<Item = &str>| -> String {
            names
                .map(|n| format!("'{n}'"))
                .collect::<Vec<_>>()
                .join(",")
        };
        let mut tables: Vec<&str> = vec!["memory_candidate_generation", "memory_tags"];
        tables.extend(CANDIDATE_GEN_EXTRA_GROUPS.iter().map(|g| g.table));
        let triggers = CANDIDATE_GEN_BASE_TRIGGERS
            .iter()
            .chain(CANDIDATE_GEN_TAG_TRIGGERS.iter())
            .chain(
                CANDIDATE_GEN_EXTRA_GROUPS
                    .iter()
                    .flat_map(|g| g.names.iter()),
            )
            .copied();
        format!(
            "SELECT type, name FROM sqlite_master \
             WHERE (type='table' AND name IN ({})) OR (type='trigger' AND name IN ({}))",
            quoted(&mut tables.into_iter()),
            quoted(&mut triggers.into_iter()),
        )
    })
}

/// What one `sqlite_master` read says about a database.
#[derive(Clone, Copy)]
struct SchemaProbe {
    tables: SideTables,
    candidate_gen: CandidateGenStatus,
}

const MAX_SCHEMA_PROBES: usize = 64;

/// Probes by connection token: `(database path, schema_version, probe)`.
type SchemaProbes = rustc_hash::FxHashMap<u32, (String, i64, SchemaProbe)>;

static SCHEMA_PROBES: std::sync::OnceLock<std::sync::Mutex<SchemaProbes>> =
    std::sync::OnceLock::new();

/// The key a probe of `c` may be kept under. None for an in-memory or encrypted database, and inside a transaction,
/// where a rolled back schema change can leave `schema_version` naming other tables later.
fn schema_probe_key(c: &Connection) -> Option<(&str, u32, i64)> {
    let path = c.path().filter(|p| !p.is_empty())?;
    if !c.is_autocommit() || may_be_encrypted(c) {
        return None;
    }
    let token = conn_token(c).ok()?;
    Some((path, token, schema_version(c).ok()?))
}

/// The side tables and candidate-generation machinery, read once per connection and schema version.
fn schema_probe(c: &Connection) -> Result<SchemaProbe> {
    match schema_probe_key(c) {
        Some(key) => cached_schema_probe(c, key),
        None => read_schema(c),
    }
}

fn cached_schema_probe(
    c: &Connection,
    (path, token, version): (&str, u32, i64),
) -> Result<SchemaProbe> {
    let probes = SCHEMA_PROBES.get_or_init(Default::default);
    if let Some((cached_path, cached_version, probe)) = probes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&token)
        && *cached_version == version
        && cached_path == path
    {
        return Ok(*probe);
    }
    let probe = read_schema(c)?;
    let mut probes = probes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if probes.len() >= MAX_SCHEMA_PROBES {
        probes.clear();
    }
    probes.insert(token, (path.to_owned(), version, probe));
    Ok(probe)
}

fn candidate_gen_status(c: &Connection) -> Result<CandidateGenStatus> {
    Ok(schema_probe(c)?.candidate_gen)
}

fn read_schema(c: &Connection) -> Result<SchemaProbe> {
    let mut stmt = c.prepare_cached(candidate_gen_status_sql())?;
    let mut has_gen_table = false;
    let mut has_tags_table = false;
    let mut base_count = 0usize;
    let mut tag_count = 0usize;
    let mut extra_table = [false; CANDIDATE_GEN_EXTRA_GROUPS.len()];
    let mut extra_count = [0usize; CANDIDATE_GEN_EXTRA_GROUPS.len()];
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let typ = row.get_ref(0)?.as_str()?;
        let name = row.get_ref(1)?.as_str()?;
        match (typ, name) {
            ("table", "memory_candidate_generation") => has_gen_table = true,
            ("table", "memory_tags") => has_tags_table = true,
            ("table", t) => {
                if let Some(i) = CANDIDATE_GEN_EXTRA_GROUPS.iter().position(|g| g.table == t) {
                    extra_table[i] = true;
                }
            }
            ("trigger", n) if CANDIDATE_GEN_BASE_TRIGGERS.contains(&n) => base_count += 1,
            ("trigger", n) if CANDIDATE_GEN_TAG_TRIGGERS.contains(&n) => tag_count += 1,
            ("trigger", n) => {
                if let Some(i) = CANDIDATE_GEN_EXTRA_GROUPS
                    .iter()
                    .position(|g| g.names.contains(&n))
                {
                    extra_count[i] += 1;
                }
            }
            _ => {}
        }
    }
    let mut extras_missing = 0u8;
    for (i, g) in CANDIDATE_GEN_EXTRA_GROUPS.iter().enumerate() {
        // `memories` always exists in a memory database; the side tables are created lazily.
        let present = g.table == "memories" || extra_table[i];
        if present && extra_count[i] != g.names.len() {
            extras_missing |= 1 << i;
        }
    }
    let mut tables = if has_tags_table { SideTables::TAGS } else { 0 };
    for (i, g) in CANDIDATE_GEN_EXTRA_GROUPS.iter().enumerate() {
        if extra_table[i] {
            tables |= SideTables::bit(g.table).unwrap_or(0);
        }
    }
    Ok(SchemaProbe {
        tables: SideTables(tables),
        candidate_gen: CandidateGenStatus {
            base_ready: has_gen_table && base_count == CANDIDATE_GEN_BASE_TRIGGERS.len(),
            has_tags_table,
            tags_ready: !has_tags_table || tag_count == CANDIDATE_GEN_TAG_TRIGGERS.len(),
            extras_missing,
        },
    })
}

fn has_candidate_generation_ready(c: &Connection) -> bool {
    matches!(candidate_gen_status(c), Ok(s) if s.base_ready && s.tags_ready)
}

/// Whether every table the hot index mirrors bumps the persisted generation on change (#983).
pub(crate) fn has_full_candidate_generation_ready(c: &Connection) -> bool {
    matches!(
        candidate_gen_status(c),
        Ok(s) if s.base_ready && s.tags_ready && s.extras_missing == 0
    )
}

/// Ensure the persisted candidate-generation table and triggers exist in `tx`.
/// Performs a read-only `sqlite_master` check first so hot writes execute zero DDL when already installed.
/// Never creates `memory_tags` (or any other side table) when absent.
pub(crate) fn ensure_candidate_generation(tx: &Connection) -> Result<()> {
    let status = candidate_gen_status(tx)?;
    if !status.base_ready {
        tx.execute_batch(CANDIDATE_GEN_BASE)?;
    }
    if status.has_tags_table && !status.tags_ready {
        tx.execute_batch(CANDIDATE_GEN_TAGS)?;
    }
    for (i, g) in CANDIDATE_GEN_EXTRA_GROUPS.iter().enumerate() {
        if status.extras_missing & (1 << i) != 0 {
            tx.execute_batch(g.sql)?;
        }
    }
    Ok(())
}

pub(crate) fn read_candidate_generation(c: &Connection) -> Result<Option<(i64, i64)>> {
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

/// Clear all in-process cached [`CandidatePool`] entries and drop the memory hot index (#983).
pub fn clear_candidate_cache() {
    let mut cache = candidate_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.clear();
    drop(cache);
    crate::hot_index::clear();
}

#[doc(hidden)]
pub fn candidate_cache_len_for_test() -> usize {
    candidate_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entries
        .len()
}

#[doc(hidden)]
pub fn candidate_cache_conn_checks_for_test(
    c: &Connection,
    scope: Option<&str>,
    tags: &[String],
) -> Result<Vec<(u32, i64, i64, u64)>> {
    let db_path = c.path().unwrap_or_default();
    let app_id: i64 = c.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let key = CandidateCacheKey {
        db_path: db_path.to_owned(),
        app_id,
        scope: scope.map(normalize_scope),
        tags: normalize_tags_key(tags),
    };
    let cache = candidate_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok(cache
        .entries
        .get(&key)
        .map(|e| e.conn_checks.clone())
        .unwrap_or_default())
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
    let tables = side_tables(c)?;
    let tagged = tables.tags();
    let has_tag_filter = !tags.is_empty() && tagged;
    let use_explicit_placeholders = has_tag_filter && tags.len() <= MAX_TAGS;
    let first_tag_param = if scope.is_some() { 2 } else { 1 };
    // One scan of the memory's tags: 2 it carries a wanted tag, 1 only other topic tags, 0 or NULL none.
    let tag_state = |wanted: &str| {
        format!(
            "coalesce((SELECT max(CASE WHEN t.tag IN ({wanted}) THEN 2 WHEN t.tag NOT IN ({META_TAGS_SQL}) THEN 1 ELSE 0 END)
               FROM memory_tags t WHERE t.source_id=m.source_id),0)!=1"
        )
    };
    let by_tag = if use_explicit_placeholders {
        let mut placeholders = String::new();
        for idx in 0..tags.len() {
            if idx > 0 {
                placeholders.push(',');
            }
            use std::fmt::Write;
            write!(&mut placeholders, "?{}", idx + first_tag_param)?;
        }
        tag_state(&placeholders)
    } else if has_tag_filter {
        tag_state(&format!("SELECT value FROM json_each(?{first_tag_param})"))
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
        crate::scope::recall_where_with_handoff(filter, tagged, tables.handoff_context())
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
    Ok(std::sync::Arc::unwrap_or_clone(
        shared_pool(c, scope, tags)?.0,
    ))
}

/// [`candidate_pool`] without the copy: the pool and its include-set, shared with the cache on a warm call (#971).
pub fn candidate_pool_arc(
    c: &Connection,
    scope: Option<&str>,
    tags: &[String],
) -> Result<(std::sync::Arc<CandidatePool>, std::sync::Arc<IdSet>)> {
    let (pool, ids) = shared_pool(c, scope, tags)?;
    let ids = ids.unwrap_or_else(|| std::sync::Arc::new(IdSet::new_public_verified(&pool.ids)));
    Ok((pool, ids))
}

/// Whether `c` may be a keyed SQLCipher database, whose ids are not kept in process-wide caches. Plain SQLite returns
/// no row for the pragma; anything else than an explicit "0", including an error, counts as encrypted.
fn may_be_encrypted(c: &Connection) -> bool {
    use rusqlite::OptionalExtension;
    let plain = c.prepare_cached("PRAGMA cipher_status").and_then(|mut s| {
        s.query_row([], |r| Ok(r.get_ref(0)?.as_str()? == "0"))
            .optional()
    });
    !matches!(plain, Ok(None | Some(true)))
}

/// A pool, with its include-set when the cache already holds one.
type SharedPool = (std::sync::Arc<CandidatePool>, Option<std::sync::Arc<IdSet>>);

fn unshared_pool(c: &Connection, scope: Option<&str>, tags: &[String]) -> Result<SharedPool> {
    let pool = candidate_pool_uncached(c, scope, tags)?;
    Ok((std::sync::Arc::new(pool), None))
}

#[cfg(test)]
thread_local! {
    /// Runs once on a cache miss, after the generation recheck and before the insert, so a test can write there.
    static BEFORE_CACHE_INSERT: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

fn shared_pool(c: &Connection, scope: Option<&str>, tags: &[String]) -> Result<SharedPool> {
    let db_path = c.path().unwrap_or_default();
    // An encrypted database reads neither this cache nor the hot index below.
    if db_path.is_empty() || !c.is_autocommit() || may_be_encrypted(c) {
        return unshared_pool(c, scope, tags);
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
            return Ok((entry.pool.clone(), Some(entry.ids.clone())));
        }
    }

    // Slow path: verify generation table/triggers are intact before consulting persisted generation.
    if !has_candidate_generation_ready(c) {
        return unshared_pool(c, scope, &norm_tags);
    }

    // Check persisted generation + instance_id across connections and OS processes.
    let Some((generation, instance_id)) = read_candidate_generation(c)? else {
        return unshared_pool(c, scope, &norm_tags);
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
            entry.conn_checks.retain(|c| c.0 != conn_check.0);
            if entry.conn_checks.len() >= MAX_CONN_CHECKS {
                entry.conn_checks.remove(0);
            }
            entry.conn_checks.push(conn_check);
            entry.used = tick;
            return Ok((entry.pool.clone(), Some(entry.ids.clone())));
        }
    }

    // Cache miss: compute pool and verify generation did not change mid-scan. A hot index built at this very
    // generation yields the same pool without touching SQLite (#983).
    let hot_pool = crate::hot_index::get(c)
        .filter(|h| h.is_at(instance_id, generation))
        .map(|h| h.candidate_pool(norm_scope.as_deref(), &norm_tags));
    let pool = match hot_pool {
        Some(pool) => pool,
        None => candidate_pool_uncached(c, norm_scope.as_deref(), &norm_tags)?,
    };
    let post_gen = read_candidate_generation(c)?;
    if post_gen != Some((generation, instance_id)) {
        return Ok((std::sync::Arc::new(pool), None));
    }
    #[cfg(test)]
    if let Some(hook) = BEFORE_CACHE_INSERT.take() {
        hook();
    }
    let ids = std::sync::Arc::new(IdSet::new_public_verified(&pool.ids));
    let pool = std::sync::Arc::new(pool);
    {
        let mut cache = candidate_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.retain(|k, v| {
            !(k.db_path == key.db_path
                && k.app_id == key.app_id
                && (v.instance_id != instance_id || v.generation != generation))
        });
        cache.insert(
            key,
            CandidateCacheEntry {
                used: 0,
                instance_id,
                generation,
                // Read before both generation reads, as in `hot_index`: a write since then shows up as a changed state.
                conn_checks: vec![conn_check],
                pool: pool.clone(),
                ids: ids.clone(),
            },
            MAX_CANDIDATE_IDS,
        );
    }
    Ok((pool, Some(ids)))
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
    let (source, private) = if agent {
        (agent_memory_source(&tx, id, project)?, false)
    } else {
        memory_source(&tx, id, false)?
    };
    anyhow::ensure!(
        private || add.iter().all(|t| crate::tag_is_clean(t)),
        "a tag to add looks like a credential; nothing changed"
    );
    // Probed once, before any table below is created.
    let has_hc = side_tables(&tx)?.handoff_context();
    if add.iter().any(|t| t == "handoff") {
        anyhow::ensure!(
            has_hc && tx.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM memories m JOIN memory_handoff_context h ON h.source_id=m.source_id
                           WHERE m.source_id=?1 AND m.kind='session' AND {MEMORY_SCOPE}!='global')"),
                [source], |r| r.get::<_, bool>(0),
            )?,
            "save a session handoff from its workspace with remember"
        );
    }
    if remove.iter().any(|t| t == "handoff") {
        let keyed = has_hc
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
    Ok(c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sources WHERE path < 'memory:' OR path >= 'memory;')",
    )?
    .query_row([], |r| r.get(0))?)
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
    fn coalesced_read_matches_the_separate_reads_and_the_probe_follows_the_schema() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        crate::write::remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "alpha", "text": "tagged one", "observed_at": "2026-12-01", "tags": ["zeta", "alpha", "locked"]},
                {"kind": "fact", "scope": "user", "text": "untagged one", "observed_at": "2026-12-01"}
            ]),
            &[],
            "cli",
        )
        .unwrap();
        let ids: Vec<i64> = c
            .prepare("SELECT id FROM chunks ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let (meta, tags) = metadata_and_tags_for_ids(&c, &ids, side_tables(&c).unwrap()).unwrap();
        assert_eq!(tags, tags_for_ids(&c, &ids).unwrap());
        assert_eq!(
            format!("{:?}", std::collections::BTreeMap::from_iter(meta)),
            format!(
                "{:?}",
                std::collections::BTreeMap::from_iter(metadata_for_ids(&c, &ids).unwrap())
            )
        );

        c.execute_batch("DROP TABLE IF EXISTS memory_anchors")
            .unwrap();
        assert!(!side_tables(&c).unwrap().anchors());
        let other = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        other.execute_batch(crate::ANCHORS).unwrap();
        assert!(side_tables(&c).unwrap().anchors());
        other.execute_batch("DROP TABLE memory_anchors").unwrap();
        assert!(!side_tables(&c).unwrap().anchors());
    }

    #[test]
    fn json_keys_escape_like_serde() {
        let keys: Vec<String> = ["a", "q\"b\\c", "n\nt\t\u{1}\u{1f}", "é 日本 \u{7f}"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let decoded: Vec<String> = serde_json::from_str(&encode_json_keys(&keys).unwrap()).unwrap();
        assert_eq!(decoded, keys);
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

    #[test]
    fn prompt_tags_explain_avoids_source_status_and_matches_parity() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        crate::write::remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "proj", "observed_at": "2026-12-01", "text": "t3 code note", "tags": ["t3-code", "rust", "locked"]},
                {"kind": "fact", "scope": "global", "observed_at": "2026-12-02", "text": "global sql", "tags": ["sqlite", "wal-mode"]},
                {"kind": "fact", "scope": "other", "observed_at": "2026-12-03", "text": "other project", "tags": ["other-tag"]},
            ]),
            &[],
            "cli",
        )
        .unwrap();

        for has_hc in [false, true] {
            if has_hc {
                c.execute_batch(crate::HANDOFF_CONTEXT).unwrap();
            }
            let ngram_sql = format!("EXPLAIN QUERY PLAN {}", prompt_tags_ngram_sql(has_hc));
            let ngram_plan: Vec<String> = c
                .prepare(&ngram_sql)
                .unwrap()
                .query_map(["proj", r#"["rust","t3-code"]"#], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(
                !ngram_plan.iter().any(|d| d.contains("source_status")),
                "prompt_tags ngram plan must not scan source_status (has_hc={has_hc}): {ngram_plan:?}"
            );
            assert!(
                ngram_plan.iter().any(|d| d.contains("memory_tags_by_tag")),
                "prompt_tags ngram plan must seek memory_tags_by_tag (has_hc={has_hc}): {ngram_plan:?}"
            );

            let fallback_sql = format!("EXPLAIN QUERY PLAN {}", prompt_tags_fallback_sql(has_hc));
            let fallback_plan: Vec<String> = c
                .prepare(&fallback_sql)
                .unwrap()
                .query_map(["proj"], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(
                !fallback_plan.iter().any(|d| d.contains("source_status")),
                "prompt_tags fallback plan must not scan source_status (has_hc={has_hc}): {fallback_plan:?}"
            );
            assert!(
                fallback_plan
                    .first()
                    .is_some_and(|d| d.contains("memory_scope_norm")),
                "prompt_tags fallback plan must drive from memory_scope_norm (has_hc={has_hc}): {fallback_plan:?}"
            );
        }

        // Empty / punctuation-only prompts return empty immediately (0 SQL).
        assert_eq!(
            prompt_tags(&c, "", Some("proj")).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            prompt_tags(&c, "   !!! --- ...  ", Some("proj")).unwrap(),
            Vec::<String>::new()
        );

        // Standard prompt matching hyphenated & unigram tags, excluding meta tags & other scopes.
        assert_eq!(
            prompt_tags(
                &c,
                "Check T3 Code with SQLite WAL mode, locked rust, and other tag",
                Some("proj")
            )
            .unwrap(),
            vec!["rust", "sqlite", "t3-code", "wal-mode"]
        );

        // Huge prompt (> 128 n-grams) exercises the CROSS JOIN fallback and matches exact parity.
        let filler: String = (0..140).map(|i| format!("w{i} ")).collect();
        let huge_prompt = format!("{filler} T3 Code sqlite wal mode rust locked other tag");
        assert!(prompt_tag_ngrams(normalize_padded(&huge_prompt, true).trim()).is_none());
        assert_eq!(
            prompt_tags(&c, &huge_prompt, Some("proj")).unwrap(),
            vec!["rust", "sqlite", "t3-code", "wal-mode"]
        );

        // MAX_TAGS cap + sorted dedup parity (both fast path and fallback).
        let many: Vec<Value> = (0..15)
            .map(|i| {
                json!({
                    "kind": "fact",
                    "scope": "proj",
                    "observed_at": "2026-12-04",
                    "text": format!("many tag note {i}"),
                    "tags": [format!("tag-{i:02}")],
                })
            })
            .collect();
        crate::write::remember(&mut c, &Value::Array(many), &[], "cli").unwrap();
        let all_tags_prompt: String = (0..15).map(|i| format!("tag {i:02} ")).collect();
        let expected: Vec<String> = (0..MAX_TAGS).map(|i| format!("tag-{i:02}")).collect();
        assert_eq!(
            prompt_tags(&c, &all_tags_prompt, Some("proj")).unwrap(),
            expected
        );
        let huge_all = format!("{filler} {all_tags_prompt}");
        assert_eq!(prompt_tags(&c, &huge_all, Some("proj")).unwrap(), expected);
    }

    fn cache_key(tag: &str) -> CandidateCacheKey {
        CandidateCacheKey {
            db_path: "mem.db".into(),
            app_id: 0,
            scope: None,
            tags: vec![tag.into()],
        }
    }

    fn cache_entry(len: i64) -> CandidateCacheEntry {
        let ids: std::collections::HashSet<i64> = (0..len).collect();
        CandidateCacheEntry {
            used: 0,
            instance_id: 1,
            generation: 1,
            conn_checks: Vec::new(),
            ids: std::sync::Arc::new(IdSet::new_public_verified(&ids)),
            pool: std::sync::Arc::new(CandidatePool {
                ids,
                newest: None,
                memories: len,
            }),
        }
    }

    fn cached_tags(cache: &CandidateCache) -> Vec<&str> {
        let mut tags: Vec<&str> = cache.entries.keys().map(|k| k.tags[0].as_str()).collect();
        tags.sort_unstable();
        tags
    }

    #[test]
    fn candidate_cache_evicts_least_recently_used_over_the_id_budget() {
        let mut cache = CandidateCache::default();
        cache.insert(cache_key("a"), cache_entry(4), 10);
        cache.insert(cache_key("b"), cache_entry(4), 10);
        // A hit on `a` leaves `b` the least recently used.
        cache.tick += 1;
        let tick = cache.tick;
        cache.entries.get_mut(&cache_key("a")).unwrap().used = tick;
        cache.insert(cache_key("c"), cache_entry(4), 10);
        assert_eq!(cached_tags(&cache), ["a", "c"]);
        assert_eq!(cache.total_ids, 8);

        // A replacement counts only its new size, and reaching the budget exactly evicts nothing.
        cache.insert(cache_key("a"), cache_entry(6), 10);
        assert_eq!(cached_tags(&cache), ["a", "c"]);
        assert_eq!(cache.total_ids, 10);

        // One entry can push out several.
        cache.insert(cache_key("d"), cache_entry(9), 10);
        assert_eq!(cached_tags(&cache), ["d"]);
        assert_eq!(cache.total_ids, 9);
    }

    #[test]
    fn candidate_cache_keeps_an_oversized_pool_alone_and_tracks_removals() {
        let mut cache = CandidateCache::default();
        cache.insert(cache_key("a"), cache_entry(4), 10);
        cache.insert(cache_key("big"), cache_entry(25), 10);
        assert_eq!(cached_tags(&cache), ["big"]);
        assert_eq!(cache.total_ids, 25);

        cache.insert(cache_key("b"), cache_entry(3), 10);
        assert_eq!(cached_tags(&cache), ["b"]);
        assert_eq!(cache.total_ids, 3);

        cache.insert(cache_key("c"), cache_entry(5), 10);
        cache.retain(|k, _| k.tags[0] != "b");
        assert_eq!(cached_tags(&cache), ["c"]);
        assert_eq!(cache.total_ids, 5);

        cache.clear();
        assert!(cache.entries.is_empty());
        assert_eq!(cache.total_ids, 0);
    }

    fn remember_one(c: &mut Connection) {
        crate::write::remember(
            c,
            &json!([{"kind": "fact", "scope": "proj", "text": "shared pool note", "observed_at": "2026-12-01"}]),
            &[],
            "cli",
        )
        .unwrap();
    }

    #[test]
    fn candidate_pool_arc_shares_the_cached_pool_and_set() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("arc.db"), true).unwrap();
        remember_one(&mut c);
        assert!(!may_be_encrypted(&c));

        let (pool, ids) = candidate_pool_arc(&c, Some("proj"), &[]).unwrap();
        let (warm_pool, warm_ids) = candidate_pool_arc(&c, Some("proj"), &[]).unwrap();
        assert!(std::sync::Arc::ptr_eq(&pool, &warm_pool));
        assert!(std::sync::Arc::ptr_eq(&ids, &warm_ids));
        assert!(ids.public_verified());
        assert_eq!(ids.len(), pool.ids.len());
        assert!(pool.ids.iter().all(|&id| ids.contains_i64(id)));
        assert_eq!(candidate_pool(&c, Some("proj"), &[]).unwrap().ids, pool.ids);
    }

    #[test]
    fn candidate_cache_sees_a_write_committed_before_the_insert() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("race.db");
        let mut c = footnote_search::store::open(&path, true).unwrap();
        remember_one(&mut c);
        let mut writer = footnote_search::store::open(&path, true).unwrap();
        BEFORE_CACHE_INSERT.set(Some(Box::new(move || {
            crate::write::remember(
                &mut writer,
                &json!([{"kind": "fact", "scope": "proj", "text": "written mid-miss", "observed_at": "2026-12-02"}]),
                &[],
                "cli",
            )
            .unwrap();
        })));

        let first = candidate_pool(&c, Some("proj"), &[]).unwrap();
        assert_eq!(first.ids.len(), 1);
        let fresh = candidate_pool_uncached(&c, Some("proj"), &[]).unwrap();
        assert_eq!(fresh.ids.len(), 2);
        assert_eq!(
            candidate_pool(&c, Some("proj"), &[]).unwrap().ids,
            fresh.ids
        );
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn encrypted_database_bypasses_the_candidate_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sealed.db");
        let mut c = footnote_search::store::open_encrypted(&path, true, &[7; 32]).unwrap();
        remember_one(&mut c);
        assert!(may_be_encrypted(&c));

        let (first, _) = candidate_pool_arc(&c, Some("proj"), &[]).unwrap();
        let (second, _) = candidate_pool_arc(&c, Some("proj"), &[]).unwrap();
        assert_eq!(first.ids.len(), 1);
        assert_eq!(first.ids, second.ids);
        assert!(!std::sync::Arc::ptr_eq(&first, &second));
        let cached = candidate_cache_conn_checks_for_test(&c, Some("proj"), &[]).unwrap();
        assert!(cached.is_empty());
    }
}
