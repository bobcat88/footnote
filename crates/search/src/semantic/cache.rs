//! Connection-scoped caches: resident vector matrices and the per-corpus-state check of their rows.
use super::quant::check_blob;
use super::rebuild::{has_embedding_state_table, is_embedding_state_clean, rebuild_fingerprint};
use super::{chunk_signature_matches, chunk_text, helper_hash, record_signature};
use anyhow::{Result, bail};
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

/// Every stored vector of one model, decoded once per process: a long-lived session (the MCP front-end, the daemon) pays the load on the
/// first hybrid query and then scores 50,000 entries in a few milliseconds instead of re-reading them from SQLite on every query.
pub(super) struct Matrix {
    pub(super) dim: usize,
    pub(super) keys: Vec<(u8, i64)>,
    pub(super) sigs: SigStore,
    pub(super) scale: Vec<f32>,
    pub(super) q: Vec<i8>,
}
/// Row signatures of a [`Matrix`] in one string buffer plus end offsets: one allocation instead of one `Arc<str>` per row.
/// Signatures are arbitrary strings (hex digests, `sha:revision`), so this stores them verbatim; `store[i]` is row `i`'s text.
#[derive(Default)]
pub(super) struct SigStore {
    pub(super) text: String,
    pub(super) ends: Vec<usize>,
}
impl SigStore {
    pub(super) fn with_capacity(rows: usize) -> Self {
        SigStore {
            text: String::new(),
            ends: Vec::with_capacity(rows),
        }
    }
    pub(super) fn push(&mut self, sig: &str) {
        self.text.push_str(sig);
        self.ends.push(self.text.len());
    }
}
impl std::ops::Index<usize> for SigStore {
    type Output = str;
    fn index(&self, i: usize) -> &str {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.text[start..self.ends[i]]
    }
}
pub(super) type ConnStateKey = (u32, i64, u64);
pub(super) const MAX_CONN_CHECKS: usize = 8;
/// Resident vector matrices kept at once (about 10 to 40 MB each at `SCAN_LIMIT`): a daemon serving many projects and libraries
/// holds the most recently used ones and reloads an evicted one from SQLite on its next search.
pub(super) const MAX_MATRICES: usize = 8;
/// Remembered clean `(database, model)` pairs: a few bytes each, bounded so the map cannot grow with every database ever opened.
pub(super) const MAX_CLEAN_ENTRIES: usize = 64;
pub(super) const MAX_VERIFIED: usize = 64;
pub(super) static CACHE_TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A monotonic use stamp for least-recently-used eviction.
pub(super) fn next_tick() -> u64 {
    CACHE_TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
pub(super) static NEXT_CONN_TOKEN: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(1);

/// Per-connection token (`PRAGMA analysis_limit`), `PRAGMA data_version`, and `total_changes()` so
/// unchanged connections skip aggregate table scans while multi-connection and same-connection writes invalidate cleanly (#208).
pub(super) fn conn_state_key(c: &Connection) -> Result<ConnStateKey> {
    let mut token: i64 = c.pragma_query_value(None, "analysis_limit", |r| r.get(0))?;
    if token <= 0 {
        let next =
            (NEXT_CONN_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 0x7fff_fffe) + 1;
        c.pragma_update(None, "analysis_limit", next)?;
        token = next as i64;
    }
    let dv: i64 = c.pragma_query_value(None, "data_version", |r| r.get(0))?;
    Ok((token as u32, dv, c.total_changes()))
}

pub(super) fn record_conn_check(checks: &mut Vec<ConnStateKey>, check: ConnStateKey) {
    checks.retain(|c| c.0 != check.0);
    checks.push(check);
    if checks.len() > MAX_CONN_CHECKS {
        checks.remove(0);
    }
}

/// One cached value per `(database path, application id, model identity)`, valid for the connection states recorded with it and
/// for the database state `S` it was built from. Shared by the resident matrices, their row checks and the clean-state fast path
/// of `needs_rebuild`: each keeps at most `cap` entries and evicts the least recently used.
pub(super) struct ConnScopedCache<S, V> {
    map: OnceLock<Mutex<HashMap<MatrixKey, ConnScoped<S, V>>>>,
    cap: usize,
    poisoned: &'static str,
}
#[derive(Default)]
struct ConnScoped<S, V> {
    used: u64,
    conn_checks: Vec<ConnStateKey>,
    state: S,
    value: V,
}
type ScopedMap<'a, S, V> = std::sync::MutexGuard<'a, HashMap<MatrixKey, ConnScoped<S, V>>>;
impl<S, V> ConnScopedCache<S, V> {
    pub(super) const fn new(cap: usize, poisoned: &'static str) -> Self {
        ConnScopedCache {
            map: OnceLock::new(),
            cap,
            poisoned,
        }
    }
    fn lock(&self) -> Result<ScopedMap<'_, S, V>> {
        self.map
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| anyhow::anyhow!(self.poisoned))
    }
    /// Make room for one new entry: drop the least recently used (smallest stamp) until fewer than `cap` remain.
    fn evict_lru(&self, map: &mut HashMap<MatrixKey, ConnScoped<S, V>>) {
        while map.len() >= self.cap {
            let Some(oldest) = map
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            map.remove(&oldest);
        }
    }
    /// The value for `key` on `c`: cached while `c`'s connection state was seen before, or while `state()` still equals the state
    /// it was built from (this connection state is then remembered too); otherwise `build` it and cache it. A database without a
    /// path (in memory) is never cached.
    pub(super) fn get_or_build(
        &self,
        c: &Connection,
        key: MatrixKey,
        state: impl FnOnce() -> Result<S>,
        build: impl FnOnce(&S) -> Result<V>,
    ) -> Result<(V, S)>
    where
        S: Clone + PartialEq,
        V: Clone,
    {
        let conn_check = if key.0.is_empty() {
            None
        } else {
            let check = conn_state_key(c)?;
            if let Some(entry) = self.lock()?.get_mut(&key)
                && entry.conn_checks.contains(&check)
            {
                entry.used = next_tick();
                return Ok((entry.value.clone(), entry.state.clone()));
            }
            Some(check)
        };
        let state = state()?;
        if let Some(check) = conn_check
            && let Some(entry) = self.lock()?.get_mut(&key)
            && entry.state == state
        {
            record_conn_check(&mut entry.conn_checks, check);
            entry.used = next_tick();
            return Ok((entry.value.clone(), entry.state.clone()));
        }
        let value = build(&state)?;
        if !key.0.is_empty() {
            let check = conn_state_key(c)?;
            let mut map = self.lock()?;
            if !map.contains_key(&key) {
                self.evict_lru(&mut map);
            }
            map.insert(
                key,
                ConnScoped {
                    used: next_tick(),
                    conn_checks: vec![check],
                    state: state.clone(),
                    value: value.clone(),
                },
            );
        }
        Ok((value, state))
    }
    /// Read the state `key` was built from, without building: `Some` only while `c`'s connection state is one recorded for the
    /// entry (the same test `get_or_build` answers a hit with), so nothing has changed since and no SQL runs.
    fn peek_state<R>(
        &self,
        c: &Connection,
        key: &MatrixKey,
        read: impl FnOnce(&S) -> R,
    ) -> Result<Option<R>> {
        if key.0.is_empty() {
            return Ok(None);
        }
        let check = conn_state_key(c)?;
        Ok(self.lock()?.get_mut(key).and_then(|e| {
            e.conn_checks.contains(&check).then(|| {
                e.used = next_tick();
                read(&e.state)
            })
        }))
    }
    /// Whether `check` is a connection state recorded for `key`; a present entry counts as used either way.
    pub(super) fn knows(&self, key: &MatrixKey, check: &ConnStateKey) -> Result<bool> {
        Ok(self.lock()?.get_mut(key).is_some_and(|e| {
            e.used = next_tick();
            e.conn_checks.contains(check)
        }))
    }
    /// Remember `check` as a connection state `key` holds for, creating the entry (default state and value) when missing.
    pub(super) fn record(&self, key: MatrixKey, check: ConnStateKey) -> Result<()>
    where
        S: Default,
        V: Default,
    {
        let mut map = self.lock()?;
        if !map.contains_key(&key) {
            self.evict_lru(&mut map);
        }
        let entry = map.entry(key).or_default();
        entry.used = next_tick();
        record_conn_check(&mut entry.conn_checks, check);
        Ok(())
    }
    /// Keep only the entries whose key passes `keep`; nothing to do when the cache was never used or is poisoned.
    pub(super) fn retain(&self, mut keep: impl FnMut(&MatrixKey) -> bool) {
        if let Some(map) = self.map.get()
            && let Ok(mut map) = map.lock()
        {
            map.retain(|k, _| keep(k));
        }
    }
    /// Drop every entry.
    pub(super) fn clear(&self) {
        self.retain(|_| false);
    }
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.map.get().map_or(0, |m| m.lock().unwrap().len())
    }
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[cfg(test)]
    pub(super) fn keys(&self) -> Vec<MatrixKey> {
        self.map
            .get()
            .map_or_else(Vec::new, |m| m.lock().unwrap().keys().cloned().collect())
    }
}

