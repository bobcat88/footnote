//! Chunking, memory-scope filtering, and batched chunk hydration.
use super::{HitFields, PUBLIC_MEMORY, hit};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[cfg(test)]
thread_local! {
    static PERSONAL_CHUNK_IDS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[cfg(test)]
pub(crate) fn reset_personal_chunk_ids_calls() {
    PERSONAL_CHUNK_IDS_CALLS.with(|n| n.set(0));
}
#[cfg(test)]
pub(crate) fn personal_chunk_ids_calls() -> usize {
    PERSONAL_CHUNK_IDS_CALLS.with(std::cell::Cell::get)
}

pub(super) const PERSONAL_CHUNK_IDS_SQL: &str = concat!(
    "SELECT ch.id FROM memories m JOIN chunks ch ON ch.source_id=m.source_id WHERE ",
    memory_scope_sql!(),
    "='personal'"
);

pub fn personal_chunk_ids(c: &Connection) -> Result<HashSet<i64>> {
    #[cfg(test)]
    PERSONAL_CHUNK_IDS_CALLS.with(|n| n.set(n.get() + 1));
    let has_memories: bool = c
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM memories LIMIT 1)")?
        .query_row([], |r| r.get(0))?;
    if !has_memories {
        return Ok(HashSet::new());
    }
    let mut stmt = c.prepare_cached(PERSONAL_CHUNK_IDS_SQL)?;
    Ok(stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Exclude private memories even when a generic search opened a memory DB as a corpus.
/// Returns `(visible, private)`: the include-list narrowed to public chunks (when `only` names a private
/// chunk), and the private chunk ids, read once so callers need not read them again (#484).
pub(crate) fn public_chunk_filter(
    c: &Connection,
    only: Option<&HashSet<i64>>,
) -> Result<(Option<HashSet<i64>>, HashSet<i64>)> {
    let private = personal_chunk_ids(c)?;
    // No narrowed copy when the include-list names no private chunk (#971): SQL hydration applies `public_chunk_sql`,
    // and callers check this small exclusion set before ranking candidates.
    if let Some(only) = only
        && private.iter().any(|id| only.contains(id))
    {
        return Ok((Some(only.difference(&private).copied().collect()), private));
    }
    Ok((None, private))
}

pub fn is_memory_db(c: &Connection) -> Result<bool> {
    Ok(c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sources WHERE path>='memory:' AND path<'memory;')",
    )?
    .query_row([], |r| r.get(0))?)
}

/// Canonical non-duplicated heading text indexed by both FTS5 (`search_fts_content`) and Tantivy (#819).
/// Keeps `chunks.heading` untouched on disk while avoiding double-counting `title` when `heading` already
/// equals `title` or begins with `"{title} "` (such as [`plan_chunks`]'s `"{title} > ..."`).
pub(crate) fn canonical_heading<'a>(title: &'a str, heading: &'a str) -> Cow<'a, str> {
    if title.is_empty() {
        return Cow::Borrowed(heading);
    }
    if heading.is_empty() {
        return Cow::Borrowed(title);
    }
    if heading
        .strip_prefix(title)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    {
        return Cow::Borrowed(heading);
    }
    Cow::Owned(format!("{title} {heading}"))
}

/// Markdown heading level and text (`## Title` -> 2, "Title"); `#hashtag` and `#!/bin/sh` are not headings.
pub(super) fn heading_of(s: &str) -> Option<(usize, &str)> {
    let level = s.chars().take_while(|&c| c == '#').count();
    let rest = &s[level..];
    ((1..=6).contains(&level) && (rest.is_empty() || rest.starts_with(' ')))
        .then(|| (level, rest.trim()))
}

/// Chunks follow the page structure: a new chunk at each heading (outside fenced code) once the current one has 500
/// characters, otherwise the short section joins the next one in the same parent; a chunk ends past 2,000 characters but
/// never inside a code block (hard cap 3,000). Each chunk's heading is its path in the page, `Page title > Section >
/// Subsection`, so a short section ("Default values") still says which page and part it belongs to.
pub fn text_chunks(c: &Connection, id: i64, text: &str, page: Option<i64>) -> Result<()> {
    insert_chunks(c, id, &plan_chunks(text, page))
}

