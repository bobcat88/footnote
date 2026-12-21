//! Embedding rebuild: the clean-state bookkeeping, `needs_rebuild`, and the batched rebuild pipeline.
use super::cache::{ConnScopedCache, MAX_CLEAN_ENTRIES, conn_state_key, matrix_key};
use super::pool::{Encoded, check_identity, encode};
use super::quant::quantize_into;
use super::{
    BATCH, MAX_MODELS, chunk_signature, chunk_text, chunk_vector_signature, helper_hash, identity,
    old_chunk_signature, read_snapshot, record_signature, record_text, stored_helper,
};
use crate::manifest::ModelManifest;
use crate::store::{IN_BATCH_SIZE, in_placeholders, write_tx};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RebuildFingerprint {
    pub(super) live_chunks: i64,
    pub(super) max_chunk_id: i64,
    pub(super) chunk_seq: i64,
    pub(super) source_count: i64,
    pub(super) source_rev: i64,
    pub(super) record_count: i64,
    pub(super) max_record_id: i64,
    pub(super) record_rev: i64,
    pub(super) emb_chunks: i64,
    pub(super) max_emb_chunk_id: i64,
    pub(super) emb_records: i64,
    pub(super) max_emb_record_id: i64,
}

/// Per `(database, model)`: when it was last used, and the connection states known clean.
pub(super) static NEEDS_REBUILD_CLEAN: ConnScopedCache<(), ()> =
    ConnScopedCache::new(MAX_CLEAN_ENTRIES, "needs_rebuild cache poisoned");

pub(super) const EMBEDDING_STATE_SCHEMA: &str = concat!(
    "CREATE TABLE IF NOT EXISTS embedding_state(
    model TEXT PRIMARY KEY,
    helper_sha256 TEXT NOT NULL,
    live_chunks INTEGER NOT NULL,
    max_chunk_id INTEGER NOT NULL,
    chunk_seq INTEGER NOT NULL,
    source_count INTEGER NOT NULL,
    source_rev INTEGER NOT NULL,
    record_count INTEGER NOT NULL,
    max_record_id INTEGER NOT NULL,
    record_rev INTEGER NOT NULL,
    emb_chunks INTEGER NOT NULL,
    max_emb_chunk_id INTEGER NOT NULL,
    emb_records INTEGER NOT NULL,
    max_emb_record_id INTEGER NOT NULL,
    dirty INTEGER NOT NULL DEFAULT 0
);
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_chunks_u
AFTER UPDATE OF heading,text,source_id ON chunks
BEGIN
    UPDATE embedding_state SET dirty=dirty+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_chunks_d
AFTER DELETE ON chunks
BEGIN
    UPDATE embedding_state SET dirty=dirty+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_sources_u
AFTER UPDATE OF status,sha256,revision ON sources
BEGIN
    UPDATE embedding_state SET dirty=dirty+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_records_u
AFTER UPDATE OF payload_sha256,revision,payload ON records
BEGIN
    UPDATE embedding_state SET dirty=dirty+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_records_d
AFTER DELETE ON records
BEGIN
    UPDATE embedding_state SET dirty=dirty+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_embeddings_u
AFTER UPDATE OF signature,vector ON embeddings
BEGIN
    UPDATE embedding_state SET dirty=dirty+1 WHERE model=NEW.model;
END;
CREATE TRIGGER IF NOT EXISTS embedding_state_dirty_embeddings_d
AFTER DELETE ON embeddings
BEGIN
    UPDATE embedding_state SET dirty=dirty+1 WHERE model=OLD.model;
END;
",
    super::embedding_generation_sql!(),
    "\n"
);

#[derive(Clone, Copy)]
pub(super) struct CorpusRebuildFingerprint {
    pub(super) live_chunks: i64,
    pub(super) max_chunk_id: i64,
    pub(super) chunk_seq: i64,
    pub(super) source_count: i64,
    pub(super) source_rev: i64,
    pub(super) record_count: i64,
    pub(super) max_record_id: i64,
    pub(super) record_rev: i64,
}

pub(super) fn corpus_rebuild_fingerprint(c: &Connection) -> Result<CorpusRebuildFingerprint> {
    Ok(c.query_row(
        "SELECT corpus_chunks.n, corpus_chunks.max_id,
                COALESCE((SELECT seq FROM sqlite_sequence WHERE name='chunks'),0),
                corpus_sources.n, corpus_sources.revision,
                corpus_records.n, corpus_records.max_id, corpus_records.revision
         FROM (SELECT count(*) n, COALESCE(max(c.id),0) max_id
               FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed') corpus_chunks,
              (SELECT count(*) n, COALESCE(sum(revision),0) revision FROM sources) corpus_sources,
              (SELECT count(*) n, COALESCE(max(id),0) max_id, COALESCE(sum(revision),0) revision FROM records) corpus_records",
        [],
        |r| Ok(CorpusRebuildFingerprint {
            live_chunks: r.get(0)?,
            max_chunk_id: r.get(1)?,
            chunk_seq: r.get(2)?,
            source_count: r.get(3)?,
            source_rev: r.get(4)?,
            record_count: r.get(5)?,
            max_record_id: r.get(6)?,
            record_rev: r.get(7)?,
        }),
    )?)
}

pub(super) fn rebuild_fingerprint_with_corpus(
    c: &Connection,
    identity: &str,
    corpus: CorpusRebuildFingerprint,
) -> Result<RebuildFingerprint> {
    let (emb_chunks, max_emb_chunk_id): (i64, i64) = c.query_row(
        "SELECT count(*), COALESCE(max(id),0) FROM embeddings WHERE model=?1 AND kind='chunk'",
        [identity],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (emb_records, max_emb_record_id): (i64, i64) = c.query_row(
        "SELECT count(*), COALESCE(max(id),0) FROM embeddings WHERE model=?1 AND kind='record'",
        [identity],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(RebuildFingerprint {
        live_chunks: corpus.live_chunks,
        max_chunk_id: corpus.max_chunk_id,
        chunk_seq: corpus.chunk_seq,
        source_count: corpus.source_count,
        source_rev: corpus.source_rev,
        record_count: corpus.record_count,
        max_record_id: corpus.max_record_id,
        record_rev: corpus.record_rev,
        emb_chunks,
        max_emb_chunk_id,
        emb_records,
        max_emb_record_id,
    })
}

pub(super) fn rebuild_fingerprint(c: &Connection, identity: &str) -> Result<RebuildFingerprint> {
    let snapshot = read_snapshot(c)?;
    let c = snapshot.as_deref().unwrap_or(c);
    rebuild_fingerprint_with_corpus(c, identity, corpus_rebuild_fingerprint(c)?)
}

pub(super) fn has_embedding_state_table(c: &Connection) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='embedding_state')",
        [],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

pub(super) fn is_embedding_state_clean(
    c: &Connection,
    identity: &str,
    helper: &str,
    fp: &RebuildFingerprint,
) -> bool {
    if !has_embedding_state_table(c) {
        return false;
    }
    let row: Option<(String, RebuildFingerprint, i64)> = c
        .query_row(
            "SELECT helper_sha256, live_chunks, max_chunk_id, chunk_seq, source_count, source_rev, record_count, max_record_id, record_rev, emb_chunks, max_emb_chunk_id, emb_records, max_emb_record_id, dirty FROM embedding_state WHERE model=?1",
            [identity],
            |r| {
                Ok((
                    r.get(0)?,
                    RebuildFingerprint {
                        live_chunks: r.get(1)?,
                        max_chunk_id: r.get(2)?,
                        chunk_seq: r.get(3)?,
                        source_count: r.get(4)?,
                        source_rev: r.get(5)?,
                        record_count: r.get(6)?,
                        max_record_id: r.get(7)?,
                        record_rev: r.get(8)?,
                        emb_chunks: r.get(9)?,
                        max_emb_chunk_id: r.get(10)?,
                        emb_records: r.get(11)?,
                        max_emb_record_id: r.get(12)?,
                    },
                    r.get(13)?,
                ))
            },
        )
        .optional()
        .unwrap_or(None);
    matches!(row, Some((h, stored_fp, 0)) if h == helper && stored_fp == *fp)
}

pub(super) fn save_clean_embedding_state(
    tx: &Connection,
    identity: &str,
    helper: &str,
) -> Result<()> {
    tx.execute_batch(EMBEDDING_STATE_SCHEMA)?;
    let fp = rebuild_fingerprint(tx, identity)?;
    tx.execute(
        "INSERT OR REPLACE INTO embedding_state VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0)",
        params![
            identity,
            helper,
            fp.live_chunks,
            fp.max_chunk_id,
            fp.chunk_seq,
            fp.source_count,
            fp.source_rev,
            fp.record_count,
            fp.max_record_id,
            fp.record_rev,
            fp.emb_chunks,
            fp.max_emb_chunk_id,
            fp.emb_records,
            fp.max_emb_record_id,
        ],
    )?;
    Ok(())
}

/// Count one more un-rebuilt change for `identity`, failing closed: the clean fast path is dropped first, and a write that does
/// not land (busy database, I/O error) is an error the caller returns, never a silent `dirty=0` over mutated vectors.
pub(super) fn mark_dirty_embedding_state(
    c: &Connection,
    db_path: &str,
    identity: &str,
) -> Result<()> {
    invalidate_needs_rebuild_clean(db_path, identity);
    if has_embedding_state_table(c) {
        write_tx(c, |tx| {
            tx.execute(
                "UPDATE embedding_state SET dirty=dirty+1 WHERE model=?1",
                [identity],
            )?;
            Ok(())
        })
        .context("mark embedding state dirty")?;
    }
    Ok(())
}

pub(super) fn record_needs_rebuild_clean(c: &Connection, db_path: &str, identity: &str) {
    if db_path.is_empty() {
        return;
    }
    if let Ok(key) = matrix_key(c, identity)
        && let Ok(check) = conn_state_key(c)
    {
        let _ = NEEDS_REBUILD_CLEAN.record(key, check);
    }
}

pub(super) fn invalidate_needs_rebuild_clean(db_path: &str, identity: &str) {
    if db_path.is_empty() {
        return;
    }
    NEEDS_REBUILD_CLEAN.retain(|k| !(k.0 == db_path && k.2 == identity));
}

/// Whether `manifest` names a runtime this build supports and a valid dimension, and lists a hash for every model file, each
/// present and non-empty in `model`. Reads file metadata only: nothing is hashed and no weights are loaded.
fn model_files_ready(model: &Path, manifest: &str) -> bool {
    let Ok(parsed) = ModelManifest::parse(manifest) else {
        return false;
    };
    let runtime = parsed.runtime.as_str();
    if runtime == "llama.cpp" {
        if cfg!(not(feature = "llama")) {
            return false;
        }
    } else if runtime != "onnx" {
        return false;
    }
    if parsed.dimension_in_range().is_none() {
        return false;
    }
    for name in crate::encoder::files(runtime) {
        if parsed.file_hash(name).unwrap_or("").is_empty() {
            return false;
        }
        let Ok(meta) = std::fs::metadata(model.join(name)) else {
            return false;
        };
        if !meta.is_file() || meta.len() == 0 {
            return false;
        }
    }
    true
}

/// Whether the vectors stored for `identity` are exactly the live corpus: one per indexed chunk and per record, each under its
/// current signature, none of an unknown kind or for a row that is gone. Read-only; strict about the signature form (see `needs_rebuild`).
fn embeddings_match_corpus(c: &Connection, identity: &str) -> Result<bool> {
    let mut have_chunks: HashMap<i64, String> = HashMap::new();
    let mut have_records: HashMap<i64, String> = HashMap::new();
    {
        let mut s = c.prepare("SELECT kind,id,signature FROM embeddings WHERE model=?1")?;
        let mut rows = s.query([identity])?;
        while let Some(r) = rows.next()? {
            let kind: String = r.get(0)?;
            let id: i64 = r.get(1)?;
            let sig: String = r.get(2)?;
            match kind.as_str() {
                "chunk" => {
                    have_chunks.insert(id, sig);
                }
                "record" => {
                    have_records.insert(id, sig);
                }
                _ => return Ok(false),
            }
        }
    }

    let mut live_chunks = 0usize;
    {
        let mut s = c.prepare(
            "SELECT c.id,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed'",
        )?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let heading: String = r.get(1)?;
            let text: String = r.get(2)?;
            let sig = chunk_vector_signature(&heading, &text);
            if have_chunks.get(&id) != Some(&sig) {
                return Ok(false);
            }
            live_chunks += 1;
        }
    }
    if have_chunks.len() != live_chunks {
        return Ok(false);
    }

    let mut live_records = 0usize;
    {
        let mut s = c.prepare("SELECT id,payload_sha256,revision FROM records")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let sha: String = r.get(1)?;
            let rev: i64 = r.get(2)?;
            let sig = record_signature(&sha, rev);
            if have_records.get(&id) != Some(&sig) {
                return Ok(false);
            }
            live_records += 1;
        }
    }
    Ok(have_records.len() == live_records)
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

pub(super) struct PendingEntry {
    pub(super) kind: String,
    pub(super) id: i64,
    pub(super) signature: String,
    pub(super) text: String,
    pub(super) cacheable: bool,
}

/// An indexed chunk with the text the encoder sees and its content signature.
pub(super) struct ScannedChunk {
    pub(super) id: i64,
    pub(super) sha: String,
    pub(super) revision: i64,
    pub(super) text: String,
    pub(super) signature: String,
}

/// Every chunk of an indexed source in id order, with its embedding text and signature.
pub(super) fn scan_chunks(c: &Connection, mut each: impl FnMut(ScannedChunk)) -> Result<()> {
    let mut s = c.prepare("SELECT c.id,s.sha256,s.revision,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' ORDER BY c.id")?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let (id, sha, revision, heading, text): (i64, String, i64, String, String) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
        let text = chunk_text(&heading, &text);
        let signature = chunk_signature(&text);
        each(ScannedChunk {
            id,
            sha,
            revision,
            text,
            signature,
        });
    }
    Ok(())
}