/// The second half of a double-checked single flight, once a first `lookup` missed: hold `gate`, look again, and only then `load`
/// (which also stores the value). Threads that want the same missing value queue on its gate and find the first one's value on
/// their re-check. A poisoned gate guards no data (a loader that panicked stored nothing), so the next holder goes on and loads.
pub(super) fn load_once<V>(
    gate: &Mutex<()>,
    lookup: impl FnOnce() -> Result<Option<V>>,
    load: impl FnOnce() -> Result<V>,
) -> Result<V> {
    let _loading = gate.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = lookup()? {
        return Ok(v);
    }
    load()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct EmbeddingFingerprint {
    pub(super) total: i64,
    pub(super) max_rowid: i64,
    pub(super) chunk_count: i64,
    pub(super) max_chunk_id: i64,
    pub(super) sum_chunk_id: i64,
    pub(super) record_count: i64,
    pub(super) max_record_id: i64,
    pub(super) sum_record_id: i64,
    pub(super) generation: i64,
}

pub(super) fn has_embedding_generation_table(c: &Connection) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='embedding_generation')",
        [],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

pub(super) fn embedding_fingerprint(
    c: &Connection,
    identity: &str,
) -> Result<EmbeddingFingerprint> {
    let (
        total,
        max_rowid,
        chunk_count,
        max_chunk_id,
        sum_chunk_id,
        record_count,
        max_record_id,
        sum_record_id,
    ): (i64, i64, i64, i64, i64, i64, i64, i64) = c.query_row(
        "SELECT count(*),COALESCE(max(rowid),0),COALESCE(sum(CASE WHEN kind='chunk' THEN 1 ELSE 0 END),0),COALESCE(max(CASE WHEN kind='chunk' THEN id END),0),COALESCE(sum(CASE WHEN kind='chunk' THEN id ELSE 0 END),0),COALESCE(sum(CASE WHEN kind='record' THEN 1 ELSE 0 END),0),COALESCE(max(CASE WHEN kind='record' THEN id END),0),COALESCE(sum(CASE WHEN kind='record' THEN id ELSE 0 END),0) FROM embeddings WHERE model=?1",
        [identity],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        },
    )?;
    let generation = if has_embedding_generation_table(c) {
        c.query_row(
            "SELECT COALESCE((SELECT gen FROM embedding_generation WHERE model=?1),0)",
            [identity],
            |r| r.get(0),
        )?
    } else {
        0
    };
    Ok(EmbeddingFingerprint {
        total,
        max_rowid,
        chunk_count,
        max_chunk_id,
        sum_chunk_id,
        record_count,
        max_record_id,
        sum_record_id,
        generation,
    })
}

