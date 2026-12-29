//! The reversible anchor and lifecycle actions on a live public memory (#86): re-anchor, undo,
//! supersede and archive. None of them touches `personal` memories.

use crate::store_ops::ensure_write_tables;
use crate::write::{
    SaveBatch, ensure_memory_db, parse_remember_item_preserving_scope, post_commit_enrich,
};
use crate::{
    ANCHORS, Connection, Context, MAX_TEXT, MEMORY_SCOPE, OptionalExtension, PathBuf, Result,
    Value, anchor, anchors_for_ids, bail, has_handoff_context, has_table, json, lexical,
    live_memory_source, params, retire, tags_of,
};

/// Reversible audit log for `--reanchor` operations (#86). Created on first write, like `memory_anchors`.
const ANCHOR_HISTORY: &str = "CREATE TABLE IF NOT EXISTS memory_anchor_history(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),old_anchor TEXT NOT NULL,new_anchor TEXT NOT NULL,had_new INTEGER NOT NULL DEFAULT 0,changed_at TEXT NOT NULL);CREATE INDEX IF NOT EXISTS memory_anchor_history_by_source ON memory_anchor_history(source_id,id)";

/// One immediate transaction on a live public memory, shared by every action here.
///
/// `begin` runs `live_memory_source` (which refuses personal, retired and missing memories) inside
/// the transaction, so the liveness check, every read and every write share it and the memory cannot
/// change between them. Dropping the guard without `commit` rolls everything back. It derefs to the
/// transaction.
struct LiveMemoryTx<'c> {
    tx: rusqlite::Transaction<'c>,
    source: i64,
}

impl<'c> LiveMemoryTx<'c> {
    fn begin(c: &'c mut Connection, id: i64) -> Result<Self> {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::metadata::ensure_candidate_generation(&tx)?;
        let (source, _) = live_memory_source(&tx, id, true)?;
        Ok(Self { tx, source })
    }

    fn commit(self) -> Result<()> {
        Ok(self.tx.commit()?)
    }
}