pub(super) fn personal_chunk_set(c: &Connection) -> Result<HashSet<i64>> {
    let has_memories: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memories')",
        [],
        |r| r.get(0),
    )?;
    if !has_memories {
        return Ok(HashSet::new());
    }
    crate::store::personal_chunk_ids(c)
}

/// Verify model artifact SHA-256 hashes against `manifest.json` without allocating an encoder session (#77).
pub(super) fn verify_model_files(model: &Path, manifest_json: &str) -> Result<()> {
    let parsed = ModelManifest::parse(manifest_json)?;
    let runtime = parsed.runtime.as_str();
    if runtime == "llama.cpp" {
        if cfg!(not(feature = "llama")) {
            bail!("this build has no llama.cpp support; rebuild with --features llama");
        }
    } else if runtime != "onnx" {
        bail!("unsupported embedding runtime: {runtime}");
    }
    parsed
        .dimension_in_range()
        .context("manifest lists no valid dimension")?;
    for name in crate::encoder::files(runtime) {
        let path = model.join(name);
        let expected = parsed
            .file_hash(name)
            .context("manifest lists no hash for a model file")?;
        crate::encoder::verify_file_hash(&path, expected, name)?;
    }
    Ok(())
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

pub(super) fn rebuild_batches(
    c: &mut Connection,
    models: &[PathBuf],
    cache_target: CacheTarget<'_>,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    max_batches: usize,
) -> Result<Value> {
    rebuild_batches_with_encoder(
        c,
        models,
        cache_target,
        keep_going,
        max_batches,
        &mut encode,
    )
}

pub(super) type EncodeFn<'a> = &'a mut dyn FnMut(&Path, &[String], &str) -> Result<Encoded>;

/// The shortlist vector lookup: parameters are `model`, `kind`, and a JSON array of ids.
pub(super) fn prepare_shortlist(c: &Connection) -> Result<rusqlite::CachedStatement<'_>> {
    Ok(c.prepare_cached(
        "SELECT id,signature,vector FROM embeddings WHERE model=?1 AND kind=?2 AND id IN (SELECT value FROM json_each(?3))",
    )?)
}

pub(super) fn fetch_chunk_vectors_by_ids(
    c: &Connection,
    identity: &str,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<u8>>> {
    let mut out = HashMap::with_capacity(ids.len());
    for batch in ids.chunks(IN_BATCH_SIZE) {
        let sql = format!(
            "SELECT id,vector FROM embeddings WHERE model=?1 AND kind='chunk' AND id IN ({})",
            in_placeholders(batch.len())
        );
        let mut s = c.prepare(&sql)?;
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + batch.len());
        params_vec.push(&identity);
        for id in batch {
            params_vec.push(id);
        }
        let mut rows = s.query(rusqlite::params_from_iter(params_vec))?;
        while let Some(r) = rows.next()? {
            out.insert(r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?);
        }
    }
    Ok(out)
}

/// A chunk with no reusable vector: `(id, signature, text, cacheable)`, where `cacheable` says the global cache may serve or keep it.
pub(super) type UnmatchedChunk = (i64, String, String, bool);

/// What one model's rebuild has to do, decided before anything is written.
pub(super) struct ModelSyncPlan {
    pub(super) identity: String,
    pub(super) manifest: String,
    pub(super) dim: usize,
    /// New model or changed recipe: every vector stored under this identity is dropped first.
    pub(super) need_model_reset: bool,
    /// Vectors kept as they are whose signature moves to the current form.
    pub(super) sig_updates: Vec<(i64, String)>,
    /// Vectors copied from another chunk with the same text, or from the global cache.
    pub(super) reused_copies: Vec<(i64, String, Vec<u8>)>,
    /// Stored vectors whose chunk or record is gone.
    pub(super) removals: Vec<(String, i64)>,
    /// Entries to encode: chunks first, then records.
    pub(super) pending: Vec<PendingEntry>,
    /// Live chunks and records.
    pub(super) total: usize,
    pub(super) reused: usize,
    pub(super) cache_hits: usize,
    pub(super) cache_misses: usize,
}

impl ModelSyncPlan {
    /// Whether the model header writes (reset, signature updates, reused copies) have nothing to do.
    fn header_clean(&self) -> bool {
        !self.need_model_reset && self.sig_updates.is_empty() && self.reused_copies.is_empty()
    }

    fn write_header(&self, tx: &Connection, helper: &str) -> Result<()> {
        apply_model_writes(
            tx,
            &self.identity,
            &self.manifest,
            helper,
            self.dim,
            self.need_model_reset,
            &self.sig_updates,
            &self.reused_copies,
        )
    }

    /// Serve the cacheable `unmatched` chunks from the global cache where it holds them; the rest go to `pending`, ahead of the
    /// records already there.
    fn take_unmatched(
        &mut self,
        unmatched: Vec<UnmatchedChunk>,
        cache: Option<&crate::embed_cache::EmbedCache>,
        helper: &str,
        mut journal_meta: Option<&mut super::journal::JournalPlanMeta>,
    ) {
        let mut chunks: Vec<PendingEntry> = Vec::new();
        if let Some(cache) = cache {
            let lookup_keys: Vec<&str> = unmatched
                .iter()
                .filter(|(_, _, _, ok)| *ok)
                .map(|(_, sig, _, _)| sig.as_str())
                .collect();
            let mut lookup = cache.get_batch(&self.identity, helper, self.dim, &lookup_keys);
            drop(lookup_keys);
            if let Some(err) = lookup.error {
                eprintln!("embedding cache lookup failed, re-encoding chunks: {err}");
            }
            let is_last: Vec<bool> = if lookup.hits.is_empty() {
                Vec::new()
            } else {
                let mut seen: HashSet<&str> = HashSet::with_capacity(lookup.hits.len());
                let mut last = vec![false; unmatched.len()];
                for (i, (_, sig, _, cacheable)) in unmatched.iter().enumerate().rev() {
                    if *cacheable && lookup.hits.contains_key(sig.as_str()) && seen.insert(sig) {
                        last[i] = true;
                    }
                }
                last
            };
            for (i, (id, signature, text, cacheable)) in unmatched.into_iter().enumerate() {
                let vector = if cacheable && !lookup.hits.is_empty() {
                    if is_last[i] {
                        lookup.hits.remove(&signature)
                    } else {
                        lookup.hits.get(&signature).cloned()
                    }
                } else {
                    None
                };
                if let Some(vector) = vector {
                    if let Some(meta) = journal_meta.as_deref_mut() {
                        meta.record_cache_hit(id);
                    }
                    self.reused_copies.push((id, signature, vector));
                    self.reused += 1;
                    self.cache_hits += 1;
                } else {
                    if cacheable {
                        self.cache_misses += 1;
                    }
                    chunks.push(PendingEntry {
                        kind: "chunk".into(),
                        id,
                        signature,
                        text,
                        cacheable,
                    });
                }
            }
        } else {
            for (id, signature, text, _) in unmatched {
                chunks.push(PendingEntry {
                    kind: "chunk".into(),
                    id,
                    signature,
                    text,
                    cacheable: false,
                });
            }
        }
        self.pending.splice(0..0, chunks);
    }
}