pub(super) fn db_application_id(c: &Connection) -> Result<i64> {
    Ok(c.query_row("PRAGMA application_id", [], |r| r.get(0))?)
}

pub(super) fn matrix_key(c: &Connection, identity: &str) -> Result<MatrixKey> {
    Ok((
        c.path().unwrap_or("").to_string(),
        db_application_id(c)?,
        identity.to_string(),
    ))
}

pub(super) type MatrixKey = (String, i64, String);
pub(super) static MATRICES: ConnScopedCache<EmbeddingFingerprint, Arc<Matrix>> =
    ConnScopedCache::new(MAX_MATRICES, "vector cache poisoned");
pub(super) static RABITQ_INDICES: ConnScopedCache<
    (EmbeddingFingerprint, Option<CorpusState>),
    Arc<super::rabitq::RabitqIndex>,
> = ConnScopedCache::new(MAX_MATRICES, "rabitq cache poisoned");

/// The vectors of `identity`, from the cache when its connection state or embedding fingerprint still matches.
/// Every rebuild that adds, replaces or removes a vector changes one of the two; damaged vectors are refused while loading, never ranked.
pub(super) fn matrix(c: &Connection, identity: &str) -> Result<Arc<Matrix>> {
    Ok(matrix_with_fp(c, identity)?.0)
}

pub(super) fn matrix_with_fp(
    c: &Connection,
    identity: &str,
) -> Result<(Arc<Matrix>, EmbeddingFingerprint)> {
    MATRICES.get_or_build(
        c,
        matrix_key(c, identity)?,
        || embedding_fingerprint(c, identity),
        |fingerprint| load_matrix(c, identity, fingerprint),
    )
}

/// How many vectors `identity` holds, when the resident matrix is warm for this connection state (no SQL runs); `None` otherwise.
pub(super) fn warm_vector_count(c: &Connection, identity: &str) -> Result<Option<usize>> {
    MATRICES.peek_state(c, &matrix_key(c, identity)?, |fp| {
        usize::try_from(fp.total).unwrap_or(0)
    })
}

fn has_corpus_tables(c: &Connection) -> bool {
    c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='chunks') AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='sources') AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='records')",
    )
    .and_then(|mut s| s.query_row([], |r| r.get(0)))
    .unwrap_or(false)
}

/// Compact 1-bit RaBitQ index for `identity` (used only above `SCAN_LIMIT`), cached per connection state, fingerprint, and corpus state.
pub(super) fn rabitq_index(
    c: &Connection,
    identity: &str,
) -> Result<Arc<super::rabitq::RabitqIndex>> {
    Ok(RABITQ_INDICES
        .get_or_build(
            c,
            matrix_key(c, identity)?,
            || {
                let fp = embedding_fingerprint(c, identity)?;
                let cs = if has_corpus_tables(c) {
                    Some(corpus_state(c)?)
                } else {
                    None
                };
                Ok((fp, cs))
            },
            |_| Ok(Arc::new(super::rabitq::RabitqIndex::from_db(c, identity)?)),
        )?
        .0)
}

/// How many vectors `identity` holds when the RaBitQ index is warm for this connection state; `None` otherwise.
pub(super) fn warm_rabitq_count(c: &Connection, identity: &str) -> Result<Option<usize>> {
    RABITQ_INDICES.peek_state(c, &matrix_key(c, identity)?, |(fp, _)| {
        usize::try_from(fp.total).unwrap_or(0)
    })
}

/// Read every stored vector of `identity`, refusing damaged ones.
fn load_matrix(
    c: &Connection,
    identity: &str,
    fingerprint: &EmbeddingFingerprint,
) -> Result<Arc<Matrix>> {
    let cap = usize::try_from(fingerprint.total).unwrap_or(0);
    let mut m = Matrix {
        dim: 0,
        keys: Vec::with_capacity(cap),
        sigs: SigStore::with_capacity(cap),
        scale: Vec::with_capacity(cap),
        q: Vec::new(),
    };
    let mut s = c.prepare(
        "SELECT kind,id,signature,vector FROM embeddings WHERE model=?1 ORDER BY kind,id",
    )?;
    let mut rows = s.query([identity])?;
    while let Some(r) = rows.next()? {
        let kind = r.get_ref(0)?.as_str()?;
        let id: i64 = r.get(1)?;
        let sig = r.get_ref(2)?.as_str()?;
        let blob = r.get_ref(3)?.as_blob()?;
        let scale = check_blob(blob)?;
        if m.dim == 0 {
            m.dim = blob.len() - 4;
            m.q.reserve(cap.saturating_mul(m.dim));
        } else if blob.len() - 4 != m.dim {
            bail!("corrupt derived vector; rebuild embeddings");
        }
        m.keys.push((u8::from(kind == "record"), id));
        m.sigs.push(sig);
        m.scale.push(scale);
        let src = &blob[4..];
        // SAFETY: `u8` and `i8` have identical size (1 byte) and alignment (1), and every bit pattern is valid for both.
        let src_i8 = unsafe { std::slice::from_raw_parts(src.as_ptr().cast::<i8>(), src.len()) };
        m.q.extend_from_slice(src_i8);
    }
    Ok(Arc::new(m))
}