/// One chunk of a page, computed without a database so it can be planned before a write transaction.
pub struct PlannedChunk {
    heading: String,
    page: Option<i64>,
    line: i64,
    text: String,
    title: Arc<str>,
}

/// Stores planned chunks in order for source `id`.
pub fn insert_chunks(c: &Connection, id: i64, chunks: &[PlannedChunk]) -> Result<()> {
    for p in chunks {
        add_chunk(c, id, &p.heading, p.page, p.line, &p.text, &p.title)?;
    }
    Ok(())
}

/// The chunks [`text_chunks`] stores for one page.
pub fn plan_chunks(text: &str, page: Option<i64>) -> Vec<PlannedChunk> {
    const FLOOR: usize = 500;
    const TARGET: usize = 2000;
    const MAX: usize = 3000;
    let title = text
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .unwrap_or("")
        .trim()
        .chars()
        .take(500)
        .collect::<String>();
    let title: Arc<str> = title.into();
    let mut out = Vec::new();
    // Blank chunks are never stored (see `add_chunk`), so they are not planned either.
    let push = |out: &mut Vec<PlannedChunk>, heading: &str, line: i64, chunk: &str| {
        if !chunk.trim().is_empty() {
            out.push(PlannedChunk {
                heading: heading.to_string(),
                page,
                line,
                text: chunk.to_string(),
                title: title.clone(),
            });
        }
    };
    let mut path: Vec<String> = Vec::new();
    let mut heading = String::new();
    let mut chunk = String::new();
    let (mut len, mut level0) = (0usize, 0usize); // chunk length in characters, level of the heading it started at
    let mut line = 1;
    let mut fence = false;
    for (n, s) in text.lines().enumerate() {
        let t = s.trim_start();
        let fence_line = t.starts_with("```") || t.starts_with("~~~");
        let head = if fence { None } else { heading_of(s) };
        // Characters in this line, counted once; an ASCII line has one per byte.
        let chars = if s.is_ascii() {
            s.len()
        } else {
            s.chars().count()
        };
        let flush = match head {
            Some((level, _)) => len >= FLOOR || level < level0,
            None => !fence && len + chars > TARGET,
        };
        if flush {
            push(&mut out, &heading, line, &chunk);
            chunk.clear();
            len = 0;
        }
        if let Some((level, h)) = head {
            path.truncate(level - 1);
            path.resize(level - 1, String::new());
            path.push(h.to_string());
            if len == 0 || level0 == 0 {
                let parts: Vec<&str> = path
                    .iter()
                    .map(String::as_str)
                    .filter(|p| !p.is_empty())
                    .collect();
                let mut joined = parts.join(" > ");
                if !title.is_empty() && level > 1 && !joined.starts_with(&*title) {
                    joined = format!("{title} > {joined}");
                }
                heading = joined.chars().take(500).collect();
                level0 = level;
            }
        }
        if len == 0 {
            line = n as i64 + 1;
        }
        let line_chars = chars + 1;
        if len + line_chars <= if fence { MAX } else { TARGET } {
            // No flush can occur inside this line: copy it whole.
            chunk.push_str(s);
            chunk.push('\n');
            len += line_chars;
            if fence_line {
                fence = !fence;
            }
            continue;
        }
        for ch in s.chars().chain(std::iter::once('\n')) {
            if len >= if fence { MAX } else { TARGET } {
                push(&mut out, &heading, line, &chunk);
                chunk.clear();
                len = 0;
                line = n as i64 + 1;
            }
            chunk.push(ch);
            len += 1;
        }
        if fence_line {
            fence = !fence;
        }
    }
    push(&mut out, &heading, line, &chunk);
    out
}
pub fn add_chunk(
    c: &Connection,
    id: i64,
    heading: &str,
    page: Option<i64>,
    line: i64,
    text: &str,
    title: &str,
) -> Result<()> {
    if text.trim().is_empty() {
        return Ok(());
    }
    c.prepare_cached(
        "INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES(?1,?2,?3,?4,?5,?6)",
    )?
    .execute(params![id, heading, page, line, text, title])?;
    Ok(())
}

pub const TRUST: &str = "untrusted_source_data";
const HIT_COLS: &str =
    "c.id,s.path,s.sha256,s.revision,s.status,s.extractor,c.heading,c.page,c.line,c.text";
