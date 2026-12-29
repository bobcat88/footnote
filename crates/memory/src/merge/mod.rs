//! Merging several memories into one, with lineage, undo, and reviewed local usefulness feedback.

use super::{
    Connection, Context, MAX_ANCHORS, MAX_TAGS, MAX_TEXT, MEMORY_SCOPE, OptionalExtension,
    PUBLIC_MEMORY, Result, Value, chunk_of, has_table, json, lexical, now_secs, params, reindex,
    retire, source_status,
};
use crate::metadata::hydrate_chunked;
use crate::store_ops::{
    MemoryRecord, RecurrenceState, ensure_write_tables, memory_heading, memory_path,
    write_memory_tx,
};
use std::collections::{BTreeSet, HashMap, HashSet};

mod feedback;
pub use feedback::{
    CONSOLIDATION_SUGGESTIONS_TABLE, ConfirmRequest, ConsolidationAction, ConsolidationSuggestion,
    FeedbackCounts, FeedbackInput, FeedbackRecordOutcome, FeedbackSignal, FeedbackSummary,
    KeepAssessment, MIN_ACTIONABLE_FEEDBACK, MIN_NEW_EVIDENCE_AFTER_DECISION, ProposalReport,
    SELF_FEEDBACK_ORIGIN, SuggestionDecision, SuggestionStatus, SuppressedProposal,
    USEFULNESS_FEEDBACK_TABLE, classify_feedback, confirm_suggestion, feedback_summary,
    list_suggestions, propose_consolidation_suggestions, record_usefulness_feedback,
    reject_suggestion,
};

/// Lineage of merged memories (#694): one row per source a merged memory replaced. Created on first merge, like `memory_tags`.
const MERGES: &str = "CREATE TABLE IF NOT EXISTS memory_merges(merged_id INTEGER NOT NULL REFERENCES sources(id),source_id INTEGER NOT NULL REFERENCES sources(id),merged_at TEXT NOT NULL,PRIMARY KEY(merged_id,source_id)) WITHOUT ROWID;CREATE INDEX IF NOT EXISTS memory_merges_by_source ON memory_merges(source_id)";
/// Most memories one merge may replace.
pub const MAX_MERGE_GROUP: usize = 8;
const MAX_UNDO_DEPTH: usize = 8;

