//! Transactional embedding-change journal for incremental `semantic::rebuild` and `needs_rebuild` (#737).
//!
//! Triggers record every `chunks`, `sources`, and `records` mutation in `embedding_journal` inside the
//! same SQLite transaction as the source mutation. Each model keeps its own watermark row in
//! `embedding_journal_cursor` (`last_seq`, `emb_gen`, `tracked_live`, `helper_sha256`).
//!
//! Planning fails closed (`Ok(None)`) whenever the schema, cursor, recipe, or `embedding_generation`
//! cannot be trusted, falling back to the full `plan_model` scan.
use super::rebuild::{ModelSyncPlan, PendingEntry, UnmatchedChunk, has_embedding_state_table};
use super::{
    chunk_signature, chunk_text, old_chunk_signature, record_signature, record_text, stored_helper,
};
use crate::manifest::ModelManifest;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Maximum distinct coalesced targets drained through the journal before falling back to a
/// sequential full scan (better for bulk ingests).
const JOURNAL_MAX_TARGETS: usize = 10_000;

/// Schema objects expected by [`schema_ready`]:
/// 3 tables (`embedding_journal`, `embedding_journal_cursor`, `embedding_generation`),
/// 2 indexes (`embedding_journal_target`, `embeddings_model_sig`),
/// 10 triggers (7 journal triggers + 3 `embedding_generation` triggers).
const EXPECTED_SCHEMA_OBJECTS: i64 = 15;

pub(super) const EMBEDDING_JOURNAL_SCHEMA: &str = concat!(
    "CREATE TABLE IF NOT EXISTS embedding_journal(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK(kind IN ('chunk','record')),
    target_id INTEGER NOT NULL,
    op TEXT NOT NULL CHECK(op IN ('upsert','delete'))
);
CREATE INDEX IF NOT EXISTS embedding_journal_target ON embedding_journal(kind, target_id, seq);
CREATE TABLE IF NOT EXISTS embedding_journal_cursor(
    model TEXT PRIMARY KEY,
    helper_sha256 TEXT NOT NULL,
    last_seq INTEGER NOT NULL,
    emb_gen INTEGER NOT NULL,
    tracked_live INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS embeddings_model_sig ON embeddings(model, kind, signature, id);
CREATE TRIGGER IF NOT EXISTS embedding_journal_chunks_i
AFTER INSERT ON chunks
BEGIN
    INSERT INTO embedding_journal(kind,target_id,op) VALUES('chunk',NEW.id,'upsert');
END;
CREATE TRIGGER IF NOT EXISTS embedding_journal_chunks_u
AFTER UPDATE OF heading,text,source_id ON chunks
BEGIN
    INSERT INTO embedding_journal(kind,target_id,op) VALUES('chunk',NEW.id,'upsert');
END;
CREATE TRIGGER IF NOT EXISTS embedding_journal_chunks_d
AFTER DELETE ON chunks
BEGIN
    INSERT INTO embedding_journal(kind,target_id,op) VALUES('chunk',OLD.id,'delete');
END;
CREATE TRIGGER IF NOT EXISTS embedding_journal_sources_u
AFTER UPDATE OF status,sha256,revision ON sources
BEGIN
    INSERT INTO embedding_journal(kind,target_id,op)
    SELECT 'chunk', c.id, CASE WHEN NEW.status='indexed' THEN 'upsert' ELSE 'delete' END
    FROM chunks c
    WHERE c.source_id=NEW.id AND (NEW.status='indexed' OR OLD.status='indexed');
END;
CREATE TRIGGER IF NOT EXISTS embedding_journal_records_i
AFTER INSERT ON records
BEGIN
    INSERT INTO embedding_journal(kind,target_id,op) VALUES('record',NEW.id,'upsert');
END;
CREATE TRIGGER IF NOT EXISTS embedding_journal_records_u
AFTER UPDATE OF payload_sha256,revision,payload ON records
BEGIN
    INSERT INTO embedding_journal(kind,target_id,op) VALUES('record',NEW.id,'upsert');
END;
CREATE TRIGGER IF NOT EXISTS embedding_journal_records_d
AFTER DELETE ON records
BEGIN
    INSERT INTO embedding_journal(kind,target_id,op) VALUES('record',OLD.id,'delete');
END;
",
    super::embedding_generation_sql!(),
    "\n"
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct JournalCursor {
    pub(super) helper_sha256: String,
    pub(super) last_seq: i64,
    pub(super) emb_gen: i64,
    pub(super) tracked_live: i64,
}

/// Bookkeeping carried alongside a journal-derived [`ModelSyncPlan`] so `embed_pending` and
/// `finish_without_encoding` can advance `embedding_journal_cursor` accurately even on pause.
#[derive(Debug, Clone)]
pub(super) struct JournalPlanMeta {
    pub(super) max_read_seq: i64,
    pub(super) had_entries: bool,
    pub(super) expected_emb_gen: i64,
    pub(super) start_tracked_live: i64,
    pub(super) final_tracked_live: i64,
    /// Net live-count delta caused by `reused_copies` (both donor copies and global-cache hits)
    /// that did not previously have an embedding row for this model.
    pub(super) header_live_delta: i64,
    /// Per-chunk `had_vector` flag for unmatched chunks, so `take_unmatched` can classify global
    /// cache hits vs pending entries accurately.
    pub(super) unmatched_had_vector: HashMap<i64, bool>,
    /// Per-target journal `max_seq` for each `(kind_num, id)` pending entry.
    pub(super) pending_seqs: HashMap<(u8, i64), i64>,
    /// Per-target `had_vector` flag for each `(kind_num, id)` pending entry.
    pub(super) pending_had_vector: HashMap<(u8, i64), bool>,
}

impl JournalPlanMeta {
    pub(super) fn seq_for(&self, entry: &PendingEntry) -> i64 {
        let kind_num = u8::from(entry.kind == "record");
        self.pending_seqs
            .get(&(kind_num, entry.id))
            .copied()
            .unwrap_or(self.max_read_seq)
    }

    pub(super) fn had_vector_for(&self, entry: &PendingEntry) -> bool {
        let kind_num = u8::from(entry.kind == "record");
        self.pending_had_vector
            .get(&(kind_num, entry.id))
            .copied()
            .unwrap_or(false)
    }

    /// Record a global-cache hit for chunk `id` so `header_live_delta` includes it when the model
    /// header commits.
    pub(super) fn record_cache_hit(&mut self, id: i64) {
        if let Some(had_vector) = self.unmatched_had_vector.remove(&id)
            && !had_vector
        {
            self.header_live_delta += 1;
        }
    }
}

fn base_tables_exist(c: &Connection) -> Result<bool> {
    let count: i64 = c
        .prepare_cached(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('sources','chunks','records','embeddings')",
        )?
        .query_row([], |r| r.get(0))?;
    Ok(count == 4)
}

pub(super) fn schema_ready(c: &Connection) -> bool {
    c.prepare_cached(
        "SELECT count(*) FROM sqlite_master WHERE \
            (type='table' AND name IN ('embedding_journal','embedding_journal_cursor','embedding_generation')) OR \
            (type='index' AND name IN ('embedding_journal_target','embeddings_model_sig')) OR \
            (type='trigger' AND name IN (\
                'embedding_journal_chunks_i',\
                'embedding_journal_chunks_u',\
                'embedding_journal_chunks_d',\
                'embedding_journal_sources_u',\
                'embedding_journal_records_i',\
                'embedding_journal_records_u',\
                'embedding_journal_records_d',\
                'embedding_generation_i',\
                'embedding_generation_u',\
                'embedding_generation_d'\
            ))",
    )
    .and_then(|mut s| s.query_row([], |r| r.get::<_, i64>(0)))
    .map(|n| n == EXPECTED_SCHEMA_OBJECTS)
    .unwrap_or(false)
}

/// Install the embedding journal tables, indexes, and triggers if base tables exist and any object
/// is missing. Read-only (zero write lock) when already installed.
pub(crate) fn ensure_embedding_journal(c: &Connection) -> Result<()> {
    if !base_tables_exist(c)? {
        return Ok(());
    }
    if !schema_ready(c) {
        c.execute_batch(EMBEDDING_JOURNAL_SCHEMA)?;
    }
    cover_model_sig_index(c)
}

/// Rebuild an `embeddings_model_sig` that predates the `id` column, so signature scans are index-only (#965).
fn cover_model_sig_index(c: &Connection) -> Result<()> {
    let covered: bool = c
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM pragma_index_info('embeddings_model_sig') WHERE name='id')",
        )?
        .query_row([], |r| r.get(0))?;
    if !covered && c.is_autocommit() {
        // Only a speed gain: a busy database keeps the old index, and a later open tries again.
        let _ = crate::store::write_tx(c, |tx| {
            tx.execute_batch(
                "DROP INDEX IF EXISTS embeddings_model_sig;
                 CREATE INDEX embeddings_model_sig ON embeddings(model, kind, signature, id);",
            )?;
            Ok(())
        });
    }
    Ok(())
}

