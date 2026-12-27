//! Clean-state bookkeeping, fingerprints, and read-only corpus/model checks for embedding rebuilds.
use super::super::cache::{ConnScopedCache, MAX_CLEAN_ENTRIES, conn_state_key, matrix_key};
use super::super::{chunk_vector_signature, read_snapshot, record_signature};
use crate::manifest::ModelManifest;
use crate::store::write_tx;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::semantic) struct RebuildFingerprint {
    pub(in crate::semantic) live_chunks: i64,
    pub(in crate::semantic) max_chunk_id: i64,
    pub(in crate::semantic) chunk_seq: i64,
    pub(in crate::semantic) source_count: i64,
    pub(in crate::semantic) source_rev: i64,
    pub(in crate::semantic) record_count: i64,
    pub(in crate::semantic) max_record_id: i64,
    pub(in crate::semantic) record_rev: i64,
    pub(in crate::semantic) emb_chunks: i64,
    pub(in crate::semantic) max_emb_chunk_id: i64,
    pub(in crate::semantic) emb_records: i64,
    pub(in crate::semantic) max_emb_record_id: i64,
}

/// Per `(database, model)`: when it was last used, and the connection states known clean.
pub(in crate::semantic) static NEEDS_REBUILD_CLEAN: ConnScopedCache<(), ()> =
    ConnScopedCache::new(MAX_CLEAN_ENTRIES, "needs_rebuild cache poisoned");

pub(in crate::semantic) const EMBEDDING_STATE_SCHEMA: &str = concat!(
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
    super::super::embedding_generation_sql!(),
    "\n"
);

#[derive(Clone, Copy)]
pub(in crate::semantic) struct CorpusRebuildFingerprint {
    pub(in crate::semantic) live_chunks: i64,
    pub(in crate::semantic) max_chunk_id: i64,
    pub(in crate::semantic) chunk_seq: i64,
    pub(in crate::semantic) source_count: i64,
    pub(in crate::semantic) source_rev: i64,
    pub(in crate::semantic) record_count: i64,
    pub(in crate::semantic) max_record_id: i64,
    pub(in crate::semantic) record_rev: i64,
}

pub(in crate::semantic) fn corpus_rebuild_fingerprint(
    c: &Connection,
) -> Result<CorpusRebuildFingerprint> {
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

pub(in crate::semantic) fn rebuild_fingerprint_with_corpus(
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

pub(in crate::semantic) fn rebuild_fingerprint(
    c: &Connection,
    identity: &str,
) -> Result<RebuildFingerprint> {
    let snapshot = read_snapshot(c)?;
    let c = snapshot.as_deref().unwrap_or(c);
    rebuild_fingerprint_with_corpus(c, identity, corpus_rebuild_fingerprint(c)?)
}

pub(in crate::semantic) fn has_embedding_state_table(c: &Connection) -> bool {
    crate::store::table_exists(c, "embedding_state").unwrap_or(false)
}

pub(in crate::semantic) fn read_embedding_state(
    c: &Connection,
    identity: &str,
) -> Option<(String, RebuildFingerprint, i64)> {
    if !has_embedding_state_table(c) {
        return None;
    }
    c.query_row(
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
    .unwrap_or(None)
}

pub(in crate::semantic) fn is_embedding_state_clean(
    c: &Connection,
    identity: &str,
    helper: &str,
    fp: &RebuildFingerprint,
) -> bool {
    matches!(
        read_embedding_state(c, identity),
        Some((h, stored_fp, 0)) if h == helper && stored_fp == *fp
    )
}

pub(in crate::semantic) fn save_clean_embedding_state(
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
pub(in crate::semantic) fn mark_dirty_embedding_state(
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

pub(in crate::semantic) fn record_needs_rebuild_clean(
    c: &Connection,
    db_path: &str,
    identity: &str,
) {
    if db_path.is_empty() {
        return;
    }
    if let Ok(key) = matrix_key(c, identity)
        && let Ok(check) = conn_state_key(c)
    {
        let _ = NEEDS_REBUILD_CLEAN.record(key, check);
    }
}

pub(in crate::semantic) fn invalidate_needs_rebuild_clean(db_path: &str, identity: &str) {
    if db_path.is_empty() {
        return;
    }
    NEEDS_REBUILD_CLEAN.retain(|k| !(k.0 == db_path && k.2 == identity));
}

/// Whether `manifest` names a runtime this build supports and a valid dimension, and lists a hash for every model file, each
/// present and non-empty in `model`. Reads file metadata only: nothing is hashed and no weights are loaded.
pub(in crate::semantic) fn model_files_ready(model: &Path, manifest: &str) -> bool {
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
pub(in crate::semantic) fn embeddings_match_corpus(c: &Connection, identity: &str) -> Result<bool> {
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