/// What the database says about the entries of one matrix, checked once per state of the corpus instead of once per candidate of
/// every search (#670): which chunks and records are live (source indexed, memory public, record present) and, per matrix row,
/// whether the stored vector still matches the text it was made from. A search then fuses on `(id, score)` alone and reads full
/// chunk rows only for the winners it returns.
pub(super) struct Verified {
    /// Aligned with `Matrix::keys`: the row is live and its signature matches the current text (either signature form).
    pub(super) current: Vec<bool>,
    /// Ids of every live chunk, with or without a vector.
    pub(super) chunks: HashSet<i64>,
    /// Ids of every record.
    pub(super) records: HashSet<i64>,
}
/// Everything `Verified` depends on besides the vectors: chunk count and last id, source count and revisions, record count and
/// revisions, private memories. Every change to a chunk, a source, a record or a memory's scope moves one of them (sources and
/// records bump `revision`, chunks are re-created with new ids), so the cached check is dropped exactly when it could be wrong.
pub(super) type CorpusState = (i64, i64, i64, i64, i64, i64, i64, i64, i64, i64);
pub(super) fn corpus_state(c: &Connection) -> Result<CorpusState> {
    let base: (i64, i64, i64, i64, i64, i64, i64) = c.query_row(
        &format!(
            "SELECT (SELECT count(*) FROM chunks),COALESCE((SELECT seq FROM sqlite_sequence WHERE name='chunks'),0),(SELECT count(*) FROM sources),(SELECT COALESCE(sum(revision),0) FROM sources),(SELECT count(*) FROM records),(SELECT COALESCE(sum(revision),0) FROM records),(SELECT count(*) FROM memories m WHERE NOT ({}))",
            crate::store::PUBLIC_MEMORY
        ),
        [],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        },
    )?;
    let (indexed_sources, indexed_source_sum): (i64, i64) = c.query_row(
        "SELECT count(*),COALESCE(sum(id),0) FROM sources WHERE status='indexed'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let dirty: i64 = if has_embedding_state_table(c) {
        c.query_row(
            "SELECT COALESCE(max(dirty),0) FROM embedding_state",
            [],
            |r| r.get(0),
        )?
    } else {
        0
    };
    Ok((
        base.0,
        base.1,
        base.2,
        base.3,
        base.4,
        base.5,
        base.6,
        indexed_sources,
        indexed_source_sum,
        dirty,
    ))
}
pub(super) static VERIFIED: ConnScopedCache<(EmbeddingFingerprint, CorpusState), Arc<Verified>> =
    ConnScopedCache::new(MAX_VERIFIED, "vector cache poisoned");

pub(super) fn verify(c: &Connection, m: &Matrix) -> Result<Verified> {
    let mut v = Verified {
        current: vec![false; m.keys.len()],
        chunks: HashSet::new(),
        records: HashSet::new(),
    };
    let public = crate::store::public_chunk_sql();
    let mut s = c.prepare(&format!("SELECT c.id,s.sha256,s.revision,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' AND {public}"))?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        v.chunks.insert(id);
        let Ok(i) = m.keys.binary_search(&(0, id)) else {
            continue; // no vector yet: lexical only
        };
        let text = chunk_text(r.get_ref(3)?.as_str()?, r.get_ref(4)?.as_str()?);
        // Both forms: a database not yet rebuilt since the signature change keeps its vectors in use.
        v.current[i] =
            chunk_signature_matches(&m.sigs[i], &text, r.get_ref(1)?.as_str()?, r.get(2)?);
    }
    let mut s = c.prepare("SELECT id,payload_sha256,revision FROM records")?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        v.records.insert(id);
        if let Ok(i) = m.keys.binary_search(&(1, id)) {
            v.current[i] = m.sigs[i] == *record_signature(r.get_ref(1)?.as_str()?, r.get(2)?);
        }
    }
    Ok(v)
}
pub(super) fn verified_from_clean_state(
    c: &Connection,
    identity: &str,
    m: &Matrix,
) -> Result<Option<Verified>> {
    if !has_embedding_state_table(c) {
        return Ok(None);
    }
    let fp = rebuild_fingerprint(c, identity)?;
    let helper = helper_hash()?;
    if !is_embedding_state_clean(c, identity, &helper, &fp) {
        return Ok(None);
    }
    if fp.live_chunks != fp.emb_chunks
        || fp.record_count != fp.emb_records
        || fp.max_chunk_id != fp.max_emb_chunk_id
        || fp.max_record_id != fp.max_emb_record_id
        || usize::try_from(fp.emb_chunks + fp.emb_records).ok() != Some(m.keys.len())
    {
        return Ok(None);
    }
    let personal = crate::store::personal_chunk_ids(c)?;
    let mut current = Vec::with_capacity(m.keys.len());
    let mut chunks = HashSet::with_capacity(
        usize::try_from(fp.emb_chunks)
            .unwrap_or(0)
            .saturating_sub(personal.len()),
    );
    let mut records = HashSet::with_capacity(usize::try_from(fp.emb_records).unwrap_or(0));
    let mut total_chunks = 0i64;
    let mut max_chunk_id = 0i64;
    let mut max_record_id = 0i64;
    for &(k, id) in &m.keys {
        if k == 0 {
            total_chunks += 1;
            max_chunk_id = max_chunk_id.max(id);
            let is_personal = personal.contains(&id);
            if !is_personal {
                chunks.insert(id);
            }
            current.push(!is_personal);
        } else {
            records.insert(id);
            max_record_id = max_record_id.max(id);
            current.push(true);
        }
    }
    if total_chunks != fp.emb_chunks
        || i64::try_from(records.len()).ok() != Some(fp.emb_records)
        || max_chunk_id != fp.max_emb_chunk_id
        || max_record_id != fp.max_emb_record_id
    {
        return Ok(None);
    }
    Ok(Some(Verified {
        current,
        chunks,
        records,
    }))
}

