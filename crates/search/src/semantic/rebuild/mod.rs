//! Embedding rebuild: the clean-state bookkeeping, `needs_rebuild`, and the batched rebuild pipeline.
use super::cache::{conn_state_key, matrix_key};
use super::pool::{Encoded, encode_with_identity};
use super::{MAX_MODELS, helper_hash, identity, read_snapshot, stored_helper};
use anyhow::{Result, bail};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

mod execute;
mod plan;
mod state;

pub(super) use self::plan::{ModelSyncPlan, PendingEntry, UnmatchedChunk, personal_chunk_set};
#[cfg(test)]
pub(super) use self::state::EMBEDDING_STATE_SCHEMA;
pub(super) use self::state::{
    NEEDS_REBUILD_CLEAN, has_embedding_state_table, is_embedding_state_clean, read_embedding_state,
    rebuild_fingerprint,
};

use self::execute::{
    Embedded, FinishOutcome, FullScanWatermark, embed_pending, finish_without_encoding, pause_model,
};
pub use self::execute::{RetireReport, retire_unlisted_models};
use self::plan::{SignedChunk, plan_model, scan_chunks};
#[cfg(test)]
use self::state::mark_dirty_embedding_state;
use self::state::{
    CorpusRebuildFingerprint, corpus_rebuild_fingerprint, embeddings_match_corpus,
    model_files_ready, rebuild_fingerprint_with_corpus, record_needs_rebuild_clean,
};

/// Ids bound per `IN (...)` query, well under SQLite's bind-parameter limit.
pub(crate) const IN_BATCH_SIZE: usize = 250;

/// `?,?,...` with `n` placeholders, for an `IN (...)` list.
pub(crate) fn in_placeholders(n: usize) -> String {
    std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",")
}

/// Fast read-only check whether `rebuild` would do any work (embedding, migration, removal, or model verification).
/// Inspects `manifest.json` and artifact metadata without hashing/loading model weights, and queries SQLite with zero write locks.
///
/// Chunk signatures are compared in the current form only (`chunk_vector_signature`). A vector still stored under the form used
/// before 17 Nov 2026 (`old_chunk_signature`) therefore reports `true`: `rebuild` has to move its signature to the current form
/// (`plan_model`'s `sig_updates`), which is work even though nothing is re-embedded. `cache::verify` accepts both forms
/// (`chunk_signature_matches`) for the opposite reason: it decides whether a search may use a stored vector, and a database
/// not yet rebuilt since the change must stay searchable. Do not share one comparison between the two.
pub fn needs_rebuild(c: &Connection, models: &[PathBuf]) -> Result<bool> {
    if models.is_empty() || models.len() > MAX_MODELS {
        bail!("give 1 to {MAX_MODELS} --model directories");
    }
    let helper = helper_hash()?;
    let snapshot = read_snapshot(c)?;
    let c = snapshot.as_deref().unwrap_or(c);
    let db_path = c.path().unwrap_or("");
    let mut corpus_fp: Option<CorpusRebuildFingerprint> = None;
    for model in models {
        let (identity, manifest) = match identity(model) {
            Ok(pair) => pair,
            Err(_) => return Ok(true),
        };
        if !model_files_ready(model, &manifest) {
            return Ok(true);
        }
        if stored_helper(c, &identity)?.as_deref() != Some(helper.as_str()) {
            return Ok(true);
        }

        // O(1) per-connection fast path when the DB has not changed on this or another connection (#210).
        if !db_path.is_empty()
            && let Ok(key) = matrix_key(c, &identity)
            && let Ok(check) = conn_state_key(c)
            && NEEDS_REBUILD_CLEAN.knows(&key, &check)?
        {
            continue;
        }

        // O(1) journal fast path when this model has a valid watermark cursor (#737).
        if let Some(pending) = super::journal::has_pending_entries(c, &identity, &helper)? {
            if pending {
                return Ok(true);
            }
            record_needs_rebuild_clean(c, db_path, &identity);
            continue;
        }

        // O(1) SQLite pre-check for fresh/read-only connections: detects added/deleted chunks or records without reading chunk text,
        // and short-circuits when persistent `embedding_state` confirms zero un-rebuilt updates (#210).
        let corpus = match corpus_fp {
            Some(c_fp) => c_fp,
            None => {
                let c_fp = corpus_rebuild_fingerprint(c)?;
                corpus_fp = Some(c_fp);
                c_fp
            }
        };
        let fp = rebuild_fingerprint_with_corpus(c, &identity, corpus)?;
        if fp.emb_chunks != fp.live_chunks
            || fp.max_emb_chunk_id != fp.max_chunk_id
            || fp.emb_records != fp.record_count
            || fp.max_emb_record_id != fp.max_record_id
        {
            return Ok(true);
        }
        if is_embedding_state_clean(c, &identity, &helper, &fp) {
            record_needs_rebuild_clean(c, db_path, &identity);
            continue;
        }

        if !embeddings_match_corpus(c, &identity)? {
            return Ok(true);
        }
        record_needs_rebuild_clean(c, db_path, &identity);
    }
    Ok(false)
}

