//! The one write path of a memory row and the lifecycle helpers around it (#437).
//!
//! `remember`, `merge` and `supersede_memory` store a memory through [`write_memory_tx`], so the path hash, the heading and
//! every side table (`memories`, tags, anchors, origin, `memory_saved_at`, the guarded marker) are written the same way.

use super::{
    ANCHORS, Connection, Context, HANDOFF_CONTEXT, ORIGINS, OptionalExtension, PREFIX,
    PUBLIC_MEMORY, Result, SAVED_AT, ScopeFilter, TAGS, has_table, hash, live_where, params,
};

/// The `sources.path` of a memory: its scope, kind and text hashed, so the same memory twice is one row.
pub(crate) fn memory_path(scope: &str, kind: &str, text: &str) -> String {
    format!(
        "{PREFIX}{}",
        &hash(format!("{scope}\n{kind}\n{text}").as_bytes())[..32]
    )
}

/// Two threads can save the same unfinished step independently.
pub(crate) fn scoped_path(scope: &str, kind: &str, text: &str, handoff: Option<&str>) -> String {
    match handoff {
        Some(key) => memory_path(scope, &format!("handoff:{}", hash(key.as_bytes())), text),
        None => memory_path(scope, kind, text),
    }
}

/// The `sources.root` of a memory in `scope`.
pub(crate) fn memory_root(scope: &str) -> String {
    format!("{PREFIX}{scope}")
}

/// The chunk heading. It carries kind, scope and date: every hit shows them, and the model can tell an old fact from a new one.
pub(crate) fn memory_heading(kind: &str, scope: &str, observed: &str) -> String {
    format!("{kind} · {scope} · {observed}")
}

/// Create the side tables and indexes a memory write fills; they are created on first write, not by a schema version.
pub(crate) fn ensure_write_tables(tx: &Connection) -> Result<()> {
    tx.execute_batch(TAGS)?;
    tx.execute_batch(ANCHORS)?;
    tx.execute_batch(ORIGINS)?;
    tx.execute_batch(SAVED_AT)?;
    tx.execute_batch(HANDOFF_CONTEXT)?;
    tx.execute_batch("CREATE INDEX IF NOT EXISTS memory_session ON memories(session)")?;
    crate::metadata::ensure_candidate_generation(tx)?;
    Ok(())
}

/// How a write treats the fix-recurrence state of the row it stores.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecurrenceState {
    /// Keep what the row has; a `guarded` tag (re)sets the guarded marker.
    Keep,
    /// Start over: clear the row's recurrences and set the guarded marker from the tags alone (a merged memory).
    Reset,
}

/// One memory to store.
pub(crate) struct MemoryRecord<'a, T: AsRef<str>> {
    pub scope: &'a str,
    pub kind: &'a str,
    pub observed: &'a str,
    pub session: Option<&'a str>,
    /// The source this memory replaces; a link to the row itself is dropped.
    pub supersedes: Option<i64>,
    pub text: &'a str,
    pub tags: &'a [T],
    pub anchors: &'a [String],
    pub origin: &'a str,
    pub saved_at: i64,
    /// Whether a forgotten or superseded twin comes back; when false, any existing row is left alone.
    pub revive: bool,
    pub recurrence: RecurrenceState,
    /// Optional branch/worktree key scoping a `session` + `handoff` memory (#666).
    pub handoff_context: Option<&'a str>,
}