/// Stage 1 of a model's rebuild: read what is stored for `model`, match every live chunk and record against it, and list what
/// must be written, copied, removed or encoded. Chunks without a reusable vector come back apart, for the global cache.
fn plan_model(
    c: &Connection,
    model: &Path,
    helper: &str,
    db_encrypted: bool,
    personal_ids: &HashSet<i64>,
    scanned: Option<&[ScannedChunk]>,
) -> Result<(ModelSyncPlan, Vec<UnmatchedChunk>)> {
    let (identity, manifest) = identity(model)?;
    let dim = ModelManifest::parse(&manifest)?
        .dimension_in_range()
        .context("manifest lists no valid dimension")?;
    let need_model_reset = stored_helper(c, &identity)?.as_deref() != Some(helper);
    // Kind as in `Matrix::keys`: 0 = chunk, 1 = record.
    let mut have: HashMap<(u8, i64), Arc<str>> = HashMap::new();
    // Map text signature -> donor chunk id without reading every vector blob into RAM up front (#208).
    let mut sig_to_id: HashMap<Arc<str>, i64> = HashMap::new();
    if !need_model_reset {
        let mut s = c.prepare("SELECT kind,id,signature FROM embeddings WHERE model=?1")?;
        for row in s.query_map([&identity], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
            let (kind, id, signature): (String, i64, String) = row?;
            let sig: Arc<str> = Arc::from(signature);
            let kind = match kind.as_str() {
                "chunk" => {
                    sig_to_id.entry(Arc::clone(&sig)).or_insert(id);
                    0
                }
                "record" => 1,
                _ => bail!("unknown embedding kind; cannot safely rebuild this model"),
            };
            have.insert((kind, id), sig);
        }
    }
    let mut live: HashSet<(u8, i64)> = HashSet::new();
    let mut reused = 0usize;
    let mut sig_updates: Vec<(i64, String)> = Vec::new();
    let mut reused_donors: Vec<(i64, String, i64)> = Vec::new();
    let mut reused_copies: Vec<(i64, String, Vec<u8>)> = Vec::new();
    let mut unmatched: Vec<UnmatchedChunk> = Vec::new();
    {
        let mut classify =
            |id: i64, sha: &str, revision: i64, text: Cow<'_, str>, signature: Cow<'_, str>| {
                live.insert((0, id));
                let current = have.get(&(0, id)).map(|s| s.as_ref());
                if current == Some(signature.as_ref()) {
                    reused += 1;
                } else if current.is_some_and(|c| c == old_chunk_signature(sha, revision, &text)) {
                    sig_updates.push((id, signature.into_owned()));
                    reused += 1;
                } else if let Some(&donor_id) = sig_to_id.get(signature.as_ref()) {
                    reused_donors.push((id, signature.into_owned(), donor_id));
                    reused += 1;
                } else {
                    let cacheable = !db_encrypted && !personal_ids.contains(&id);
                    unmatched.push((id, signature.into_owned(), text.into_owned(), cacheable));
                }
            };
        if let Some(scanned) = scanned {
            // Several models: the rows, their text and signatures were computed once above.
            for ch in scanned {
                classify(
                    ch.id,
                    &ch.sha,
                    ch.revision,
                    Cow::Borrowed(&ch.text),
                    Cow::Borrowed(&ch.signature),
                );
            }
        } else {
            // One model: stream the rows, so a warm corpus never sits in memory.
            scan_chunks(c, |ch| {
                classify(
                    ch.id,
                    &ch.sha,
                    ch.revision,
                    Cow::Owned(ch.text),
                    Cow::Owned(ch.signature),
                )
            })?;
        }
    }
    drop(sig_to_id);
    if !reused_donors.is_empty() {
        let mut donor_ids: Vec<i64> = reused_donors.iter().map(|(_, _, d)| *d).collect();
        donor_ids.sort_unstable();
        donor_ids.dedup();
        let vectors = fetch_chunk_vectors_by_ids(c, &identity, &donor_ids)?;
        for (id, signature, donor_id) in reused_donors {
            if let Some(vector) = vectors.get(&donor_id) {
                reused_copies.push((id, signature, vector.clone()));
            } else {
                anyhow::bail!("missing reused embedding vector for chunk {donor_id}");
            }
        }
    }
    let mut pending: Vec<PendingEntry> = Vec::new();
    {
        let mut s =
            c.prepare("SELECT id,payload_sha256,revision,payload FROM records ORDER BY id")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let (id, sha, revision, payload): (i64, String, i64, String) =
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            let signature = record_signature(&sha, revision);
            live.insert((1, id));
            if have.get(&(1, id)).map(|s| s.as_ref()) == Some(signature.as_str()) {
                reused += 1;
            } else {
                pending.push(PendingEntry {
                    kind: "record".into(),
                    id,
                    signature,
                    text: record_text(&payload)?,
                    cacheable: false,
                });
            }
        }
    }
    let total = live.len();
    let removals: Vec<(String, i64)> = have
        .keys()
        .filter(|k| !live.contains(*k))
        .map(|&(k, id)| ((if k == 1 { "record" } else { "chunk" }).to_string(), id))
        .collect();
    Ok((
        ModelSyncPlan {
            identity,
            manifest,
            dim,
            need_model_reset,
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
    ))
}

