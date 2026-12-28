//! Connection-scoped caches: resident vector matrices and the per-corpus-state check of their rows.
use super::quant::check_blob;
use super::rebuild::{
    has_embedding_state_table, is_embedding_state_clean, read_embedding_state, rebuild_fingerprint,
};
use super::{chunk_signature_matches, chunk_text, helper_hash, record_signature_matches};
use anyhow::{Result, bail};
use rusqlite::{Connection, TransactionState};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(test)]
mod tests;

/// Conservative estimate of heap memory retained by a dense [`Matrix`].
pub(in crate::semantic) fn estimate_matrix_bytes(matrix: &Matrix) -> usize {
    std::mem::size_of::<Matrix>()
        .saturating_add(
            matrix
                .keys
                .capacity()
                .saturating_mul(std::mem::size_of::<(u8, i64)>()),
        )
        .saturating_add(matrix.sigs.text.capacity())
        .saturating_add(
            matrix
                .sigs
                .ends
                .capacity()
                .saturating_mul(std::mem::size_of::<usize>()),
        )
        .saturating_add(
            matrix
                .scale
                .capacity()
                .saturating_mul(std::mem::size_of::<f32>()),
        )
        .saturating_add(
            matrix
                .q
                .capacity()
                .saturating_mul(std::mem::size_of::<i8>()),
        )
}

/// Conservative estimate of heap memory retained by a [`Verified`] row-check set.
pub(in crate::semantic) fn estimate_verified_bytes(verified: &Verified) -> usize {
    std::mem::size_of::<Verified>()
        .saturating_add(
            verified
                .current
                .capacity()
                .saturating_mul(std::mem::size_of::<bool>()),
        )
        .saturating_add(
            verified
                .chunks
                .capacity()
                .saturating_mul(std::mem::size_of::<i64>().saturating_add(1)),
        )
        .saturating_add(
            verified
                .records
                .capacity()
                .saturating_mul(std::mem::size_of::<i64>().saturating_add(1)),
        )
}