/// Store `m` in `tx`: a new source, or a retired twin revived at a new revision. Returns its source id, or `None` when a
/// live or pending row with the same path already exists (or a twin exists and `revive` is false). The caller has run
/// [`ensure_write_tables`] in this transaction.
pub(crate) fn write_memory_tx<T: AsRef<str>>(
    tx: &rusqlite::Transaction<'_>,
    m: &MemoryRecord<'_, T>,
) -> Result<Option<i64>> {
    anyhow::ensure!(
        m.kind != "session" || m.scope != "global",
        "session memories require a project scope"
    );
    let handoff = m
        .handoff_context
        .filter(|_| m.kind == "session" && m.tags.iter().any(|t| t.as_ref() == "handoff"));
    let path = scoped_path(m.scope, m.kind, m.text, handoff);
    let changed = tx.execute(
        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES(?1,?2,?3,1,'indexed','memory-v1') ON CONFLICT(path) DO UPDATE SET status='indexed',revision=sources.revision+1 WHERE sources.status NOT IN ('indexed','pending') AND ?4",
        params![memory_root(m.scope), path, hash(m.text.as_bytes()), m.revive],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    let id: i64 = tx.query_row("SELECT id FROM sources WHERE path=?1", [&path], |r| {
        r.get(0)
    })?;
    tx.execute("DELETE FROM chunks WHERE source_id=?1", [id])?;
    tx.execute(
        "INSERT OR REPLACE INTO memories VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            id,
            m.kind,
            m.scope,
            m.observed,
            m.session,
            m.supersedes.filter(|&old| old != id)
        ],
    )?;
    tx.execute("DELETE FROM memory_tags WHERE source_id=?1", [id])?;
    let mut insert_tag = tx.prepare_cached("INSERT INTO memory_tags VALUES(?1,?2)")?;
    for t in m.tags {
        insert_tag.execute(params![id, t.as_ref()])?;
    }
    drop(insert_tag);
    let guarded = m.tags.iter().any(|t| t.as_ref() == "guarded");
    match m.recurrence {
        RecurrenceState::Keep => {
            if guarded {
                crate::recurrence::sync_guarded_marker(tx, id, true)?;
            }
        }
        RecurrenceState::Reset => {
            if has_table(tx, "memory_recurrences")? {
                tx.execute("DELETE FROM memory_recurrences WHERE source_id=?1", [id])?;
            }
            if has_table(tx, "memory_guarded_at")? {
                tx.execute("DELETE FROM memory_guarded_at WHERE source_id=?1", [id])?;
            }
            crate::recurrence::sync_guarded_marker(tx, id, guarded)?;
        }
    }
    tx.execute("DELETE FROM memory_anchors WHERE source_id=?1", [id])?;
    let mut insert_anchor = tx.prepare_cached("INSERT INTO memory_anchors VALUES(?1,?2)")?;
    for a in m.anchors {
        insert_anchor.execute(params![id, a])?;
    }
    drop(insert_anchor);
    tx.execute(
        "INSERT OR REPLACE INTO memory_origin VALUES(?1,?2)",
        params![id, m.origin],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO memory_saved_at VALUES(?1,?2)",
        params![id, m.saved_at],
    )?;
    tx.execute(
        "DELETE FROM memory_handoff_context WHERE source_id=?1",
        [id],
    )?;
    if let Some(ctx) = handoff {
        tx.execute(
            "INSERT OR REPLACE INTO memory_handoff_context VALUES(?1,?2)",
            params![id, ctx],
        )?;
    }
    footnote_search::store::add_chunk(
        tx,
        id,
        &memory_heading(m.kind, m.scope, m.observed),
        None,
        1,
        m.text,
        "",
    )?;
    Ok(Some(id))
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

/// SQL scope parameter for an agent session's project: global memories plus that project's, or global alone without one.
fn session_scope(project: Option<&str>) -> String {
    project.map_or_else(String::new, crate::project_scope)
}

/// Source id of a memory an agent session may change: live (`indexed`), public, and global or in the session's project
/// (#534). Anything else, another project's memory, a pending proposal, a retired one or a handoff (another thread may own
/// it), reads as an unknown id.
pub(crate) fn agent_memory_source(
    c: &Connection,
    chunk: i64,
    project: Option<&str>,
) -> Result<i64> {
    let live = crate::scope::recall_where(ScopeFilter::GlobalOrNonEmpty("?2"), crate::has_tags(c)?);
    c.query_row(
        &format!("SELECT m.source_id FROM chunks c JOIN memories m ON m.source_id=c.source_id JOIN sources s ON s.id=m.source_id
                  WHERE c.id=?1 AND {live}"),
        params![chunk, session_scope(project)],
        |r| r.get(0),
    )
    .optional()?
    .with_context(|| format!("no agent memory with id {chunk}"))
}

/// Whether an agent session may read chunk `chunk` (#534, #804): a chunk with no memory row (corpus text) always;
/// a memory only when it is live, public, and global or in the session's project.
/// Session notes stored with `scope = "global"` are never readable by agents.
/// A keyed handoff (one with a `memory_handoff_context` row) is readable only when `handoff_context` matches it.
/// A legacy unkeyed handoff is readable only within its matching project scope.
pub fn agent_can_read(c: &Connection, chunk: i64, project: Option<&str>) -> Result<bool> {
    agent_can_read_in_context(c, chunk, project, None)
}

/// Like [`agent_can_read`], also enforcing the caller's workspace+thread `handoff_context` (#804).
pub fn agent_can_read_in_context(
    c: &Connection,
    chunk: i64,
    project: Option<&str>,
    handoff_context: Option<&str>,
) -> Result<bool> {
    let live = live_where(ScopeFilter::GlobalOrNonEmpty("?2"));
    let row: Option<(String, String, i64)> = c
        .query_row(
            "SELECT m.kind, m.scope, m.source_id FROM chunks c JOIN memories m ON m.source_id=c.source_id WHERE c.id=?1",
            [chunk],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((kind, scope, source_id)) = row else {
        return Ok(true);
    };
    let is_live_in_scope: bool = c.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM memories m JOIN sources s ON s.id=m.source_id WHERE m.source_id=?1 AND {live})"
        ),
        params![source_id, session_scope(project)],
        |r| r.get(0),
    )?;
    if !is_live_in_scope {
        return Ok(false);
    }
    if kind == "session" && scope == "global" {
        return Ok(false);
    }
    if kind == "session" && crate::has_handoff_context(c)? {
        let stored_ctx: Option<String> = c
            .query_row(
                "SELECT context FROM memory_handoff_context WHERE source_id=?1",
                [source_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(ctx) = stored_ctx {
            let caller_ctx = handoff_context.map(str::trim).filter(|s| !s.is_empty());
            return Ok(caller_ctx == Some(ctx.as_str()));
        }
    }
    Ok(true)
}

pub(crate) fn retire(c: &Connection, source: i64, status: &str) -> Result<()> {
    c.prepare_cached("UPDATE sources SET status=?2,revision=revision+1 WHERE id=?1")?
        .execute(params![source, status])?;
    Ok(())
}

pub(crate) fn source_status(c: &Connection, source: i64) -> Result<String> {
    Ok(
        c.query_row("SELECT status FROM sources WHERE id=?1", [source], |r| {
            r.get(0)
        })?,
    )
}

/// Source id and privacy flag of a live (`indexed`) memory from its chunk id (#479).
/// Rejects unknown ids (and `personal` ids when `agent` is true) via [`memory_source`],
/// and rejects any non-live status with one consistent message.
pub(crate) fn live_memory_source(c: &Connection, chunk: i64, agent: bool) -> Result<(i64, bool)> {
    let (source, private) = memory_source(c, chunk, agent)?;
    let status = source_status(c, source)?;
    anyhow::ensure!(
        status == "indexed",
        "memory {chunk} is not live (status: {status})"
    );
    Ok((source, private))
}

pub(crate) fn chunk_of(c: &Connection, source: i64) -> Result<i64> {
    Ok(c.query_row(
        "SELECT min(id) FROM chunks WHERE source_id=?1",
        [source],
        |r| r.get(0),
    )?)
}

/// Make a retired memory searchable again, at a new revision.
pub(crate) fn reindex(tx: &Connection, source: i64) -> Result<()> {
    tx.execute(
        "UPDATE sources SET status='indexed',revision=revision+1 WHERE id=?1",
        [source],
    )?;
    Ok(())
}
