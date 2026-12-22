//! Rebuild execution: apply model headers, batched encoding commits, removals, and early pauses.
use super::super::BATCH;
use super::super::pool::check_identity;
use super::super::quant::quantize_into;
use super::EncodeFn;
use super::plan::{ModelSyncPlan, verify_model_files};
use super::state::{
    invalidate_needs_rebuild_clean, is_embedding_state_clean, mark_dirty_embedding_state,
    rebuild_fingerprint, record_needs_rebuild_clean, save_clean_embedding_state,
};
use crate::store::write_tx;
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use std::path::Path;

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
    let (mut embedded, mut truncated) = (0usize, 0usize);
    let mut marked_clean = true;
    let mut texts: Vec<String> = Vec::with_capacity(BATCH);
    let mut quantized: Vec<u8> = Vec::new();
    let mut blobs = Vec::with_capacity(BATCH);
    for (n, batch) in plan.pending.chunks(BATCH).enumerate() {
        if *batches >= max_batches {
            mark_dirty_embedding_state(c, db_path, identity)?;
            if journal_meta.is_none() {
                let _ = write_tx(c, |tx| super::super::journal::delete_cursor(tx, identity));
            }
            bail!("stopped after {batches} batches");
        }
        texts.resize_with(batch.len(), String::new);
        for (text, entry) in texts.iter_mut().zip(batch) {
            text.clone_from(&entry.text);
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
        let next_idx = (n + 1) * BATCH;
        let is_last_batch = next_idx >= plan.pending.len();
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
            for (entry, blob) in batch.iter().zip(&blobs) {
                stmt.execute(params![
                    identity,
                    entry.kind,
                    entry.id,
                    entry.signature,
                    &quantized[blob.clone()]
                ])?;
                if let Some(meta) = journal_meta
                    && !meta.had_vector_for(entry)
                {
                    committed_live += 1;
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
                    let safe_last_seq = meta.seq_for(&plan.pending[next_idx]) - 1;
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
                .filter(|(entry, _)| entry.cacheable && entry.kind == "chunk")
                .map(|(entry, blob)| (entry.signature.as_str(), &quantized[blob.clone()]))
                .collect();
            if !to_cache.is_empty() {
                let _ = cache.put_batch(identity, helper, plan.dim, &to_cache);
            }
        }
        header_written = true;
        embedded += batch.len();
        *batches += 1;
        let done = first + n * BATCH + batch.len();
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