/// Stage 2, when nothing needs encoding: check the model, then write the header, the removals and the clean state when any of
/// them is due.
#[allow(clippy::too_many_arguments)]
fn finish_without_encoding(
    c: &Connection,
    model: &Path,
    plan: &ModelSyncPlan,
    helper: &str,
    db_path: &str,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    journal_meta: Option<&super::journal::JournalPlanMeta>,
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
        && super::journal::schema_ready(c)
        && super::journal::read_cursor(c, identity)?.is_none_or(|cur| cur.helper_sha256 != helper);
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
                let has_newer = super::journal::has_entries_after(tx, meta.max_read_seq)?;
                super::journal::upsert_cursor(
                    tx,
                    identity,
                    helper,
                    meta.max_read_seq,
                    meta.final_tracked_live,
                )?;
                super::journal::prune_journal(tx)?;
                if !has_newer {
                    save_clean_embedding_state(tx, identity, helper)?;
                } else {
                    marked_clean = false;
                }
            } else if let Some(hw) = full_scan_high_water {
                super::journal::ensure_embedding_journal(tx)?;
                let has_newer = super::journal::has_entries_after(tx, hw)?;
                super::journal::upsert_cursor(tx, identity, helper, hw, plan.total as i64)?;
                super::journal::prune_journal(tx)?;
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
enum Embedded {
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
fn embed_pending(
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
    journal_meta: Option<&super::journal::JournalPlanMeta>,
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
    for (n, batch) in plan.pending.chunks(BATCH).enumerate() {
        if *batches >= max_batches {
            mark_dirty_embedding_state(c, db_path, identity)?;
            if journal_meta.is_none() {
                let _ = write_tx(c, |tx| super::journal::delete_cursor(tx, identity));
            }
            bail!("stopped after {batches} batches");
        }
        let texts: Vec<String> = batch.iter().map(|b| b.text.clone()).collect();
        let encoded = encode_fn(model, &texts, "passage")?;
        check_identity(identity, &encoded)?;
        truncated += encoded.truncated_at_limit;
        // One buffer of `rows * (4 + dim)` bytes; `blobs` slices it per row.
        let mut quantized: Vec<u8> =
            Vec::with_capacity(encoded.vectors.len() * (4 + encoded.vectors.dim()));
        for v in encoded.vectors.rows() {
            quantize_into(v, &mut quantized);
        }
        let blobs: Vec<&[u8]> = quantized.chunks_exact(4 + encoded.vectors.dim()).collect();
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
                super::journal::delete_cursor(tx, identity)?;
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
                    blob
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
                    let has_newer = super::journal::has_entries_after(tx, meta.max_read_seq)?;
                    super::journal::upsert_cursor(
                        tx,
                        identity,
                        helper,
                        meta.max_read_seq,
                        meta.final_tracked_live,
                    )?;
                    super::journal::prune_journal(tx)?;
                    if !has_newer {
                        save_clean_embedding_state(tx, identity, helper)?;
                    } else {
                        marked_clean = false;
                    }
                } else {
                    let safe_last_seq = meta.seq_for(&plan.pending[next_idx]) - 1;
                    super::journal::upsert_cursor(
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
                .map(|(entry, blob)| (entry.signature.as_str(), *blob))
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
                super::journal::ensure_embedding_journal(tx)?;
                let has_newer = super::journal::has_entries_after(tx, hw)?;
                super::journal::upsert_cursor(tx, identity, helper, hw, plan.total as i64)?;
                super::journal::prune_journal(tx)?;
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
fn pause_model(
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
            super::journal::delete_cursor(tx, &plan.identity)?;
            Ok(())
        })?;
    } else if !journal_mode {
        write_tx(c, |tx| super::journal::delete_cursor(tx, &plan.identity))?;
    }
    mark_dirty_embedding_state(c, db_path, &plan.identity)
}

/// The rebuild report: totals over every model handled, and one entry per model.
#[derive(Default)]
struct RebuildReport {
    embedded: usize,
    cache_hits: usize,
    cache_misses: usize,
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
        if paused {
            out["paused"] = json!(true);
        }
        out
    }
}

pub(super) fn rebuild_batches_with_encoder(
    c: &mut Connection,
    models: &[PathBuf],
    cache_target: CacheTarget<'_>,
    keep_going: &mut dyn FnMut(usize, usize) -> bool,
    max_batches: usize,
    encode_fn: EncodeFn<'_>,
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
    let mut scanned: Option<Vec<ScannedChunk>> = None;
    let mut scanned_state: Option<super::cache::CorpusState> = None;
    let query_only: bool = c
        .pragma_query_value(None, "query_only", |r| r.get(0))
        .unwrap_or(false);
    for model in models.iter() {
        let (model_id, manifest) = identity(model)?;
        let journal_attempt = super::journal::try_plan_model_from_journal(
            c,
            model,
            &model_id,
            &manifest,
            &helper,
            db_encrypted,
            &mut personal_ids,
        )?;
        let (mut plan, unmatched, mut journal_meta, full_scan_high_water) =
            if let Some((plan, unmatched, meta)) = journal_attempt {
                (plan, unmatched, Some(meta), None)
            } else {
                if !query_only {
                    super::journal::ensure_embedding_journal(c)?;
                }
                let high_water = if super::journal::schema_ready(c) {
                    Some(super::journal::max_journal_seq(c)?)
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
                        let mut all = Vec::new();
                        scan_chunks(c, |ch| all.push(ch))?;
                        scanned = Some(all);
                        scanned_state = Some(current_state);
                    }
                }
                let (plan, unmatched) =
                    plan_model(c, model, &helper, db_encrypted, pids, scanned.as_deref())?;
                (plan, unmatched, None, high_water)
            };
        report.dimensions.push(plan.dim);
        let active_cache: Option<&crate::embed_cache::EmbedCache> =
            if unmatched.iter().any(|(_, _, _, ok)| *ok) {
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
            finish_without_encoding(
                c,
                model,
                &plan,
                &helper,
                &db_path,
                keep_going,
                journal_meta.as_ref(),
                full_scan_high_water,
            )?;
            report.add(&plan, 0, 0, plan.removals.len());
            continue;
        }
        match embed_pending(
            c,
            model,
            &plan,
            &helper,
            &db_path,
            active_cache,
            keep_going,
            encode_fn,
            &mut batches,
            max_batches,
            journal_meta.as_ref(),
            full_scan_high_water,
        )? {
            Embedded::Done {
                embedded,
                truncated,
            } => report.add(&plan, embedded, truncated, plan.removals.len()),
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
    Ok(report.finish(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
    use crate::semantic::cache::{MAX_CLEAN_ENTRIES, db_application_id};
    use crate::semantic::embed_cache_tests::{
        deterministic_vec, make_fake_encoder, make_synthetic_model, seed_doc_chunks,
    };
    use crate::semantic::pool::{ENCODERS, QUERY_VECTORS, loaded_sessions};
    use crate::semantic::resident_tests::{cache_db, state_table_only};
    use crate::semantic::search::search;
    use crate::semantic::{
        DIM, chunk_text, chunk_vector_signature, embedding_recipe, helper_hash, identity,
        old_chunk_signature, quantize_vector, read_snapshot, signatures, unload,
    };
    use anyhow::{Result, bail};
    use rusqlite::{Connection, params};
    use serde_json::Value;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn plan_refuses_unknown_kinds_instead_of_scheduling_chunk_deletion() {
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m", 8);
        let c = seed_doc_chunks(&t.path().join("k.db"), &[]);
        let (id, manifest) = identity(&model).unwrap();
        c.execute(
            "INSERT INTO embedding_models VALUES(?1,?2,'h',8)",
            params![id, manifest],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'future',42,'sig',X'00')",
            [&id],
        )
        .unwrap();
        let err = plan_model(&c, &model, "h", false, &HashSet::new(), None)
            .err()
            .expect("unknown kinds must not alias chunk 42");
        assert!(err.to_string().contains("embedding kind"), "{err}");
    }

    fn pause_before_the_first_batch(c: &mut Connection, model: &Path) -> Result<Value> {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));
        let out = rebuild_batches_with_encoder(
            c,
            &[model.to_path_buf()],
            CacheTarget::Default,
            &mut |_, _| false,
            usize::MAX,
            &mut fake,
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "a pause encodes nothing");
        out
    }

    fn model_rows(c: &Connection) -> i64 {
        c.query_row("SELECT count(*) FROM embedding_models", [], |r| r.get(0))
            .unwrap()
    }

    /// #426: a pause before the first batch reports the model like any other pause, and checks the model files before it
    /// commits a model reset, even when no vector came from the global cache.
    #[test]
    fn a_pause_before_the_first_batch_verifies_the_model_and_reports_it() {
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m", 8);
        let chunks = [("A", "alpha text"), ("B", "beta text")];

        let mut c = seed_doc_chunks(&t.path().join("ok.db"), &chunks);
        let out = pause_before_the_first_batch(&mut c, &model).unwrap();
        assert_eq!(out["paused"], true);
        assert_eq!(out["embedded"], 0);
        let models = out["models"].as_array().unwrap();
        assert_eq!(models.len(), 1, "{out}");
        assert_eq!(models[0]["embedded"], 0);
        assert_eq!(models[0]["removed"], 0);
        assert_eq!(model_rows(&c), 1, "the model header is committed");

        // The model weights no longer match the manifest: the reset must not land.
        std::fs::write(model.join("model.onnx"), b"tampered").unwrap();
        let mut c = seed_doc_chunks(&t.path().join("tampered.db"), &chunks);
        assert!(pause_before_the_first_batch(&mut c, &model).is_err());
        assert_eq!(model_rows(&c), 0, "no model header for unverified files");
    }

    /// #669 / #687:
    /// 1. A cold bulk `rebuild` with pending chunks skips the `"verify"` `"query"` probe and allocates only the
    ///    `bulk` ONNX session `(false, true)`, never the `query` session (avoiding hashing/loading `model.onnx` twice
    ///    and avoiding a CPU GGUF load on GPU runs).
    /// 2. When 0 chunks are pending (`pending.is_empty()`), `rebuild` verifies the model manifest and artifact hashes
    ///    without allocating any ONNX session (`None`), and still rejects tampered model files.
    #[test]
    fn bulk_rebuild_allocates_only_passage_session_and_zero_work_still_verifies() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/models/minilm");
        if !fixture.join("manifest.json").is_file() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        // Other ONNX tests use the fixture path in the same process-wide encoder cache.
        let model = t.path().join("model");
        std::fs::create_dir(&model).unwrap();
        for name in ["manifest.json", "tokenizer.json", "model.onnx"] {
            std::fs::copy(fixture.join(name), model.join(name)).unwrap();
        }
        let db_path = t.path().join("r.db");
        let mut c = crate::store::open(&db_path, true).unwrap();
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&tx, 1, "H1", None, 1, "First chunk for bulk session.", "")
            .unwrap();
        tx.commit().unwrap();

        // 1. Cold bulk rebuild with 1 pending chunk must allocate ONLY `bulk` (false, true), never `query`.
        let r1 = rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert_eq!(r1["embedded"], 1);
        assert_eq!(r1["dimension"], 384);
        assert_eq!(
            loaded_sessions(&model),
            Some((false, true)),
            "cold rebuild must only allocate bulk session, not query"
        );

        // 2. Cold zero-work rebuild (0 pending chunks) verifies manifest & hashes without allocating any ONNX session (#687).
        let pool = ENCODERS.get().unwrap();
        pool.lock().unwrap().remove(&model);
        let r2 = rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert_eq!(r2["embedded"], 0);
        assert_eq!(r2["models"][0]["reused"], 1);
        assert_eq!(
            loaded_sessions(&model),
            None,
            "cold zero-work rebuild must not allocate any ONNX session"
        );
        // Tampered model.onnx must still fail verification even on zero-work rebuild.
        let saved = std::fs::read(model.join("model.onnx")).unwrap();
        std::fs::write(model.join("model.onnx"), b"tampered").unwrap();
        assert!(rebuild(&mut c, std::slice::from_ref(&model)).is_err());
        std::fs::write(model.join("model.onnx"), saved).unwrap();
        pool.lock().unwrap().remove(&model);
    }

    #[test]
    fn a_failed_dirty_mark_is_an_error_and_drops_the_clean_cache() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let c = cache_db(t.path());
        c.execute_batch(state_table_only()).unwrap();
        let db_path = c.path().unwrap().to_string();
        record_needs_rebuild_clean(&c, &db_path, "m");
        assert_eq!(NEEDS_REBUILD_CLEAN.len(), 1);
        // An open transaction makes `BEGIN IMMEDIATE` fail, as a busy database or an I/O error would.
        c.execute_batch("BEGIN").unwrap();
        assert!(mark_dirty_embedding_state(&c, &db_path, "m").is_err());
        c.execute_batch("ROLLBACK").unwrap();
        assert!(
            NEEDS_REBUILD_CLEAN.is_empty(),
            "a failed mark must not leave the clean fast path in place"
        );
    }

    #[test]
    fn a_dirty_mark_bumps_the_counter() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = cache_db(t.path());
        c.execute_batch(state_table_only()).unwrap();
        c.execute(
            "INSERT INTO embedding_state VALUES('m','h',0,0,0,0,0,0,0,0,0,0,0,0,0)",
            [],
        )
        .unwrap();
        mark_dirty_embedding_state(&c, "x.db", "m").unwrap();
        let dirty: i64 = c
            .query_row("SELECT dirty FROM embedding_state", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dirty, 1);
    }

    #[test]
    fn the_clean_state_cache_is_capped() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let c = cache_db(t.path());
        let db_path = c.path().unwrap().to_string();
        for i in 0..3 * MAX_CLEAN_ENTRIES {
            record_needs_rebuild_clean(&c, &db_path, &format!("m{i}"));
        }
        let map = NEEDS_REBUILD_CLEAN.keys();
        assert_eq!(map.len(), MAX_CLEAN_ENTRIES);
        let newest = format!("m{}", 3 * MAX_CLEAN_ENTRIES - 1);
        assert!(
            map.contains(&(db_path, db_application_id(&c).unwrap(), newest)),
            "the newest entry stays"
        );
    }

    #[test]
    fn needs_rebuild_covers_clean_dirty_and_manifest_cases() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let fixture = std::env::var_os("FOOTNOTE_TEST_MODEL")
            .map(PathBuf::from)
            .filter(|p| p.join("manifest.json").is_file())
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../artifacts/models/minilm")
            });
        if !fixture.join("manifest.json").is_file() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let model = t.path().join("model");
        std::fs::create_dir(&model).unwrap();
        for name in ["manifest.json", "tokenizer.json", "model.onnx"] {
            std::fs::copy(fixture.join(name), model.join(name)).unwrap();
        }
        let db_path = t.path().join("nr.db");
        let mut c = crate::store::open(&db_path, true).unwrap();

        // Empty DB with no embedding_models row needs rebuild.
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Insert a chunk + a record and rebuild.
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&tx, 1, "H1", None, 1, "Chunk one.", "").unwrap();
        tx.execute(
            "INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1','{\"body\":\"hello\"}','rsha1','validated',1)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Mismatched helper_sha256 -> needs rebuild.
        c.execute("UPDATE embedding_models SET helper_sha256='stale'", [])
            .unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        c.execute(
            "UPDATE embedding_models SET helper_sha256=?1",
            [helper_hash().unwrap()],
        )
        .unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Old chunk signature needing migration -> needs rebuild.
        let (id_str, _) = identity(&model).unwrap();
        let old_sig = old_chunk_signature("h1", 1, &chunk_text("H1", "Chunk one."));
        c.execute(
            "UPDATE embeddings SET signature=?1 WHERE model=?2 AND kind='chunk' AND id=1",
            params![old_sig, id_str],
        )
        .unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Stale embedding needing removal -> needs rebuild.
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'chunk',999,'sig',X'0000803f')",
            [&id_str],
        )
        .unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Modified record revision -> needs rebuild.
        c.execute("UPDATE records SET revision=2 WHERE id=1", [])
            .unwrap();
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Empty model artifact file -> returns true without hashing.
        let empty_model = t.path().join("empty_model");
        std::fs::create_dir(&empty_model).unwrap();
        std::fs::copy(
            fixture.join("manifest.json"),
            empty_model.join("manifest.json"),
        )
        .unwrap();
        std::fs::copy(
            fixture.join("tokenizer.json"),
            empty_model.join("tokenizer.json"),
        )
        .unwrap();
        std::fs::write(empty_model.join("model.onnx"), b"").unwrap();
        assert!(needs_rebuild(&c, &[empty_model]).unwrap());

        // llama.cpp manifest when built without --features llama -> returns true.
        if cfg!(not(feature = "llama")) {
            let gguf_model = t.path().join("gguf_model");
            std::fs::create_dir(&gguf_model).unwrap();
            std::fs::write(
                gguf_model.join("manifest.json"),
                r#"{"runtime":"llama.cpp","dimension":384,"pooling":"mean","query_prefix":"","passage_prefix":"","max_length":512,"files":{"model.gguf":{"sha256":"abc"}}}"#,
            )
            .unwrap();
            std::fs::write(gguf_model.join("model.gguf"), b"dummy").unwrap();
            assert!(needs_rebuild(&c, &[gguf_model]).unwrap());
        }
    }

    #[test]
    fn zero_work_rebuild_and_needs_rebuild_acquire_no_write_locks() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let fixture = std::env::var_os("FOOTNOTE_TEST_MODEL")
            .map(PathBuf::from)
            .filter(|p| p.join("manifest.json").is_file())
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../artifacts/models/minilm")
            });
        if !fixture.join("manifest.json").is_file() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let model = t.path().join("model");
        std::fs::create_dir(&model).unwrap();
        for name in ["manifest.json", "tokenizer.json", "model.onnx"] {
            std::fs::copy(fixture.join(name), model.join(name)).unwrap();
        }
        let db_path = t.path().join("zw.db");
        let mut c = crate::store::open(&db_path, true).unwrap();
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','r/a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&tx, 1, "H1", None, 1, "Clean chunk.", "").unwrap();
        tx.commit().unwrap();
        rebuild(&mut c, std::slice::from_ref(&model)).unwrap();

        // Hold an active BEGIN IMMEDIATE write lock on a second connection.
        let writer = crate::store::open(&db_path, false).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();

        // Both needs_rebuild and zero-work rebuild must succeed without blocking or failing on SQLITE_BUSY,
        // and also succeed under PRAGMA query_only = ON (proving zero write transactions).
        c.execute_batch("PRAGMA query_only = ON").unwrap();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        let r = rebuild(&mut c, std::slice::from_ref(&model)).unwrap();
        assert_eq!(r["embedded"], 0);
        assert_eq!(r["models"][0]["reused"], 1);
        c.execute_batch("PRAGMA query_only = OFF").unwrap();
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn global_cache_cross_corpus_hit_runs_zero_inference_and_preserves_exact_rankings() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let (model_id, _) = identity(&model).unwrap();
        let state_dir = t.path().join("state");
        let cache =
            EmbedCache::open(&state_dir.join(CACHE_FILENAME), CacheConfig::default()).unwrap();

        let v1_chunks: Vec<(&str, &str)> = vec![
            (
                "Install",
                "Run cargo build to compile the Rust project cleanly.",
            ),
            (
                "Routing",
                "Configure HTTP routes with query parameters and middleware.",
            ),
            (
                "Caching",
                "Content addressed caches reuse vectors by SHA-256 digest.",
            ),
            (
                "Testing",
                "Write deterministic unit tests with isolated temp directories.",
            ),
            (
                "Storage",
                "SQLite WAL mode allows concurrent readers alongside one writer.",
            ),
            (
                "Hooks",
                "React useEffect synchronizes components with external systems.",
            ),
            (
                "State",
                "React useState returns a stateful value and an updater function.",
            ),
            (
                "Memo",
                "React useMemo caches expensive derived calculations between renders.",
            ),
            (
                "Refs",
                "React useRef persists mutable values without triggering rerenders.",
            ),
            (
                "Context",
                "React useContext reads values provided higher in the tree.",
            ),
        ];
        // Simulated v1 -> v2 upgrade: 7 unchanged chunks, 3 modified chunks.
        let v2_chunks: Vec<(&str, &str)> = vec![
            v1_chunks[0],
            v1_chunks[1],
            v1_chunks[2],
            v1_chunks[3],
            v1_chunks[4],
            v1_chunks[5],
            v1_chunks[6],
            (
                "Memo",
                "React 19 compiler automatically memoizes component calculations.",
            ),
            (
                "Actions",
                "React 19 Actions handle async form transitions and pending state.",
            ),
            (
                "Use",
                "React 19 use API reads promises and context conditionally in render.",
            ),
        ];

        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        // 1. Cold rebuild of v1 populates the global cache.
        let mut c1 = seed_doc_chunks(&t.path().join("v1.db"), &v1_chunks);
        let r1 = rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r1["embedded"], 10);
        assert_eq!(r1["cache_hits"], 0);
        assert_eq!(r1["cache_misses"], 10);
        assert_eq!(calls.load(Ordering::SeqCst), 10);

        // 2. Warm rebuild of v2 reuses 7 unchanged chunks from cache and encodes only 3.
        calls.store(0, Ordering::SeqCst);
        let mut c2_warm = seed_doc_chunks(&t.path().join("v2_warm.db"), &v2_chunks);
        let r2 = rebuild_batches_with_encoder(
            &mut c2_warm,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r2["embedded"], 3);
        assert_eq!(r2["cache_hits"], 7);
        assert_eq!(r2["cache_misses"], 3);
        assert_eq!(r2["models"][0]["reused"], 7);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "encoder must run only on the 3 cache misses"
        );

        // 3. Second worktree / re-crawl with 100% overlap: production `rebuild_in_state`
        // completes with ZERO encoder sessions (dummy model.onnx would fail if ONNX loaded!).
        let mut c2_worktree = seed_doc_chunks(&t.path().join("v2_worktree.db"), &v2_chunks);
        let r3 =
            rebuild_in_state(&mut c2_worktree, std::slice::from_ref(&model), &state_dir).unwrap();
        assert_eq!(r3["embedded"], 0);
        assert_eq!(r3["cache_hits"], 10);
        assert_eq!(r3["cache_misses"], 0);
        assert_eq!(r3["models"][0]["reused"], 10);
        assert_eq!(
            loaded_sessions(&model),
            None,
            "100% cache hit must allocate zero encoder sessions"
        );

        // 4. Cold reference build of v2 (separate empty cache) produces byte-identical vectors
        // and identical hybrid search rankings & scores as warm cache reuse.
        let empty_cache =
            EmbedCache::open(&t.path().join("cold-cache.db"), CacheConfig::default()).unwrap();
        let mut c2_cold = seed_doc_chunks(&t.path().join("v2_cold.db"), &v2_chunks);
        rebuild_batches_with_encoder(
            &mut c2_cold,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&empty_cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        let blobs = |conn: &Connection| -> Vec<(i64, String, Vec<u8>)> {
            conn.prepare("SELECT id, signature, vector FROM embeddings ORDER BY id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(blobs(&c2_cold), blobs(&c2_warm));
        assert_eq!(blobs(&c2_cold), blobs(&c2_worktree));

        // Seed query vectors in QUERY_VECTORS so `search` uses the synthetic model without ONNX.
        for q in [
            "React 19 Actions",
            "SQLite WAL concurrent",
            "content addressed",
        ] {
            let qv = deterministic_vec(&model_id, q, DIM);
            QUERY_VECTORS
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .push(((model_id.clone(), q.to_string()), Arc::new(qv)));
            let f = crate::records::Filters::default();
            let cold_res = search(&c2_cold, q, 10, &f, std::slice::from_ref(&model)).unwrap();
            let warm_res = search(&c2_warm, q, 10, &f, std::slice::from_ref(&model)).unwrap();
            let wt_res = search(&c2_worktree, q, 10, &f, std::slice::from_ref(&model)).unwrap();
            let cold_arr = cold_res["results"].as_array().unwrap();
            let warm_arr = warm_res["results"].as_array().unwrap();
            let wt_arr = wt_res["results"].as_array().unwrap();
            assert_eq!(cold_arr.len(), warm_arr.len(), "query={q}");
            assert_eq!(cold_arr.len(), wt_arr.len(), "query={q}");
            for (label, other) in [("warm", warm_arr), ("worktree", wt_arr)] {
                for (a, b) in cold_arr.iter().zip(other.iter()) {
                    assert_eq!(a["id"], b["id"], "query={q} ({label}) rank mismatch");
                    assert_eq!(
                        a["dense_cosine"], b["dense_cosine"],
                        "query={q} ({label}) dense_cosine must be bit-identical"
                    );
                    let fa = a["fusion_score"].as_f64().unwrap();
                    let fb = b["fusion_score"].as_f64().unwrap();
                    assert!(
                        (fa - fb).abs() < 1e-5,
                        "query={q} ({label}) fusion_score drift: {fa} vs {fb}"
                    );
                }
            }
        }
        unload();
    }

    #[test]
    fn global_cache_enforces_strict_model_sha256_isolation() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model_a = make_synthetic_model(t.path(), "model-a", DIM);
        let model_b = make_synthetic_model(t.path(), "model-b", DIM);
        let (id_a, _) = identity(&model_a).unwrap();
        let (id_b, _) = identity(&model_b).unwrap();
        assert_ne!(id_a, id_b);

        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let chunks = [("Intro", "Shared documentation paragraph across models.")];
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let mut c1 = seed_doc_chunks(&t.path().join("c1.db"), &chunks);
        let r1 = rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model_a),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r1["embedded"], 1);
        assert_eq!(r1["cache_hits"], 0);

        // Same text rebuilt with model_b must NOT hit model_a's cached vector.
        calls.store(0, Ordering::SeqCst);
        let mut c2 = seed_doc_chunks(&t.path().join("c2.db"), &chunks);
        let r2 = rebuild_batches_with_encoder(
            &mut c2,
            std::slice::from_ref(&model_b),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r2["embedded"], 1);
        assert_eq!(r2["cache_hits"], 0);
        assert_eq!(r2["cache_misses"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let va: Vec<u8> = c1
            .query_row("SELECT vector FROM embeddings WHERE id=1", [], |r| r.get(0))
            .unwrap();
        let vb: Vec<u8> = c2
            .query_row("SELECT vector FROM embeddings WHERE id=1", [], |r| r.get(0))
            .unwrap();
        assert_ne!(va, vb, "distinct models must store distinct vectors");
    }

    #[test]
    fn global_cache_corrupt_entry_fails_open_and_recovers_and_tampered_model_fails() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let cache_path = t.path().join("state").join(CACHE_FILENAME);
        let cache = EmbedCache::open(&cache_path, CacheConfig::default()).unwrap();

        let chunks = [
            ("One", "First cached documentation chunk."),
            ("Two", "Second cached documentation chunk."),
            ("Three", "Third cached documentation chunk."),
        ];
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let mut c1 = seed_doc_chunks(&t.path().join("c1.db"), &chunks);
        rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        // Corrupt chunk Two in the cache DB.
        let bad_sig = chunk_vector_signature("Two", "Second cached documentation chunk.");
        let raw = Connection::open(&cache_path).unwrap();
        raw.execute(
            "UPDATE embed_cache SET vector=zeroblob(388) WHERE content_key=?1",
            [&bad_sig],
        )
        .unwrap();
        drop(raw);

        // Rebuild c2: One and Three hit cache; Two fails open, falls back to encoder, and recovers cache.
        calls.store(0, Ordering::SeqCst);
        let mut c2 = seed_doc_chunks(&t.path().join("c2.db"), &chunks);
        let r2 = rebuild_batches_with_encoder(
            &mut c2,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r2["cache_hits"], 2);
        assert_eq!(r2["cache_misses"], 1);
        assert_eq!(r2["embedded"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Rebuild c3: Two is now healed in the cache -> 100% cache hit, 0 inference.
        calls.store(0, Ordering::SeqCst);
        let mut c3 = seed_doc_chunks(&t.path().join("c3.db"), &chunks);
        let r3 = rebuild_batches_with_encoder(
            &mut c3,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r3["cache_hits"], 3);
        assert_eq!(r3["cache_misses"], 0);
        assert_eq!(r3["embedded"], 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Tampering with model.onnx must still fail even on a 100% cache hit.
        std::fs::write(model.join("model.onnx"), b"tampered-weights").unwrap();
        let mut c4 = seed_doc_chunks(&t.path().join("c4.db"), &chunks);
        let err = rebuild_in_state(
            &mut c4,
            std::slice::from_ref(&model),
            &t.path().join("state"),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("hash mismatch"), "unexpected error: {err}");
        let rows: i64 = c4
            .query_row("SELECT count(*) FROM embeddings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "failed verification must not write embeddings");
    }

    #[test]
    fn global_cache_never_reads_or_writes_personal_scope_memories() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let (model_id, _) = identity(&model).unwrap();
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();

        let db1 = t.path().join("mem1.db");
        let mut c1 = crate::store::open(&db1, true).unwrap();
        let add_mem = |c: &Connection, sid: i64, scope: &str, text: &str| {
            c.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'memory:a',?2,'h',1,'indexed','memory-v1')",
                params![sid, format!("memory:{sid}")],
            )
            .unwrap();
            c.execute(
                "INSERT INTO memories VALUES(?1,'fact',?2,'2026-11-25',NULL,NULL)",
                params![sid, scope],
            )
            .unwrap();
            crate::store::add_chunk(c, sid, "Memory", None, 1, text, "Memory").unwrap();
        };
        add_mem(&c1, 1, "personal", "Private passport number 000-111.");
        add_mem(&c1, 2, " Personal \t", "Private medical appointment note.");
        add_mem(&c1, 3, "footnote", "Public project architecture decision.");
        // Regular non-memory doc chunk.
        c1.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(4,'docs','docs/a.md','h4',1,'indexed','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(
            &c1,
            4,
            "Guide",
            None,
            1,
            "Public documentation text.",
            "Guide",
        )
        .unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let r1 = rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r1["embedded"], 4);
        assert_eq!(r1["cache_hits"], 0);
        // Only the 2 non-personal chunks (sid 3 and sid 4) consulted the cache.
        assert_eq!(r1["cache_misses"], 2);
        assert_eq!(cache.stats().unwrap().entries, 2);

        let p1_sig = chunk_vector_signature("Memory", "Private passport number 000-111.");
        let p2_sig = chunk_vector_signature("Memory", "Private medical appointment note.");
        let pub_sig = chunk_vector_signature("Memory", "Public project architecture decision.");
        let doc_sig = chunk_vector_signature("Guide", "Public documentation text.");

        let check = cache.get_batch(
            &model_id,
            embedding_recipe(),
            DIM,
            &[&p1_sig, &p2_sig, &pub_sig, &doc_sig],
        );
        assert!(
            !check.hits.contains_key(&p1_sig),
            "personal chunk must never be cached"
        );
        assert!(
            !check.hits.contains_key(&p2_sig),
            "trimmed/cased personal chunk must never be cached"
        );
        assert!(check.hits.contains_key(&pub_sig));
        assert!(check.hits.contains_key(&doc_sig));

        // Even if an attacker or coincidental public corpus pre-seeded the cache with identical text,
        // a personal scope chunk must NEVER read from the global cache.
        let seeded_blob = quantize_vector(&deterministic_vec(&model_id, "seeded", DIM));
        cache
            .put_batch(
                &model_id,
                embedding_recipe(),
                DIM,
                &[(&p1_sig, &seeded_blob)],
            )
            .unwrap();

        calls.store(0, Ordering::SeqCst);
        let db2 = t.path().join("mem2.db");
        let mut c2 = crate::store::open(&db2, true).unwrap();
        add_mem(&c2, 1, "personal", "Private passport number 000-111.");
        let r2 = rebuild_batches_with_encoder(
            &mut c2,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(
            r2["cache_hits"], 0,
            "personal chunk must never read from cache"
        );
        assert_eq!(
            r2["cache_misses"], 0,
            "personal chunk must bypass cache entirely"
        );
        assert_eq!(r2["embedded"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn global_cache_lru_eviction_behaves_deterministically_across_rebuilds() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let cache = EmbedCache::open(
            &t.path().join(CACHE_FILENAME),
            CacheConfig {
                max_entries: 3,
                max_bytes: u64::MAX,
            },
        )
        .unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        // Fill cache with 3 entries: c0, c1, c2.
        let mut a = seed_doc_chunks(
            &t.path().join("a.db"),
            &[("H0", "chunk 0"), ("H1", "chunk 1"), ("H2", "chunk 2")],
        );
        rebuild_batches_with_encoder(
            &mut a,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        // Touch c0 via a cache hit so c1 becomes the oldest entry.
        let mut b = seed_doc_chunks(&t.path().join("b.db"), &[("H0", "chunk 0")]);
        let rb = rebuild_batches_with_encoder(
            &mut b,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(rb["cache_hits"], 1);

        // Insert c3 -> evicts c1, keeping c0, c2, c3.
        let mut c = seed_doc_chunks(&t.path().join("c.db"), &[("H3", "chunk 3")]);
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(cache.stats().unwrap().entries, 3);

        // Verify c0, c2, c3 hit and c1 misses.
        calls.store(0, Ordering::SeqCst);
        let mut d = seed_doc_chunks(
            &t.path().join("d.db"),
            &[
                ("H0", "chunk 0"),
                ("H1", "chunk 1"),
                ("H2", "chunk 2"),
                ("H3", "chunk 3"),
            ],
        );
        let rd = rebuild_batches_with_encoder(
            &mut d,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(rd["cache_hits"], 3);
        assert_eq!(rd["cache_misses"], 1);
        assert_eq!(rd["embedded"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// Release-mode benchmark for #77: measures global cache lookup/write-back overhead and
    /// simulated cross-version doc upgrade (44.2% reuse matching DOC-20 Sphinx overlap and 100%
    /// worktree/re-crawl reuse) on an isolated fixture.
    /// Run with: `FOOTNOTE_RUN_BENCHES=1 cargo test --release --locked -p footnote-search bench_global_embed_cache_77 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_global_embed_cache_77() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!("skipping bench_global_embed_cache_77 (set FOOTNOTE_RUN_BENCHES=1 to run)");
            return;
        }
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let n = 2_000usize;
        let overlap = 884usize; // 44.2% reuse (DOC-20 Sphinx cross-version median)

        for &dim in &[384usize, 768usize] {
            let model = make_synthetic_model(t.path(), &format!("bench-m-{dim}"), dim);
            let (model_id, _) = identity(&model).unwrap();
            let cache_path = t.path().join(format!("bench-cache-{dim}.db"));
            let cache = EmbedCache::open(&cache_path, CacheConfig::default()).unwrap();

            let v1_owned: Vec<(String, String)> = (0..n)
                .map(|i| {
                    (
                        format!("Section {i}"),
                        format!(
                            "Documentation chunk {i} explaining API behavior, defaults, and edge cases."
                        ),
                    )
                })
                .collect();
            let v2_owned: Vec<(String, String)> = (0..n)
                .map(|i| {
                    if i < overlap {
                        v1_owned[i].clone()
                    } else {
                        (
                            format!("Section {i}"),
                            format!(
                                "Updated v2 documentation chunk {i} with revised options and migration notes."
                            ),
                        )
                    }
                })
                .collect();
            let v1_refs: Vec<(&str, &str)> = v1_owned
                .iter()
                .map(|(h, b)| (h.as_str(), b.as_str()))
                .collect();
            let v2_refs: Vec<(&str, &str)> = v2_owned
                .iter()
                .map(|(h, b)| (h.as_str(), b.as_str()))
                .collect();

            // Pre-compute quantized blobs to isolate pure cache overhead + rebuild plumbing.
            let v1_sigs: Vec<String> = v1_refs
                .iter()
                .map(|(h, b)| chunk_vector_signature(h, b))
                .collect();
            let v1_blobs: Vec<Vec<u8>> = v1_refs
                .iter()
                .map(|(h, b)| {
                    quantize_vector(&deterministic_vec(&model_id, &chunk_text(h, b), dim))
                })
                .collect();
            let put_pairs: Vec<(&str, &[u8])> = v1_sigs
                .iter()
                .zip(&v1_blobs)
                .map(|(s, b)| (s.as_str(), b.as_slice()))
                .collect();

            let t_put = std::time::Instant::now();
            let written = cache
                .put_batch(&model_id, embedding_recipe(), dim, &put_pairs)
                .unwrap();
            let put_ms = t_put.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(written, n);

            let key_refs: Vec<&str> = v1_sigs.iter().map(String::as_str).collect();
            let t_get = std::time::Instant::now();
            let got = cache.get_batch(&model_id, embedding_recipe(), dim, &key_refs);
            let get_ms = t_get.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(got.hits.len(), n);

            // 100% cache-hit worktree rebuild (zero inference, pure SQLite cache -> target DB).
            let mut c_wt = seed_doc_chunks(&t.path().join(format!("wt-{dim}.db")), &v1_refs);
            let t_wt = std::time::Instant::now();
            let r_wt = rebuild_batches_with_encoder(
                &mut c_wt,
                std::slice::from_ref(&model),
                CacheTarget::Explicit(&cache),
                &mut |_, _| true,
                usize::MAX,
                &mut |_, _, _| bail!("encoder must not run on 100% cache hit"),
            )
            .unwrap();
            let wt_ms = t_wt.elapsed().as_secs_f64() * 1000.0;

            // 44.2% overlap doc upgrade rebuild (measures exact re-embed reduction).
            let calls = Arc::new(AtomicUsize::new(0));
            let mut fake = make_fake_encoder(Arc::clone(&calls));
            let mut c_v2 = seed_doc_chunks(&t.path().join(format!("v2-{dim}.db")), &v2_refs);
            let r_v2 = rebuild_batches_with_encoder(
                &mut c_v2,
                std::slice::from_ref(&model),
                CacheTarget::Explicit(&cache),
                &mut |_, _| true,
                usize::MAX,
                &mut fake,
            )
            .unwrap();
            let stats = cache.stats().unwrap();
            let db_bytes = std::fs::metadata(&cache_path).map(|m| m.len()).unwrap_or(0);
            println!(
                "BENCH_77 dim={dim} n={n}: put_{n}={put_ms:.2}ms get_{n}={get_ms:.2}ms worktree_100pct_hit={wt_ms:.2}ms ({:.0} chunks/s) upgrade_hits={} upgrade_embedded={} reduction={:.2}% cache_entries={} cache_logical_bytes={} cache_file_bytes={}",
                n as f64 / (wt_ms / 1000.0),
                r_v2["cache_hits"],
                r_v2["embedded"],
                100.0 * (r_v2["cache_hits"].as_u64().unwrap() as f64) / (n as f64),
                stats.entries,
                stats.bytes,
                db_bytes,
            );
            assert_eq!(r_wt["cache_hits"], n);
            assert_eq!(r_wt["embedded"], 0);
            assert_eq!(r_v2["cache_hits"], overlap);
            assert_eq!(r_v2["embedded"], n - overlap);
            assert_eq!(calls.load(Ordering::SeqCst), n - overlap);
        }
    }

    #[test]
    fn rebuild_reuses_donor_vectors_without_loading_unrelated_blobs() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let mut c = seed_doc_chunks(
            &t.path().join("donor.db"),
            &[
                ("H0", "Reusable chunk body text."),
                ("H1", "To be deleted chunk."),
                ("H2", "Unchanged third chunk."),
            ],
        );
        let r1 = rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r1["embedded"], 3);
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        // Add one duplicate-text chunk (reuses chunk 1's donor blob), one brand-new chunk, and delete chunk 2.
        calls.store(0, Ordering::SeqCst);
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(4,'docs','docs/p4.md','s4',1,'indexed','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&c, 4, "H0", None, 1, "Reusable chunk body text.", "H0").unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(5,'docs','docs/p5.md','s5',1,'indexed','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&c, 5, "H5", None, 1, "Brand new unique chunk text.", "H5")
            .unwrap();
        c.execute(
            "UPDATE sources SET status='deleted',revision=2 WHERE id=2",
            [],
        )
        .unwrap();

        let r2 = rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r2["embedded"], 1, "only brand-new chunk should embed: {r2}");
        assert_eq!(r2["models"][0]["reused"], 3);
        assert_eq!(r2["models"][0]["removed"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        let v1: Vec<u8> = c
            .query_row(
                "SELECT vector FROM embeddings WHERE kind='chunk' AND id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let v4: Vec<u8> = c
            .query_row(
                "SELECT vector FROM embeddings WHERE kind='chunk' AND id=4",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v1, v4);
    }

    #[test]
    fn needs_rebuild_fast_path_and_mutation_detection() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let model_alt = make_synthetic_model(t.path(), "m2", DIM);
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let db_path = t.path().join("fast_nr.db");
        let mut c = seed_doc_chunks(
            &db_path,
            &[
                ("H1", "First chunk text."),
                ("H2", "Second chunk text."),
                ("H3", "Third chunk text."),
            ],
        );
        assert!(needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());

        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        // 1. Unchanged fast-path computes ZERO chunk SHA-256 hashes on both warm & fresh read-only connections.
        unload();
        let ro = crate::store::open(&db_path, false).unwrap();
        let sigs_before = signatures();
        assert!(!needs_rebuild(&c, std::slice::from_ref(&model)).unwrap());
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        ro.execute_batch("PRAGMA query_only = ON").unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        ro.execute_batch("PRAGMA query_only = OFF").unwrap();
        assert_eq!(
            signatures(),
            sigs_before,
            "unchanged fast-path must not SHA-256 hash chunk text"
        );

        // 2. Updated chunk text in place (direct SQL UPDATE without bumping counts/max_id) -> returns true.
        c.execute(
            "UPDATE chunks SET text='Updated first chunk' WHERE id=1",
            [],
        )
        .unwrap();
        unload();
        assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

        // 3. Updated chunk heading -> returns true.
        c.execute("UPDATE chunks SET heading='Changed heading' WHERE id=2", [])
            .unwrap();
        assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

        // 4. New chunk added -> returns true without hashing all existing chunks.
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(4,'docs','docs/p4.md','s4',1,'indexed','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&c, 4, "H4", None, 1, "Fourth chunk.", "H4").unwrap();
        let before_new = signatures();
        assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        assert_eq!(signatures(), before_new);
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

        // 5. Deleted chunk / source retired -> returns true.
        c.execute(
            "UPDATE sources SET status='deleted',revision=2 WHERE id=3",
            [],
        )
        .unwrap();
        assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

        // 6. Direct DELETE FROM chunks -> returns true.
        c.execute("DELETE FROM chunks WHERE id=4", []).unwrap();
        assert!(needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert!(!needs_rebuild(&ro, std::slice::from_ref(&model)).unwrap());

        // 7. Model change -> returns true.
        assert!(needs_rebuild(&ro, &[model, model_alt]).unwrap());
    }

    #[test]
    fn two_model_rebuild_hashes_each_chunk_once_and_stores_what_one_model_runs_store() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let models = [
            make_synthetic_model(t.path(), "m1", DIM),
            make_synthetic_model(t.path(), "m2", DIM),
        ];
        let texts: Vec<(String, String)> = (0..40)
            .map(|i| {
                (
                    format!("Heading {i}"),
                    format!("Body of chunk {i}. ").repeat(5),
                )
            })
            .collect();
        let chunks: Vec<(&str, &str)> = texts
            .iter()
            .map(|(h, b)| (h.as_str(), b.as_str()))
            .collect();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));
        let rows = |c: &Connection| -> Vec<(String, i64, String, Vec<u8>)> {
            c.prepare("SELECT model, id, signature, vector FROM embeddings ORDER BY model, id")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let cold = |name: &str, models: &[PathBuf]| {
            let mut c = seed_doc_chunks(&t.path().join(name), &chunks);
            let cache = EmbedCache::open(
                &t.path().join(format!("{name}.cache")),
                CacheConfig::default(),
            )
            .unwrap();
            let before = signatures();
            rebuild_batches_with_encoder(
                &mut c,
                models,
                CacheTarget::Explicit(&cache),
                &mut |_, _| true,
                usize::MAX,
                &mut make_fake_encoder(Arc::new(AtomicUsize::new(0))),
            )
            .unwrap();
            (rows(&c), signatures() - before)
        };

        let (both, signed) = cold("both.db", &models);
        assert_eq!(signed, 40, "each chunk is hashed once, not once per model");
        assert_eq!(both.len(), 80);
        let (first, _) = cold("first.db", &models[..1]);
        let (second, _) = cold("second.db", &models[1..]);
        let separate: Vec<_> = first.into_iter().chain(second).collect();
        let mut both_sorted = both;
        both_sorted.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        let mut separate_sorted = separate;
        separate_sorted.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        assert_eq!(both_sorted, separate_sorted);

        // A second run over the finished database reuses every vector and hashes zero chunks via the journal (#737).
        let mut c = seed_doc_chunks(&t.path().join("warm.db"), &chunks);
        let cache = EmbedCache::open(&t.path().join("warm.cache"), CacheConfig::default()).unwrap();
        rebuild_batches_with_encoder(
            &mut c,
            &models,
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        let before = signatures();
        let r = rebuild_batches_with_encoder(
            &mut c,
            &models,
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        assert_eq!(r["embedded"], 0);
        assert_eq!(
            signatures() - before,
            0,
            "journal fast path hashes no chunks on a clean warm corpus"
        );
    }

    #[test]
    fn rebuild_fingerprint_keeps_the_corpus_snapshot_during_a_concurrent_write() {
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("snapshot.sqlite");
        let reader = crate::store::open(&db_path, true).unwrap();
        let writer = crate::store::open(&db_path, true).unwrap();
        let snapshot = read_snapshot(&reader).unwrap().unwrap();
        assert_eq!(
            corpus_rebuild_fingerprint(&snapshot).unwrap().source_count,
            0
        );

        writer.execute(
            "INSERT INTO sources(root,path,extractor,sha256,revision,status) VALUES ('r','a.md','md','s',1,'indexed')",
            [],
        ).unwrap();

        assert_eq!(
            rebuild_fingerprint(&snapshot, "model")
                .unwrap()
                .source_count,
            0
        );
        drop(snapshot);
        assert_eq!(
            rebuild_fingerprint(&reader, "model").unwrap().source_count,
            1
        );
    }

    #[test]
    fn multi_model_rebuild_refreshes_corpus_between_models() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let m1 = make_synthetic_model(t.path(), "mm-refresh-a", 4);
        let m2 = make_synthetic_model(t.path(), "mm-refresh-b", 4);
        let models = [m1.clone(), m2.clone()];
        let (id1, _) = identity(&m1).unwrap();
        let (id2, _) = identity(&m2).unwrap();
        let db_path = t.path().join("mm_refresh.db");
        let mut c = seed_doc_chunks(&db_path, &[("One", "initial chunk")]);
        let cache = EmbedCache::open(&t.path().join("mm.cache"), CacheConfig::default()).unwrap();

        let writer = crate::store::open(&db_path, true).unwrap();
        let mut inserted = false;
        let mut inner = make_fake_encoder(Arc::new(AtomicUsize::new(0)));
        let mut encoder = |model: &Path, texts: &[String], role: &str| {
            let out = inner(model, texts, role)?;
            if !inserted {
                inserted = true;
                writer
                    .execute(
                        "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r','b.md','hb',1,'indexed','md')",
                        [],
                    )
                    .unwrap();
                let sid = writer.last_insert_rowid();
                crate::store::add_chunk(&writer, sid, "Two", None, 1, "concurrent chunk", "")
                    .unwrap();
            }
            Ok(out)
        };

        rebuild_batches_with_encoder(
            &mut c,
            &models,
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut encoder,
        )
        .unwrap();

        let m1_count: i64 = c
            .query_row(
                "SELECT count(*) FROM embeddings WHERE model=?1",
                [&id1],
                |r| r.get(0),
            )
            .unwrap();
        let m2_count: i64 = c
            .query_row(
                "SELECT count(*) FROM embeddings WHERE model=?1",
                [&id2],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(m1_count, 1);
        assert_eq!(
            m2_count, 2,
            "second model must see the chunk added concurrently during model 1"
        );
    }

    #[test]
    fn prepare_shortlist_uses_json_each_plan() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::semantic::MIGRATION).unwrap();
        let stmt = prepare_shortlist(&c).unwrap();
        let sql = stmt.expanded_sql().unwrap_or_default();
        assert!(
            sql.contains("json_each"),
            "prepare_shortlist must use json_each to avoid statement cache churn: {sql}"
        );
    }

    #[test]
    fn take_unmatched_moves_last_hit_and_preserves_duplicates_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let cache = crate::embed_cache::EmbedCache::open(
            &dir.path().join("cache.sqlite"),
            crate::embed_cache::CacheConfig::default(),
        )
        .unwrap();
        let identity = "model-parity".to_owned();
        let helper = "helper-v1";
        let dim = 4;
        let to_blob = |xs: &[f32]| -> Vec<u8> {
            let max = xs.iter().fold(0.0f32, |m, x| m.max(x.abs()));
            let scale = max / 127.0;
            let mut b = Vec::with_capacity(4 + xs.len());
            b.extend_from_slice(&scale.to_le_bytes());
            let qs: Vec<i8> = xs
                .iter()
                .map(|&x| (x / scale).round().clamp(-127.0, 127.0) as i8)
                .collect();
            let norm = qs
                .iter()
                .map(|&x| (x as f32) * (x as f32))
                .sum::<f32>()
                .sqrt();
            let unit_scale = 1.0 / norm;
            b[..4].copy_from_slice(&unit_scale.to_le_bytes());
            b.extend(qs.into_iter().map(|q| q as u8));
            b
        };
        let vec_a = to_blob(&[1.0, 2.0, 3.0, 4.0]);
        let vec_b = to_blob(&[5.0, 6.0, 7.0, 8.0]);
        let written = cache
            .put_batch(
                &identity,
                helper,
                dim,
                &[("sig-a", vec_a.as_slice()), ("sig-b", vec_b.as_slice())],
            )
            .unwrap();
        assert_eq!(written, 2);

        let unmatched = vec![
            (1, "sig-a".to_owned(), "a1".to_owned(), true),
            (2, "sig-miss".to_owned(), "m".to_owned(), true),
            (3, "sig-b".to_owned(), "b1".to_owned(), true),
            (4, "sig-a".to_owned(), "a2".to_owned(), true),
            (5, "sig-uncache".to_owned(), "u".to_owned(), false),
            (6, "sig-a".to_owned(), "a3".to_owned(), true),
        ];
        let mut plan = ModelSyncPlan {
            identity,
            manifest: String::new(),
            dim,
            need_model_reset: false,
            sig_updates: Vec::new(),
            reused_copies: Vec::new(),
            removals: Vec::new(),
            pending: Vec::new(),
            total: unmatched.len(),
            reused: 0,
            cache_hits: 0,
            cache_misses: 0,
        };
        plan.take_unmatched(unmatched, Some(&cache), helper, None);

        assert_eq!(plan.reused, 4);
        assert_eq!(plan.cache_hits, 4);
        assert_eq!(plan.cache_misses, 1);
        assert_eq!(
            plan.reused_copies,
            vec![
                (1, "sig-a".to_owned(), vec_a.clone()),
                (3, "sig-b".to_owned(), vec_b),
                (4, "sig-a".to_owned(), vec_a.clone()),
                (6, "sig-a".to_owned(), vec_a),
            ]
        );
        let pending_ids: Vec<(i64, &str, bool)> = plan
            .pending
            .iter()
            .map(|p| (p.id, p.signature.as_str(), p.cacheable))
            .collect();
        assert_eq!(
            pending_ids,
            vec![(2, "sig-miss", true), (5, "sig-uncache", false)]
        );
    }

    #[test]
    #[ignore = "benchmark; run with --release -- --ignored --nocapture"]
    fn bench_take_unmatched_warm_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = crate::embed_cache::EmbedCache::open(
            &dir.path().join("bench-cache.sqlite"),
            crate::embed_cache::CacheConfig::default(),
        )
        .unwrap();
        let identity = "model-bench".to_owned();
        let helper = "helper-v1";
        let dim = 768usize;
        let vec_bytes = 4 + dim;
        let n = 4000usize;
        let iters = 5usize;

        let make_unmatched = |unique: bool| -> Vec<UnmatchedChunk> {
            (0..n)
                .map(|i| {
                    let k = if unique { i } else { i % (n / 2) };
                    (i as i64, format!("sig-{k:06}"), String::new(), true)
                })
                .collect()
        };

        let entries: Vec<(String, Vec<u8>)> = (0..n)
            .map(|i| {
                let mut blob = Vec::with_capacity(vec_bytes);
                blob.extend_from_slice(&(1.0f32 / 100.0).to_le_bytes());
                blob.resize(vec_bytes, 0);
                blob[4 + (i % dim)] = 100;
                (format!("sig-{i:06}"), blob)
            })
            .collect();
        let entry_refs: Vec<(&str, &[u8])> = entries
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .collect();
        cache
            .put_batch(&identity, helper, dim, &entry_refs)
            .unwrap();

        for (label, unique) in [("unique", true), ("repeated-50pct", false)] {
            let mut total_ms = 0.0f64;
            let mut copies_bytes = 0usize;
            for _ in 0..iters {
                let unmatched = make_unmatched(unique);
                let unique_sigs = if unique { n } else { n / 2 };
                copies_bytes = (n - unique_sigs) * vec_bytes;
                let mut plan = ModelSyncPlan {
                    identity: identity.clone(),
                    manifest: String::new(),
                    dim,
                    need_model_reset: false,
                    sig_updates: Vec::new(),
                    reused_copies: Vec::with_capacity(n),
                    removals: Vec::new(),
                    pending: Vec::new(),
                    total: n,
                    reused: 0,
                    cache_hits: 0,
                    cache_misses: 0,
                };
                let t0 = std::time::Instant::now();
                plan.take_unmatched(unmatched, Some(&cache), helper, None);
                total_ms += t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(plan.cache_hits, n);
            }
            let clone_all_bytes = n * vec_bytes;
            println!(
                "bench_take_unmatched_warm_cache[{label}]: avg={:.2}ms (n={n}, dim={dim}), copied={}B vs clone_all={}B",
                total_ms / iters as f64,
                copies_bytes,
                clone_all_bytes,
            );
        }
    }
}