/// The merged memories (as source ids) that replaced `source`.
fn merged_of(c: &Connection, source: i64) -> Result<Vec<i64>> {
    if !has_table(c, "memory_merges")? {
        return Ok(vec![]);
    }
    let mut s = c.prepare(
        "SELECT merged_id FROM memory_merges WHERE source_id=?1 AND merged_id!=?1 ORDER BY 1",
    )?;
    Ok(s.query_map([source], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn sources_of(c: &Connection, merged: i64) -> Result<Vec<i64>> {
    let mut s = c.prepare(
        "SELECT source_id FROM memory_merges WHERE merged_id=?1 AND source_id!=?1 ORDER BY 1",
    )?;
    Ok(s.query_map([merged], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn is_reused_in_place(c: &Connection, merged: i64) -> Result<bool> {
    if !has_table(c, "memory_merges")? {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM memory_merges WHERE merged_id=?1 AND source_id=?1)",
        [merged],
        |r| r.get(0),
    )?)
}

/// Whether a merged memory that replaced `source` is live, directly or through later merges of it.
fn merge_is_live(c: &Connection, source: i64, depth: usize) -> Result<bool> {
    for m in merged_of(c, source)? {
        match source_status(c, m)?.as_str() {
            "indexed" => return Ok(true),
            "superseded" if depth < MAX_UNDO_DEPTH && merge_is_live(c, m, depth + 1)? => {
                return Ok(true);
            }
            _ => {}
        }
    }
    Ok(false)
}

/// Undo the live merges that replaced `source`: retire each merged memory and bring back the other sources it replaced.
/// Returns the merged memories retired and the chunk ids of the memories brought back, as ids of chunks.
pub(crate) fn undo_merges(
    tx: &Connection,
    source: i64,
    depth: usize,
) -> Result<(Vec<i64>, Vec<i64>)> {
    let (mut undone, mut restored) = (vec![], vec![]);
    for m in merged_of(tx, source)? {
        // A merged memory that a later merge replaced comes back first, so that merge is undone too.
        let mut status = source_status(tx, m)?;
        if status == "superseded" && depth < MAX_UNDO_DEPTH && merge_is_live(tx, m, depth)? {
            let (u, r) = undo_merges(tx, m, depth + 1)?;
            for id in u {
                restored.retain(|r_id| *r_id != id);
                if !undone.contains(&id) {
                    undone.push(id);
                }
            }
            for id in r {
                if !undone.contains(&id) && !restored.contains(&id) {
                    restored.push(id);
                }
            }
            // Refresh after recursion: undoing later merges may already have reindexed or retired `m`.
            status = source_status(tx, m)?;
        } else if status != "indexed" {
            continue;
        }
        if status != "indexed" && status != "superseded" {
            continue;
        }
        if is_reused_in_place(tx, m)? {
            if status == "superseded" {
                reindex(tx, m)?;
                let m_chunk = chunk_of(tx, m)?;
                if !undone.contains(&m_chunk) && !restored.contains(&m_chunk) {
                    restored.push(m_chunk);
                }
            }
            tx.execute(
                "DELETE FROM memory_merges WHERE merged_id=?1 AND source_id=?2",
                params![m, source],
            )?;
            continue;
        }
        let m_chunk = chunk_of(tx, m)?;
        retire(tx, m, "deleted")?;
        restored.retain(|id| *id != m_chunk);
        if !undone.contains(&m_chunk) {
            undone.push(m_chunk);
        }
        for sibling in sources_of(tx, m)? {
            if sibling != source && source_status(tx, sibling)? == "superseded" {
                reindex(tx, sibling)?;
                let sib_chunk = chunk_of(tx, sibling)?;
                if !undone.contains(&sib_chunk) && !restored.contains(&sib_chunk) {
                    restored.push(sib_chunk);
                }
            }
        }
    }
    Ok((undone, restored))
}

/// What a merge of several memories would store, checked against the database (#694).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePlan {
    pub scope: String,
    pub kind: String,
    /// The newest date among the sources.
    pub observed_at: String,
    /// The union of the sources' tags and code anchors, both sorted.
    pub tags: Vec<String>,
    pub anchors: Vec<String>,
    sources: Vec<i64>,
}

/// One live public memory, as a merge check reads it.
struct LiveMemory {
    source: i64,
    kind: String,
    scope: String,
    observed_at: String,
}

/// Everything a merge check reads about a set of chunk ids, loaded in at most five queries
/// however many ids there are (#978). Retired, personal and unknown ids are simply absent.
struct MergeFacts {
    memories: HashMap<i64, LiveMemory>,
    /// Tags and code anchors by source id.
    tags: HashMap<i64, Vec<String>>,
    anchors: HashMap<i64, Vec<String>>,
    /// Source ids present in `memory_handoff_context`.
    handoff_sources: HashSet<i64>,
}

impl MergeFacts {
    fn load(c: &Connection, ids: &[i64]) -> Result<Self> {
        let mut memories = HashMap::with_capacity(ids.len());
        hydrate_chunked(
            c,
            &[],
            ids,
            |ph| {
                format!(
                    "SELECT c.id,m.source_id,m.kind,{MEMORY_SCOPE},m.observed_at
                     FROM chunks c CROSS JOIN memories m ON m.source_id=c.source_id
                     CROSS JOIN sources s ON s.id=m.source_id
                     WHERE c.id IN ({ph}) AND s.status='indexed' AND {PUBLIC_MEMORY}"
                )
            },
            |r| {
                memories.insert(
                    r.get(0)?,
                    LiveMemory {
                        source: r.get(1)?,
                        kind: r.get(2)?,
                        scope: r.get(3)?,
                        observed_at: r.get(4)?,
                    },
                );
                Ok(())
            },
        )?;
        let sources: Vec<i64> = memories.values().map(|m| m.source).collect();
        let (mut has_tags, mut has_anchors, mut has_handoff_ctx) = (false, false, false);
        let mut tables = c.prepare_cached(
            "SELECT name FROM sqlite_master WHERE type='table'
               AND name IN ('memory_tags','memory_anchors','memory_handoff_context')",
        )?;
        for name in tables.query_map([], |r| r.get::<_, String>(0))? {
            match name?.as_str() {
                "memory_tags" => has_tags = true,
                "memory_anchors" => has_anchors = true,
                "memory_handoff_context" => has_handoff_ctx = true,
                _ => {}
            }
        }
        let labels = |present: bool, table: &str, column: &str| -> Result<_> {
            let mut out: HashMap<i64, Vec<String>> = HashMap::new();
            if present {
                hydrate_chunked(
                    c,
                    &[],
                    &sources,
                    |ph| {
                        format!("SELECT source_id,{column} FROM {table} WHERE source_id IN ({ph})")
                    },
                    |r| {
                        out.entry(r.get(0)?).or_default().push(r.get(1)?);
                        Ok(())
                    },
                )?;
            }
            Ok(out)
        };
        let tags = labels(has_tags, "memory_tags", "tag")?;
        let anchors = labels(has_anchors, "memory_anchors", "anchor")?;
        let mut handoff_sources = HashSet::new();
        if has_handoff_ctx {
            hydrate_chunked(
                c,
                &[],
                &sources,
                |ph| {
                    format!(
                        "SELECT source_id FROM memory_handoff_context WHERE source_id IN ({ph})"
                    )
                },
                |r| {
                    handoff_sources.insert(r.get(0)?);
                    Ok(())
                },
            )?;
        }
        Ok(Self {
            memories,
            tags,
            anchors,
            handoff_sources,
        })
    }

    /// The merge checks of [`plan_merge`] on loaded facts; `ids` are distinct and within the group limit.
    fn plan(&self, ids: &[i64]) -> Result<MergePlan> {
        let mut sources = Vec::with_capacity(ids.len());
        let mut head: Option<(&str, &str)> = None;
        let mut observed = "";
        for id in ids {
            let m = self
                .memories
                .get(id)
                .with_context(|| format!("memory {id} is not a live memory that can be merged"))?;
            let scope_trimmed = m.scope.trim();
            if scope_trimmed.eq_ignore_ascii_case("global") {
                anyhow::bail!("memory {id} is global; only project memories are merged");
            }
            if scope_trimmed.eq_ignore_ascii_case("user") {
                anyhow::bail!("memory {id} is user-scoped; only project memories are merged");
            }
            match head {
                None => head = Some((&m.scope, &m.kind)),
                Some((s, k)) => {
                    anyhow::ensure!(s == m.scope, "memories come from different scopes");
                    anyhow::ensure!(k == m.kind, "memories are of different kinds");
                }
            }
            observed = observed.max(m.observed_at.as_str());
            sources.push(m.source);
        }
        let (scope, kind) = head.context("no memory to merge")?;
        let union = |by_source: &HashMap<i64, Vec<String>>| -> Vec<String> {
            let set: BTreeSet<&String> = sources
                .iter()
                .filter_map(|s| by_source.get(s))
                .flatten()
                .collect();
            set.into_iter().cloned().collect()
        };
        let tags = union(&self.tags);
        // A merged memory carries no thread key, so a merged handoff would never be delivered.
        anyhow::ensure!(
            !tags.iter().any(|t| t == "handoff")
                && !sources.iter().any(|s| self.handoff_sources.contains(s)),
            "a handoff belongs to one thread and is not merged"
        );
        let anchors = union(&self.anchors);
        anyhow::ensure!(
            tags.len() <= MAX_TAGS,
            "the sources carry {} tags together; a memory holds {MAX_TAGS}",
            tags.len()
        );
        anyhow::ensure!(
            anchors.len() <= MAX_ANCHORS,
            "the sources carry {} code anchors together; a memory holds {MAX_ANCHORS}",
            anchors.len()
        );
        Ok(MergePlan {
            scope: scope.to_string(),
            kind: kind.to_string(),
            observed_at: observed.to_string(),
            tags,
            anchors,
            sources,
        })
    }
}

/// Check that `ids` (chunk ids) can be merged: 2 to `MAX_MERGE_GROUP` distinct live memories of one project scope and one kind.
/// Global and personal memories are never merged, whatever the caller asks. The union of tags and anchors must fit the limits
/// a memory has; the merge refuses rather than drop one.
pub fn plan_merge(c: &Connection, ids: &[i64]) -> Result<MergePlan> {
    anyhow::ensure!(
        (2..=MAX_MERGE_GROUP).contains(&ids.len()),
        "a merge takes 2 to {MAX_MERGE_GROUP} memories"
    );
    let mut seen = HashSet::new();
    anyhow::ensure!(
        ids.iter().all(|i| seen.insert(*i)),
        "a memory is listed twice"
    );
    MergeFacts::load(c, ids)?.plan(ids)
}

/// Execute a validated merge inside an existing write transaction (#694, #747).
pub(super) fn merge_in_tx(
    tx: &rusqlite::Transaction<'_>,
    ids: &[i64],
    text: &str,
) -> Result<Value> {
    let text = text.trim();
    anyhow::ensure!(
        !text.is_empty() && text.chars().count() <= MAX_TEXT,
        "the merged text is 1 to {MAX_TEXT} characters"
    );
    let (redacted_text, _) = footnote_core::redact::redact_secrets(text);
    let text = redacted_text.as_ref();
    let plan = plan_merge(tx, ids)?;
    ensure_write_tables(tx)?;
    tx.execute_batch(MERGES)?;
    // A merged memory keeps the label of any source an agent saved after an external read (#988).
    let mut external_origin: Option<String> = None;
    for source in &plan.sources {
        let origin: Option<String> = tx
            .query_row(
                "SELECT origin FROM memory_origin WHERE source_id=?1",
                [source],
                |r| r.get(0),
            )
            .optional()?;
        external_origin =
            external_origin.or(origin.filter(|o| o.starts_with(crate::metadata::EXTERNAL_ORIGIN)));
    }
    // New, or revived after an undone merge or a forget. A live memory with the same text is no obstacle when it is one
    // of the sources: the others fold into it (#629). Any other live twin means nothing to merge into.
    let written = write_memory_tx(
        tx,
        &MemoryRecord {
            scope: &plan.scope,
            kind: &plan.kind,
            observed: &plan.observed_at,
            session: None,
            supersedes: None,
            text,
            tags: &plan.tags,
            anchors: &plan.anchors,
            origin: "clean",
            saved_at: now_secs(),
            revive: true,
            recurrence: RecurrenceState::Reset,
            handoff_context: None,
        },
    )?;
    let is_new_or_revived = written.is_some();
    let mut had_prior_merges = false;
    let id = match written {
        Some(id) => id,
        None => {
            let own: Option<i64> = tx
                .query_row(
                    "SELECT id FROM sources WHERE path=?1",
                    [memory_path(&plan.scope, &plan.kind, text)],
                    |r| r.get(0),
                )
                .optional()?;
            let id = own
                .filter(|id| plan.sources.contains(id))
                .with_context(|| {
                    format!(
                        "a memory with exactly this text already exists in `{}`; nothing merged",
                        plan.scope
                    )
                })?;
            had_prior_merges = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_merges WHERE merged_id=?1)",
                [id],
                |r| r.get(0),
            )?;
            tx.execute("UPDATE sources SET revision=revision+1 WHERE id=?1", [id])?;
            tx.execute(
                "UPDATE memories SET observed_at=?2 WHERE source_id=?1",
                params![id, plan.observed_at],
            )?;
            tx.execute(
                "UPDATE chunks SET heading=?2 WHERE source_id=?1",
                params![
                    id,
                    memory_heading(&plan.kind, &plan.scope, &plan.observed_at)
                ],
            )?;
            // The surviving source takes the union of every source's tags and code anchors.
            if !plan.tags.is_empty() {
                let mut add =
                    tx.prepare_cached("INSERT OR IGNORE INTO memory_tags VALUES(?1,?2)")?;
                for tag in &plan.tags {
                    add.execute(params![id, tag])?;
                }
            }
            if !plan.anchors.is_empty() {
                let mut add =
                    tx.prepare_cached("INSERT OR IGNORE INTO memory_anchors VALUES(?1,?2)")?;
                for anchor in &plan.anchors {
                    add.execute(params![id, anchor])?;
                }
            }
            if plan.tags.iter().any(|t| t == "guarded") {
                crate::recurrence::sync_guarded_marker(tx, id, true)?;
            }
            id
        }
    };
    if let Some(origin) = &external_origin {
        tx.execute(
            "INSERT OR REPLACE INTO memory_origin VALUES(?1,?2)",
            params![id, origin],
        )?;
    }
    if is_new_or_revived {
        // A newly created or revived source must not retain stale superseded ancestors from a prior life.
        tx.execute("DELETE FROM memory_merges WHERE merged_id=?1", [id])?;
    } else {
        // Keep prior superseded ancestors intact when reusing an existing merged memory id (#691);
        // only drop stale links whose source is no longer superseded (e.g. after an undo).
        tx.execute(
            "DELETE FROM memory_merges WHERE merged_id=?1
               AND source_id!=?1
               AND NOT EXISTS (SELECT 1 FROM sources s
                   WHERE s.id=memory_merges.source_id AND s.status='superseded')",
            [id],
        )?;
        if !had_prior_merges {
            tx.execute(
                "INSERT OR REPLACE INTO memory_merges VALUES(?1,?1,date('now'))",
                [id],
            )?;
        }
    }
    let mut lineage =
        tx.prepare_cached("INSERT OR REPLACE INTO memory_merges VALUES(?1,?2,date('now'))")?;
    for source in plan.sources.iter().filter(|s| **s != id) {
        retire(tx, *source, "superseded")?;
        lineage.execute(params![id, source])?;
    }
    let chunk = chunk_of(tx, id)?;
    Ok(
        json!({"merged": chunk, "from": ids, "scope": plan.scope, "kind": plan.kind,
              "tags": plan.tags, "code": plan.anchors}),
    )
}

/// Replace the memories `ids` (chunk ids) by one memory with `text`, in their scope: it carries the union of their tags and
/// code anchors, and they are retired as `superseded` (#694). `restore` on any of them undoes the merge.
pub fn merge(c: &mut Connection, ids: &[i64], text: &str) -> Result<Value> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let report = merge_in_tx(&tx, ids, text)?;
    tx.commit()?;
    let _ = lexical::sync(c);
    Ok(report)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod handoff_merge_tests {
    use super::*;

    #[test]
    fn plan_merge_and_merge_reject_keyed_handoff_without_tag() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        let keyed = crate::remember_in_context(
            &mut c,
            &json!([{
                "kind": "session",
                "scope": "alpha",
                "text": "keyed handoff body",
                "observed_at": "2026-12-01",
                "tags": ["handoff"]
            }]),
            &[],
            "cli",
            Some("alpha"),
            Some("wt-merge-keyed"),
        )
        .unwrap();
        let other = crate::write::remember(
            &mut c,
            &json!([{
                "kind": "session",
                "scope": "alpha",
                "text": "plain session note",
                "observed_at": "2026-12-02"
            }]),
            &[],
            "cli",
        )
        .unwrap();
        let keyed_id = keyed["stored"][0]["id"].as_i64().unwrap();
        let other_id = other["stored"][0]["id"].as_i64().unwrap();
        let keyed_source: i64 = c
            .query_row(
                "SELECT source_id FROM chunks WHERE id=?1",
                [keyed_id],
                |r| r.get(0),
            )
            .unwrap();
        // Remove the tag so only memory_handoff_context identifies it as a handoff.
        c.execute(
            "DELETE FROM memory_tags WHERE source_id=?1 AND tag='handoff'",
            [keyed_source],
        )
        .unwrap();

        let err = plan_merge(&c, &[keyed_id, other_id]).unwrap_err();
        assert!(err.to_string().contains("handoff belongs to one thread"));
        let err = merge(&mut c, &[keyed_id, other_id], "merged body").unwrap_err();
        assert!(err.to_string().contains("handoff belongs to one thread"));
    }

    #[test]
    fn plan_merge_and_merge_reject_legacy_user_scope() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        for raw_scope in ["user", " User "] {
            let saved = crate::write::remember(
                &mut c,
                &json!([
                    {"kind": "fact", "scope": "alpha", "text": format!("legacy {raw_scope} one"), "observed_at": "2026-12-01"},
                    {"kind": "fact", "scope": "alpha", "text": format!("legacy {raw_scope} two"), "observed_at": "2026-12-02"},
                ]),
                &[],
                "cli",
            )
            .unwrap();
            let id_a = saved["stored"][0]["id"].as_i64().unwrap();
            let id_b = saved["stored"][1]["id"].as_i64().unwrap();
            for id in [id_a, id_b] {
                c.execute(
                    "UPDATE memories SET scope=?2 WHERE source_id=(SELECT source_id FROM chunks WHERE id=?1)",
                    params![id, raw_scope],
                )
                .unwrap();
            }
            let err = plan_merge(&c, &[id_a, id_b]).unwrap_err().to_string();
            assert!(
                err.contains("only project memories are merged"),
                "{raw_scope:?}: {err}"
            );
            let err = merge(&mut c, &[id_a, id_b], "merged body")
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("only project memories are merged"),
                "{raw_scope:?}: {err}"
            );
        }
    }
}
