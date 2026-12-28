//! Rebuild execution: apply model headers, batched encoding commits, removals, and early pauses.
use super::super::pool::check_identity;
use super::super::quant::quantize_into;
use super::super::{BATCH, chunk_signature};
use super::EncodeFn;
use super::plan::{ModelSyncPlan, PendingEntry, load_chunk_texts, verify_model_files};
use super::state::{
    has_embedding_state_table, invalidate_needs_rebuild_clean, is_embedding_state_clean,
    mark_dirty_embedding_state, rebuild_fingerprint, record_needs_rebuild_clean,
    save_clean_embedding_state,
};
use crate::store::write_tx;
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Counts returned by [`retire_unlisted_models`] so callers can report reclaimed models and vectors.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RetireReport {
    pub retired_models: usize,
    pub deleted_embeddings: usize,
}

/// Explicitly retire every model in `embedding_models` whose identity is not in `keep_identities`.
///
/// Deletes dependent rows in foreign-key-safe order (`embeddings`, `embedding_journal_cursor`,
/// `embedding_state`, `embedding_generation`, then `embedding_models`), prunes `embedding_journal`
/// now that retired identities no longer pin its watermark, and invalidates the clean-state cache.
/// Refuses an empty `keep_identities` list so a caller error can never wipe every model's vectors.
pub fn retire_unlisted_models(c: &Connection, keep_identities: &[&str]) -> Result<RetireReport> {
    if keep_identities.is_empty() {
        bail!("refusing to retire all embedding models with an empty keep list");
    }
    let keep: HashSet<&str> = keep_identities.iter().copied().collect();
    let db_path = c.path().unwrap_or("");
    let (to_retire, deleted_embeddings) = write_tx(c, |tx| {
        if !crate::store::table_exists(tx, "embedding_models")? {
            return Ok((Vec::new(), 0usize));
        }
        let existing: Vec<String> = tx
            .prepare("SELECT identity FROM embedding_models ORDER BY identity")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let to_retire: Vec<String> = existing
            .into_iter()
            .filter(|id| !keep.contains(id.as_str()))
            .collect();
        if to_retire.is_empty() {
            return Ok((to_retire, 0usize));
        }
        let has_state = has_embedding_state_table(tx);
        let has_gen = crate::store::table_exists(tx, "embedding_generation")?;
        let mut deleted = 0usize;
        for old_id in &to_retire {
            // Delete vectors before `embedding_models` to respect the foreign-key reference.
            deleted += tx.execute("DELETE FROM embeddings WHERE model=?1", [old_id])?;
            super::super::journal::delete_cursor(tx, old_id)?;
            if has_state {
                tx.execute("DELETE FROM embedding_state WHERE model=?1", [old_id])?;
            }
            if has_gen {
                // Also clears the row touched by the `embedding_generation_d` trigger above.
                tx.execute("DELETE FROM embedding_generation WHERE model=?1", [old_id])?;
            }
            tx.execute("DELETE FROM embedding_models WHERE identity=?1", [old_id])?;
        }
        super::super::journal::prune_journal(tx)?;
        Ok((to_retire, deleted))
    })?;
    for old_id in &to_retire {
        invalidate_needs_rebuild_clean(db_path, old_id);
    }
    if !to_retire.is_empty() && !db_path.is_empty() {
        let retired: HashSet<&str> = to_retire.iter().map(String::as_str).collect();
        let keep = |k: &super::super::cache::MatrixKey| {
            !(k.0 == db_path && retired.contains(k.2.as_str()))
        };
        super::super::cache::MATRICES.retain(keep);
        super::super::cache::RABITQ_INDICES.retain(keep);
        super::super::cache::VERIFIED.retain(keep);
    }
    Ok(RetireReport {
        retired_models: to_retire.len(),
        deleted_embeddings,
    })
}