impl<'c> std::ops::Deref for LiveMemoryTx<'c> {
    type Target = rusqlite::Transaction<'c>;

    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

/// Safely replace one code anchor on a live public memory with a new anchor (#86).
/// Records history in `memory_anchor_history` so `undo_reanchor` (or swapping `from`/`to`) reverses it cleanly.
/// Never touches `personal` memories.
pub fn reanchor(c: &mut Connection, id: i64, from: &str, to: &str) -> Result<Value> {
    let from = anchor(from).context("`--from` must be a valid anchor of 1 to 300 characters")?;
    let to = anchor(to).context("`--to` must be a valid anchor of 1 to 300 characters")?;
    anyhow::ensure!(
        from != to,
        "`--from` and `--to` are the same anchor ({from})"
    );

    let live = LiveMemoryTx::begin(c, id)?;
    let source = live.source;
    live.execute_batch(ANCHORS)?;
    live.execute_batch(ANCHOR_HISTORY)?;

    let had_from: bool = live.query_row(
        "SELECT EXISTS(SELECT 1 FROM memory_anchors WHERE source_id=?1 AND anchor=?2)",
        params![source, &from],
        |r| r.get(0),
    )?;
    anyhow::ensure!(had_from, "memory {id} does not have anchor {from:?}");

    let had_new: bool = live.query_row(
        "SELECT EXISTS(SELECT 1 FROM memory_anchors WHERE source_id=?1 AND anchor=?2)",
        params![source, &to],
        |r| r.get(0),
    )?;
    live.execute(
        "DELETE FROM memory_anchors WHERE source_id=?1 AND anchor=?2",
        params![source, &from],
    )?;
    live.execute(
        "INSERT OR IGNORE INTO memory_anchors(source_id, anchor) VALUES(?1, ?2)",
        params![source, &to],
    )?;
    live.execute(
        "INSERT INTO memory_anchor_history(source_id, old_anchor, new_anchor, had_new, changed_at)
         VALUES(?1, ?2, ?3, ?4, date('now'))",
        params![source, &from, &to, i64::from(had_new)],
    )?;
    live.execute(
        "UPDATE sources SET revision=revision+1 WHERE id=?1",
        [source],
    )?;
    live.commit()?;

    let anchors = anchors_for_ids(c, &[id])?.remove(&id).unwrap_or_default();
    Ok(json!({
        "action": "reanchor",
        "id": id,
        "from": from,
        "to": to,
        "anchors": anchors,
        "reversible_by": format!("footnote memory-clean --undo-reanchor {id}"),
    }))
}

/// Undo the most recent `reanchor` on a live public memory, restoring its exact previous anchor set (#86).
/// Never touches `personal` memories.
pub fn undo_reanchor(c: &mut Connection, id: i64) -> Result<Value> {
    let live = LiveMemoryTx::begin(c, id)?;
    let source = live.source;
    if !has_table(&live, "memory_anchor_history")? {
        bail!("memory {id} has no re-anchor change to undo");
    }
    let last: Option<(i64, String, String, i64)> = live
        .query_row(
            "SELECT id, old_anchor, new_anchor, had_new
             FROM memory_anchor_history
             WHERE source_id=?1
             ORDER BY id DESC LIMIT 1",
            [source],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((hist_id, old_anchor, new_anchor, had_new)) = last else {
        bail!("memory {id} has no re-anchor change to undo");
    };
    live.execute_batch(ANCHORS)?;
    if had_new == 0 {
        live.execute(
            "DELETE FROM memory_anchors WHERE source_id=?1 AND anchor=?2",
            params![source, &new_anchor],
        )?;
    }
    live.execute(
        "INSERT OR IGNORE INTO memory_anchors(source_id, anchor) VALUES(?1, ?2)",
        params![source, &old_anchor],
    )?;
    live.execute("DELETE FROM memory_anchor_history WHERE id=?1", [hist_id])?;
    live.execute(
        "UPDATE sources SET revision=revision+1 WHERE id=?1",
        [source],
    )?;
    live.commit()?;

    let anchors = anchors_for_ids(c, &[id])?.remove(&id).unwrap_or_default();
    Ok(json!({
        "action": "undo_reanchor",
        "id": id,
        "restored_anchor": old_anchor,
        "removed_anchor": if had_new == 0 { json!(new_anchor) } else { Value::Null },
        "anchors": anchors,
    }))
}

/// Safely replace a live public memory with updated text (and optional explicit code anchors),
/// inheriting its kind, scope, and tags and marking the old memory `superseded` (#86).
/// Reversible via `restore(c, old_id)`. Never touches `personal` memories.
pub fn supersede_memory(
    c: &mut Connection,
    old_id: i64,
    new_text: &str,
    new_anchors: Option<&[String]>,
    models: &[PathBuf],
) -> Result<Value> {
    let trimmed = new_text.trim();
    anyhow::ensure!(
        !trimmed.is_empty() && trimmed.chars().count() <= MAX_TEXT,
        "replacement text must be 1 to {MAX_TEXT} characters"
    );
    // The checks, the reads and the save run in one transaction, so the memory cannot change between them.
    let live = LiveMemoryTx::begin(c, old_id)?;
    let source = live.source;
    let (kind, scope, old_text): (String, String, String) = live.query_row(
        &format!(
            "SELECT m.kind, {MEMORY_SCOPE}, ch.text
             FROM memories m JOIN chunks ch ON ch.source_id=m.source_id
             WHERE m.source_id=?1 AND ch.id=?2"
        ),
        params![source, old_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let tags = tags_of(&live, old_id)?;
    let has_context = has_handoff_context(&live)?
        && live.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_handoff_context WHERE source_id=?1)",
            [source],
            |r| r.get::<_, bool>(0),
        )?;
    anyhow::ensure!(
        !has_context && !tags.iter().any(|t| t == "handoff"),
        "a handoff belongs to one thread and is not superseded"
    );
    let today = crate::dates::current_utc_date();
    anyhow::ensure!(
        trimmed != old_text.trim(),
        "replacement text is identical to memory {old_id}; use `--reanchor` to update anchors without changing text"
    );
    let mut item = json!({
        "text": trimmed,
        "kind": kind,
        "scope": scope,
        "observed_at": today,
        "tags": tags,
        "supersedes": old_id,
    });
    if let Some(code) = new_anchors {
        item["code"] = json!(code);
    }
    // The replacement goes through the same checks and write as any `remember` item.
    ensure_memory_db(&live)?;
    ensure_write_tables(&live)?;
    let mut batch = SaveBatch::new(&live, "cli", None);
    let parsed = parse_remember_item_preserving_scope(&live, &item, "cli")?;
    batch.save(&live, parsed)?;
    // The replacement of a memory saved after an external read keeps its label (#988).
    live.execute(
        "UPDATE memory_origin SET origin=(SELECT origin FROM memory_origin WHERE source_id=?1)
         WHERE source_id IN (SELECT source_id FROM memories WHERE supersedes=?1)
           AND EXISTS(SELECT 1 FROM memory_origin WHERE source_id=?1 AND origin LIKE ?2)",
        params![source, format!("{}%", crate::metadata::EXTERNAL_ORIGIN)],
    )?;
    live.commit()?;
    let report = post_commit_enrich(c, batch, models);
    let created = report["stored"]
        .as_array()
        .and_then(|arr| arr.first())
        .context("replacement memory already exists as a live duplicate; nothing superseded")?;
    Ok(json!({
        "action": "supersede",
        "superseded": old_id,
        "created": created["id"],
        "scope": created["scope"],
        "kind": created["kind"],
        "tags": created["tags"],
        "code": created.get("code").cloned().unwrap_or_else(|| json!([])),
        "reversible_by": format!("footnote memory-restore {old_id}"),
    }))
}

/// Safely soft-archive a live public memory (`status='deleted'`, never physically deleted) (#86).
/// Reversible via `restore(c, id)`. Never touches `personal` memories.
pub fn archive_memory(c: &mut Connection, id: i64) -> Result<Value> {
    let live = LiveMemoryTx::begin(c, id)?;
    let source = live.source;
    let (kind, scope): (String, String) = live.query_row(
        &format!("SELECT kind, {MEMORY_SCOPE} FROM memories m WHERE source_id=?1"),
        [source],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    retire(&live, source, "deleted")?;
    live.commit()?;
    let _ = lexical::sync(c);
    Ok(json!({
        "action": "archive",
        "archived": id,
        "kind": kind,
        "scope": scope,
        "reversible_by": format!("footnote memory-restore {id}"),
    }))
}
