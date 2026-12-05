//! Embedding rebuild: the clean-state bookkeeping, `needs_rebuild`, and the batched rebuild pipeline.
use super::*;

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
pub(super) type CleanEntry = (u64, Vec<ConnStateKey>);
pub(super) static NEEDS_REBUILD_CLEAN: OnceLock<Mutex<HashMap<MatrixKey, CleanEntry>>> =
    OnceLock::new();

pub(super) const EMBEDDING_STATE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS embedding_state(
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
CREATE TABLE IF NOT EXISTS embedding_generation(
    model TEXT PRIMARY KEY,
    gen INTEGER NOT NULL DEFAULT 0
);
CREATE TRIGGER IF NOT EXISTS embedding_generation_i
AFTER INSERT ON embeddings
BEGIN
    INSERT INTO embedding_generation(model,gen) VALUES(NEW.model,1)
    ON CONFLICT(model) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_generation_u
AFTER UPDATE OF signature,vector ON embeddings
BEGIN
    INSERT INTO embedding_generation(model,gen) VALUES(NEW.model,1)
    ON CONFLICT(model) DO UPDATE SET gen=gen+1;
END;
CREATE TRIGGER IF NOT EXISTS embedding_generation_d
AFTER DELETE ON embeddings
BEGIN
    INSERT INTO embedding_generation(model,gen) VALUES(OLD.model,1)
    ON CONFLICT(model) DO UPDATE SET gen=gen+1;
END;
";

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
    let (emb_chunks, max_emb_chunk_id, emb_records, max_emb_record_id): (i64, i64, i64, i64) = c
        .query_row(
            "SELECT \
                count(CASE WHEN kind='chunk' THEN 1 END), \
                COALESCE(max(CASE WHEN kind='chunk' THEN id END),0), \
                count(CASE WHEN kind='record' THEN 1 END), \
                COALESCE(max(CASE WHEN kind='record' THEN id END),0) \
             FROM embeddings WHERE model=?1",
            [identity],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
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
        && let Ok(mut map) = NEEDS_REBUILD_CLEAN.get_or_init(Default::default).lock()
    {
        if !map.contains_key(&key) {
            evict_lru(&mut map, MAX_CLEAN_ENTRIES, |e| e.0);
        }
        let entry = map.entry(key).or_default();
        entry.0 = next_tick();
        record_conn_check(&mut entry.1, check);
    }
}

pub(super) fn invalidate_needs_rebuild_clean(db_path: &str, identity: &str) {
    if db_path.is_empty() {
        return;
    }
    if let Some(map) = NEEDS_REBUILD_CLEAN.get()
        && let Ok(mut map) = map.lock()
    {
        map.retain(|k, _| !(k.0 == db_path && k.2 == identity));
    }
}

/// Fast read-only check whether `rebuild` would do any work (embedding, migration, removal, or model verification).
/// Inspects `manifest.json` and artifact metadata without hashing/loading model weights, and queries SQLite with zero write locks.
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
        let parsed = match ModelManifest::parse(&manifest) {
            Ok(v) => v,
            Err(_) => return Ok(true),
        };
        let runtime = parsed.runtime.as_str();
        if runtime == "llama.cpp" {
            if cfg!(not(feature = "llama")) {
                return Ok(true);
            }
        } else if runtime != "onnx" {
            return Ok(true);
        }
        if parsed.dimension_in_range().is_none() {
            return Ok(true);
        }
        for name in crate::encoder::files(runtime) {
            let expected_hash = parsed.file_hash(name).unwrap_or("");
            if expected_hash.is_empty() {
                return Ok(true);
            }
            let Ok(meta) = std::fs::metadata(model.join(name)) else {
                return Ok(true);
            };
            if !meta.is_file() || meta.len() == 0 {
                return Ok(true);
            }
        }

        let stored: Option<String> = c
            .query_row(
                "SELECT helper_sha256 FROM embedding_models WHERE identity=?1",
                [&identity],
                |r| r.get(0),
            )
            .optional()?;
        if stored.as_deref() != Some(helper.as_str()) {
            return Ok(true);
        }

        // O(1) per-connection fast path when the DB has not changed on this or another connection (#210).
        if !db_path.is_empty()
            && let Ok(key) = matrix_key(c, &identity)
            && let Ok(check) = conn_state_key(c)
            && let Some(map) = NEEDS_REBUILD_CLEAN.get()
            && map
                .lock()
                .map_err(|_| anyhow::anyhow!("needs_rebuild cache poisoned"))?
                .get_mut(&key)
                .is_some_and(|(used, checks)| {
                    *used = next_tick();
                    checks.contains(&check)
                })
        {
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

        let mut have_chunks: HashMap<i64, String> = HashMap::new();
        let mut have_records: HashMap<i64, String> = HashMap::new();
        {
            let mut s = c.prepare("SELECT kind,id,signature FROM embeddings WHERE model=?1")?;
            let mut rows = s.query([&identity])?;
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
                    _ => return Ok(true),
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
                let sig = chunk_signature(&chunk_text(&heading, &text));
                if have_chunks.get(&id) != Some(&sig) {
                    return Ok(true);
                }
                live_chunks += 1;
            }
        }
        if have_chunks.len() != live_chunks {
            return Ok(true);
        }

        let mut live_records = 0usize;
        {
            let mut s = c.prepare("SELECT id,payload_sha256,revision FROM records")?;
            let mut rows = s.query([])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let sha: String = r.get(1)?;
                let rev: i64 = r.get(2)?;
                let sig = format!("{sha}:{revision}", revision = rev);
                if have_records.get(&id) != Some(&sig) {
                    return Ok(true);
                }
                live_records += 1;
            }
        }
        if have_records.len() != live_records {
            return Ok(true);
        }
        record_needs_rebuild_clean(c, db_path, &identity);
    }
    Ok(false)
}