/// Every stored vector of one model, decoded once per process: a long-lived session (the MCP front-end, the daemon) pays the load on the
/// first hybrid query and then scores 50,000 entries in a few milliseconds instead of re-reading them from SQLite on every query.
pub(super) struct Matrix {
    pub(super) dim: usize,
    pub(super) keys: Vec<(u8, i64)>,
    pub(super) sigs: SigStore,
    pub(super) scale: Vec<f32>,
    pub(super) q: Vec<i8>,
}
impl Matrix {
    /// Whether `keys` is strictly ascending, as every matrix loaded from SQLite is, so lookups in key order can walk a
    /// cursor. Checked on the first call only: a matrix is not changed once it is scanned.
    pub(super) fn keys_sorted(&self) -> bool {
        *self
            .sigs
            .keys_sorted
            .get_or_init(|| self.keys.windows(2).all(|w| w[0] < w[1]))
    }
}
/// Row signatures of a [`Matrix`] in one string buffer plus end offsets: one allocation instead of one `Arc<str>` per row.
/// Signatures are arbitrary strings (hex digests, `sha:revision`), so this stores them verbatim; `store[i]` is row `i`'s text.
#[derive(Default)]
pub(super) struct SigStore {
    pub(super) text: String,
    pub(super) ends: Vec<usize>,
    /// Memo of [`Matrix::keys_sorted`], kept with the rows it describes.
    keys_sorted: OnceLock<bool>,
}
impl SigStore {
    pub(super) fn with_capacity(rows: usize) -> Self {
        SigStore {
            text: String::new(),
            ends: Vec::with_capacity(rows),
            keys_sorted: OnceLock::new(),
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
/// Default total byte budget shared by resident vector matrices, 1-bit RaBitQ indexes, and verified row sets (256 MiB).
/// Override with `FOOTNOTE_CACHE_MAX_BYTES`. Entries larger than the budget are still served from SQLite without caching.
pub(super) const DEFAULT_CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;
/// Remembered clean `(database, model)` pairs: a few bytes each, bounded so the map cannot grow with every database ever opened.
pub(super) const MAX_CLEAN_ENTRIES: usize = 64;
#[cfg(test)]
static CACHE_MAX_BYTES_OVERRIDE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static CACHE_MAX_BYTES_OVERRIDE_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Configured total byte budget shared across `MATRICES`, `RABITQ_INDICES`, and `VERIFIED`.
/// Reads `FOOTNOTE_CACHE_MAX_BYTES` if set to a valid integer (0 disables caching and falls back to SQLite).
pub(super) fn cache_max_bytes() -> usize {
    #[cfg(test)]
    if CACHE_MAX_BYTES_OVERRIDE_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        return CACHE_MAX_BYTES_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
    }
    std::env::var("FOOTNOTE_CACHE_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_CACHE_MAX_BYTES)
}

#[cfg(test)]
pub(super) struct CacheBudgetGuard;

#[cfg(test)]
impl CacheBudgetGuard {
    pub(super) fn set(max_bytes: usize) -> Self {
        CACHE_MAX_BYTES_OVERRIDE.store(max_bytes, std::sync::atomic::Ordering::Relaxed);
        CACHE_MAX_BYTES_OVERRIDE_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
        Self
    }
}

#[cfg(test)]
impl Drop for CacheBudgetGuard {
    fn drop(&mut self) {
        CACHE_MAX_BYTES_OVERRIDE_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Which byte-budgeted pool an insertion targets.
#[derive(Clone, Copy)]
pub(super) enum BudgetPool {
    Matrices,
    Rabitq,
    Verified,
}

fn estimate_key_bytes(key: &MatrixKey) -> usize {
    std::mem::size_of::<MatrixKey>()
        .saturating_add(key.0.capacity())
        .saturating_add(key.2.capacity())
}
pub(super) static CACHE_TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// A monotonic use stamp for least-recently-used eviction.
pub(super) fn next_tick() -> u64 {
    CACHE_TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
pub(super) static NEXT_CONN_TOKEN: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(1);

/// Whether `c` has a write under way on its main database (or its state cannot be read). What it reads then may be rolled
/// back, and a rollback moves none of [`ConnStateKey`]'s counters back, so nothing read in that state may be cached.
fn write_under_way(c: &Connection) -> bool {
    !matches!(
        c.transaction_state(Some(rusqlite::MAIN_DB)),
        Ok(TransactionState::None | TransactionState::Read)
    )
}

/// Per-connection token (`PRAGMA analysis_limit`), `PRAGMA data_version`, and `total_changes()` so
/// unchanged connections skip aggregate table scans while multi-connection and same-connection writes invalidate cleanly (#208).
/// Refused while a write is under way, so no caller can remember an uncommitted state (#1036).
pub(super) fn conn_state_key(c: &Connection) -> Result<ConnStateKey> {
    if write_under_way(c) {
        bail!("write under way: connection state is not cacheable");
    }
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
/// for the database state `S` it was built from. Shared by the resident matrices, their row checks, RaBitQ indexes (all sharing a
/// single byte budget), and the clean-state fast path of `needs_rebuild` (count-capped at `MAX_CLEAN_ENTRIES`).
pub(super) struct ConnScopedCache<S, V> {
    inner: OnceLock<Mutex<ScopedInner<S, V>>>,
    cap: usize,
    poisoned: &'static str,
}
struct ScopedInner<S, V> {
    map: HashMap<MatrixKey, ConnScoped<S, V>>,
    used_bytes: usize,
}
impl<S, V> Default for ScopedInner<S, V> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            used_bytes: 0,
        }
    }
}
#[derive(Default)]
struct ConnScoped<S, V> {
    used: u64,
    bytes: usize,
    conn_checks: Vec<ConnStateKey>,
    state: S,
    value: V,
}
impl<S, V> ScopedInner<S, V> {
    fn remove_entry(&mut self, key: &MatrixKey) -> bool {
        if let Some(removed) = self.map.remove(key) {
            self.used_bytes = self.used_bytes.saturating_sub(removed.bytes);
            true
        } else {
            false
        }
    }
    fn oldest(&self) -> Option<(u64, MatrixKey)> {
        self.map
            .iter()
            .min_by_key(|(_, e)| e.used)
            .map(|(k, e)| (e.used, k.clone()))
    }
    fn insert_entry(&mut self, key: MatrixKey, entry: ConnScoped<S, V>) {
        let bytes = entry.bytes;
        if let Some(prev) = self.map.insert(key, entry) {
            self.used_bytes = self.used_bytes.saturating_sub(prev.bytes);
        }
        self.used_bytes = self.used_bytes.saturating_add(bytes);
    }
}
type ScopedGuard<'a, S, V> = std::sync::MutexGuard<'a, ScopedInner<S, V>>;
impl<S, V> ConnScopedCache<S, V> {
    pub(super) const fn new(cap: usize, poisoned: &'static str) -> Self {
        ConnScopedCache {
            inner: OnceLock::new(),
            cap,
            poisoned,
        }
    }
    fn lock(&self) -> Result<ScopedGuard<'_, S, V>> {
        self.inner
            .get_or_init(Default::default)
            .lock()
            .map_err(|_| anyhow::anyhow!(self.poisoned))
    }
    /// Make room for one new entry in a count-capped cache: drop the least recently used (smallest stamp) until fewer than `cap` remain.
    fn evict_lru(&self, inner: &mut ScopedInner<S, V>) {
        while inner.map.len() >= self.cap {
            let Some((_, oldest)) = inner.oldest() else {
                break;
            };
            inner.remove_entry(&oldest);
        }
    }
    /// The value for `key` on `c`: cached while `c`'s connection state was seen before, or while `state()` still equals the state
    /// it was built from (this connection state is then remembered too); otherwise `build` it and cache it under the shared byte
    /// budget across `MATRICES`, `RABITQ_INDICES`, and `VERIFIED`. A database without a path (in memory) is never cached; while `c`
    /// has a write under way the cache is neither read nor written.
    pub(super) fn get_or_build_budgeted(
        &self,
        c: &Connection,
        key: MatrixKey,
        pool: BudgetPool,
        state: impl FnOnce() -> Result<S>,
        build: impl FnOnce(&S) -> Result<V>,
        estimate: impl FnOnce(&V) -> usize,
    ) -> Result<(V, S)>
    where
        S: Clone + PartialEq + 'static,
        V: Clone + 'static,
    {
        let conn_check = if key.0.is_empty() || write_under_way(c) {
            None
        } else {
            let check = conn_state_key(c)?;
            if let Some(entry) = self.lock()?.map.get_mut(&key)
                && entry.conn_checks.contains(&check)
            {
                entry.used = next_tick();
                return Ok((entry.value.clone(), entry.state.clone()));
            }
            Some(check)
        };
        let state = state()?;
        if let Some(check) = conn_check
            && let Some(entry) = self.lock()?.map.get_mut(&key)
            && entry.state == state
        {
            entry.state = state; // equal, but it may carry a newer shortcut (`VerifiedState::clean`)
            record_conn_check(&mut entry.conn_checks, check);
            entry.used = next_tick();
            return Ok((entry.value.clone(), entry.state.clone()));
        }
        let value = build(&state)?;
        if let Some(pre_check) = conn_check
            && conn_state_key(c)? == pre_check
        {
            let entry_bytes = estimate_key_bytes(&key).saturating_add(estimate(&value));
            insert_in_budget(
                pool,
                key,
                pre_check,
                state.clone(),
                value.clone(),
                entry_bytes,
            )?;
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
        if key.0.is_empty() || write_under_way(c) {
            return Ok(None);
        }
        let check = conn_state_key(c)?;
        Ok(self.lock()?.map.get_mut(key).and_then(|e| {
            e.conn_checks.contains(&check).then(|| {
                e.used = next_tick();
                read(&e.state)
            })
        }))
    }
    /// What `read` finds in the state `key` was built from, whatever connection asks.
    fn read_state<R>(
        &self,
        key: &MatrixKey,
        read: impl FnOnce(&S) -> Option<R>,
    ) -> Result<Option<R>> {
        Ok(self.lock()?.map.get(key).and_then(|e| read(&e.state)))
    }
    /// Whether `check` is a connection state recorded for `key`; a present entry counts as used either way.
    pub(super) fn knows(&self, key: &MatrixKey, check: &ConnStateKey) -> Result<bool> {
        Ok(self.lock()?.map.get_mut(key).is_some_and(|e| {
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
        let mut inner = self.lock()?;
        if !inner.map.contains_key(&key) {
            self.evict_lru(&mut inner);
        }
        let entry = inner.map.entry(key).or_default();
        entry.used = next_tick();
        record_conn_check(&mut entry.conn_checks, check);
        Ok(())
    }
    /// Keep only the entries whose key passes `keep`; nothing to do when the cache was never used or is poisoned.
    pub(super) fn retain(&self, mut keep: impl FnMut(&MatrixKey) -> bool) {
        if let Some(inner) = self.inner.get()
            && let Ok(mut inner) = inner.lock()
        {
            let mut freed = 0usize;
            inner.map.retain(|k, e| {
                let retained = keep(k);
                if !retained {
                    freed = freed.saturating_add(e.bytes);
                }
                retained
            });
            inner.used_bytes = inner.used_bytes.saturating_sub(freed);
        }
    }
    /// Drop every entry.
    pub(super) fn clear(&self) {
        self.retain(|_| false);
    }
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.inner.get().map_or(0, |m| m.lock().unwrap().map.len())
    }
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[cfg(test)]
    pub(super) fn used_bytes(&self) -> usize {
        self.inner.get().map_or(0, |m| m.lock().unwrap().used_bytes)
    }
    #[cfg(test)]
    pub(super) fn keys(&self) -> Vec<MatrixKey> {
        self.inner.get().map_or_else(Vec::new, |m| {
            m.lock().unwrap().map.keys().cloned().collect()
        })
    }
}

/// Evict the globally least-recently-used entries across `MATRICES`, `RABITQ_INDICES`, and `VERIFIED`
/// until `incoming_bytes` fits within [`cache_max_bytes`], then insert into `pool`.
///
/// Locks are always acquired in the fixed order `MATRICES -> RABITQ_INDICES -> VERIFIED` to prevent deadlock.
/// Entries larger than the budget are never inserted (any stale entry for the same key is removed instead).
fn insert_in_budget<S: 'static, V: 'static>(
    pool: BudgetPool,
    key: MatrixKey,
    check: ConnStateKey,
    state: S,
    value: V,
    incoming_bytes: usize,
) -> Result<()> {
    let max_bytes = cache_max_bytes();
    let mut matrices = MATRICES.lock()?;
    let mut rabitq = RABITQ_INDICES.lock()?;
    let mut verified = VERIFIED.lock()?;

    // Remove any existing entry for this key so its bytes are freed before checking fit.
    match pool {
        BudgetPool::Matrices => {
            matrices.remove_entry(&key);
        }
        BudgetPool::Rabitq => {
            rabitq.remove_entry(&key);
        }
        BudgetPool::Verified => {
            verified.remove_entry(&key);
        }
    }

    // Oversized entries stay servable directly from SQLite and never wedge the cache.
    if incoming_bytes > max_bytes {
        return Ok(());
    }

    loop {
        let total = matrices
            .used_bytes
            .saturating_add(rabitq.used_bytes)
            .saturating_add(verified.used_bytes);
        if total.saturating_add(incoming_bytes) <= max_bytes {
            break;
        }
        let m_old = matrices.oldest().map(|(t, k)| (t, BudgetPool::Matrices, k));
        let r_old = rabitq.oldest().map(|(t, k)| (t, BudgetPool::Rabitq, k));
        let v_old = verified.oldest().map(|(t, k)| (t, BudgetPool::Verified, k));
        let Some((_, victim_pool, victim_key)) = [m_old, r_old, v_old]
            .into_iter()
            .flatten()
            .min_by_key(|(t, _, _)| *t)
        else {
            break;
        };
        match victim_pool {
            BudgetPool::Matrices => {
                matrices.remove_entry(&victim_key);
            }
            BudgetPool::Rabitq => {
                rabitq.remove_entry(&victim_key);
            }
            BudgetPool::Verified => {
                verified.remove_entry(&victim_key);
            }
        }
    }

    // Insert via a type-erased closure on the already-locked target guard by using `Any` downcasting.
    let entry_any: Box<dyn std::any::Any> = Box::new(ConnScoped {
        used: next_tick(),
        bytes: incoming_bytes,
        conn_checks: vec![check],
        state,
        value,
    });
    match pool {
        BudgetPool::Matrices => {
            let entry = *entry_any
                .downcast::<ConnScoped<EmbeddingFingerprint, Arc<Matrix>>>()
                .map_err(|_| anyhow::anyhow!("cache pool type mismatch"))?;
            matrices.insert_entry(key, entry);
        }
        BudgetPool::Rabitq => {
            let entry = *entry_any
                .downcast::<ConnScoped<
                    (EmbeddingFingerprint, Option<CorpusState>),
                    Arc<super::rabitq::RabitqIndex>,
                >>()
                .map_err(|_| anyhow::anyhow!("cache pool type mismatch"))?;
            rabitq.insert_entry(key, entry);
        }
        BudgetPool::Verified => {
            let entry = *entry_any
                .downcast::<ConnScoped<VerifiedState, Arc<Verified>>>()
                .map_err(|_| anyhow::anyhow!("cache pool type mismatch"))?;
            verified.insert_entry(key, entry);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn total_budget_bytes() -> usize {
    MATRICES
        .used_bytes()
        .saturating_add(RABITQ_INDICES.used_bytes())
        .saturating_add(VERIFIED.used_bytes())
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
    crate::store::table_exists(c, "embedding_generation").unwrap_or(false)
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
        "SELECT count(*),COALESCE(max(rowid),0),COALESCE(sum(CASE WHEN kind='chunk' THEN 1 ELSE 0 END),0),COALESCE(max(CASE WHEN kind='chunk' THEN id END),0),COALESCE(sum(CASE WHEN kind='chunk' THEN id END),0),COALESCE(sum(CASE WHEN kind='record' THEN 1 ELSE 0 END),0),COALESCE(max(CASE WHEN kind='record' THEN id END),0),COALESCE(sum(CASE WHEN kind='record' THEN id END),0) FROM embeddings WHERE model=?1",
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
    ConnScopedCache::new(usize::MAX, "vector cache poisoned");
pub(super) static RABITQ_INDICES: ConnScopedCache<
    (EmbeddingFingerprint, Option<CorpusState>),
    Arc<super::rabitq::RabitqIndex>,
> = ConnScopedCache::new(usize::MAX, "rabitq cache poisoned");

/// The vectors of `identity`, from the cache when its connection state or embedding fingerprint still matches.
/// Every rebuild that adds, replaces or removes a vector changes one of the two; damaged vectors are refused while loading, never ranked.
pub(super) fn matrix(c: &Connection, identity: &str) -> Result<Arc<Matrix>> {
    Ok(matrix_with_fp(c, identity)?.0)
}

pub(super) fn matrix_with_fp(
    c: &Connection,
    identity: &str,
) -> Result<(Arc<Matrix>, EmbeddingFingerprint)> {
    MATRICES.get_or_build_budgeted(
        c,
        matrix_key(c, identity)?,
        BudgetPool::Matrices,
        || embedding_fingerprint(c, identity),
        |fingerprint| load_matrix(c, identity, fingerprint),
        |m| estimate_matrix_bytes(m),
    )
}

/// How many vectors `identity` holds, when the resident matrix is warm for this connection state (no SQL runs); `None` otherwise.
pub(super) fn warm_vector_count(c: &Connection, identity: &str) -> Result<Option<usize>> {
    MATRICES.peek_state(c, &matrix_key(c, identity)?, |fp| {
        usize::try_from(fp.total).unwrap_or(0)
    })
}

fn has_corpus_tables(c: &Connection) -> bool {
    crate::store::table_exists(c, "chunks").unwrap_or(false)
        && crate::store::table_exists(c, "sources").unwrap_or(false)
        && crate::store::table_exists(c, "records").unwrap_or(false)
}

/// Compact 1-bit RaBitQ index for `identity` (used only above `SCAN_LIMIT`), cached per connection state, fingerprint, and corpus state.
pub(super) fn rabitq_index(
    c: &Connection,
    identity: &str,
) -> Result<Arc<super::rabitq::RabitqIndex>> {
    Ok(RABITQ_INDICES
        .get_or_build_budgeted(
            c,
            matrix_key(c, identity)?,
            BudgetPool::Rabitq,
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
            |idx| idx.estimate_bytes(),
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
/// revisions, private memory source IDs (deterministic hash), indexed sources, and dirty flag. Every change to a chunk, a source,
/// a record or a memory's scope moves one of them (sources and records bump `revision`, chunks are re-created with new ids), so
/// the cached check is dropped exactly when it could be wrong.
pub(super) type CorpusState = (i64, i64, i64, i64, i64, i64, i64, i64, i64, i64);
#[cfg(test)]
thread_local! {
    /// Full corpus-state reads by this thread, so a test can show a fresh connection to a clean database runs none.
    static CORPUS_STATE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
pub(super) fn corpus_state(c: &Connection) -> Result<CorpusState> {
    #[cfg(test)]
    CORPUS_STATE_READS.with(|n| n.set(n.get() + 1));
    let base: (i64, i64, i64, i64, i64, i64) = c.query_row(
        "SELECT (SELECT count(*) FROM chunks),COALESCE((SELECT seq FROM sqlite_sequence WHERE name='chunks'),0),(SELECT count(*) FROM sources),(SELECT COALESCE(sum(revision),0) FROM sources),(SELECT count(*) FROM records),(SELECT COALESCE(sum(revision),0) FROM records)",
        [],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )?;
    let mut private_hash = 0xcbf2_9ce4_8422_2325u64;
    let mut stmt = c.prepare_cached(&format!(
        "SELECT DISTINCT m.source_id FROM memories m WHERE NOT ({}) ORDER BY m.source_id",
        crate::store::PUBLIC_MEMORY
    ))?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let source_id: i64 = r.get(0)?;
        for byte in source_id.to_le_bytes() {
            private_hash ^= u64::from(byte);
            private_hash = private_hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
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
        private_hash as i64,
        indexed_sources,
        indexed_source_sum,
        dirty,
    ))
}
/// The triggers that make [`CleanGeneration`] move with everything a [`Verified`] depends on: their name, what fires them, and
/// the update they must hold. The `trg_cand_gen_*` ones belong to `footnote-memory` (`CANDIDATE_GEN_BASE`), the others to
/// `EMBEDDING_STATE_SCHEMA`. If a definition changes there, this list stops matching and only the shortcut is lost.
const CLEAN_TRIGGERS: [(&str, &str, &str); 19] = {
    const GEN: &str = "gen=gen+1";
    const DIRTY: &str = "UPDATE embedding_state SET dirty=dirty+1";
    [
        ("trg_cand_gen_mem_ins", "INSERT ON memories", GEN),
        (
            "trg_cand_gen_mem_upd",
            "UPDATE OF scope,observed_at,kind,source_id ON memories",
            GEN,
        ),
        ("trg_cand_gen_mem_del", "DELETE ON memories", GEN),
        ("trg_cand_gen_src_ins", "INSERT ON sources", GEN),
        ("trg_cand_gen_src_upd", "UPDATE OF status ON sources", GEN),
        ("trg_cand_gen_src_del", "DELETE ON sources", GEN),
        ("trg_cand_gen_chk_ins", "INSERT ON chunks", GEN),
        ("trg_cand_gen_chk_upd", "UPDATE OF source_id ON chunks", GEN),
        ("trg_cand_gen_chk_del", "DELETE ON chunks", GEN),
        ("embedding_generation_i", "INSERT ON embeddings", GEN),
        (
            "embedding_generation_u",
            "UPDATE OF signature,vector ON embeddings",
            GEN,
        ),
        ("embedding_generation_d", "DELETE ON embeddings", GEN),
        (
            "embedding_state_dirty_chunks_u",
            "UPDATE OF heading,text,source_id ON chunks",
            DIRTY,
        ),
        ("embedding_state_dirty_chunks_d", "DELETE ON chunks", DIRTY),
        (
            "embedding_state_dirty_sources_u",
            "UPDATE OF status,sha256,revision ON sources",
            DIRTY,
        ),
        (
            "embedding_state_dirty_records_u",
            "UPDATE OF payload_sha256,revision,payload ON records",
            DIRTY,
        ),
        (
            "embedding_state_dirty_records_d",
            "DELETE ON records",
            DIRTY,
        ),
        (
            "embedding_state_dirty_embeddings_u",
            "UPDATE OF signature,vector ON embeddings",
            DIRTY,
        ),
        (
            "embedding_state_dirty_embeddings_d",
            "DELETE ON embeddings",
            DIRTY,
        ),
    ]
};

/// A cheap stand-in for [`CorpusState`] on a plaintext database whose vectors are clean (`embedding_state.dirty` is 0): equal
/// values mean the same [`Verified`]. `memory_candidate_generation` moves with chunks, sources and memories, but not with a
/// chunk's text or with records, so the clean flag covers changed text and records, and the record count covers new ones.
/// `schema_version` moves when a trigger is dropped and put back. The embeddings' own generation is in the fingerprint.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CleanGeneration {
    schema_version: i64,
    memory_generation: i64,
    memory_instance: i64,
    chunk_seq: i64,
    record_count: i64,
    record_revisions: i64,
}

/// Whether `c` is known to be a plaintext database. Fails closed: an unreadable cipher state counts as encrypted.
fn is_plaintext(c: &Connection) -> bool {
    #[cfg(feature = "encryption")]
    {
        c.pragma_query_value(None, "cipher_status", |r| r.get::<_, String>(0))
            .is_ok_and(|status| status == "0")
    }
    #[cfg(not(feature = "encryption"))]
    {
        let _ = c;
        true
    }
}

fn triggers_intact(c: &Connection, expected: &[(&str, &str, &str)]) -> Result<bool> {
    let mut stmt = c.prepare_cached("SELECT name,sql FROM sqlite_master WHERE type='trigger'")?;
    let mut rows = stmt.query([])?;
    let mut intact = 0usize;
    while let Some(r) = rows.next()? {
        let name = r.get_ref(0)?.as_str()?;
        let Some((_, event, action)) = expected.iter().find(|t| t.0 == name) else {
            continue;
        };
        let words: Vec<&str> = r.get_ref(1)?.as_str()?.split_whitespace().collect();
        let sql = words.join(" ");
        // `BEGIN` right after the event: no `WHEN` clause narrows it.
        intact +=
            usize::from(sql.contains(&format!("AFTER {event} BEGIN ")) && sql.contains(action));
    }
    Ok(intact == expected.len())
}

fn clean_triggers_intact(c: &Connection) -> Result<bool> {
    triggers_intact(c, &CLEAN_TRIGGERS)
}

/// The 7 `embedding_state_dirty_*` triggers (tail of [`CLEAN_TRIGGERS`]): if all are intact and `dirty == 0`,
/// no previously embedded chunk, record, source, or vector has been updated or deleted.
const DIRTY_TRIGGER_OFFSET: usize = 12;

/// The clean generation of `identity` in `c`, or `None` (use [`corpus_state`]) unless every condition holds: a plaintext
/// database file, no write under way in this connection (a rollback would let a generation be used twice), all of
/// [`CLEAN_TRIGGERS`], and a clean embedding state for the current recipe. Any error counts as `None`.
fn clean_generation(c: &Connection, identity: &str) -> Option<CleanGeneration> {
    if c.path().is_none_or(str::is_empty)
        || write_under_way(c)
        || !is_plaintext(c)
        || !clean_triggers_intact(c).unwrap_or(false)
    {
        return None;
    }
    let schema_version = c
        .pragma_query_value(None, "schema_version", |r| r.get(0))
        .ok()?;
    // No row (or any error) is `None`.
    c.prepare_cached(
        "SELECT g.gen,g.instance_id,COALESCE((SELECT seq FROM sqlite_sequence WHERE name='chunks'),0),r.n,r.revisions
         FROM memory_candidate_generation g,(SELECT count(*) n,COALESCE(sum(revision),0) revisions FROM records) r
         WHERE g.id=1 AND EXISTS(SELECT 1 FROM embedding_state WHERE model=?1 AND helper_sha256=?2 AND dirty=0)",
    )
    .ok()?
    .query_row([identity, &helper_hash().ok()?], |r| {
        Ok(CleanGeneration {
            schema_version,
            memory_generation: r.get(0)?,
            memory_instance: r.get(1)?,
            chunk_seq: r.get(2)?,
            record_count: r.get(3)?,
            record_revisions: r.get(4)?,
        })
    })
    .ok()
}

/// The database state a [`Verified`] was built from.
#[derive(Clone, Copy)]
pub(super) struct VerifiedState {
    embeddings: EmbeddingFingerprint,
    corpus: CorpusState,
    /// Set when `corpus` was read from a clean plaintext database: a new connection that finds the same value takes `corpus`
    /// from here instead of scanning the tables.
    clean: Option<CleanGeneration>,
}
/// `clean` is a shortcut to `corpus`, not part of the state.
impl PartialEq for VerifiedState {
    fn eq(&self, other: &Self) -> bool {
        self.embeddings == other.embeddings && self.corpus == other.corpus
    }
}
fn verified_state(
    c: &Connection,
    key: &MatrixKey,
    embeddings: EmbeddingFingerprint,
) -> Result<VerifiedState> {
    let clean = clean_generation(c, &key.2);
    if clean.is_some()
        && let Some(known) = VERIFIED.read_state(key, |s| {
            (s.clean == clean && s.embeddings == embeddings).then_some(*s)
        })?
    {
        return Ok(known);
    }
    Ok(VerifiedState {
        embeddings,
        corpus: corpus_state(c)?,
        clean,
    })
}
pub(super) static VERIFIED: ConnScopedCache<VerifiedState, Arc<Verified>> =
    ConnScopedCache::new(usize::MAX, "vector cache poisoned");

#[cfg(test)]
thread_local! {
    /// Full-text `verify()` scans on this thread, so tests can prove append-only clean writes skip them.
    pub(super) static FULL_VERIFY_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(super) fn verify(c: &Connection, m: &Matrix) -> Result<Verified> {
    #[cfg(test)]
    FULL_VERIFY_CALLS.with(|n| n.set(n.get() + 1));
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
            v.current[i] = record_signature_matches(&m.sigs[i], r.get_ref(1)?.as_str()?, r.get(2)?);
        }
    }
    Ok(v)
}
fn build_verified_from_clean_snapshot(
    c: &Connection,
    m: &Matrix,
    emb_chunks: i64,
    max_emb_chunk_id: i64,
    emb_records: i64,
    max_emb_record_id: i64,
) -> Result<Option<Verified>> {
    if usize::try_from(emb_chunks + emb_records).ok() != Some(m.keys.len()) {
        return Ok(None);
    }
    let personal = crate::store::personal_chunk_ids(c)?;
    let mut current = Vec::with_capacity(m.keys.len());
    let mut chunks = HashSet::with_capacity(
        usize::try_from(emb_chunks)
            .unwrap_or(0)
            .saturating_sub(personal.len()),
    );
    let mut records = HashSet::with_capacity(usize::try_from(emb_records).unwrap_or(0));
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
    if total_chunks != emb_chunks
        || i64::try_from(records.len()).ok() != Some(emb_records)
        || max_chunk_id != max_emb_chunk_id
        || max_record_id != max_emb_record_id
    {
        return Ok(None);
    }
    Ok(Some(Verified {
        current,
        chunks,
        records,
    }))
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
    {
        return Ok(None);
    }
    build_verified_from_clean_snapshot(
        c,
        m,
        fp.emb_chunks,
        fp.max_emb_chunk_id,
        fp.emb_records,
        fp.max_emb_record_id,
    )
}

/// Fast path for an append-only corpus after a clean rebuild (e.g. a single `footnote_remember` before async
/// embedding finishes, #1078). When `embedding_state.dirty == 0`, all 7 dirty triggers are intact, records and
/// embeddings are unchanged, and no chunk was inserted at or below the clean `max_chunk_id`, every existing
/// embedded row stays verified without reading chunk text or re-hashing SHA-256; only newly appended public
/// chunk IDs (`c.id > stored.max_chunk_id`) are queried as lexical-only hits.
pub(super) fn verified_from_append_only_clean_state(
    c: &Connection,
    identity: &str,
    m: &Matrix,
) -> Result<Option<Verified>> {
    let Some((stored_helper, stored_fp, 0)) = read_embedding_state(c, identity) else {
        return Ok(None);
    };
    let helper = helper_hash()?;
    if stored_helper != helper
        || stored_fp.live_chunks != stored_fp.emb_chunks
        || stored_fp.max_chunk_id != stored_fp.max_emb_chunk_id
        || stored_fp.record_count != stored_fp.emb_records
        || stored_fp.max_record_id != stored_fp.max_emb_record_id
        || !triggers_intact(c, &CLEAN_TRIGGERS[DIRTY_TRIGGER_OFFSET..]).unwrap_or(false)
    {
        return Ok(None);
    }
    let fp = rebuild_fingerprint(c, identity)?;
    if fp.emb_chunks != stored_fp.emb_chunks
        || fp.max_emb_chunk_id != stored_fp.max_emb_chunk_id
        || fp.emb_records != stored_fp.emb_records
        || fp.max_emb_record_id != stored_fp.max_emb_record_id
        || fp.record_count != stored_fp.record_count
        || fp.max_record_id != stored_fp.max_record_id
        || fp.record_rev != stored_fp.record_rev
        || fp.live_chunks <= stored_fp.live_chunks
        || fp.max_chunk_id <= stored_fp.max_chunk_id
        || fp.chunk_seq < stored_fp.chunk_seq
    {
        return Ok(None);
    }
    let live_at_or_before: i64 = c.query_row(
        "SELECT count(*) FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' AND c.id<=?1",
        [stored_fp.max_chunk_id],
        |r| r.get(0),
    )?;
    if live_at_or_before != stored_fp.live_chunks {
        return Ok(None);
    }
    let Some(mut v) = build_verified_from_clean_snapshot(
        c,
        m,
        fp.emb_chunks,
        fp.max_emb_chunk_id,
        fp.emb_records,
        fp.max_emb_record_id,
    )?
    else {
        return Ok(None);
    };
    let public = crate::store::public_chunk_sql();
    let mut s = c.prepare(&format!(
        "SELECT c.id FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' AND {public} AND c.id>?1"
    ))?;
    let mut rows = s.query([stored_fp.max_chunk_id])?;
    while let Some(r) = rows.next()? {
        v.chunks.insert(r.get(0)?);
    }
    Ok(Some(v))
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
    let (v, _) = VERIFIED.get_or_build_budgeted(
        c,
        key.clone(),
        BudgetPool::Verified,
        || {
            let emb_fp = match fp {
                Some(f) => f,
                None => embedding_fingerprint(c, identity)?,
            };
            verified_state(c, &key, emb_fp)
        },
        |_| {
            Ok(Arc::new(crate::metrics::timed!("search.verify", {
                match verified_from_clean_state(c, identity, m) {
                    Ok(Some(fast)) => Ok(fast),
                    _ => match verified_from_append_only_clean_state(c, identity, m) {
                        Ok(Some(fast)) => Ok(fast),
                        _ => verify(c, m),
                    },
                }
            })?))
        },
        |v| estimate_verified_bytes(v),
    )?;
    Ok(v)
}

#[cfg(test)]
mod clean_generation_tests {
    use super::*;
    use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
    use crate::semantic::embed_cache_tests::{
        make_fake_encoder, make_synthetic_model, seed_doc_chunks,
    };
    use crate::semantic::rebuild::{CacheTarget, rebuild_batches_with_encoder};
    use crate::semantic::{DIM, identity, unload};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;

    /// The generation schema `footnote-memory` installs, read from its source: this crate cannot depend on it, and a changed
    /// trigger there must fail here instead of quietly turning the shortcut off.
    fn memory_generation_schema() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../memory/src/metadata.rs");
        let source = std::fs::read_to_string(path).unwrap();
        let (_, rest) = source
            .split_once("const CANDIDATE_GEN_BASE: &str = \"\\")
            .unwrap();
        rest.split_once("\";").unwrap().0.to_string()
    }

    struct Corpus {
        dir: tempfile::TempDir,
        model: PathBuf,
        id: String,
    }
    impl Corpus {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let model = make_synthetic_model(dir.path(), "m1", DIM);
            let id = identity(&model).unwrap().0;
            Corpus { dir, model, id }
        }
        fn rebuild(&self, c: &mut Connection) {
            let cache = EmbedCache::open(
                &self.dir.path().join(CACHE_FILENAME),
                CacheConfig::default(),
            )
            .unwrap();
            rebuild_batches_with_encoder(
                c,
                std::slice::from_ref(&self.model),
                CacheTarget::Explicit(&cache),
                &mut |_, _| true,
                usize::MAX,
                &mut make_fake_encoder(Arc::new(AtomicUsize::new(0))),
            )
            .unwrap();
        }
        /// What `c` finds verified (checked against a full `verify`), and how many corpus-state reads it took.
        fn verified(&self, c: &Connection) -> (Arc<Verified>, u64) {
            let m = matrix(c, &self.id).unwrap();
            let before = CORPUS_STATE_READS.with(std::cell::Cell::get);
            let v = verified(c, &self.id, &m).unwrap();
            let reads = CORPUS_STATE_READS.with(std::cell::Cell::get) - before;
            let full = verify(c, &m).unwrap();
            assert_eq!(v.current, full.current);
            assert_eq!(v.chunks, full.chunks);
            assert_eq!(v.records, full.records);
            (v, reads)
        }
    }

    const DOCS: [(&str, &str); 3] = [
        ("H0", "First chunk body text."),
        ("H1", "Second chunk body text."),
        ("H2", "Third chunk body text."),
    ];

    #[test]
    fn a_new_connection_to_a_clean_database_reuses_the_check_without_a_corpus_scan() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let k = Corpus::new();
        let db = k.dir.path().join("clean.db");
        let mut c = seed_doc_chunks(&db, &DOCS);
        c.execute_batch(&memory_generation_schema()).unwrap();
        k.rebuild(&mut c);
        assert!(clean_generation(&c, &k.id).is_some());
        let (v, reads) = k.verified(&c);
        assert_eq!(reads, 1);
        let open = || crate::store::open(&db, false).unwrap();
        let (again, reads) = k.verified(&open());
        assert!(Arc::ptr_eq(&v, &again));
        assert_eq!(reads, 0, "a new connection takes the known corpus state");

        // Every change a check depends on is seen by a new connection, also the ones only one of the two flags covers.
        let mut last = v;
        for sql in [
            "UPDATE chunks SET text='mutated' WHERE id=1",
            "UPDATE sources SET status='deleted' WHERE id=2",
            "INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES('fp1','{}','sha','validated',1)",
            "UPDATE records SET payload_sha256='sha2',revision=revision+1",
            "DELETE FROM records",
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(3,'fact','personal','2026-01-01')",
            "UPDATE memories SET scope='alpha'",
            "UPDATE embeddings SET signature='x' WHERE id=3",
        ] {
            c.execute(sql, []).unwrap();
            let (now, _) = k.verified(&open());
            assert!(!Arc::ptr_eq(&last, &now), "stale after {sql}");
            // Clean again, so the next change starts from a value the shortcut could wrongly reuse.
            k.rebuild(&mut c);
            assert!(clean_generation(&c, &k.id).is_some(), "{sql}");
            last = k.verified(&open()).0;
            let (warm, reads) = k.verified(&open());
            assert!(Arc::ptr_eq(&last, &warm) && reads == 0, "{sql}");
        }

        // An unrelated move of the generation keeps the check; the connection after it is fast again.
        c.execute("UPDATE memory_candidate_generation SET gen=gen+1", [])
            .unwrap();
        let (same, reads) = k.verified(&open());
        assert!(Arc::ptr_eq(&last, &same) && reads == 1);
        assert_eq!(k.verified(&open()).1, 0);
    }

    #[test]
    fn the_clean_generation_fails_closed() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let k = Corpus::new();
        let db = k.dir.path().join("closed.db");
        let mut c = seed_doc_chunks(&db, &DOCS);
        k.rebuild(&mut c);
        assert!(clean_generation(&c, &k.id).is_none(), "no memory triggers");
        c.execute_batch(&memory_generation_schema()).unwrap();
        let clean = clean_generation(&c, &k.id);
        assert!(clean.is_some());
        assert!(clean_generation(&c, "other").is_none(), "per model");

        // Each trigger is required: missing, narrowed by `WHEN`, or without its update.
        for (name, event, action) in CLEAN_TRIGGERS {
            let sql: String = c
                .query_row("SELECT sql FROM sqlite_master WHERE name=?1", [name], |r| {
                    r.get(0)
                })
                .unwrap();
            let drop = format!("DROP TRIGGER {name}");
            c.execute_batch(&drop).unwrap();
            assert!(clean_generation(&c, &k.id).is_none(), "{name} missing");
            for body in [
                format!("WHEN 0 BEGIN SELECT 1 /* {action} */; END"),
                "BEGIN SELECT 1; END".to_string(),
            ] {
                c.execute_batch(&format!("CREATE TRIGGER {name} AFTER {event} {body}"))
                    .unwrap();
                assert!(clean_generation(&c, &k.id).is_none(), "{name}: {body}");
                c.execute_batch(&drop).unwrap();
            }
            c.execute_batch(&sql).unwrap();
            let back = clean_generation(&c, &k.id);
            assert!(back.is_some(), "{name} restored");
            assert!(back != clean, "writes may have been missed without {name}");
        }

        // A rolled back write would hand its generation to the next one.
        c.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(clean_generation(&c, &k.id).is_none(), "write under way");
        c.execute_batch("ROLLBACK").unwrap();
        assert!(clean_generation(&c, &k.id).is_some());

        c.execute("UPDATE embedding_state SET dirty=1", []).unwrap();
        assert!(clean_generation(&c, &k.id).is_none(), "dirty");
        c.execute("UPDATE embedding_state SET dirty=0,helper_sha256='old'", [])
            .unwrap();
        assert!(clean_generation(&c, &k.id).is_none(), "another recipe");
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn an_encrypted_database_never_takes_the_clean_shortcut() {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let k = Corpus::new();
        let db = k.dir.path().join("enc.db");
        let key = [7u8; 32];
        let mut c = crate::store::open_encrypted(&db, true, &key).unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','a.md','h',1,'indexed','md')",
            [],
        )
        .unwrap();
        crate::store::add_chunk(&c, 1, "H", None, 1, "Encrypted body.", "H").unwrap();
        c.execute_batch(&memory_generation_schema()).unwrap();
        k.rebuild(&mut c);
        // Everything but the encryption would allow it.
        assert!(clean_triggers_intact(&c).unwrap());
        let dirty: i64 = c
            .query_row("SELECT dirty FROM embedding_state", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dirty, 0);
        assert!(!is_plaintext(&c));
        assert!(clean_generation(&c, &k.id).is_none());
        k.verified(&c);
        let other = crate::store::open_encrypted(&db, false, &key).unwrap();
        assert_eq!(k.verified(&other).1, 1, "the full corpus state is read");
    }
}

#[cfg(test)]
mod write_txn_tests {
    use super::*;
    use crate::embed_cache::{CACHE_FILENAME, CacheConfig, EmbedCache};
    use crate::semantic::embed_cache_tests::{
        make_fake_encoder, make_synthetic_model, seed_doc_chunks,
    };
    use crate::semantic::rebuild::{CacheTarget, rebuild_batches_with_encoder};
    use crate::semantic::{DIM, identity, unload};
    use std::sync::atomic::AtomicUsize;

    type Seen = (Vec<(u8, i64)>, Vec<bool>, HashSet<i64>, usize);

    /// What the three caches answer to `c`.
    fn read(c: &Connection, id: &str) -> Seen {
        let (m, fp) = matrix_with_fp(c, id).unwrap();
        let v = verified_with_fp(c, id, &m, Some(fp)).unwrap();
        let rabitq = rabitq_index(c, id).unwrap().len();
        (m.keys.clone(), v.current.clone(), v.chunks.clone(), rabitq)
    }

    /// Warm the caches, write in a transaction, read inside it, roll back: the next reads must be the first ones.
    fn rolled_back(name: &str, writes: &[&str]) {
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        unload();
        let t = tempfile::tempdir().unwrap();
        let model = make_synthetic_model(t.path(), name, DIM);
        let (id, _) = identity(&model).unwrap();
        let cache =
            EmbedCache::open(&t.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let mut c = seed_doc_chunks(
            &t.path().join("txn.db"),
            &[("H0", "First body."), ("H1", "Second body.")],
        );
        rebuild_batches_with_encoder(
            &mut c,
            std::slice::from_ref(&model),
            CacheTarget::Explicit(&cache),
            &mut |_, _| true,
            usize::MAX,
            &mut make_fake_encoder(Arc::new(AtomicUsize::new(0))),
        )
        .unwrap();
        c.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(1,'fact','alpha','2026-01-01')",
            [],
        )
        .unwrap();

        for sql in writes {
            let before = read(&c, &id);
            assert_eq!(before.3, 2, "{sql}");
            c.execute_batch("BEGIN IMMEDIATE").unwrap();
            assert_eq!(c.execute(sql, []).unwrap(), 1, "{sql}");
            let inside = read(&c, &id);
            assert_ne!(inside, before, "the transaction sees its own write: {sql}");
            assert_eq!(warm_vector_count(&c, &id).unwrap(), None, "{sql}");
            assert_eq!(warm_rabitq_count(&c, &id).unwrap(), None, "{sql}");
            assert!(conn_state_key(&c).is_err(), "{sql}");
            c.execute_batch("ROLLBACK").unwrap();
            assert_eq!(read(&c, &id), before, "after rollback: {sql}");
        }
    }

    #[test]
    fn a_rolled_back_embedding_write_leaves_no_cached_snapshot() {
        rolled_back("txn-vectors", &["DELETE FROM embeddings WHERE id=2"]);
    }

    #[test]
    fn a_rolled_back_scope_or_status_write_leaves_no_cached_snapshot() {
        rolled_back(
            "txn-scope",
            &[
                "UPDATE memories SET scope='personal'",
                "UPDATE sources SET status='deleted' WHERE id=2",
            ],
        );
    }
}
