//! The one write path of a memory row and the lifecycle helpers around it (#437).
//!
//! `remember`, `merge` and `supersede_memory` store a memory through [`write_memory_tx`], so the path hash, the heading and
//! every side table (`memories`, tags, anchors, origin, `memory_saved_at`, the guarded marker) are written the same way.

use super::{
    ANCHORS, Connection, Context, HANDOFF_CONTEXT, MEMORY_SCOPE, ORIGINS, OptionalExtension,
    PREFIX, PUBLIC_MEMORY, Result, SAVED_AT, ScopeFilter, TAGS, has_table, hash, live_where,
    params,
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

/// Total objects created by [`ensure_write_tables`] + [`crate::metadata::ensure_candidate_generation`]:
/// 6 tables (`memory_tags`, `memory_anchors`, `memory_origin`, `memory_saved_at`,
/// `memory_handoff_context`, `memory_candidate_generation`), 5 indexes (`memory_tags_by_tag`,
/// `memory_anchors_by_anchor`, `memory_anchors_by_anchor_nocase`,
/// `memory_handoff_context_by_ctx`, `memory_session`), and 22 candidate-generation triggers: the 12 on
/// `memories`, `sources`, `chunks` and `memory_tags`, plus the 10 the hot index also needs (`trg_cand_gen_mem_ses`
/// and the insert, update and delete triggers on `memory_anchors`, `memory_handoff_context` and `memory_origin`).
const WRITE_SCHEMA_OBJECT_COUNT: i64 = 33;

/// Create the side tables and indexes a memory write fills; they are created on first write, not by a schema version.
/// Performs one cached `sqlite_master` check so steady-state writes execute zero DDL.
pub(crate) fn ensure_write_tables(tx: &Connection) -> Result<()> {
    let ready: i64 = tx
        .prepare_cached(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE (type='table' AND name IN (\
                 'memory_tags','memory_anchors','memory_origin','memory_saved_at',\
                 'memory_handoff_context','memory_candidate_generation'\
             )) \
             OR (type='index' AND name IN (\
                 'memory_tags_by_tag','memory_anchors_by_anchor',\
                 'memory_anchors_by_anchor_nocase','memory_handoff_context_by_ctx',\
                 'memory_session'\
             )) \
             OR (type='trigger' AND name IN (\
                 'trg_cand_gen_mem_ins','trg_cand_gen_mem_upd','trg_cand_gen_mem_del',\
                 'trg_cand_gen_src_ins','trg_cand_gen_src_upd','trg_cand_gen_src_del',\
                 'trg_cand_gen_chk_ins','trg_cand_gen_chk_upd','trg_cand_gen_chk_del',\
                 'trg_cand_gen_tag_ins','trg_cand_gen_tag_upd','trg_cand_gen_tag_del',\
                 'trg_cand_gen_mem_ses',\
                 'trg_cand_gen_anc_ins','trg_cand_gen_anc_upd','trg_cand_gen_anc_del',\
                 'trg_cand_gen_hc_ins','trg_cand_gen_hc_upd','trg_cand_gen_hc_del',\
                 'trg_cand_gen_org_ins','trg_cand_gen_org_upd','trg_cand_gen_org_del'\
             ))",
        )?
        .query_row([], |r| r.get(0))?;
    if ready == WRITE_SCHEMA_OBJECT_COUNT {
        return Ok(());
    }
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
    let Some((source_id, _, is_revival)) = write_memory_tx_with_chunk(tx, m)? else {
        return Ok(None);
    };
    if is_revival {
        clear_incoming_supersedes(tx, source_id)?;
    }
    Ok(Some(source_id))
}

/// Like [`write_memory_tx`], also returning the inserted chunk id directly from `last_insert_rowid()`
/// and whether an existing retired source was revived (`revision > 1`). Callers that keep the row
/// live must call [`clear_incoming_supersedes`] when `is_revival` is `true`; callers holding it
/// as `pending` must defer that until approval (`reindex`).
pub(crate) fn write_memory_tx_with_chunk<T: AsRef<str>>(
    tx: &rusqlite::Transaction<'_>,
    m: &MemoryRecord<'_, T>,
) -> Result<Option<(i64, i64, bool)>> {
    anyhow::ensure!(
        m.kind != "session" || m.scope != "global",
        "session memories require a project scope"
    );
    let handoff = m
        .handoff_context
        .filter(|_| m.kind == "session" && m.tags.iter().any(|t| t.as_ref() == "handoff"));
    let path = scoped_path(m.scope, m.kind, m.text, handoff);
    let Some((id, revision)) = tx
        .prepare_cached(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) \
             VALUES(?1,?2,?3,1,'indexed','memory-v1') \
             ON CONFLICT(path) DO UPDATE SET status='indexed',revision=sources.revision+1 \
             WHERE sources.status NOT IN ('indexed','pending') AND ?4 \
             RETURNING id, revision",
        )?
        .query_row(
            params![
                memory_root(m.scope),
                path,
                hash(m.text.as_bytes()),
                m.revive
            ],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let is_revival = revision > 1;
    if is_revival {
        tx.prepare_cached("DELETE FROM chunks WHERE source_id=?1")?
            .execute([id])?;
    }
    tx.prepare_cached("INSERT OR REPLACE INTO memories VALUES(?1,?2,?3,?4,?5,?6)")?
        .execute(params![
            id,
            m.kind,
            m.scope,
            m.observed,
            m.session,
            m.supersedes.filter(|&old| old != id)
        ])?;
    if is_revival {
        tx.prepare_cached("DELETE FROM memory_tags WHERE source_id=?1")?
            .execute([id])?;
    }
    if !m.tags.is_empty() {
        let mut insert_tag = tx.prepare_cached("INSERT INTO memory_tags VALUES(?1,?2)")?;
        for t in m.tags {
            insert_tag.execute(params![id, t.as_ref()])?;
        }
    }
    let guarded = m.tags.iter().any(|t| t.as_ref() == "guarded");
    match m.recurrence {
        RecurrenceState::Keep => {
            if guarded {
                crate::recurrence::sync_guarded_marker(tx, id, true)?;
            }
        }
        RecurrenceState::Reset => {
            if has_table(tx, "memory_recurrences")? {
                tx.prepare_cached("DELETE FROM memory_recurrences WHERE source_id=?1")?
                    .execute([id])?;
            }
            if has_table(tx, "memory_guarded_at")? {
                tx.prepare_cached("DELETE FROM memory_guarded_at WHERE source_id=?1")?
                    .execute([id])?;
            }
            crate::recurrence::sync_guarded_marker(tx, id, guarded)?;
        }
    }
    if is_revival {
        tx.prepare_cached("DELETE FROM memory_anchors WHERE source_id=?1")?
            .execute([id])?;
    }
    if !m.anchors.is_empty() {
        let mut insert_anchor = tx.prepare_cached("INSERT INTO memory_anchors VALUES(?1,?2)")?;
        for a in m.anchors {
            insert_anchor.execute(params![id, a])?;
        }
    }
    tx.prepare_cached("INSERT OR REPLACE INTO memory_origin VALUES(?1,?2)")?
        .execute(params![id, m.origin])?;
    tx.prepare_cached("INSERT OR REPLACE INTO memory_saved_at VALUES(?1,?2)")?
        .execute(params![id, m.saved_at])?;
    if is_revival {
        tx.prepare_cached("DELETE FROM memory_handoff_context WHERE source_id=?1")?
            .execute([id])?;
    }
    if let Some(ctx) = handoff {
        tx.prepare_cached("INSERT OR REPLACE INTO memory_handoff_context VALUES(?1,?2)")?
            .execute(params![id, ctx])?;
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
    let chunk_id = tx.last_insert_rowid();
    Ok(Some((id, chunk_id, is_revival)))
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
    let live = crate::scope::recall_where_with_handoff(
        ScopeFilter::GlobalOrNonEmpty("?2"),
        crate::has_tags(c)?,
        crate::has_handoff_context(c)?,
    );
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
    let (context, join) = if crate::has_handoff_context(c)? {
        (
            "h.context",
            "LEFT JOIN memory_handoff_context h ON h.source_id=m.source_id",
        )
    } else {
        ("NULL", "")
    };
    let row: Option<(bool, Option<String>)> = c
        .prepare_cached(&format!(
            "SELECT coalesce({live},0) AND NOT (m.kind='session' AND {MEMORY_SCOPE}='global'), {context}
             FROM chunks c JOIN memories m ON m.source_id=c.source_id LEFT JOIN sources s ON s.id=m.source_id {join}
             WHERE c.id=?1"
        ))?
        .query_row(params![chunk, session_scope(project)], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    Ok(match row {
        None => true,
        Some((false, _)) => false,
        Some((true, None)) => true,
        Some((true, Some(stored))) => {
            handoff_context.map(str::trim).filter(|s| !s.is_empty()) == Some(stored.as_str())
        }
    })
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

/// Drop the links of the memories that replaced `source`: it was brought back, so none of them outranks it any more.
/// A pending correction keeps its link, because approving it must still retire `source`.
pub(crate) fn clear_incoming_supersedes(tx: &Connection, source: i64) -> Result<()> {
    tx.prepare_cached(
        "UPDATE memories SET supersedes=NULL
         WHERE supersedes=?1 AND source_id NOT IN (SELECT id FROM sources WHERE status='pending')",
    )?
    .execute([source])?;
    Ok(())
}

/// Make a retired memory searchable again, at a new revision.
pub(crate) fn reindex(tx: &Connection, source: i64) -> Result<()> {
    tx.execute(
        "UPDATE sources SET status='indexed',revision=revision+1 WHERE id=?1",
        [source],
    )?;
    clear_incoming_supersedes(tx, source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{json, remember};
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const HOT_INDEX_EXTRA_TRIGGERS: [&str; 11] = [
        "trg_cand_gen_mem_ses",
        "trg_cand_gen_mem_sup",
        "trg_cand_gen_anc_ins",
        "trg_cand_gen_anc_upd",
        "trg_cand_gen_anc_del",
        "trg_cand_gen_hc_ins",
        "trg_cand_gen_hc_upd",
        "trg_cand_gen_hc_del",
        "trg_cand_gen_org_ins",
        "trg_cand_gen_org_upd",
        "trg_cand_gen_org_del",
    ];

    /// A file-backed database as written before the hot-index triggers: every older object, none of the extra triggers.
    fn legacy_db(dir: &std::path::Path) -> Result<Connection> {
        let mut c = footnote_search::store::open(&dir.join("mem.db"), true)?;
        let items = json!([{"kind":"fact","scope":"proj","observed_at":"2026-12-01","text":"A legacy fact."}]);
        remember(&mut c, &items, &[], "cli")?;
        for name in HOT_INDEX_EXTRA_TRIGGERS {
            c.execute_batch(&format!("DROP TRIGGER {name}"))?;
        }
        Ok(c)
    }

    fn generation_triggers(c: &Connection) -> Result<i64> {
        Ok(c.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name LIKE 'trg_cand_gen_%'",
            [],
            |r| r.get(0),
        )?)
    }

    /// The number of `CREATE` statements [`ensure_write_tables`] runs on `c`.
    fn creates_run_by_ensure(c: &mut Connection) -> Result<usize> {
        let creates = Arc::new(AtomicUsize::new(0));
        let seen = creates.clone();
        c.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |e: TraceEvent<'_>| {
                if let TraceEvent::Stmt(_, sql) = e
                    && sql.trim_start().starts_with("CREATE")
                {
                    seen.fetch_add(1, Ordering::Relaxed);
                }
            }),
        )?;
        let ensured = ensure_write_tables(c);
        c.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)?;
        ensured?;
        Ok(creates.load(Ordering::Relaxed))
    }

    #[test]
    fn ensure_write_tables_installs_missing_hot_index_triggers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = legacy_db(dir.path())?;
        assert_eq!(generation_triggers(&c)?, 12);
        assert!(!crate::hot_index::warm_hot_index(&c));

        ensure_write_tables(&c)?;

        assert_eq!(generation_triggers(&c)?, 23);
        assert!(crate::hot_index::warm_hot_index(&c));
        Ok(())
    }

    #[test]
    fn ensure_write_tables_runs_no_ddl_once_complete() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut c = legacy_db(dir.path())?;
        assert!(creates_run_by_ensure(&mut c)? > 0, "the upgrade is traced");
        let version =
            |c: &Connection| c.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0));
        let upgraded = version(&c)?;

        assert_eq!(creates_run_by_ensure(&mut c)?, 0);
        assert_eq!(version(&c)?, upgraded);
        Ok(())
    }
}
