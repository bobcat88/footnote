//! Merging several memories into one, with lineage and undo.

use super::{
    Connection, Context, MAX_ANCHORS, MAX_TAGS, MAX_TEXT, MEMORY_SCOPE, OptionalExtension,
    PUBLIC_MEMORY, Result, Value, chunk_of, has_table, json, lexical, now_secs, params, reindex,
    retire, source_status,
};
use crate::store_ops::{
    MemoryRecord, RecurrenceState, ensure_write_tables, memory_heading, memory_path,
    write_memory_tx,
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

fn sources_of(c: &Connection, merged: i64) -> Result<Vec<i64>> {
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
        let status = source_status(tx, m)?;
        if status == "superseded" && depth < MAX_UNDO_DEPTH && merge_is_live(tx, m, depth)? {
            let (u, r) = undo_merges(tx, m, depth + 1)?;
            undone.extend(u);
            restored.extend(r);
        } else if status != "indexed" {
            continue;
        }
        if is_reused_in_place(tx, m)? {
            tx.execute(
                "DELETE FROM memory_merges WHERE merged_id=?1 AND source_id=?2",
                params![m, source],
            )?;
            continue;
        }
        retire(tx, m, "deleted")?;
        undone.push(chunk_of(tx, m)?);
        for sibling in sources_of(tx, m)? {
            if sibling != source && source_status(tx, sibling)? == "superseded" {
                reindex(tx, sibling)?;
                restored.push(chunk_of(tx, sibling)?);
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

/// Check that `ids` (chunk ids) can be merged: 2 to `MAX_MERGE_GROUP` distinct live memories of one project scope and one kind.
/// Global and personal memories are never merged, whatever the caller asks. The union of tags and anchors must fit the limits
/// a memory has; the merge refuses rather than drop one.
pub fn plan_merge(c: &Connection, ids: &[i64]) -> Result<MergePlan> {
    anyhow::ensure!(
        (2..=MAX_MERGE_GROUP).contains(&ids.len()),
        "a merge takes 2 to {MAX_MERGE_GROUP} memories"
    );
    let mut seen = std::collections::HashSet::new();
    anyhow::ensure!(
        ids.iter().all(|i| seen.insert(*i)),
        "a memory is listed twice"
    );
    let mut sources = Vec::new();
    let mut head: Option<(String, String)> = None;
    let mut observed = String::new();
    let mut memory = c.prepare_cached(&format!(
        "SELECT m.source_id,m.kind,{MEMORY_SCOPE},m.observed_at FROM chunks c JOIN memories m ON m.source_id=c.source_id
         JOIN sources s ON s.id=m.source_id WHERE c.id=?1 AND s.status='indexed' AND {PUBLIC_MEMORY}"
    ))?;
    for id in ids {
        let (source, kind, scope, date) = memory
            .query_row([id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .optional()?
            .with_context(|| format!("memory {id} is not a live memory that can be merged"))?;
        anyhow::ensure!(
            scope != "global",
            "memory {id} is global; only project memories are merged"
        );
        match &head {
            None => head = Some((scope, kind)),
            Some((s, k)) => {
                anyhow::ensure!(*s == scope, "memories come from different scopes");
                anyhow::ensure!(*k == kind, "memories are of different kinds");
            }
        }
        observed = observed.max(date);
        sources.push(source);
    }
    drop(memory);
    let (scope, kind) = head.context("no memory to merge")?;
    let union = |table: &str, column: &str| -> Result<Vec<String>> {
        if !has_table(c, table)? {
            return Ok(vec![]);
        }
        let mut out = std::collections::BTreeSet::new();
        let mut s =
            c.prepare_cached(&format!("SELECT {column} FROM {table} WHERE source_id=?1"))?;
        for source in &sources {
            for v in s.query_map([source], |r| r.get::<_, String>(0))? {
                out.insert(v?);
            }
        }
        Ok(out.into_iter().collect())
    };
    let tags = union("memory_tags", "tag")?;
    // A merged memory carries no thread key, so a merged handoff would never be delivered.
    anyhow::ensure!(
        !tags.iter().any(|t| t == "handoff"),
        "a handoff belongs to one thread and is not merged"
    );
    let anchors = union("memory_anchors", "anchor")?;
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
        scope,
        kind,
        observed_at: observed,
        tags,
        anchors,
        sources,
    })
}

/// Replace the memories `ids` (chunk ids) by one memory with `text`, in their scope: it carries the union of their tags and
/// code anchors, and they are retired as `superseded` (#694). `restore` on any of them undoes the merge.
pub fn merge(c: &mut Connection, ids: &[i64], text: &str) -> Result<Value> {
    let text = text.trim();
    anyhow::ensure!(
        !text.is_empty() && text.chars().count() <= MAX_TEXT,
        "the merged text is 1 to {MAX_TEXT} characters"
    );
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let plan = plan_merge(&tx, ids)?;
    ensure_write_tables(&tx)?;
    tx.execute_batch(MERGES)?;
    // New, or revived after an undone merge or a forget. A live memory with the same text is no obstacle when it is one
    // of the sources: the others fold into it (#629). Any other live twin means nothing to merge into.
    let written = write_memory_tx(
        &tx,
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
            for tag in &plan.tags {
                tx.execute(
                    "INSERT INTO memory_tags SELECT ?1,?2 WHERE NOT EXISTS (SELECT 1 FROM memory_tags WHERE source_id=?1 AND tag=?2)",
                    params![id, tag],
                )?;
            }
            for anchor in &plan.anchors {
                tx.execute(
                    "INSERT INTO memory_anchors SELECT ?1,?2 WHERE NOT EXISTS (SELECT 1 FROM memory_anchors WHERE source_id=?1 AND anchor=?2)",
                    params![id, anchor],
                )?;
            }
            if plan.tags.iter().any(|t| t == "guarded") {
                crate::recurrence::sync_guarded_marker(&tx, id, true)?;
            }
            id
        }
    };
    if is_new_or_revived {
        // A newly created or revived source must not retain stale superseded ancestors from a prior life.
        tx.execute("DELETE FROM memory_merges WHERE merged_id=?1", [id])?;
    } else {
        // Keep prior superseded ancestors intact when reusing an existing merged memory id (#691);
        // only drop stale links whose source is no longer superseded (e.g. after an undo).
        tx.execute(
            "DELETE FROM memory_merges WHERE merged_id=?1
               AND source_id!=?1
               AND source_id NOT IN (SELECT id FROM sources WHERE status='superseded')",
            [id],
        )?;
        if !had_prior_merges {
            tx.execute(
                "INSERT OR REPLACE INTO memory_merges VALUES(?1,?1,date('now'))",
                [id],
            )?;
        }
    }
    for source in plan.sources.iter().filter(|s| **s != id) {
        retire(&tx, *source, "superseded")?;
        tx.execute(
            "INSERT OR REPLACE INTO memory_merges VALUES(?1,?2,date('now'))",
            params![id, source],
        )?;
    }
    let chunk = chunk_of(&tx, id)?;
    tx.commit()?;
    let _ = lexical::sync(c);
    Ok(
        json!({"merged": chunk, "from": ids, "scope": plan.scope, "kind": plan.kind,
              "tags": plan.tags, "code": plan.anchors}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::{forget, remember, restore};

    fn test_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        (dir, c)
    }

    #[test]
    fn reviving_deleted_merged_source_clears_stale_ancestor_links() {
        let (_dir, mut c) = test_db();
        let saved = remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "alpha", "text": "old source X", "observed_at": "2026-11-01"},
                {"kind": "fact", "scope": "alpha", "text": "old source Y", "observed_at": "2026-11-01"},
                {"kind": "fact", "scope": "alpha", "text": "new source A", "observed_at": "2026-12-01"},
                {"kind": "fact", "scope": "alpha", "text": "new source B", "observed_at": "2026-12-01"},
            ]),
            &[],
            "cli",
        )
        .unwrap();
        let ids: Vec<i64> = saved["stored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_i64().unwrap())
            .collect();
        let m1 = merge(&mut c, &[ids[0], ids[1]], "Combined fact text.").unwrap()["merged"]
            .as_i64()
            .unwrap();
        forget(&mut c, m1).unwrap();

        let m2 = merge(&mut c, &[ids[2], ids[3]], "Combined fact text.").unwrap()["merged"]
            .as_i64()
            .unwrap();
        let merged_src: i64 = c
            .query_row("SELECT source_id FROM chunks WHERE id=?1", [m2], |r| {
                r.get(0)
            })
            .unwrap();
        let linked = sources_of(&c, merged_src).unwrap();
        assert_eq!(
            linked.len(),
            2,
            "revived merged memory must not retain stale superseded ancestors: {linked:?}"
        );
    }

    #[test]
    fn reusing_live_source_updates_metadata_and_restore_preserves_it() {
        let (_dir, mut c) = test_db();
        let saved = remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "alpha", "text": "Canonical pool size is 64.", "observed_at": "2026-11-01"},
                {"kind": "fact", "scope": "alpha", "text": "Pool size is sixty-four.", "observed_at": "2026-12-01"},
            ]),
            &[],
            "cli",
        )
        .unwrap();
        let id_a = saved["stored"][0]["id"].as_i64().unwrap();
        let id_b = saved["stored"][1]["id"].as_i64().unwrap();
        let src_a: i64 = c
            .query_row("SELECT source_id FROM chunks WHERE id=?1", [id_a], |r| {
                r.get(0)
            })
            .unwrap();
        let rev_before: i64 = c
            .query_row("SELECT revision FROM sources WHERE id=?1", [src_a], |r| {
                r.get(0)
            })
            .unwrap();

        let res = merge(&mut c, &[id_a, id_b], "Canonical pool size is 64.").unwrap();
        assert_eq!(res["merged"].as_i64().unwrap(), id_a);

        let (obs_after, heading_after, rev_after): (String, String, i64) = c
            .query_row(
                "SELECT m.observed_at, ch.heading, s.revision
                 FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks ch ON ch.source_id=s.id
                 WHERE s.id=?1",
                [src_a],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(obs_after, "2026-12-01");
        assert!(heading_after.contains("2026-12-01"), "{heading_after}");
        assert!(rev_after > rev_before, "revision should increment");

        // Second in-place merge reusing standalone `id_a` must keep self-reuse marker `(src_a, src_a)`.
        let third = remember(
            &mut c,
            &json!([
                {"kind": "fact", "scope": "alpha", "text": "Pool size equals 64.", "observed_at": "2026-12-02"}
            ]),
            &[],
            "cli",
        )
        .unwrap();
        let id_c = third["stored"][0]["id"].as_i64().unwrap();
        let res2 = merge(&mut c, &[id_a, id_c], "Canonical pool size is 64.").unwrap();
        assert_eq!(res2["merged"].as_i64().unwrap(), id_a);

        restore(&mut c, id_c).unwrap();
        assert_eq!(source_status(&c, src_a).unwrap(), "indexed");
        restore(&mut c, id_b).unwrap();
        assert_eq!(source_status(&c, src_a).unwrap(), "indexed");
    }
}