pub(super) fn current_emb_gen(c: &Connection, identity: &str) -> Result<i64> {
    Ok(c.prepare_cached(
        "SELECT COALESCE((SELECT gen FROM embedding_generation WHERE model=?1), 0)",
    )?
    .query_row([identity], |r| r.get(0))?)
}

pub(super) fn max_journal_seq(c: &Connection) -> Result<i64> {
    if !schema_ready(c) {
        return Ok(0);
    }
    Ok(
        c.prepare_cached("SELECT COALESCE((SELECT MAX(seq) FROM embedding_journal), 0)")?
            .query_row([], |r| r.get(0))?,
    )
}

pub(super) fn has_entries_after(c: &Connection, seq: i64) -> Result<bool> {
    if !schema_ready(c) {
        return Ok(false);
    }
    Ok(
        c.prepare_cached("SELECT EXISTS(SELECT 1 FROM embedding_journal WHERE seq > ?1)")?
            .query_row([seq], |r| r.get(0))?,
    )
}

pub(super) fn read_cursor(c: &Connection, identity: &str) -> Result<Option<JournalCursor>> {
    if !schema_ready(c) {
        return Ok(None);
    }
    Ok(c.prepare_cached(
        "SELECT helper_sha256, last_seq, emb_gen, tracked_live FROM embedding_journal_cursor WHERE model=?1",
    )?
    .query_row([identity], |r| {
        Ok(JournalCursor {
            helper_sha256: r.get(0)?,
            last_seq: r.get(1)?,
            emb_gen: r.get(2)?,
            tracked_live: r.get(3)?,
        })
    })
    .optional()?)
}