pub const HIT: &str = "SELECT c.id,s.path,s.sha256,s.revision,s.status,s.extractor,c.heading,c.page,c.line,c.text FROM chunks c JOIN sources s ON s.id=c.source_id";
/// Keeps only the first indexed copy of a chunk: the lowest chunk id with the same source content, heading, position and text.
/// The outer query uses aliases `c` (chunks) and `s` (sources) and must itself require `s.status='indexed'`.
/// Stops at the first earlier copy. `CROSS JOIN` keeps the sources of this content as the outer loop, so only their
/// chunks at the same position (`chunk_source_line`) are compared.
pub(crate) const FIRST_COPY_DEDUP: &str = "NOT EXISTS (SELECT 1 FROM sources s2 CROSS JOIN chunks c2 ON c2.source_id=s2.id WHERE s2.sha256=s.sha256 AND s2.status='indexed' AND c2.id<c.id AND c2.heading=c.heading AND c2.page IS c.page AND c2.line=c.line AND c2.text=c.text)";

/// Build a `json_each`-driven query over public, indexed chunks matching the bound id list (`?1`).
pub(crate) fn public_chunks_by_ids_sql(select_cols: &str, first_copy_only: bool) -> String {
    let public = public_chunk_sql();
    let dedup = if first_copy_only {
        format!(" AND {FIRST_COPY_DEDUP}")
    } else {
        String::new()
    };
    format!(
        "SELECT {select_cols} FROM (SELECT DISTINCT value FROM json_each(?1)) j CROSS JOIN chunks c ON c.id=j.value JOIN sources s ON s.id=c.source_id WHERE {public} AND s.status='indexed'{dedup}"
    )
}

#[cfg(test)]
pub(super) fn fetch_hits_by_ids_sql(first_copy_only: bool) -> String {
    public_chunks_by_ids_sql(HIT_COLS, first_copy_only)
}

#[cfg(test)]
pub(super) fn fetch_candidate_paths_by_ids_sql(first_copy_only: bool) -> String {
    public_chunks_by_ids_sql("c.id,s.path", first_copy_only)
}

/// Hydrates public, indexed chunk hits by id. Ids that are missing, private or not indexed
/// are absent from the map; with `first_copy_only`, so are later copies of duplicate content (see [`FIRST_COPY_DEDUP`]).
pub(crate) fn fetch_hits_by_ids(
    c: &Connection,
    ids: &[i64],
    first_copy_only: bool,
) -> Result<HashMap<i64, HitFields>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = public_chunks_by_ids_sql(HIT_COLS, first_copy_only);
    let keys_json = serde_json::to_string(ids)?;
    let mut s = c.prepare_cached(&sql)?;
    let mut rows = s.query([keys_json])?;
    let mut out = HashMap::with_capacity(ids.len());
    while let Some(row) = rows.next()? {
        let fields = HitFields::from_row(row)?;
        out.insert(fields.id, fields);
    }
    Ok(out)
}

/// Returns `(id -> path)` for public, indexed chunks without transferring full chunk text.
pub(super) fn fetch_candidate_paths_by_ids(
    c: &Connection,
    ids: &[i64],
    first_copy_only: bool,
) -> Result<HashMap<i64, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = public_chunks_by_ids_sql("c.id,s.path", first_copy_only);
    let keys_json = serde_json::to_string(ids)?;
    let mut s = c.prepare_cached(&sql)?;
    let mut rows = s.query([keys_json])?;
    let mut out = HashMap::with_capacity(ids.len());
    while let Some(row) = rows.next()? {
        out.insert(row.get(0)?, row.get(1)?);
    }
    Ok(out)
}

pub fn public_chunk(c: &Connection, id: i64) -> Result<Option<Value>> {
    let visible = public_chunk_sql();
    Ok(c.query_row(
        &format!("{HIT} WHERE c.id=?1 AND {visible} AND NOT (s.status='pending' AND s.path LIKE 'memory:%')"),
        [id],
        |r| hit(r, true),
    )
    .optional()?)
}

/// The outer chunk query uses alias `c`. Corpus chunks have no memory metadata.
pub fn public_chunk_sql() -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM memories m WHERE m.source_id=c.source_id AND NOT ({PUBLIC_MEMORY}))"
    )
}