pub(super) fn write_tx<T>(c: &Connection, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = f(c);
    if r.is_ok() {
        if let Err(e) = c.execute_batch("COMMIT") {
            if !c.is_autocommit() {
                let _ = c.execute_batch("ROLLBACK");
            }
            return Err(e.into());
        }
    } else if !c.is_autocommit() {
        let _ = c.execute_batch("ROLLBACK");
    }
    r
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

/// `?,?,...` with `n` placeholders, for an `IN (...)` list.
pub(super) fn in_placeholders(n: usize) -> String {
    std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",")
}

/// The shortlist vector lookup for `n` ids: parameters are `model`, `kind`, then the `n` ids.
pub(super) fn prepare_shortlist(c: &Connection, n: usize) -> Result<rusqlite::CachedStatement<'_>> {
    Ok(c.prepare_cached(&format!(
        "SELECT id,signature,vector FROM embeddings WHERE model=?1 AND kind=?2 AND id IN ({})",
        in_placeholders(n)
    ))?)
}

pub(super) fn fetch_chunk_vectors_by_ids(
    c: &Connection,
    identity: &str,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<u8>>> {
    let mut out = HashMap::with_capacity(ids.len());
    for batch in ids.chunks(250) {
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
    let personal_ids = personal_chunk_set(c)?;
    let mut owned_cache: Option<Option<crate::embed_cache::EmbedCache>> = None;
    let mut batches = 0usize;
    let mut report = Vec::new();
    let mut embedded_total = 0usize;
    let mut cache_hits_total = 0usize;
    let mut cache_misses_total = 0usize;
    let mut dimensions = Vec::new();
    // The chunk rows, texts and signatures do not depend on the model: read and hash them once for all of them.
    let scanned: Option<Vec<ScannedChunk>> = if models.len() > 1 {
        let mut all = Vec::new();
        scan_chunks(c, |ch| all.push(ch))?;
        Some(all)
    } else {
        None
    };
    for model in models {
        let (identity, manifest) = identity(model)?;
        let dim = ModelManifest::parse(&manifest)?
            .dimension_in_range()
            .context("manifest lists no valid dimension")?;
        dimensions.push(dim);
        let stored: Option<String> = c
            .query_row(
                "SELECT helper_sha256 FROM embedding_models WHERE identity=?1",
                [&identity],
                |r| r.get(0),
            )
            .optional()?;
        let need_model_reset = stored.as_deref() != Some(helper.as_str());
        // Kind as in `Matrix::keys`: 0 = chunk, 1 = record.
        let mut have: HashMap<(u8, i64), Arc<str>> = HashMap::new();
        // Map text signature -> donor chunk id without reading every vector blob into RAM up front (#208).
        let mut sig_to_id: HashMap<Arc<str>, i64> = HashMap::new();
        if !need_model_reset {
            let mut s = c.prepare("SELECT kind,id,signature FROM embeddings WHERE model=?1")?;
            for row in s.query_map([&identity], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
                let (kind, id, signature): (String, i64, String) = row?;
                let sig: Arc<str> = Arc::from(signature);
                if kind == "chunk" {
                    sig_to_id.entry(Arc::clone(&sig)).or_insert(id);
                }
                have.insert((u8::from(kind == "record"), id), sig);
            }
        }
        let total = c.query_row::<i64, _, _>(
            "SELECT (SELECT count(*) FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed')+(SELECT count(*) FROM records)",
            [],
            |r| r.get(0),
        )? as usize;
        let mut live: HashSet<(u8, i64)> = HashSet::new();
        let (mut embedded, mut reused, mut truncated) = (0usize, 0usize, 0usize);
        let (mut cache_hits, mut cache_misses) = (0usize, 0usize);
        let mut sig_updates: Vec<(i64, String)> = Vec::new();
        let mut reused_donors: Vec<(i64, String, i64)> = Vec::new();
        let mut reused_copies: Vec<(i64, String, Vec<u8>)> = Vec::new();
        let mut unmatched_chunks: Vec<(i64, String, String, bool)> = Vec::new();
        {
            let mut classify =
                |id: i64, sha: &str, revision: i64, text: Cow<'_, str>, signature: Cow<'_, str>| {
                    live.insert((0, id));
                    let current = have.get(&(0, id)).map(|s| s.as_ref());
                    if current == Some(signature.as_ref()) {
                        reused += 1;
                    } else if current
                        .is_some_and(|c| c == old_chunk_signature(sha, revision, &text))
                    {
                        sig_updates.push((id, signature.into_owned()));
                        reused += 1;
                    } else if let Some(&donor_id) = sig_to_id.get(signature.as_ref()) {
                        reused_donors.push((id, signature.into_owned(), donor_id));
                        reused += 1;
                    } else {
                        let cacheable = !db_encrypted && !personal_ids.contains(&id);
                        unmatched_chunks.push((
                            id,
                            signature.into_owned(),
                            text.into_owned(),
                            cacheable,
                        ));
                    }
                };
            if let Some(scanned) = &scanned {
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
        let has_cacheable = unmatched_chunks.iter().any(|(_, _, _, ok)| *ok);
        let active_cache: Option<&crate::embed_cache::EmbedCache> = if has_cacheable {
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
        let mut pending: Vec<PendingEntry> = Vec::new();
        if let Some(cache) = active_cache {
            let lookup_keys: Vec<&str> = unmatched_chunks
                .iter()
                .filter(|(_, _, _, ok)| *ok)
                .map(|(_, sig, _, _)| sig.as_str())
                .collect();
            let lookup = cache.get_batch(&identity, &helper, dim, &lookup_keys);
            for (id, signature, text, cacheable) in unmatched_chunks {
                if cacheable && let Some(vector) = lookup.hits.get(&signature) {
                    reused_copies.push((id, signature, vector.clone()));
                    reused += 1;
                    cache_hits += 1;
                } else {
                    if cacheable {
                        cache_misses += 1;
                    }
                    pending.push(PendingEntry {
                        kind: "chunk".into(),
                        id,
                        signature,
                        text,
                        cacheable,
                    });
                }
            }
        } else {
            for (id, signature, text, _) in unmatched_chunks {
                pending.push(PendingEntry {
                    kind: "chunk".into(),
                    id,
                    signature,
                    text,
                    cacheable: false,
                });
            }
        }
        {
            let mut s =
                c.prepare("SELECT id,payload_sha256,revision,payload FROM records ORDER BY id")?;
            let mut rows = s.query([])?;
            while let Some(r) = rows.next()? {
                let (id, sha, revision, payload): (i64, String, i64, String) =
                    (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
                let signature = format!("{sha}:{revision}");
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
        let removals: Vec<(String, i64)> = have
            .keys()
            .filter(|k| !live.contains(*k))
            .map(|&(k, id)| ((if k == 1 { "record" } else { "chunk" }).to_string(), id))
            .collect();
        let mut header_written =
            !need_model_reset && sig_updates.is_empty() && reused_copies.is_empty();
        if pending.is_empty() {
            if cache_hits == 0 {
                // Verify the model files against the manifest even when nothing needs embedding; when chunks are pending,
                // batch 0 verifies the model on the passage path without opening an unused query session (#669).
                let probe = encode_fn(model, &["verify".to_string()], "query")?;
                check_identity(&identity, &probe)?;
            } else {
                // Every needed vector came from the global content-addressed cache: verify model artifact hashes
                // against the manifest without allocating an encoder session or running inference (#77).
                verify_model_files(model, &manifest)?;
            }
            let fp = rebuild_fingerprint(c, &identity)?;
            let state_clean = is_embedding_state_clean(c, &identity, &helper, &fp);
            let query_only: bool = c
                .pragma_query_value(None, "query_only", |r| r.get(0))
                .unwrap_or(false);
            if !header_written || !removals.is_empty() || (!state_clean && !query_only) {
                write_tx(c, |tx| {
                    if !header_written {
                        apply_model_writes(
                            tx,
                            &identity,
                            &manifest,
                            &helper,
                            dim,
                            need_model_reset,
                            &sig_updates,
                            &reused_copies,
                        )?;
                    }
                    apply_removals(tx, &identity, &removals)?;
                    save_clean_embedding_state(tx, &identity, &helper)?;
                    Ok(())
                })?;
                invalidate_needs_rebuild_clean(&db_path, &identity);
            }
            record_needs_rebuild_clean(c, &db_path, &identity);
            if cache_hits > 0 {
                let _ = keep_going(total, total);
            }
            embedded_total += embedded;
            cache_hits_total += cache_hits;
            cache_misses_total += cache_misses;
            report.push(json!({"model_sha256":identity,"embedded":embedded,"reused":reused,"cache_hits":cache_hits,"cache_misses":cache_misses,"removed":removals.len(),"truncated_at_limit":truncated}));
            continue;
        }
        let first = total.saturating_sub(pending.len()); // entries already done, so a resumed run starts at its real n
        if !keep_going(first, total) {
            if !header_written {
                if cache_hits > 0 {
                    verify_model_files(model, &manifest)?;
                }
                write_tx(c, |tx| {
                    apply_model_writes(
                        tx,
                        &identity,
                        &manifest,
                        &helper,
                        dim,
                        need_model_reset,
                        &sig_updates,
                        &reused_copies,
                    )
                })?;
            }
            mark_dirty_embedding_state(c, &db_path, &identity)?;
            cache_hits_total += cache_hits;
            cache_misses_total += cache_misses;
            return Ok(
                json!({"paused":true,"embedded":embedded_total,"cache_hits":cache_hits_total,"cache_misses":cache_misses_total,"models":report,"dimension":dimensions[0],"dimensions":dimensions,"storage":"int8","derived_only":true}),
            );
        }
        for (n, batch) in pending.chunks(BATCH).enumerate() {
            if batches >= max_batches {
                mark_dirty_embedding_state(c, &db_path, &identity)?;
                bail!("stopped after {batches} batches");
            }
            let texts: Vec<String> = batch.iter().map(|b| b.text.clone()).collect();
            let encoded = encode_fn(model, &texts, "passage")?;
            check_identity(&identity, &encoded)?;
            truncated += encoded.truncated_at_limit;
            // One buffer of `rows * (4 + dim)` bytes; `blobs` slices it per row.
            let mut quantized: Vec<u8> =
                Vec::with_capacity(encoded.vectors.len() * (4 + encoded.vectors.dim()));
            for v in encoded.vectors.rows() {
                quantize_into(v, &mut quantized);
            }
            let blobs: Vec<&[u8]> = quantized.chunks_exact(4 + encoded.vectors.dim()).collect();
            write_tx(c, |tx| {
                if !header_written {
                    apply_model_writes(
                        tx,
                        &identity,
                        &manifest,
                        &helper,
                        dim,
                        need_model_reset,
                        &sig_updates,
                        &reused_copies,
                    )?;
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
                }
                Ok(())
            })?;
            if let Some(cache) = active_cache {
                let to_cache: Vec<(&str, &[u8])> = batch
                    .iter()
                    .zip(&blobs)
                    .filter(|(entry, _)| entry.cacheable && entry.kind == "chunk")
                    .map(|(entry, blob)| (entry.signature.as_str(), *blob))
                    .collect();
                if !to_cache.is_empty() {
                    let _ = cache.put_batch(&identity, &helper, dim, &to_cache);
                }
            }
            header_written = true;
            embedded += batch.len();
            batches += 1;
            let done = first + n * BATCH + batch.len();
            if !keep_going(done, total) && done < total {
                mark_dirty_embedding_state(c, &db_path, &identity)?;
                embedded_total += embedded;
                cache_hits_total += cache_hits;
                cache_misses_total += cache_misses;
                report.push(json!({"model_sha256":identity,"embedded":embedded,"reused":reused,"cache_hits":cache_hits,"cache_misses":cache_misses,"removed":0,"truncated_at_limit":truncated}));
                return Ok(
                    json!({"paused":true,"embedded":embedded_total,"cache_hits":cache_hits_total,"cache_misses":cache_misses_total,"models":report,"dimension":dimensions[0],"dimensions":dimensions,"storage":"int8","derived_only":true}),
                );
            }
        }
        write_tx(c, |tx| {
            apply_removals(tx, &identity, &removals)?;
            save_clean_embedding_state(tx, &identity, &helper)?;
            Ok(())
        })?;
        record_needs_rebuild_clean(c, &db_path, &identity);
        embedded_total += embedded;
        cache_hits_total += cache_hits;
        cache_misses_total += cache_misses;
        report.push(json!({"model_sha256":identity,"embedded":embedded,"reused":reused,"cache_hits":cache_hits,"cache_misses":cache_misses,"removed":removals.len(),"truncated_at_limit":truncated}));
    }
    Ok(
        json!({"embedded":embedded_total,"cache_hits":cache_hits_total,"cache_misses":cache_misses_total,"models":report,"dimension":dimensions[0],"dimensions":dimensions,"storage":"int8","derived_only":true}),
    )
}