pub fn rebuild(c: &mut Connection, models: &[PathBuf]) -> Result<Value> {
    rebuild_with(c, models, &mut |_, _| {})
}

/// Like `rebuild`, but once every model in `models` finishes without pausing, retires every other
/// identity in `embedding_models` (deleting its vectors, journal cursor, state, and model row) and
/// prunes `embedding_journal`. Only call when `models` is the complete active set (#1117).
pub fn rebuild_retiring(c: &mut Connection, models: &[PathBuf]) -> Result<Value> {
    rebuild_batches_inner(
        c,
        models,
        CacheTarget::Default,
        &mut |_, _| true,
        usize::MAX,
        None,
        true,
    )
}

/// `rebuild` that reports `(entries handled, entries in total)` for the model being embedded.
pub fn rebuild_with(
    c: &mut Connection,
    models: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Value> {
    rebuild_while(c, models, &mut |d, t| {
        progress(d, t);
        true
    })
}

/// Like `rebuild_with`, stopping cleanly after the last committed batch when `keep_going(done, total)` returns `false` (#632).
pub fn rebuild_while(
    c: &mut Connection,
    models: &[PathBuf],
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Value> {
    rebuild_batches(c, models, CacheTarget::Default, keep_going, usize::MAX)
}

/// Like `rebuild`, using the global embedding cache inside an explicit Footnote `state_dir` (#77).
pub fn rebuild_in_state(c: &mut Connection, models: &[PathBuf], state_dir: &Path) -> Result<Value> {
    rebuild_while_in_state(c, models, state_dir, &mut |_, _| true)
}

/// Like `rebuild_while`, using the global embedding cache inside an explicit Footnote `state_dir` (#77).
pub fn rebuild_while_in_state(
    c: &mut Connection,
    models: &[PathBuf],
    state_dir: &Path,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Value> {
    rebuild_batches(
        c,
        models,
        CacheTarget::StateDir(state_dir),
        keep_going,
        usize::MAX,
    )
}

/// `rebuild_with` that stops with an error after `max_batches` committed batches (tests simulate a killed run with it).
pub fn rebuild_stopping(
    c: &mut Connection,
    models: &[PathBuf],
    progress: &mut dyn FnMut(usize, usize),
    max_batches: usize,
) -> Result<Value> {
    // Each batch of vectors is committed, so a killed run resumes at the first chunk without a vector.
    rebuild_batches(
        c,
        models,
        CacheTarget::Default,
        &mut |d, t| {
            progress(d, t);
            true
        },
        max_batches,
    )
}

pub(super) enum CacheTarget<'a> {
    Default,
    StateDir(&'a Path),
    #[cfg(test)]
    Explicit(&'a crate::embed_cache::EmbedCache),
}

pub(super) fn rebuild_batches(
    c: &mut Connection,
    models: &[PathBuf],
    cache_target: CacheTarget<'_>,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    max_batches: usize,
) -> Result<Value> {
    rebuild_batches_inner(
        c,
        models,
        cache_target,
        keep_going,
        max_batches,
        None,
        false,
    )
}

pub(super) type EncodeFn<'a> = &'a mut dyn FnMut(&Path, &[String], &str) -> Result<Encoded>;

/// The rebuild report: totals over every model handled, and one entry per model.
#[derive(Default)]
struct RebuildReport {
    embedded: usize,
    cache_hits: usize,
    cache_misses: usize,
    retired_models: usize,
    deleted_embeddings: usize,
    models: Vec<Value>,
    dimensions: Vec<usize>,
}

impl RebuildReport {
    fn add(&mut self, plan: &ModelSyncPlan, embedded: usize, truncated: usize, removed: usize) {
        self.embedded += embedded;
        self.cache_hits += plan.cache_hits;
        self.cache_misses += plan.cache_misses;
        self.models.push(json!({"model_sha256":plan.identity,"embedded":embedded,"reused":plan.reused,"cache_hits":plan.cache_hits,"cache_misses":plan.cache_misses,"removed":removed,"truncated_at_limit":truncated}));
    }

    fn finish(self, paused: bool) -> Value {
        let mut out = json!({"embedded":self.embedded,"cache_hits":self.cache_hits,"cache_misses":self.cache_misses,"models":self.models,"dimension":self.dimensions[0],"dimensions":self.dimensions,"storage":"int8","derived_only":true});
        if self.retired_models > 0 {
            out["retired_models"] = json!(self.retired_models);
            out["deleted_embeddings"] = json!(self.deleted_embeddings);
        }
        if paused {
            out["paused"] = json!(true);
        }
        out
    }
}

#[cfg(test)]
pub(super) fn rebuild_batches_with_encoder(
    c: &mut Connection,
    models: &[PathBuf],
    cache_target: CacheTarget<'_>,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    max_batches: usize,
    encode_fn: EncodeFn<'_>,
) -> Result<Value> {
    rebuild_batches_inner(
        c,
        models,
        cache_target,
        keep_going,
        max_batches,
        Some(encode_fn),
        false,
    )
}

#[cfg(test)]
pub(super) fn rebuild_batches_with_encoder_retiring(
    c: &mut Connection,
    models: &[PathBuf],
    cache_target: CacheTarget<'_>,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    max_batches: usize,
    encode_fn: EncodeFn<'_>,
) -> Result<Value> {
    rebuild_batches_inner(
        c,
        models,
        cache_target,
        keep_going,
        max_batches,
        Some(encode_fn),
        true,
    )
}

fn rebuild_batches_inner(
    c: &mut Connection,
    models: &[PathBuf],
    cache_target: CacheTarget<'_>,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    max_batches: usize,
    mut encode_fn: Option<EncodeFn<'_>>,
    retire_others: bool,
) -> Result<Value> {
    if models.is_empty() || models.len() > MAX_MODELS {
        bail!("give 1 to {MAX_MODELS} --model directories");
    }
    let helper = helper_hash()?;
    let db_path = c.path().unwrap_or("").to_string();
    let db_encrypted = crate::store::is_encrypted_conn(c);
    let mut personal_ids: Option<HashSet<i64>> = None;
    let mut owned_cache: Option<Option<crate::embed_cache::EmbedCache>> = None;
    let mut batches = 0usize;
    let mut report = RebuildReport::default();
    // Multi-model chunk scan is deferred lazily so incremental journal drains never full-scan (#737).
    let mut scanned: Option<Vec<SignedChunk>> = None;
    let mut scanned_state: Option<super::cache::CorpusState> = None;
    let query_only: bool = c
        .pragma_query_value(None, "query_only", |r| r.get(0))
        .unwrap_or(false);
    let mut active_identities: Vec<String> = Vec::with_capacity(models.len());
    for model in models.iter() {
        let (model_id, manifest) = identity(model)?;
        active_identities.push(model_id.clone());
        let journal_attempt = super::journal::try_plan_model_from_journal(
            c,
            model,
            &model_id,
            &manifest,
            &helper,
            db_encrypted,
            &mut personal_ids,
        )?;
        let (mut plan, unmatched, mut journal_meta, full_scan) =
            if let Some((plan, unmatched, meta)) = journal_attempt {
                (plan, unmatched, Some(meta), None)
            } else {
                if !query_only {
                    super::journal::ensure_embedding_journal(c)?;
                }
                let full_scan = if super::journal::schema_ready(c) {
                    let tx = c.transaction()?;
                    let watermark = FullScanWatermark {
                        high_water: super::journal::max_journal_seq(&tx)?,
                        expected_emb_gen: super::journal::current_emb_gen(&tx, &model_id)?,
                    };
                    tx.commit()?;
                    Some(watermark)
                } else {
                    None
                };
                let pids = match personal_ids.as_ref() {
                    Some(pids) => pids,
                    None => personal_ids.insert(personal_chunk_set(c)?),
                };
                if models.len() > 1 {
                    let current_state = super::cache::corpus_state(c)?;
                    if scanned_state != Some(current_state) {
                        // Ids and signatures only: the text of each chunk is read again when it is encoded (#1118).
                        let mut all = Vec::new();
                        scan_chunks(c, |ch| {
                            all.push(SignedChunk {
                                id: ch.id,
                                signature: ch.signature,
                            });
                            Ok(())
                        })?;
                        scanned = Some(all);
                        scanned_state = Some(current_state);
                    }
                }
                let (plan, unmatched) =
                    plan_model(c, model, &helper, db_encrypted, pids, scanned.as_deref())?;
                (plan, unmatched, None, full_scan)
            };
        report.dimensions.push(plan.dim);
        let active_cache: Option<&crate::embed_cache::EmbedCache> =
            if unmatched.iter().any(|(_, _, ok)| *ok) {
                match cache_target {
                    CacheTarget::Default => owned_cache
                        .get_or_insert_with(crate::embed_cache::EmbedCache::open_default)
                        .as_ref(),
                    CacheTarget::StateDir(dir) => owned_cache
                        .get_or_insert_with(|| crate::embed_cache::EmbedCache::open_in_state(dir))
                        .as_ref(),
                    #[cfg(test)]
                    CacheTarget::Explicit(cache) => Some(cache),
                }
            } else {
                None
            };
        plan.take_unmatched(unmatched, active_cache, &helper, journal_meta.as_mut());
        if let Some(meta) = journal_meta.as_ref() {
            super::journal::sort_pending_by_seq(&mut plan, meta);
        }
        if plan.pending.is_empty() {
            match finish_without_encoding(
                c,
                model,
                &plan,
                &helper,
                &db_path,
                keep_going,
                journal_meta.as_ref(),
                full_scan,
            )? {
                FinishOutcome::Done => report.add(&plan, 0, 0, plan.removals.len()),
                FinishOutcome::Stale => {
                    bail!(
                        "embedding generation changed concurrently for {model_id} during rebuild; retry"
                    );
                }
            }
            continue;
        }
        let mut encode_batch =
            |path: &Path, texts: &[String], kind: &str| match encode_fn.as_deref_mut() {
                Some(encode) => encode(path, texts, kind),
                None => encode_with_identity(path, &model_id, texts, kind),
            };
        match embed_pending(
            c,
            model,
            &plan,
            &helper,
            &db_path,
            active_cache,
            keep_going,
            &mut encode_batch,
            &mut batches,
            max_batches,
            journal_meta.as_ref(),
            full_scan,
        )? {
            Embedded::Done {
                embedded,
                truncated,
            } => report.add(&plan, embedded, truncated, plan.removals.len()),
            Embedded::Stale { .. } => {
                bail!(
                    "embedding generation changed concurrently for {model_id} during rebuild; retry"
                );
            }
            Embedded::Paused {
                embedded,
                truncated,
                header_written,
            } => {
                pause_model(
                    c,
                    model,
                    &plan,
                    &helper,
                    &db_path,
                    header_written,
                    journal_meta.is_some(),
                )?;
                report.add(&plan, embedded, truncated, 0);
                return Ok(report.finish(true));
            }
        }
    }
    if retire_others && !query_only {
        let keep: Vec<&str> = active_identities.iter().map(String::as_str).collect();
        let retired = retire_unlisted_models(c, &keep)?;
        report.retired_models = retired.retired_models;
        report.deleted_embeddings = retired.deleted_embeddings;
    }
    Ok(report.finish(false))
}

#[cfg(test)]
mod tests;