/// Pending entries sharing the same `(kind, signature)` and exact `text`, encoded once and fanned
/// out to every matching target row inside the same batch transaction (#1050).
struct PendingGroup {
    /// First index in `plan.pending` for this group (canonical text and lowest journal `seq`).
    primary: usize,
    /// Additional indices in `plan.pending` matching `primary`'s `(kind, signature)` and `text`.
    duplicates: Vec<usize>,
    /// True only when `kind == "chunk"` and every target in the group is `cacheable`.
    cacheable: bool,
}

impl PendingGroup {
    fn target_count(&self) -> usize {
        1 + self.duplicates.len()
    }

    fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        std::iter::once(self.primary).chain(self.duplicates.iter().copied())
    }
}

/// Coalesce duplicate `(kind, signature)` pending entries in first-seen order so each unique text
/// is encoded once while preserving `plan.pending`'s minimum-`seq` ordering for journal pauses.
fn coalesce_pending(pending: &[PendingEntry]) -> Vec<PendingGroup> {
    let mut groups: Vec<PendingGroup> = Vec::with_capacity(pending.len());
    let mut by_key: HashMap<(&str, &str), usize> = HashMap::with_capacity(pending.len());
    for (idx, entry) in pending.iter().enumerate() {
        let key = (entry.kind.as_str(), entry.signature.as_str());
        if let Some(&group_idx) = by_key.get(&key) {
            let group = &mut groups[group_idx];
            if pending[group.primary].text == entry.text {
                group.duplicates.push(idx);
                group.cacheable &= entry.cacheable;
                continue;
            }
            if !entry.cacheable {
                group.cacheable = false;
            }
        } else {
            by_key.insert(key, groups.len());
        }
        groups.push(PendingGroup {
            primary: idx,
            duplicates: Vec::new(),
            cacheable: entry.cacheable && entry.kind == "chunk",
        });
    }
    groups
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_model_writes(
    tx: &Connection,
    identity: &str,
    manifest: &str,
    helper: &str,
    dim: usize,
    need_model_reset: bool,
    sig_updates: &[(i64, String)],
    reused_copies: &[(i64, String, Vec<u8>)],
) -> Result<()> {
    if need_model_reset {
        // New model or a changed recipe: nothing stored under this identity can be trusted.
        tx.execute("DELETE FROM embeddings WHERE model=?1", [identity])?;
        tx.execute(
            "INSERT OR REPLACE INTO embedding_models VALUES(?1,?2,?3,?4)",
            params![identity, manifest, helper, dim as i64],
        )?;
    }
    if !sig_updates.is_empty() {
        let mut stmt = tx.prepare_cached(
            "UPDATE embeddings SET signature=?1 WHERE model=?2 AND kind='chunk' AND id=?3",
        )?;
        for (id, signature) in sig_updates {
            stmt.execute(params![signature, identity, id])?;
        }
    }
    if !reused_copies.is_empty() {
        let mut stmt =
            tx.prepare_cached("INSERT OR REPLACE INTO embeddings VALUES(?1,'chunk',?2,?3,?4)")?;
        for (id, signature, vector) in reused_copies {
            stmt.execute(params![identity, id, signature, vector])?;
        }
    }
    Ok(())
}

pub(super) fn apply_removals(
    tx: &Connection,
    identity: &str,
    removals: &[(String, i64)],
) -> Result<()> {
    if !removals.is_empty() {
        let mut stmt =
            tx.prepare_cached("DELETE FROM embeddings WHERE model=?1 AND kind=?2 AND id=?3")?;
        for (kind, id) in removals {
            stmt.execute(params![identity, kind, id])?;
        }
    }
    Ok(())
}

/// Stage 2, when nothing needs encoding: check the model, then write the header, the removals and the clean state when any of
/// them is due.
#[allow(clippy::too_many_arguments)]
pub(super) fn finish_without_encoding(
    c: &Connection,
    model: &Path,
    plan: &ModelSyncPlan,
    helper: &str,
    db_path: &str,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    journal_meta: Option<&super::super::journal::JournalPlanMeta>,
    full_scan_high_water: Option<i64>,
) -> Result<()> {
    let identity = plan.identity.as_str();
    // Verify model manifest compatibility and artifact hashes without allocating an ONNX/GGUF session (#77, #687).
    verify_model_files(model, &plan.manifest)?;
    let header_written = plan.header_clean();
    let query_only: bool = c
        .pragma_query_value(None, "query_only", |r| r.get(0))
        .unwrap_or(false);
    let journal_clean = journal_meta
        .is_some_and(|meta| !meta.had_entries && header_written && plan.removals.is_empty());
    let state_clean = if journal_clean {
        true
    } else {
        let fp = rebuild_fingerprint(c, identity)?;
        is_embedding_state_clean(c, identity, helper, &fp)
    };
    let cursor_missing = !query_only
        && full_scan_high_water.is_some()
        && super::super::journal::schema_ready(c)
        && super::super::journal::read_cursor(c, identity)?
            .is_none_or(|cur| cur.helper_sha256 != helper);
    let journal_needs_commit = journal_meta.is_some_and(|meta| meta.had_entries);
    let mut marked_clean = true;
    if !header_written
        || !plan.removals.is_empty()
        || (!state_clean && !query_only)
        || (journal_needs_commit && !query_only)
        || cursor_missing
    {
        write_tx(c, |tx| {
            if !header_written {
                plan.write_header(tx, helper)?;
            }
            apply_removals(tx, identity, &plan.removals)?;
            if let Some(meta) = journal_meta {
                let has_newer = super::super::journal::has_entries_after(tx, meta.max_read_seq)?;
                super::super::journal::upsert_cursor(
                    tx,
                    identity,
                    helper,
                    meta.max_read_seq,
                    meta.final_tracked_live,
                )?;
                super::super::journal::prune_journal(tx)?;
                if !has_newer {
                    save_clean_embedding_state(tx, identity, helper)?;
                } else {
                    marked_clean = false;
                }
            } else if let Some(hw) = full_scan_high_water {
                super::super::journal::ensure_embedding_journal(tx)?;
                let has_newer = super::super::journal::has_entries_after(tx, hw)?;
                super::super::journal::upsert_cursor(tx, identity, helper, hw, plan.total as i64)?;
                super::super::journal::prune_journal(tx)?;
                if !has_newer {
                    save_clean_embedding_state(tx, identity, helper)?;
                } else {
                    marked_clean = false;
                }
            } else {
                save_clean_embedding_state(tx, identity, helper)?;
            }
            Ok(())
        })?;
        invalidate_needs_rebuild_clean(db_path, identity);
    }
    if marked_clean {
        record_needs_rebuild_clean(c, db_path, identity);
    }
    if plan.cache_hits > 0 {
        let _ = keep_going(plan.total, plan.total);
    }
    Ok(())
}

/// How far stage 2 got for one model.
pub(super) enum Embedded {
    /// Every pending entry is stored and the clean state saved.
    Done { embedded: usize, truncated: usize },
    /// `keep_going` asked to stop; `header_written` says whether the model header is already committed.
    Paused {
        embedded: usize,
        truncated: usize,
        header_written: bool,
    },
}

/// Stage 2, when entries need encoding: encode and commit them batch by batch (the first batch also writes the model header),
/// then the removals and the clean state.
#[allow(clippy::too_many_arguments)]
pub(super) fn embed_pending(
    c: &Connection,
    model: &Path,
    plan: &ModelSyncPlan,
    helper: &str,
    db_path: &str,
    cache: Option<&crate::embed_cache::EmbedCache>,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    encode_fn: EncodeFn<'_>,
    batches: &mut usize,
    max_batches: usize,
    journal_meta: Option<&super::super::journal::JournalPlanMeta>,
    full_scan_high_water: Option<i64>,
) -> Result<Embedded> {
    let identity = plan.identity.as_str();
    let total = plan.total;
    let first = total.saturating_sub(plan.pending.len()); // entries already done, so a resumed run starts at its real n
    let mut header_written = plan.header_clean();
    let mut journal_header_and_removals_done = false;
    let mut full_scan_cursor_cleared = false;
    let mut committed_live = journal_meta.map_or(0, |m| m.start_tracked_live);
    if !keep_going(first, total) {
        return Ok(Embedded::Paused {
            embedded: 0,
            truncated: 0,
            header_written,
        });
    }
    let groups = coalesce_pending(&plan.pending);
    let (mut embedded, mut truncated) = (0usize, 0usize);
    let mut marked_clean = true;
    let mut texts: Vec<String> = Vec::with_capacity(BATCH);
    let mut quantized: Vec<u8> = Vec::new();
    let mut blobs = Vec::with_capacity(BATCH);
    for (n, batch) in groups.chunks(BATCH).enumerate() {
        if *batches >= max_batches {
            mark_dirty_embedding_state(c, db_path, identity)?;
            if journal_meta.is_none() {
                let _ = write_tx(c, |tx| super::super::journal::delete_cursor(tx, identity));
            }
            bail!("stopped after {batches} batches");
        }
        // Chunk text is read now, for this batch only (#1118). A chunk edited since planning keeps its planned signature,
        // so the rebuild stops here as a pause does, and the next run plans it again.
        let chunk_ids: Vec<i64> = batch
            .iter()
            .map(|group| &plan.pending[group.primary])
            .filter(|entry| entry.text.is_none())
            .map(|entry| entry.id)
            .collect();
        let mut loaded = load_chunk_texts(c, &chunk_ids)?;
        texts.resize_with(batch.len(), String::new);
        for (text, group) in texts.iter_mut().zip(batch) {
            let entry = &plan.pending[group.primary];
            match &entry.text {
                Some(stored) => text.clone_from(stored),
                None => match loaded.remove(&entry.id) {
                    Some(current) if chunk_signature(&current) == entry.signature => {
                        *text = current;
                    }
                    _ => {
                        return Ok(Embedded::Paused {
                            embedded,
                            truncated,
                            header_written,
                        });
                    }
                },
            }
        }
        let encoded = encode_fn(model, &texts, "passage")?;
        check_identity(identity, &encoded)?;
        truncated += encoded.truncated_at_limit;
        // One buffer of `rows * (4 + dim)` bytes; `blobs` slices it per row.
        quantized.clear();
        quantized.reserve(encoded.vectors.len() * (4 + encoded.vectors.dim()));
        for v in encoded.vectors.rows() {
            quantize_into(v, &mut quantized);
        }
        blobs.clear();
        let width = 4 + encoded.vectors.dim();
        blobs.extend(
            (0..quantized.len())
                .step_by(width)
                .map(|start| start..start + width),
        );
        let next_group_idx = (n + 1) * BATCH;
        let is_last_batch = next_group_idx >= groups.len();
        write_tx(c, |tx| {
            if !header_written {
                plan.write_header(tx, helper)?;
            }
            if let Some(meta) = journal_meta
                && !journal_header_and_removals_done
            {
                apply_removals(tx, identity, &plan.removals)?;
                committed_live += meta.header_live_delta;
                committed_live -= plan.removals.len() as i64;
                journal_header_and_removals_done = true;
            }
            if journal_meta.is_none() && !full_scan_cursor_cleared {
                super::super::journal::delete_cursor(tx, identity)?;
                full_scan_cursor_cleared = true;
            }
            let mut stmt =
                tx.prepare_cached("INSERT OR REPLACE INTO embeddings VALUES(?1,?2,?3,?4,?5)")?;
            for (group, blob) in batch.iter().zip(&blobs) {
                let vector = &quantized[blob.clone()];
                for entry_idx in group.indices() {
                    let entry = &plan.pending[entry_idx];
                    stmt.execute(params![
                        identity,
                        entry.kind,
                        entry.id,
                        entry.signature,
                        vector
                    ])?;
                    if let Some(meta) = journal_meta
                        && !meta.had_vector_for(entry)
                    {
                        committed_live += 1;
                    }
                }
            }
            if let Some(meta) = journal_meta {
                if is_last_batch {
                    debug_assert_eq!(
                        committed_live, meta.final_tracked_live,
                        "journal tracked_live drift"
                    );
                    let has_newer =
                        super::super::journal::has_entries_after(tx, meta.max_read_seq)?;
                    super::super::journal::upsert_cursor(
                        tx,
                        identity,
                        helper,
                        meta.max_read_seq,
                        meta.final_tracked_live,
                    )?;
                    super::super::journal::prune_journal(tx)?;
                    if !has_newer {
                        save_clean_embedding_state(tx, identity, helper)?;
                    } else {
                        marked_clean = false;
                    }
                } else {
                    let next_min_seq = meta.seq_for(&plan.pending[groups[next_group_idx].primary]);
                    debug_assert!(
                        groups[next_group_idx..]
                            .iter()
                            .flat_map(PendingGroup::indices)
                            .all(|i| meta.seq_for(&plan.pending[i]) >= next_min_seq),
                        "coalesced groups must stay ordered by minimum journal seq"
                    );
                    let safe_last_seq = next_min_seq - 1;
                    super::super::journal::upsert_cursor(
                        tx,
                        identity,
                        helper,
                        safe_last_seq,
                        committed_live,
                    )?;
                }
            }
            Ok(())
        })?;
        if let Some(cache) = cache {
            let to_cache: Vec<(&str, &[u8])> = batch
                .iter()
                .zip(&blobs)
                .filter(|(group, _)| group.cacheable)
                .map(|(group, blob)| {
                    (
                        plan.pending[group.primary].signature.as_str(),
                        &quantized[blob.clone()],
                    )
                })
                .collect();
            if !to_cache.is_empty() {
                let _ = cache.put_batch(identity, helper, plan.dim, &to_cache);
            }
        }
        let batch_embedded: usize = batch
            .iter()
            .zip(&blobs)
            .map(|(group, _)| group.target_count())
            .sum();
        header_written = true;
        embedded += batch_embedded;
        *batches += 1;
        let done = first + embedded;
        if !keep_going(done, total) && done < total {
            return Ok(Embedded::Paused {
                embedded,
                truncated,
                header_written,
            });
        }
    }
    if journal_meta.is_none() {
        write_tx(c, |tx| {
            apply_removals(tx, identity, &plan.removals)?;
            if let Some(hw) = full_scan_high_water {
                super::super::journal::ensure_embedding_journal(tx)?;
                let has_newer = super::super::journal::has_entries_after(tx, hw)?;
                super::super::journal::upsert_cursor(tx, identity, helper, hw, plan.total as i64)?;
                super::super::journal::prune_journal(tx)?;
                if !has_newer {
                    save_clean_embedding_state(tx, identity, helper)?;
                } else {
                    marked_clean = false;
                }
            } else {
                save_clean_embedding_state(tx, identity, helper)?;
            }
            Ok(())
        })?;
    }
    if marked_clean {
        record_needs_rebuild_clean(c, db_path, identity);
    }
    Ok(Embedded::Done {
        embedded,
        truncated,
    })
}

/// The one way a rebuild stops early on request: commit the model header if no batch did (after checking the model files against
/// the manifest, so a reset never lands for a model that does not match it), then mark the state dirty so the next run resumes.
pub(super) fn pause_model(
    c: &Connection,
    model: &Path,
    plan: &ModelSyncPlan,
    helper: &str,
    db_path: &str,
    header_written: bool,
    journal_mode: bool,
) -> Result<()> {
    if !header_written {
        verify_model_files(model, &plan.manifest)?;
        write_tx(c, |tx| {
            plan.write_header(tx, helper)?;
            super::super::journal::delete_cursor(tx, &plan.identity)?;
            Ok(())
        })?;
    } else if !journal_mode {
        write_tx(c, |tx| {
            super::super::journal::delete_cursor(tx, &plan.identity)
        })?;
    }
    mark_dirty_embedding_state(c, db_path, &plan.identity)
}
