//! Connection-scoped caches: resident vector matrices and the per-corpus-state check of their rows.
use super::*;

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
/// Make room for one new entry: drop the least recently used (smallest stamp) until fewer than `cap` remain.
pub(super) fn evict_lru<V>(map: &mut HashMap<MatrixKey, V>, cap: usize, stamp: impl Fn(&V) -> u64) {
    while map.len() >= cap {
        let Some(oldest) = map
            .iter()
            .min_by_key(|(_, v)| stamp(v))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.remove(&oldest);
    }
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

pub(super) struct MatrixEntry {
    pub(super) used: u64,
    pub(super) fingerprint: EmbeddingFingerprint,
    pub(super) conn_checks: Vec<ConnStateKey>,
    pub(super) matrix: Arc<Matrix>,
}
pub(super) type MatrixKey = (String, i64, String);
pub(super) static MATRICES: OnceLock<Mutex<HashMap<MatrixKey, MatrixEntry>>> = OnceLock::new();

/// The vectors of `identity`, from the cache when its connection state or embedding fingerprint still matches.
/// Every rebuild that adds, replaces or removes a vector changes one of the two; damaged vectors are refused while loading, never ranked.
pub(super) fn matrix(c: &Connection, identity: &str) -> Result<Arc<Matrix>> {
    Ok(matrix_with_fp(c, identity)?.0)
}

pub(super) fn matrix_with_fp(
    c: &Connection,
    identity: &str,
) -> Result<(Arc<Matrix>, EmbeddingFingerprint)> {
    let key = matrix_key(c, identity)?;
    let cache = MATRICES.get_or_init(|| Mutex::new(HashMap::new()));
    let conn_check = if key.0.is_empty() {
        None
    } else {
        let check = conn_state_key(c)?;
        if let Some(entry) = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?
            .get_mut(&key)
            && entry.conn_checks.contains(&check)
        {
            entry.used = next_tick();
            return Ok((entry.matrix.clone(), entry.fingerprint));
        }
        Some(check)
    };
    let fingerprint = embedding_fingerprint(c, identity)?;
    if let Some(check) = conn_check
        && let Some(entry) = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?
            .get_mut(&key)
        && entry.fingerprint == fingerprint
    {
        record_conn_check(&mut entry.conn_checks, check);
        entry.used = next_tick();
        return Ok((entry.matrix.clone(), entry.fingerprint));
    }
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
        m.q.extend(blob[4..].iter().map(|b| *b as i8));
    }
    let m = Arc::new(m);
    if !key.0.is_empty() {
        let check = conn_state_key(c)?;
        let mut cache = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?;
        if !cache.contains_key(&key) {
            evict_lru(&mut cache, MAX_MATRICES, |e| e.used);
        }
        cache.insert(
            key,
            MatrixEntry {
                used: next_tick(),
                fingerprint,
                conn_checks: vec![check],
                matrix: m.clone(),
            },
        );
    }
    Ok((m, fingerprint))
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
pub(super) type CorpusState = (i64, i64, i64, i64, i64, i64, i64, i64);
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
        base.0, base.1, base.2, base.3, base.4, base.5, base.6, dirty,
    ))
}
pub(super) struct VerifiedEntry {
    pub(super) state: (EmbeddingFingerprint, CorpusState),
    pub(super) conn_checks: Vec<ConnStateKey>,
    pub(super) verified: Arc<Verified>,
    pub(super) used: u64,
}
pub(super) static VERIFIED: OnceLock<Mutex<HashMap<MatrixKey, VerifiedEntry>>> = OnceLock::new();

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
        v.current[i] = m.sigs[i] == *chunk_signature(&text)
            || m.sigs[i] == *old_chunk_signature(r.get_ref(1)?.as_str()?, r.get(2)?, &text);
    }
    let mut s = c.prepare("SELECT id,payload_sha256,revision FROM records")?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        v.records.insert(id);
        if let Ok(i) = m.keys.binary_search(&(1, id)) {
            v.current[i] =
                m.sigs[i] == *format!("{}:{}", r.get_ref(1)?.as_str()?, r.get::<_, i64>(2)?);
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
    let key = matrix_key(c, identity)?;
    let cache = VERIFIED.get_or_init(Default::default);
    let conn_check = if key.0.is_empty() {
        None
    } else {
        let check = conn_state_key(c)?;
        if let Some(entry) = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?
            .get_mut(&key)
            && entry.conn_checks.contains(&check)
        {
            entry.used = next_tick();
            return Ok(entry.verified.clone());
        }
        Some(check)
    };
    let emb_fp = match fp {
        Some(f) => f,
        None => embedding_fingerprint(c, identity)?,
    };
    let state = (emb_fp, corpus_state(c)?);
    if let Some(check) = conn_check
        && let Some(entry) = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?
            .get_mut(&key)
        && entry.state == state
    {
        entry.used = next_tick();
        record_conn_check(&mut entry.conn_checks, check);
        return Ok(entry.verified.clone());
    }
    let v = Arc::new(crate::metrics::timed!("search.verify", {
        match verified_from_clean_state(c, identity, m) {
            Ok(Some(fast)) => Ok(fast),
            _ => verify(c, m),
        }
    })?);
    if !key.0.is_empty() {
        let check = conn_state_key(c)?;
        let mut map = cache
            .lock()
            .map_err(|_| anyhow::anyhow!("vector cache poisoned"))?;
        if !map.contains_key(&key) {
            evict_lru(&mut map, MAX_VERIFIED, |e| e.used);
        }
        map.insert(
            key,
            VerifiedEntry {
                state,
                conn_checks: vec![check],
                verified: v.clone(),
                used: next_tick(),
            },
        );
    }
    Ok(v)
}