/// The check of `m` for the current state of `c`: cached while the connection state or vectors/corpus are unchanged.
pub(super) fn verified(c: &Connection, identity: &str, m: &Matrix) -> Result<Arc<Verified>> {
    verified_with_fp(c, identity, m, None)
}

pub(super) fn verified_with_fp(
    c: &Connection,
    identity: &str,
    m: &Matrix,
    fp: Option<EmbeddingFingerprint>,
) -> Result<Arc<Verified>> {
    let (v, _) = VERIFIED.get_or_build(
        c,
        matrix_key(c, identity)?,
        || {
            let emb_fp = match fp {
                Some(f) => f,
                None => embedding_fingerprint(c, identity)?,
            };
            Ok((emb_fp, corpus_state(c)?))
        },
        |_| {
            Ok(Arc::new(crate::metrics::timed!("search.verify", {
                match verified_from_clean_state(c, identity, m) {
                    Ok(Some(fast)) => Ok(fast),
                    _ => verify(c, m),
                }
            })?))
        },
    )?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
    use crate::semantic::embed_cache_tests::{
        deterministic_vec, make_fake_encoder, make_synthetic_model, seed_doc_chunks,
    };
    use crate::semantic::quant::quantize;
    use crate::semantic::rebuild::{
        CacheTarget, EMBEDDING_STATE_SCHEMA, rebuild_batches_with_encoder, rebuild_fingerprint,
    };
    use crate::semantic::resident_tests::{cache_db, corpus, go, ids};
    use crate::semantic::{DIM, MIGRATION, helper_hash, identity, signatures, unload};
    use rusqlite::{Connection, params};
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn the_vector_matrix_is_cached_and_follows_rebuilds() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let c = Connection::open(t.path().join("k.db")).unwrap();
        c.execute_batch(MIGRATION).unwrap();
        c.execute("INSERT INTO embedding_models VALUES('m','{}','h',384)", [])
            .unwrap();
        let unit: Vec<f64> = (0..DIM).map(|i| if i == 0 { 1.0 } else { 0.0 }).collect();
        let add = |id: i64| {
            c.execute(
                "INSERT INTO embeddings VALUES('m','chunk',?1,'sig',?2)",
                params![id, quantize(&unit)],
            )
            .unwrap();
        };
        add(1);
        let first = matrix(&c, "m").unwrap();
        assert!(
            Arc::ptr_eq(&first, &matrix(&c, "m").unwrap()),
            "same fingerprint, same matrix"
        );
        assert_eq!(first.keys, vec![(0, 1)]);
        add(2);
        let second = matrix(&c, "m").unwrap();
        assert!(
            !Arc::ptr_eq(&first, &second),
            "a new vector must invalidate the cache"
        );
        assert_eq!(second.keys.len(), 2);
        c.execute("UPDATE embeddings SET vector=zeroblob(388) WHERE id=2", [])
            .unwrap();
        c.execute("DELETE FROM embeddings WHERE id=1", []).unwrap();
        assert!(
            matrix(&c, "m").is_err(),
            "a damaged vector is refused while loading"
        );
    }

    #[test]
    fn a_scan_search_checks_signatures_once_per_corpus_state_not_per_search() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let (c, model) = corpus(t.path(), 12);
        let before = signatures();
        let first = go(&c, &model).unwrap();
        assert_eq!(first["strategy"], "full_dense_scan");
        assert_eq!(first["with_vectors"], 12, "{first}");
        assert_eq!(ids(&first).len(), 12);
        assert_eq!(
            ids(&first)[0],
            1,
            "the chunk closest to the query ranks first"
        );
        let after_first = signatures();
        assert_eq!(
            after_first - before,
            12,
            "one signature per chunk to verify the vectors"
        );
        for _ in 0..5 {
            assert_eq!(ids(&go(&c, &model).unwrap()), ids(&first));
        }
        assert_eq!(
            signatures(),
            after_first,
            "later searches of the same corpus state hash nothing"
        );

        // A source retired (its revision moves): the chunk leaves the results and the check runs again.
        c.execute(
            "UPDATE sources SET status='deleted',revision=revision+1 WHERE id=1",
            [],
        )
        .unwrap();
        let second = go(&c, &model).unwrap();
        assert!(!ids(&second).contains(&1), "{second}");
        assert_eq!(ids(&second).len(), 11);
        assert!(signatures() > after_first);

        // A chunk whose text changed since its vector was made stays a keyword result but loses its dense score.
        c.execute("UPDATE chunks SET heading='changed' WHERE id=2", [])
            .unwrap();
        c.execute("UPDATE sources SET revision=revision+1 WHERE id=2", [])
            .unwrap();
        let third = go(&c, &model).unwrap();
        assert_eq!(third["with_vectors"], 10, "{third}");
        let hit = |id: i64| {
            third["results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["id"] == id)
                .unwrap()
                .clone()
        };
        assert!(hit(2)["dense_cosine"].is_null(), "stale vector not scored");
        assert!(hit(3)["dense_cosine"].is_number());
    }

    #[test]
    fn resident_matrices_are_capped_and_evict_the_least_recently_used() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let c = cache_db(t.path());
        let held = || -> HashSet<String> { MATRICES.keys().into_iter().map(|k| k.2).collect() };
        for i in 0..MAX_MATRICES {
            matrix(&c, &format!("m{i}")).unwrap();
        }
        assert_eq!(held().len(), MAX_MATRICES);
        matrix(&c, "m0").unwrap(); // m0 is now the most recently used, m1 the least
        matrix(&c, "extra").unwrap();
        let after = held();
        assert_eq!(after.len(), MAX_MATRICES, "{after:?}");
        assert!(after.contains("m0") && after.contains("extra"));
        assert!(!after.contains("m1"), "the least recently used goes first");
        for i in 0..3 * MAX_MATRICES {
            matrix(&c, &format!("more{i}")).unwrap();
        }
        assert_eq!(held().len(), MAX_MATRICES);
    }

    #[test]
    fn verified_from_clean_state_matches_full_verify_and_fails_closed() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let (id, _) = identity(&model).unwrap();
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));

        let mut c = seed_doc_chunks(
            &t.path().join("clean_verify.db"),
            &[
                ("H0", "First chunk body text."),
                ("H1", "Second chunk body text."),
            ],
        );
        let mut rebuild = |c: &mut Connection| {
            rebuild_batches_with_encoder(
                c,
                std::slice::from_ref(&model),
                CacheTarget::Explicit(&cache),
                &mut |_, _| true,
                usize::MAX,
                &mut fake,
            )
            .unwrap();
        };
        rebuild(&mut c);

        let m = matrix(&c, &id).unwrap();
        let fast = verified_from_clean_state(&c, &id, &m)
            .unwrap()
            .expect("clean corpus must use fast verify");
        let full = verify(&c, &m).unwrap();
        assert_eq!(fast.current, full.current);
        assert_eq!(fast.chunks, full.chunks);
        assert_eq!(fast.records, full.records);

        // 1. Modifying a chunk invalidates fast verify.
        c.execute("UPDATE chunks SET text='mutated' WHERE id=1", [])
            .unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
        rebuild(&mut c);
        let m = matrix(&c, &id).unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

        // 2. Modifying source revision invalidates fast verify.
        c.execute("UPDATE sources SET revision=revision+1", [])
            .unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
        rebuild(&mut c);
        let m = matrix(&c, &id).unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

        // 3. Inserting a record invalidates fast verify.
        c.execute(
            "INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES('fp1','{}','sha','validated',1)",
            [],
        )
        .unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
        rebuild(&mut c);
        let m = matrix(&c, &id).unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

        // 4. Dirtying embedding_state invalidates fast verify.
        c.execute("UPDATE embedding_state SET dirty=1 WHERE model=?1", [&id])
            .unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
        rebuild(&mut c);
        let m = matrix(&c, &id).unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_some());

        // 5. Adding a personal memory invalidates fast verify.
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','memory:99','s99',1,'indexed','memory')",
            [],
        )
        .unwrap();
        let src_id = c.last_insert_rowid();
        c.execute(
            "INSERT INTO chunks(source_id,heading,page,line,text) VALUES(?1,'',NULL,1,'secret')",
            [src_id],
        )
        .unwrap();
        c.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(?1,'fact','personal','2026-01-01')",
            [src_id],
        )
        .unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());

        // 6. Legacy DB without embedding_state falls back to full verify.
        c.execute("DROP TABLE embedding_state", []).unwrap();
        assert!(verified_from_clean_state(&c, &id, &m).unwrap().is_none());
    }

    #[test]
    fn matrix_and_verified_invalidate_on_same_conn_other_conn_new_conn_and_in_memory() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("dv.db");
        let model = make_synthetic_model(t.path(), "m1", DIM);
        let (model_id, _) = identity(&model).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = make_fake_encoder(Arc::clone(&calls));
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();

        let mut c1 = seed_doc_chunks(&db_path, &[("H1", "First chunk text.")]);
        rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();
        unload();

        // Warm same-connection calls skip re-verifying chunk signatures.
        let m1 = matrix(&c1, &model_id).unwrap();
        let v1 = verified(&c1, &model_id, &m1).unwrap();
        let after_first = signatures();
        for _ in 0..4 {
            assert!(Arc::ptr_eq(&m1, &matrix(&c1, &model_id).unwrap()));
            assert!(Arc::ptr_eq(&v1, &verified(&c1, &model_id, &m1).unwrap()));
        }
        assert_eq!(signatures(), after_first);

        // Another connection writes while `c1` is open -> `c1` sees `data_version` change and invalidates.
        let mut c2 = crate::store::open(&db_path, true).unwrap();
        c2.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'docs','docs/p2.md','s2',1,'indexed','utf8-v3')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&c2, 2, "H2", None, 1, "Second chunk text.", "H2").unwrap();
        rebuild_batches_with_encoder(
            &mut c2,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        let m2 = matrix(&c1, &model_id).unwrap();
        assert!(!Arc::ptr_eq(&m1, &m2));
        assert_eq!(m2.keys.len(), 2);
        let v2 = verified(&c1, &model_id, &m2).unwrap();
        assert!(!Arc::ptr_eq(&v1, &v2));
        assert_eq!(v2.chunks.len(), 2);

        // Same-connection write (`total_changes()`) invalidates too, and a brand-new connection sees the change.
        c1.execute("UPDATE chunks SET text='Mutated text' WHERE id=1", [])
            .unwrap();
        let v3 = verified(&c1, &model_id, &m2).unwrap();
        assert!(!v3.current[0]);
        drop(c1);
        drop(c2);

        let c3 = crate::store::open(&db_path, false).unwrap();
        let m3 = matrix(&c3, &model_id).unwrap();
        let v3_ro = verified(&c3, &model_id, &m3).unwrap();
        assert!(!v3_ro.current[0]);
        assert!(v3_ro.current[1]);

        // Two separate in-memory DBs must never share cached matrices/verified state.
        let mem_a = Connection::open_in_memory().unwrap();
        mem_a.execute_batch(MIGRATION).unwrap();
        mem_a
            .execute("INSERT INTO embedding_models VALUES('m','{}','h',384)", [])
            .unwrap();
        mem_a
            .execute(
                "INSERT INTO embeddings VALUES('m','chunk',1,'s',?1)",
                [quantize(&deterministic_vec("m", "a", DIM))],
            )
            .unwrap();
        let mem_b = Connection::open_in_memory().unwrap();
        mem_b.execute_batch(MIGRATION).unwrap();
        assert_eq!(matrix(&mem_a, "m").unwrap().keys.len(), 1);
        assert_eq!(matrix(&mem_b, "m").unwrap().keys.len(), 0);
    }

    #[test]
    fn verified_cache_stays_bounded_by_lru() {
        let _cache_guard = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let dir = tempfile::tempdir().unwrap();
        let identity = "test-verified-lru";
        let mut conns = Vec::new();
        let mut keys = Vec::new();
        for i in 0..MAX_VERIFIED {
            let db_path = dir.path().join(format!("db_{i}.sqlite"));
            let c = crate::store::open(&db_path, true).unwrap();
            let m = matrix(&c, identity).unwrap();
            verified(&c, identity, &m).unwrap();
            keys.push(matrix_key(&c, identity).unwrap());
            conns.push((c, m));
        }
        assert!(
            VERIFIED.keys().contains(&keys[0]),
            "oldest key must still be present before re-touching"
        );
        // Re-touch the first DB on hit so it becomes most-recently-used.
        verified(&conns[0].0, identity, &conns[0].1).unwrap();
        // Trigger one more insertion to evict the least-recently-used entry (keys[1]).
        let extra_path = dir.path().join("db_extra.sqlite");
        let extra_c = crate::store::open(&extra_path, true).unwrap();
        let extra_m = matrix(&extra_c, identity).unwrap();
        verified(&extra_c, identity, &extra_m).unwrap();

        let guard = VERIFIED.keys();
        assert!(
            guard.len() <= MAX_VERIFIED,
            "VERIFIED len {} exceeded {MAX_VERIFIED}",
            guard.len()
        );
        assert!(guard.contains(&keys[0]), "re-touched key should remain");
        assert!(!guard.contains(&keys[1]), "LRU key should be evicted");
    }

    #[test]
    fn matrix_cache_reloads_on_rowid_reuse() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("rowid_reuse.sqlite");
        let c = crate::store::open(&db_path, true).unwrap();
        let identity = "test-rowid-reuse";
        c.execute(
            "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
            [identity],
        )
        .unwrap();
        let v1 = quantize(&[1.0, 0.0]);
        let v2 = quantize(&[0.0, 1.0]);
        let v3 = quantize(&[0.0, 1.0]);
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sig1',?2)",
            rusqlite::params![identity, v1],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',2,'sig2',?2)",
            rusqlite::params![identity, v2],
        )
        .unwrap();

        let m1 = matrix(&c, identity).unwrap();
        assert_eq!(m1.keys, vec![(0, 1), (0, 2)]);

        // Delete tail row (rowid=2) and insert chunk 3 (SQLite reuses rowid=2).
        c.execute(
            "DELETE FROM embeddings WHERE model=?1 AND kind='chunk' AND id=2",
            [identity],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',3,'sig3',?2)",
            rusqlite::params![identity, v3],
        )
        .unwrap();

        let m2 = matrix(&c, identity).unwrap();
        assert_eq!(
            m2.keys,
            vec![(0, 1), (0, 3)],
            "matrix() must reload when rowid is reused for a new chunk id"
        );
    }

    #[test]
    fn matrix_cache_invalidates_on_same_path_db_swap() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("swap.sqlite");
        let identity = "test-db-swap";
        let va = quantize(&[1.0, 0.0]);
        let vb = quantize(&[0.0, 1.0]);

        {
            let ca = crate::store::open(&db_path, true).unwrap();
            ca.execute_batch("PRAGMA application_id = 101;").unwrap();
            ca.execute(
                "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
                [identity],
            )
            .unwrap();
            ca.execute(
                "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sigA',?2)",
                rusqlite::params![identity, va],
            )
            .unwrap();
            let ma = matrix(&ca, identity).unwrap();
            assert_eq!(&ma.sigs[0], "sigA");
            verified(&ca, identity, &ma).unwrap();
        }

        // Overwrite the same path with a fresh DB having a different application_id
        // but identical (count, max_rowid, ids).
        let swap_tmp = t.path().join("swap_b.sqlite");
        {
            let cb = crate::store::open(&swap_tmp, true).unwrap();
            cb.execute_batch("PRAGMA application_id = 202;").unwrap();
            cb.execute(
                "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
                [identity],
            )
            .unwrap();
            cb.execute(
                "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sigB',?2)",
                rusqlite::params![identity, vb],
            )
            .unwrap();
        }
        std::fs::rename(&swap_tmp, &db_path).unwrap();

        let cb = crate::store::open(&db_path, true).unwrap();
        let mb = matrix(&cb, identity).unwrap();
        assert_eq!(
            &mb.sigs[0], "sigB",
            "matrix() must not serve DB A's cached vector after same-path DB swap"
        );
    }

    #[test]
    fn matrix_cache_invalidates_on_inplace_embedding_update() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("inplace_update.sqlite");
        let c = crate::store::open(&db_path, true).unwrap();
        let identity = "test-inplace-update";
        let v1 = quantize(&[1.0, 0.0]);
        let v2 = quantize(&[0.0, 1.0]);
        c.execute(
            "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
            [identity],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'sig_old',?2)",
            rusqlite::params![identity, v1],
        )
        .unwrap();

        let m1 = matrix(&c, identity).unwrap();
        assert_eq!(&m1.sigs[0], "sig_old");

        c.execute(
            "UPDATE embeddings SET signature='sig_new', vector=?2 WHERE model=?1 AND kind='chunk' AND id=1",
            rusqlite::params![identity, v2],
        )
        .unwrap();

        let m2 = matrix(&c, identity).unwrap();
        assert_eq!(
            &m2.sigs[0], "sig_new",
            "matrix() must reload after in-place UPDATE of signature/vector"
        );
    }

    #[test]
    fn verified_from_clean_state_rejects_stale_matrix_with_mismatched_max_chunk_id() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("clean_state_mismatch.sqlite");
        let c = crate::store::open(&db_path, true).unwrap();
        let identity = "test-clean-mismatch";
        c.execute_batch(EMBEDDING_STATE_SCHEMA).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,extractor,sha256,revision,status) VALUES ('r','a.md','md','s',1,'indexed')",
            [],
        )
        .unwrap();
        let sid: i64 = c.last_insert_rowid();
        c.execute(
            "INSERT INTO chunks(id,source_id,heading,text,line) VALUES (1,?1,'h','one',1),(3,?1,'h','three',2)",
            [sid],
        )
        .unwrap();
        c.execute(
            "INSERT INTO embedding_models(identity,manifest,helper_sha256,dimension) VALUES (?1,'{}','h',2)",
            [identity],
        )
        .unwrap();
        let v = quantize(&[1.0, 0.0]);
        c.execute(
            "INSERT INTO embeddings(model,kind,id,signature,vector) VALUES (?1,'chunk',1,'s1',?2),(?1,'chunk',3,'s3',?2)",
            rusqlite::params![identity, v],
        )
        .unwrap();
        let fp = rebuild_fingerprint(&c, identity).unwrap();
        let helper = helper_hash().unwrap();
        c.execute(
            "INSERT INTO embedding_state(model,helper_sha256,live_chunks,max_chunk_id,chunk_seq,source_count,source_rev,record_count,max_record_id,record_rev,emb_chunks,max_emb_chunk_id,emb_records,max_emb_record_id,dirty) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,0)",
            rusqlite::params![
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
        )
        .unwrap();

        // Stale matrix has 2 keys (1, 2) instead of (1, 3).
        let stale = Matrix {
            dim: 2,
            keys: vec![(0, 1), (0, 2)],
            sigs: SigStore::with_capacity(2),
            scale: vec![1.0, 1.0],
            q: vec![0, 0, 0, 0],
        };
        let res = verified_from_clean_state(&c, identity, &stale).unwrap();
        assert!(
            res.is_none(),
            "verified_from_clean_state must return Ok(None) when matrix max_chunk_id mismatches"
        );
    }

    #[test]
    fn verified_from_clean_state_supports_personal_memories_matching_verify() {
        use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
        use std::sync::atomic::AtomicUsize;

        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let model = crate::semantic::embed_cache_tests::make_synthetic_model(
            t.path(),
            "personal-fast-verify",
            4,
        );
        let (identity, _) = identity(&model).unwrap();
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = crate::semantic::embed_cache_tests::make_fake_encoder(Arc::clone(&calls));

        let mut c = crate::semantic::embed_cache_tests::seed_doc_chunks(
            &t.path().join("personal_verify.db"),
            &[
                ("Public", "public body text"),
                ("Personal", "personal body text"),
            ],
        );
        // Mark the second source/chunk as a personal memory.
        c.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(2,'fact','personal','2026-01-01')",
            [],
        )
        .unwrap();

        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        let m = matrix(&c, &identity).unwrap();
        let fast = verified_from_clean_state(&c, &identity, &m)
            .unwrap()
            .expect("verified_from_clean_state must return Some when personal memories exist");
        let full = verify(&c, &m).unwrap();
        assert_eq!(fast.current, full.current);
        assert_eq!(fast.chunks, full.chunks);
        assert_eq!(fast.records, full.records);
    }

    #[test]
    fn rabitq_index_invalidates_when_sources_status_toggles() {
        use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
        use std::sync::atomic::AtomicUsize;

        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let model = crate::semantic::embed_cache_tests::make_synthetic_model(
            t.path(),
            "rabitq-corpus-state",
            4,
        );
        let (identity, _) = identity(&model).unwrap();
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut fake = crate::semantic::embed_cache_tests::make_fake_encoder(Arc::clone(&calls));

        let db_path = t.path().join("rabitq_status.db");
        let mut c1 = crate::semantic::embed_cache_tests::seed_doc_chunks(
            &db_path,
            &[("First", "first body text"), ("Second", "second body text")],
        );
        rebuild_batches_with_encoder(
            &mut c1,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut fake,
        )
        .unwrap();

        assert_eq!(rabitq_index(&c1, &identity).unwrap().len(), 2);

        // Toggle source 1 to deleted on a second connection without changing embeddings.
        let c2 = crate::store::open(&db_path, true).unwrap();
        c2.execute("UPDATE sources SET status='deleted' WHERE id=1", [])
            .unwrap();
        assert_eq!(
            rabitq_index(&c2, &identity).unwrap().len(),
            1,
            "RABITQ_INDICES must invalidate when sources.status changes"
        );
    }
}