pub(super) fn upsert_cursor(
    tx: &Connection,
    identity: &str,
    helper: &str,
    last_seq: i64,
    tracked_live: i64,
) -> Result<()> {
    let emb_gen = current_emb_gen(tx, identity)?;
    tx.prepare_cached(
        "INSERT OR REPLACE INTO embedding_journal_cursor(model, helper_sha256, last_seq, emb_gen, tracked_live) \
         VALUES(?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![identity, helper, last_seq, emb_gen, tracked_live])?;
    Ok(())
}

pub(super) fn delete_cursor(tx: &Connection, identity: &str) -> Result<()> {
    if !schema_ready(tx) {
        return Ok(());
    }
    tx.prepare_cached("DELETE FROM embedding_journal_cursor WHERE model=?1")?
        .execute([identity])?;
    Ok(())
}

/// Prune journal entries that every model in `embedding_models` has already drained.
/// Does nothing when `embedding_models` is empty or any model lacks a cursor row.
pub(super) fn prune_journal(tx: &Connection) -> Result<()> {
    if !schema_ready(tx) {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM embedding_journal \
         WHERE EXISTS (SELECT 1 FROM embedding_models) \
           AND NOT EXISTS ( \
               SELECT 1 FROM embedding_models m \
               LEFT JOIN embedding_journal_cursor jc ON jc.model = m.identity \
               WHERE jc.model IS NULL \
           ) \
           AND seq <= COALESCE(( \
               SELECT MIN(jc.last_seq) \
               FROM embedding_journal_cursor jc \
               JOIN embedding_models m ON m.identity = jc.model \
           ), 0)",
        [],
    )?;
    Ok(())
}

fn embedding_state_is_clean_row(c: &Connection, identity: &str, helper: &str) -> bool {
    if !has_embedding_state_table(c) {
        return false;
    }
    c.prepare_cached("SELECT helper_sha256, dirty FROM embedding_state WHERE model=?1")
        .and_then(|mut s| {
            s.query_row([identity], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()
        })
        .ok()
        .flatten()
        .is_some_and(|(h, dirty)| h == helper && dirty == 0)
}

/// O(1) read-only check for `needs_rebuild`.
///
/// - Returns `Ok(Some(true))` when the cursor exists for `identity` and either newer journal rows
///   arrived or `embeddings` was modified out of band (`emb_gen` mismatch).
/// - Returns `Ok(Some(false))` when the cursor is valid, `emb_gen` matches, no journal rows exist
///   after `last_seq`, and `embedding_state` is clean (`dirty == 0`).
/// - Returns `Ok(None)` when the journal/cursor cannot answer and the caller should fall back.
pub(super) fn has_pending_entries(
    c: &Connection,
    identity: &str,
    helper: &str,
) -> Result<Option<bool>> {
    let Some(cursor) = read_cursor(c, identity)? else {
        return Ok(None);
    };
    if cursor.helper_sha256 != helper {
        return Ok(None);
    }
    if current_emb_gen(c, identity)? != cursor.emb_gen {
        return Ok(Some(true));
    }
    if has_entries_after(c, cursor.last_seq)? {
        return Ok(Some(true));
    }
    if embedding_state_is_clean_row(c, identity, helper) {
        return Ok(Some(false));
    }
    Ok(None)
}

/// Stage 1 (incremental fast path): build a [`ModelSyncPlan`] from `embedding_journal` entries
/// newer than `embedding_journal_cursor.last_seq` for `model`.
///
/// Fails closed (returns `Ok(None)`) when:
/// - the journal schema, cursor, `embedding_state` table, or recipe does not match;
/// - `embedding_generation.gen` disagrees with the cursor (out-of-band `embeddings` edit);
/// - the journal is empty while `embedding_state` is dirty/missing;
/// - more than [`JOURNAL_MAX_TARGETS`] distinct targets changed (bulk ingest -> full scan).
#[allow(clippy::too_many_arguments)]
pub(super) fn try_plan_model_from_journal(
    c: &Connection,
    model: &Path,
    identity: &str,
    manifest: &str,
    helper: &str,
    db_encrypted: bool,
    personal_ids: &mut Option<HashSet<i64>>,
) -> Result<Option<(ModelSyncPlan, Vec<UnmatchedChunk>, JournalPlanMeta)>> {
    let _ = model;
    if !schema_ready(c) || !has_embedding_state_table(c) {
        return Ok(None);
    }
    let Some(cursor) = read_cursor(c, identity)? else {
        return Ok(None);
    };
    if cursor.helper_sha256 != helper {
        return Ok(None);
    }
    if stored_helper(c, identity)?.as_deref() != Some(helper) {
        return Ok(None);
    }
    if current_emb_gen(c, identity)? != cursor.emb_gen {
        return Ok(None);
    }
    let expected_emb_gen = cursor.emb_gen;
    let dim = ModelManifest::parse(manifest)?
        .dimension_in_range()
        .context("manifest lists no valid dimension")?;

    let mut coalesced: HashMap<(u8, i64), i64> = HashMap::new();
    let mut max_read_seq = cursor.last_seq;
    {
        let mut stmt = c.prepare_cached(
            "SELECT seq, kind, target_id FROM embedding_journal WHERE seq > ?1 ORDER BY seq ASC",
        )?;
        let mut rows = stmt.query([cursor.last_seq])?;
        while let Some(r) = rows.next()? {
            let seq: i64 = r.get(0)?;
            let kind: String = r.get(1)?;
            let target_id: i64 = r.get(2)?;
            if seq > max_read_seq {
                max_read_seq = seq;
            }
            let kind_num = match kind.as_str() {
                "chunk" => 0,
                "record" => 1,
                _ => return Ok(None),
            };
            coalesced.insert((kind_num, target_id), seq);
            if coalesced.len() > JOURNAL_MAX_TARGETS {
                return Ok(None);
            }
        }
    }

    if coalesced.is_empty() {
        if !embedding_state_is_clean_row(c, identity, helper) {
            return Ok(None);
        }
        let total = cursor.tracked_live.max(0) as usize;
        return Ok(Some((
            ModelSyncPlan {
                identity: identity.to_string(),
                manifest: manifest.to_string(),
                dim,
                need_model_reset: false,
                sig_updates: Vec::new(),
                reused_copies: Vec::new(),
                removals: Vec::new(),
                pending: Vec::new(),
                total,
                reused: total,
                cache_hits: 0,
                cache_misses: 0,
            },
            Vec::new(),
            JournalPlanMeta {
                max_read_seq: cursor.last_seq,
                had_entries: false,
                expected_emb_gen,
                start_tracked_live: cursor.tracked_live,
                final_tracked_live: cursor.tracked_live,
                header_live_delta: 0,
                unmatched_had_vector: HashMap::new(),
                pending_seqs: HashMap::new(),
                pending_had_vector: HashMap::new(),
            },
        )));
    }

    let mut targets: Vec<(i64, u8, i64)> = coalesced
        .into_iter()
        .map(|((kind_num, id), seq)| (seq, kind_num, id))
        .collect();
    targets.sort_unstable();

    let mut had_vector_count: i64 = 0;
    let mut now_live_count: i64 = 0;
    let mut in_delta_reused: usize = 0;
    let mut header_live_delta: i64 = 0;

    let mut sig_updates: Vec<(i64, String)> = Vec::new();
    let mut reused_copies: Vec<(i64, String, Vec<u8>)> = Vec::new();
    let mut removals: Vec<(String, i64)> = Vec::new();
    let mut unmatched: Vec<UnmatchedChunk> = Vec::new();
    let mut pending: Vec<PendingEntry> = Vec::new();
    let mut unmatched_had_vector: HashMap<i64, bool> = HashMap::new();
    let mut pending_seqs: HashMap<(u8, i64), i64> = HashMap::new();
    let mut pending_had_vector: HashMap<(u8, i64), bool> = HashMap::new();

    for (seq, kind_num, id) in targets {
        let kind_str = if kind_num == 1 { "record" } else { "chunk" };
        let existing_sig: Option<String> = c
            .prepare_cached(
                "SELECT signature FROM embeddings WHERE model=?1 AND kind=?2 AND id=?3",
            )?
            .query_row(params![identity, kind_str, id], |r| r.get(0))
            .optional()?;
        let had_vector = existing_sig.is_some();
        if had_vector {
            had_vector_count += 1;
        }

        if kind_num == 0 {
            let live_row: Option<(String, i64, String, String)> = c
                .prepare_cached(
                    "SELECT s.sha256, s.revision, c.heading, c.text \
                     FROM chunks c JOIN sources s ON s.id=c.source_id \
                     WHERE c.id=?1 AND s.status='indexed'",
                )?
                .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .optional()?;

            let Some((sha, revision, heading, text)) = live_row else {
                if had_vector {
                    removals.push(("chunk".into(), id));
                }
                continue;
            };
            now_live_count += 1;
            let text = chunk_text(&heading, &text);
            let signature = chunk_signature(&text);

            if existing_sig.as_deref() == Some(signature.as_str()) {
                in_delta_reused += 1;
            } else if existing_sig
                .as_deref()
                .is_some_and(|s| s == old_chunk_signature(&sha, revision, &text))
            {
                sig_updates.push((id, signature));
                in_delta_reused += 1;
            } else if let Some(vector) = find_donor_vector(c, identity, &signature)? {
                reused_copies.push((id, signature, vector));
                in_delta_reused += 1;
                if !had_vector {
                    header_live_delta += 1;
                }
            } else {
                let cacheable = if db_encrypted {
                    false
                } else {
                    if personal_ids.is_none() {
                        *personal_ids = Some(super::rebuild::personal_chunk_set(c)?);
                    }
                    !personal_ids.as_ref().is_some_and(|pids| pids.contains(&id))
                };
                unmatched_had_vector.insert(id, had_vector);
                pending_seqs.insert((0, id), seq);
                pending_had_vector.insert((0, id), had_vector);
                unmatched.push((id, signature, cacheable));
            }
        } else {
            let live_row: Option<(String, i64, String)> = c
                .prepare_cached(
                    "SELECT payload_sha256, revision, payload FROM records WHERE id=?1",
                )?
                .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;

            let Some((sha, revision, payload)) = live_row else {
                if had_vector {
                    removals.push(("record".into(), id));
                }
                continue;
            };
            now_live_count += 1;
            let signature = record_signature(&sha, revision);
            if existing_sig.as_deref() == Some(signature.as_str()) {
                in_delta_reused += 1;
            } else {
                pending_seqs.insert((1, id), seq);
                pending_had_vector.insert((1, id), had_vector);
                pending.push(PendingEntry {
                    kind: "record".into(),
                    id,
                    signature,
                    text: Some(record_text(&payload)?),
                    cacheable: false,
                });
            }
        }
    }

    let final_tracked_live = cursor.tracked_live - had_vector_count + now_live_count;
    let total = final_tracked_live.max(0) as usize;
    let reused = (cursor.tracked_live - had_vector_count).max(0) as usize + in_delta_reused;
    debug_assert_eq!(
        reused + unmatched.len() + pending.len(),
        total,
        "journal plan invariant violated: reused={reused} unmatched={} pending={} total={total}",
        unmatched.len(),
        pending.len()
    );

    Ok(Some((
        ModelSyncPlan {
            identity: identity.to_string(),
            manifest: manifest.to_string(),
            dim,
            need_model_reset: false,
            sig_updates,
            reused_copies,
            removals,
            pending,
            total,
            reused,
            cache_hits: 0,
            cache_misses: 0,
        },
        unmatched,
        JournalPlanMeta {
            max_read_seq,
            had_entries: true,
            expected_emb_gen,
            start_tracked_live: cursor.tracked_live,
            final_tracked_live,
            header_live_delta,
            unmatched_had_vector,
            pending_seqs,
            pending_had_vector,
        },
    )))
}

fn find_donor_vector(c: &Connection, identity: &str, signature: &str) -> Result<Option<Vec<u8>>> {
    let vector: Option<Vec<u8>> = c
        .prepare_cached(
            "SELECT vector FROM embeddings \
             WHERE model=?1 AND kind='chunk' AND signature=?2 \
             LIMIT 1",
        )?
        .query_row(params![identity, signature], |r| r.get(0))
        .optional()?;
    Ok(vector)
}

/// After `take_unmatched` finishes on a journal-derived plan, sort `plan.pending` by journal
/// `max_seq ASC` so committing batches in order lets a paused run advance `last_seq` cleanly
/// without ever skipping an uncommitted lower-`seq` entry.
pub(super) fn sort_pending_by_seq(plan: &mut ModelSyncPlan, meta: &JournalPlanMeta) {
    plan.pending.sort_by_key(|e| meta.seq_for(e));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_sig_index_is_upgraded_to_cover_signature_scans() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::store::open(&dir.path().join("sig.db"), true).unwrap();
        c.execute_batch(
            "DROP INDEX embeddings_model_sig;
             CREATE INDEX embeddings_model_sig ON embeddings(model, kind, signature);",
        )
        .unwrap();
        ensure_embedding_journal(&c).unwrap();
        let plan: String = c
            .query_row(
                "EXPLAIN QUERY PLAN SELECT kind,id,signature FROM embeddings WHERE model='m'",
                [],
                |r| r.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("COVERING INDEX embeddings_model_sig"),
            "{plan}"
        );
    }
    use crate::semantic::embed_cache_tests::{
        make_fake_encoder, make_synthetic_model, seed_doc_chunks,
    };
    use crate::semantic::rebuild::{
        CacheTarget, rebuild_batches_with_encoder, rebuild_batches_with_encoder_retiring,
        retire_unlisted_models,
    };
    use crate::semantic::{helper_hash, identity, needs_rebuild, search};
    use crate::store;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn run_rebuild(
        c: &mut Connection,
        models: &[std::path::PathBuf],
        calls: &Arc<AtomicUsize>,
    ) -> Result<serde_json::Value> {
        let mut fake = make_fake_encoder(Arc::clone(calls));
        rebuild_batches_with_encoder(
            c,
            models,
            CacheTarget::Default,
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
    }

    fn run_rebuild_stopping(
        c: &mut Connection,
        models: &[std::path::PathBuf],
        calls: &Arc<AtomicUsize>,
        max_batches: usize,
    ) -> Result<serde_json::Value> {
        let mut fake = make_fake_encoder(Arc::clone(calls));
        rebuild_batches_with_encoder(
            c,
            models,
            CacheTarget::Default,
            &mut |_, _| true,
            max_batches,
            &mut fake,
        )
    }

    fn run_rebuild_keep_going(
        c: &mut Connection,
        models: &[std::path::PathBuf],
        calls: &Arc<AtomicUsize>,
        keep_going: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<serde_json::Value> {
        let mut fake = make_fake_encoder(Arc::clone(calls));
        rebuild_batches_with_encoder(
            c,
            models,
            CacheTarget::Default,
            keep_going,
            usize::MAX,
            &mut fake,
        )
    }

    fn run_rebuild_retiring(
        c: &mut Connection,
        models: &[std::path::PathBuf],
        calls: &Arc<AtomicUsize>,
    ) -> Result<serde_json::Value> {
        let mut fake = make_fake_encoder(Arc::clone(calls));
        rebuild_batches_with_encoder_retiring(
            c,
            models,
            CacheTarget::Default,
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
    }

    fn journal_count(c: &Connection) -> i64 {
        c.query_row("SELECT count(*) FROM embedding_journal", [], |r| r.get(0))
            .unwrap()
    }

    fn dump_embeddings(c: &Connection, model_id: &str) -> Vec<(String, i64, String, Vec<u8>)> {
        let mut s = c
            .prepare(
                "SELECT kind, id, signature, vector FROM embeddings WHERE model=?1 ORDER BY kind, id",
            )
            .unwrap();
        s.query_map([model_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    #[test]
    fn triggers_record_mutations_and_rollback_leaves_zero_rows() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("j.db");
        let mut c = store::open(&db, true).unwrap();
        assert!(schema_ready(&c));
        assert_eq!(journal_count(&c), 0);

        // Rolled-back transaction leaves zero journal rows.
        {
            let tx = c.transaction().unwrap();
            tx.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
                [],
            )
            .unwrap();
            store::add_chunk(&tx, 1, "H1", None, 1, "rolled back text", "").unwrap();
            tx.execute(
                "INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1','{\"symptom\":\"s\"}','rs1','validated',1)",
                [],
            )
            .unwrap();
            tx.rollback().unwrap();
        }
        assert_eq!(journal_count(&c), 0);

        // Committed mutations: insert, update, retire, revive, backdated heading, record upsert/delete.
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();
        store::add_chunk(&tx, 1, "H1", None, 1, "live chunk", "").unwrap();
        tx.execute("UPDATE chunks SET heading='Backdated H1' WHERE id=1", [])
            .unwrap();
        tx.execute("UPDATE sources SET status='deleted' WHERE id=1", [])
            .unwrap();
        tx.execute("UPDATE sources SET status='indexed' WHERE id=1", [])
            .unwrap();
        tx.execute(
            "INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1','{\"symptom\":\"s1\"}','rs1','validated',1)",
            [],
        )
        .unwrap();
        tx.execute(
            "UPDATE records SET payload='{\"symptom\":\"s2\"}', payload_sha256='rs2', revision=2 WHERE id=1",
            [],
        )
        .unwrap();
        tx.execute("DELETE FROM records WHERE id=1", []).unwrap();
        tx.commit().unwrap();

        let ops: Vec<(String, i64, String)> = c
            .prepare("SELECT kind, target_id, op FROM embedding_journal ORDER BY seq")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            ops,
            vec![
                ("chunk".into(), 1, "upsert".into()),
                ("chunk".into(), 1, "upsert".into()),
                ("chunk".into(), 1, "delete".into()),
                ("chunk".into(), 1, "upsert".into()),
                ("record".into(), 1, "upsert".into()),
                ("record".into(), 1, "upsert".into()),
                ("record".into(), 1, "delete".into()),
            ]
        );
    }

    #[test]
    fn incremental_drain_handles_idempotent_retry_and_interrupted_resume() {
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m", 8);
        let (model_id, _) = identity(&model).unwrap();
        let db = t.path().join("r.db");
        let mut c = seed_doc_chunks(&db, &[("A", "initial alpha"), ("B", "initial beta")]);

        // Initial full rebuild establishes cursor.
        let calls = Arc::new(AtomicUsize::new(0));
        run_rebuild(&mut c, std::slice::from_ref(&model), &calls).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let cursor0 = read_cursor(&c, &model_id).unwrap().unwrap();
        assert_eq!(cursor0.tracked_live, 2);

        // Idempotent retry with no changes encodes zero items and stays clean.
        calls.store(0, Ordering::SeqCst);
        let r = run_rebuild(&mut c, std::slice::from_ref(&model), &calls).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(r["embedded"], 0);
        assert_eq!(r["models"][0]["reused"], 2);
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Insert 70 new chunks (more than BATCH = 64) and interrupt after 1 batch.
        let tx = c.transaction().unwrap();
        for i in 0..70 {
            let sid = 100 + i as i64;
            tx.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'r',?2,'h',1,'indexed','md')",
                params![sid, format!("r/n{i}.md")],
            )
            .unwrap();
            store::add_chunk(&tx, sid, "N", None, 1, &format!("new chunk {i}"), "").unwrap();
        }
        tx.commit().unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Interrupt via keep_going returning false after batch 1.
        calls.store(0, Ordering::SeqCst);
        let mut stops = 0;
        let p = run_rebuild_keep_going(
            &mut c,
            std::slice::from_ref(&model),
            &calls,
            &mut |d, tot| {
                if d > 2 && d < tot {
                    stops += 1;
                    return false;
                }
                true
            },
        )
        .unwrap();
        assert_eq!(p["paused"], true);
        assert_eq!(stops, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 64);

        // Cursor must STILL exist and have advanced past the first 64 entries!
        let cursor_mid = read_cursor(&c, &model_id).unwrap().unwrap();
        assert!(
            cursor_mid.last_seq > cursor0.last_seq,
            "cursor must advance on pause"
        );
        assert_eq!(cursor_mid.tracked_live, 66);

        // Resume encodes ONLY the remaining 6 chunks (not the 64 already committed).
        calls.store(0, Ordering::SeqCst);
        let r2 = run_rebuild(&mut c, std::slice::from_ref(&model), &calls).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        assert_eq!(r2["embedded"], 6);
        let cursor_end = read_cursor(&c, &model_id).unwrap().unwrap();
        assert_eq!(cursor_end.tracked_live, 72);
        assert_eq!(
            journal_count(&c),
            0,
            "journal pruned once single model drained"
        );

        // Also test max_batches = 1 error interruption + resume.
        let tx = c.transaction().unwrap();
        for i in 0..70 {
            let sid = 200 + i as i64;
            tx.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'r',?2,'h',1,'indexed','md')",
                params![sid, format!("r/e{i}.md")],
            )
            .unwrap();
            store::add_chunk(&tx, sid, "E", None, 1, &format!("err chunk {i}"), "").unwrap();
        }
        tx.commit().unwrap();
        calls.store(0, Ordering::SeqCst);
        assert!(run_rebuild_stopping(&mut c, std::slice::from_ref(&model), &calls, 1).is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 64);
        assert!(read_cursor(&c, &model_id).unwrap().is_some());

        calls.store(0, Ordering::SeqCst);
        let r3 = run_rebuild(&mut c, std::slice::from_ref(&model), &calls).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        assert_eq!(r3["embedded"], 6);
        assert_eq!(
            read_cursor(&c, &model_id).unwrap().unwrap().tracked_live,
            142
        );
    }

    #[test]
    fn fail_closed_on_model_recipe_tamper_dirty_or_missing_trigger() {
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m", 8);
        let (model_id, _) = identity(&model).unwrap();
        let db = t.path().join("fc.db");
        let mut c = seed_doc_chunks(&db, &[("A", "alpha"), ("B", "beta")]);
        let calls = Arc::new(AtomicUsize::new(0));
        run_rebuild(&mut c, std::slice::from_ref(&model), &calls).unwrap();
        assert!(read_cursor(&c, &model_id).unwrap().is_some());

        // 1. Out-of-band embedding edit bumps emb_gen -> fails closed and rebuilds cleanly.
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'chunk',999,'bogus',X'0000803f')",
            [&model_id],
        )
        .unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        let mut personal = None;
        let (_, manifest) = identity(&model).unwrap();
        assert!(
            try_plan_model_from_journal(
                &c,
                &model,
                &model_id,
                &manifest,
                &helper_hash().unwrap(),
                false,
                &mut personal
            )
            .unwrap()
            .is_none()
        );
        run_rebuild(&mut c, std::slice::from_ref(&model), &calls).unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        let bogus_exists: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM embeddings WHERE model=?1 AND id=999)",
                [&model_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!bogus_exists);

        // 2. Manual embedding_state.dirty = 1 -> try_plan returns None and full scan reconciles.
        c.execute(
            "UPDATE embedding_state SET dirty=1 WHERE model=?1",
            [&model_id],
        )
        .unwrap();
        assert!(
            try_plan_model_from_journal(
                &c,
                &model,
                &model_id,
                &manifest,
                &helper_hash().unwrap(),
                false,
                &mut personal
            )
            .unwrap()
            .is_none()
        );
        run_rebuild(&mut c, std::slice::from_ref(&model), &calls).unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // 3. Recipe change in cursor -> fails closed.
        c.execute(
            "UPDATE embedding_journal_cursor SET helper_sha256='old-recipe' WHERE model=?1",
            [&model_id],
        )
        .unwrap();
        assert!(
            try_plan_model_from_journal(
                &c,
                &model,
                &model_id,
                &manifest,
                &helper_hash().unwrap(),
                false,
                &mut personal
            )
            .unwrap()
            .is_none()
        );
        run_rebuild(&mut c, std::slice::from_ref(&model), &calls).unwrap();
        assert_eq!(
            read_cursor(&c, &model_id).unwrap().unwrap().helper_sha256,
            helper_hash().unwrap()
        );

        // 4. Missing trigger -> fails closed and ensure_embedding_journal restores it.
        c.execute("DROP TRIGGER embedding_journal_chunks_i", [])
            .unwrap();
        assert!(!schema_ready(&c));
        assert!(
            try_plan_model_from_journal(
                &c,
                &model,
                &model_id,
                &manifest,
                &helper_hash().unwrap(),
                false,
                &mut personal
            )
            .unwrap()
            .is_none()
        );
        ensure_embedding_journal(&c).unwrap();
        assert!(schema_ready(&c));
        run_rebuild(&mut c, std::slice::from_ref(&model), &calls).unwrap();
        assert!(read_cursor(&c, &model_id).unwrap().is_some());
    }

    #[test]
    fn multi_model_prunes_only_after_all_models_drain() {
        let t = tempfile::tempdir().unwrap();
        let m1 = make_synthetic_model(t.path(), "m1", 8);
        let m2 = make_synthetic_model(t.path(), "m2", 12);
        let (id1, _) = identity(&m1).unwrap();
        let (id2, _) = identity(&m2).unwrap();
        let db = t.path().join("mm.db");
        let mut c = seed_doc_chunks(&db, &[("A", "alpha")]);
        let calls = Arc::new(AtomicUsize::new(0));

        // Initial rebuild for both models.
        run_rebuild(&mut c, &[m1.clone(), m2.clone()], &calls).unwrap();
        assert_eq!(journal_count(&c), 0);

        // Insert a second chunk -> 1 journal entry.
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'r','r/b.md','h2',1,'indexed','md')",
            [],
        )
        .unwrap();
        store::add_chunk(&tx, 2, "B", None, 1, "beta", "").unwrap();
        tx.commit().unwrap();
        assert_eq!(journal_count(&c), 1);

        // Draining only m1 must NOT prune the entry still needed by m2.
        calls.store(0, Ordering::SeqCst);
        run_rebuild(&mut c, std::slice::from_ref(&m1), &calls).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(journal_count(&c), 1, "m2 still needs this entry");
        assert!(
            read_cursor(&c, &id1).unwrap().unwrap().last_seq
                > read_cursor(&c, &id2).unwrap().unwrap().last_seq
        );

        // Draining m2 now prunes the journal cleanly.
        calls.store(0, Ordering::SeqCst);
        run_rebuild(&mut c, std::slice::from_ref(&m2), &calls).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(journal_count(&c), 0, "both models drained -> pruned");
    }

    #[test]
    fn retired_model_is_removed_and_journal_stays_bounded() {
        let t = tempfile::tempdir().unwrap();
        let m_old = make_synthetic_model(t.path(), "model_a_v1", 8);
        let m_new = make_synthetic_model(t.path(), "model_a_v2", 12);
        let (id_old, _) = identity(&m_old).unwrap();
        let (id_new, _) = identity(&m_new).unwrap();
        assert_ne!(id_old, id_new);
        let db = t.path().join("retire.db");
        let mut c = seed_doc_chunks(&db, &[("A", "alpha"), ("B", "beta")]);
        let calls = Arc::new(AtomicUsize::new(0));

        // Build initial vectors with model A.
        run_rebuild(&mut c, std::slice::from_ref(&m_old), &calls).unwrap();
        assert_eq!(dump_embeddings(&c, &id_old).len(), 2);
        assert!(read_cursor(&c, &id_old).unwrap().is_some());

        // Upgrade to model A' and explicitly retire A.
        let rep = run_rebuild_retiring(&mut c, std::slice::from_ref(&m_new), &calls).unwrap();
        assert_eq!(rep["retired_models"], 1);
        assert_eq!(rep["deleted_embeddings"], 2);

        // Old identity is gone from every per-model table.
        assert_eq!(dump_embeddings(&c, &id_old).len(), 0);
        let old_model_row: i64 = c
            .query_row(
                "SELECT count(*) FROM embedding_models WHERE identity=?1",
                [&id_old],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_model_row, 0);
        assert!(read_cursor(&c, &id_old).unwrap().is_none());
        let old_state_row: i64 = c
            .query_row(
                "SELECT count(*) FROM embedding_state WHERE model=?1",
                [&id_old],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_state_row, 0);
        let old_gen_row: i64 = c
            .query_row(
                "SELECT count(*) FROM embedding_generation WHERE model=?1",
                [&id_old],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_gen_row, 0);

        // New identity remains intact.
        assert_eq!(dump_embeddings(&c, &id_new).len(), 2);
        assert!(read_cursor(&c, &id_new).unwrap().is_some());

        // Subsequent mutations prune cleanly with only A' active.
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(3,'r','r/c.md','h3',1,'indexed','md')",
            [],
        )
        .unwrap();
        store::add_chunk(&tx, 3, "C", None, 1, "gamma", "").unwrap();
        tx.commit().unwrap();
        assert_eq!(journal_count(&c), 1);

        run_rebuild(&mut c, std::slice::from_ref(&m_new), &calls).unwrap();
        assert_eq!(
            journal_count(&c),
            0,
            "retired model must not block journal pruning"
        );
    }

    #[test]
    fn rebuild_keeps_unretired_models_and_retires_only_unlisted() {
        let t = tempfile::tempdir().unwrap();
        let ma = make_synthetic_model(t.path(), "model_a", 8);
        let mb = make_synthetic_model(t.path(), "model_b", 12);
        let mc = make_synthetic_model(t.path(), "model_c", 16);
        let (ida, _) = identity(&ma).unwrap();
        let (idb, _) = identity(&mb).unwrap();
        let (idc, _) = identity(&mc).unwrap();
        let db = t.path().join("keep.db");
        let mut c = seed_doc_chunks(&db, &[("A", "alpha"), ("B", "beta")]);
        let calls = Arc::new(AtomicUsize::new(0));

        // Build with [A, B].
        run_rebuild(&mut c, &[ma.clone(), mb.clone()], &calls).unwrap();
        assert_eq!(dump_embeddings(&c, &ida).len(), 2);
        assert_eq!(dump_embeddings(&c, &idb).len(), 2);

        // Single-model non-retiring rebuild of A must NEVER delete B.
        run_rebuild(&mut c, std::slice::from_ref(&ma), &calls).unwrap();
        assert_eq!(dump_embeddings(&c, &idb).len(), 2);
        assert!(read_cursor(&c, &idb).unwrap().is_some());

        // Add C, then retire while keeping [A, B]: only C is removed.
        run_rebuild(&mut c, std::slice::from_ref(&mc), &calls).unwrap();
        assert_eq!(dump_embeddings(&c, &idc).len(), 2);

        let rep = run_rebuild_retiring(&mut c, &[ma.clone(), mb.clone()], &calls).unwrap();
        assert_eq!(rep["retired_models"], 1);
        assert_eq!(rep["deleted_embeddings"], 2);
        assert_eq!(dump_embeddings(&c, &ida).len(), 2);
        assert_eq!(dump_embeddings(&c, &idb).len(), 2);
        assert_eq!(dump_embeddings(&c, &idc).len(), 0);
        assert!(read_cursor(&c, &idc).unwrap().is_none());

        // Empty keep list must be refused rather than wiping all models.
        assert!(retire_unlisted_models(&c, &[]).is_err());
        assert_eq!(dump_embeddings(&c, &ida).len(), 2);
        assert_eq!(dump_embeddings(&c, &idb).len(), 2);
    }

    #[test]
    fn deterministic_parity_against_full_rebuild_and_hybrid_search() {
        // The search below relies on the query vector seeded into QUERY_VECTORS: another test's `unload` must not clear it.
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m", 16);
        let (model_id, _) = identity(&model).unwrap();

        let inc_db = t.path().join("inc.db");
        let full_db = t.path().join("full.db");

        // Apply identical complex history to incremental DB (draining incrementally between steps).
        let mut inc = seed_doc_chunks(
            &inc_db,
            &[
                ("Intro", "Rust memory safety and ownership rules."),
                ("Retire", "Deprecated endpoint removed in version 2."),
                ("Supersede", "Old caching strategy before journal."),
                ("Revive", "Temporary outage guidance."),
            ],
        );
        let calls = Arc::new(AtomicUsize::new(0));
        run_rebuild(&mut inc, std::slice::from_ref(&model), &calls).unwrap();

        // Step 1: retire chunk 2, supersede chunk 3, insert chunk 5 & record 1.
        let tx = inc.transaction().unwrap();
        tx.execute("UPDATE sources SET status='deleted' WHERE id=2", [])
            .unwrap();
        tx.execute("UPDATE sources SET status='superseded' WHERE id=3", [])
            .unwrap();
        tx.execute("UPDATE sources SET status='pending' WHERE id=4", [])
            .unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(5,'r','r/5.md','h5',1,'indexed','md')",
            [],
        )
        .unwrap();
        store::add_chunk(
            &tx,
            5,
            "Journal",
            None,
            1,
            "Transactional embedding journal cuts rebuild p95.",
            "",
        )
        .unwrap();
        tx.execute(
            "INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1','{\"technology\":\"sqlite\",\"symptom\":\"slow rebuild\",\"root_cause\":\"full scan\",\"remediation\":\"journal\"}','rs1','validated',1)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        run_rebuild(&mut inc, std::slice::from_ref(&model), &calls).unwrap();

        // Step 2: revive chunk 4, backdated heading update on chunk 1, record update, duplicate chunk text (donor copy).
        let tx = inc.transaction().unwrap();
        tx.execute("UPDATE sources SET status='indexed' WHERE id=4", [])
            .unwrap();
        tx.execute("UPDATE chunks SET heading='Backdated Intro' WHERE id=1", [])
            .unwrap();
        tx.execute(
            "UPDATE records SET payload='{\"technology\":\"sqlite\",\"symptom\":\"slow rebuild\",\"root_cause\":\"full scan\",\"remediation\":\"transactional journal\"}', payload_sha256='rs2', revision=2 WHERE id=1",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(6,'r','r/6.md','h6',1,'indexed','md')",
            [],
        )
        .unwrap();
        store::add_chunk(
            &tx,
            6,
            "Journal",
            None,
            1,
            "Transactional embedding journal cuts rebuild p95.",
            "",
        )
        .unwrap();
        tx.commit().unwrap();
        run_rebuild(&mut inc, std::slice::from_ref(&model), &calls).unwrap();

        // Step 3: add 70 chunks, pause mid-batch, resume.
        let tx = inc.transaction().unwrap();
        for i in 0..70 {
            let sid = 10 + i as i64;
            tx.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'r',?2,'h',1,'indexed','md')",
                params![sid, format!("r/b{i}.md")],
            )
            .unwrap();
            store::add_chunk(
                &tx,
                sid,
                "Bulk",
                None,
                1,
                &format!("Bulk memory note {i} about indexing."),
                "",
            )
            .unwrap();
        }
        tx.commit().unwrap();
        assert!(run_rebuild_stopping(&mut inc, std::slice::from_ref(&model), &calls, 1).is_err());
        run_rebuild(&mut inc, std::slice::from_ref(&model), &calls).unwrap();

        // Build a brand-new DB with the exact final corpus and perform a single full rebuild.
        let mut full = store::open(&full_db, true).unwrap();
        {
            let tx = full.transaction().unwrap();
            let mut s = inc
                .prepare(
                    "SELECT id,root,path,sha256,revision,status,extractor FROM sources ORDER BY id",
                )
                .unwrap();
            let sources: Vec<(i64, String, String, String, i64, String, String)> = s
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            for (id, root, path, sha, rev, status, ext) in sources {
                tx.execute(
                    "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    params![id, root, path, sha, rev, status, ext],
                )
                .unwrap();
            }
            let mut sc = inc
                .prepare("SELECT id,source_id,heading,page,line,text,title FROM chunks ORDER BY id")
                .unwrap();
            type ChunkRow = (i64, i64, String, Option<i64>, i64, String, String);
            let chunks: Vec<ChunkRow> = sc
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            for (id, sid, heading, page, line, text, title) in chunks {
                tx.execute(
                    "INSERT INTO chunks(id,source_id,heading,page,line,text,title) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    params![id, sid, heading, page, line, text, title],
                )
                .unwrap();
            }
            let mut sr = inc
                .prepare("SELECT id,fingerprint,payload,payload_sha256,status,revision FROM records ORDER BY id")
                .unwrap();
            let records: Vec<(i64, String, String, String, String, i64)> = sr
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            for (id, fp, payload, sha, status, rev) in records {
                tx.execute(
                    "INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(?1,?2,?3,?4,?5,?6)",
                    params![id, fp, payload, sha, status, rev],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        // Force full-scan rebuild on `full` by dropping cursor (already absent).
        let calls_full = Arc::new(AtomicUsize::new(0));
        run_rebuild(&mut full, std::slice::from_ref(&model), &calls_full).unwrap();

        // Exact embedding row parity: (kind, id, signature, vector).
        let inc_rows = dump_embeddings(&inc, &model_id);
        let full_rows = dump_embeddings(&full, &model_id);
        assert_eq!(inc_rows, full_rows, "exact embedding rows must match");

        // Exact cursor tracked_live parity.
        let inc_live = read_cursor(&inc, &model_id).unwrap().unwrap().tracked_live;
        let full_live = read_cursor(&full, &model_id).unwrap().unwrap().tracked_live;
        assert_eq!(inc_live, full_live);

        // Exact hybrid search parity using cached query vector (no ONNX load).
        let mut q =
            crate::semantic::embed_cache_tests::deterministic_vec(&model_id, "journal rebuild", 16);
        let _ = &mut q;
        crate::semantic::pool::QUERY_VECTORS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .push(((model_id.clone(), "journal rebuild".into()), Arc::from(q)));
        let r_inc = search(
            &inc,
            "journal rebuild",
            10,
            &crate::records::Filters::default(),
            std::slice::from_ref(&model),
        )
        .unwrap();
        let r_full = search(
            &full,
            "journal rebuild",
            10,
            &crate::records::Filters::default(),
            std::slice::from_ref(&model),
        )
        .unwrap();
        assert_eq!(
            r_inc["results"], r_full["results"],
            "hybrid search rankings and scores must match identically"
        );
    }

    fn percentile(sorted: &[f64], p: f64) -> f64 {
        let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
        sorted[idx]
    }

    fn run_50k_bench(db_path: &Path, model: &Path, encrypted_key: Option<&[u8; 32]>, label: &str) {
        let mut c = match encrypted_key {
            Some(key) => {
                #[cfg(feature = "encryption")]
                {
                    store::open_encrypted(db_path, true, key).unwrap()
                }
                #[cfg(not(feature = "encryption"))]
                {
                    let _ = key;
                    unreachable!()
                }
            }
            None => store::open(db_path, true).unwrap(),
        };
        let (model_id, manifest) = identity(model).unwrap();
        let dim = ModelManifest::parse(&manifest)
            .unwrap()
            .dimension_in_range()
            .unwrap();
        let helper = helper_hash().unwrap();

        // Seed 50,000 chunks + embeddings fast in a single transaction.
        let n = 50_000usize;
        let dummy_vec = crate::semantic::quant::quantize(&vec![0.1; dim]);
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT OR REPLACE INTO embedding_models VALUES(?1,?2,?3,?4)",
            params![model_id, manifest, helper, dim as i64],
        )
        .unwrap();
        {
            let mut ss = tx
                .prepare("INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'r',?2,'h',1,'indexed','md')")
                .unwrap();
            let mut sc = tx
                .prepare("INSERT INTO chunks(id,source_id,heading,page,line,text,title) VALUES(?1,?1,'H',NULL,1,?2,'')")
                .unwrap();
            let mut se = tx
                .prepare("INSERT INTO embeddings(model,kind,id,signature,vector) VALUES(?1,'chunk',?2,?3,?4)")
                .unwrap();
            for i in 1..=n as i64 {
                let text = format!("seeded chunk content number {i}");
                let sig = chunk_signature(&chunk_text("H", &text));
                ss.execute(params![i, format!("r/s{i}.md")]).unwrap();
                sc.execute(params![i, text]).unwrap();
                se.execute(params![model_id, i, sig, dummy_vec]).unwrap();
            }
        }
        tx.commit().unwrap();

        // Establish baseline cursor & clean state via one full rebuild.
        let calls = Arc::new(AtomicUsize::new(0));
        run_rebuild(&mut c, &[model.to_path_buf()], &calls).unwrap();

        let iters = 20usize;
        let mut full_ms = Vec::with_capacity(iters);
        let mut inc_ms = Vec::with_capacity(iters);
        let mut next_id = n as i64 + 1;

        for _ in 0..iters {
            // Incremental journal single-write rebuild.
            let id = next_id;
            next_id += 1;
            let tx = c.transaction().unwrap();
            tx.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'r',?2,'h',1,'indexed','md')",
                params![id, format!("r/i{id}.md")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO chunks(id,source_id,heading,page,line,text,title) VALUES(?1,?1,'H',NULL,1,?2,'')",
                params![id, format!("incremental write {id}")],
            )
            .unwrap();
            tx.commit().unwrap();
            let t0 = Instant::now();
            run_rebuild(&mut c, &[model.to_path_buf()], &calls).unwrap();
            inc_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

            // Full-scan single-write rebuild (bypass cursor).
            let id2 = next_id;
            next_id += 1;
            let tx = c.transaction().unwrap();
            tx.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'r',?2,'h',1,'indexed','md')",
                params![id2, format!("r/f{id2}.md")],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO chunks(id,source_id,heading,page,line,text,title) VALUES(?1,?1,'H',NULL,1,?2,'')",
                params![id2, format!("fullscan write {id2}")],
            )
            .unwrap();
            tx.execute(
                "DELETE FROM embedding_journal_cursor WHERE model=?1",
                [&model_id],
            )
            .unwrap();
            tx.commit().unwrap();
            let t1 = Instant::now();
            run_rebuild(&mut c, &[model.to_path_buf()], &calls).unwrap();
            full_ms.push(t1.elapsed().as_secs_f64() * 1000.0);
        }

        full_ms.sort_by(|a, b| a.total_cmp(b));
        inc_ms.sort_by(|a, b| a.total_cmp(b));
        let full_p50 = percentile(&full_ms, 0.50);
        let full_p95 = percentile(&full_ms, 0.95);
        let full_p99 = percentile(&full_ms, 0.99);
        let inc_p50 = percentile(&inc_ms, 0.50);
        let inc_p95 = percentile(&inc_ms, 0.95);
        let inc_p99 = percentile(&inc_ms, 0.99);
        let reduction = (1.0 - inc_p95 / full_p95) * 100.0;
        eprintln!(
            "[{label}] 50k single-write rebuild: full p50={full_p50:.2}ms p95={full_p95:.2}ms p99={full_p99:.2}ms | \
             journal p50={inc_p50:.2}ms p95={inc_p95:.2}ms p99={inc_p99:.2}ms | p95 reduction={reduction:.1}%"
        );
        assert!(
            reduction >= 70.0,
            "[{label}] expected >= 70% p95 reduction, got {reduction:.1}%"
        );
    }

    #[test]
    #[ignore = "50k paired benchmark; run with FOOTNOTE_RUN_BENCHES=1 --release -- --ignored"]
    fn bench_embedding_journal_50k_737() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m", 16);
        run_50k_bench(&t.path().join("plain.db"), &model, None, "plaintext");
        #[cfg(feature = "encryption")]
        {
            let key = [0x42u8; 32];
            run_50k_bench(&t.path().join("enc.db"), &model, Some(&key), "encrypted");
        }
    }
}
