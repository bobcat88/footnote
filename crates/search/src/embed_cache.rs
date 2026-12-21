//! Bounded global content-addressed int8 embedding cache (#77).
//!
//! Stores quantized int8 chunk vectors (`[scale: f32 LE][dim x i8]`) in a single SQLite database
//! inside Footnote's state directory (`<state>/embed-cache.db`), keyed by `(model_sha256, content_key)`
//! where `content_key` is the SHA-256 of the chunk text embedded (`heading\nbody`).
//!
//! Safety invariants:
//! - Strict `model_sha256` + `recipe` + `dim` isolation: vectors never cross-mix across models.
//! - Every read validates blob length, stored dimension, recipe, finite positive scale, unit L2 norm,
//!   and an 8-byte SHA-256 integrity tag binding `(model_sha256, content_key, vector)`. Corrupt or
//!   mismatched entries fail open (treated as misses and purged) without ever failing a rebuild.
//! - Privacy: callers must NEVER look up or write `personal` scope memories or encrypted-DB chunks.
//! - Bounded disk footprint via explicit entry + byte caps with deterministic monotonic-sequence LRU
//!   eviction and atomic WAL transactions safe under concurrent readers and writers.
use crate::store::write_tx;
use anyhow::{Context, Result};
use footnote_core::Sha256;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

/// File name inside Footnote's state directory.
pub const CACHE_FILENAME: &str = "embed-cache.db";
/// Default maximum cached chunk vectors across all models.
pub const DEFAULT_MAX_ENTRIES: usize = 250_000;
/// Default maximum logical cached bytes (~256 MiB).
pub const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;

const CACHE_SCHEMA_VERSION: i64 = 1;
const LOOKUP_CHUNK: usize = 500;
const EVICT_BATCH: usize = 256;
/// Occupancy (percent of either cap) below which cache hits do not refresh LRU recency.
const TOUCH_BELOW_PERCENT: u128 = 80;

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS cache_meta(
    key TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS embed_cache(
    model_sha256 TEXT NOT NULL,
    content_key TEXT NOT NULL,
    recipe TEXT NOT NULL,
    dim INTEGER NOT NULL,
    vector BLOB NOT NULL,
    checksum BLOB NOT NULL,
    bytes INTEGER NOT NULL,
    last_used INTEGER NOT NULL,
    PRIMARY KEY(model_sha256, content_key)
);
CREATE INDEX IF NOT EXISTS idx_embed_cache_lru
    ON embed_cache(last_used ASC, model_sha256 ASC, content_key ASC);
";

/// Capacity bounds for [`EmbedCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheConfig {
    pub max_entries: usize,
    pub max_bytes: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

impl CacheConfig {
    /// Load default bounds, honoring optional `FOOTNOTE_EMBED_CACHE_MAX_ENTRIES` and
    /// `FOOTNOTE_EMBED_CACHE_MAX_BYTES` environment overrides.
    #[must_use]
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Some(v) = std::env::var("FOOTNOTE_EMBED_CACHE_MAX_ENTRIES")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
        {
            cfg.max_entries = v;
        }
        if let Some(v) = std::env::var("FOOTNOTE_EMBED_CACHE_MAX_BYTES")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            cfg.max_bytes = v;
        }
        cfg
    }
}

/// Snapshot of current cache occupancy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheStats {
    pub entries: usize,
    pub bytes: u64,
}

/// Outcome of a batch cache lookup.
#[derive(Debug, Default)]
pub struct LookupResult {
    pub hits: HashMap<String, Vec<u8>>,
    pub corrupt: usize,
    /// A failed SQLite lookup invalidates the batch. Callers can re-encode and report the failure.
    pub error: Option<anyhow::Error>,
}

/// Bounded global SQLite-backed embedding cache.
pub struct EmbedCache {
    path: PathBuf,
    conn: Connection,
    config: CacheConfig,
}

/// Whether `FOOTNOTE_EMBED_CACHE` explicitly disables the global cache.
#[must_use]
pub fn disabled_by_env() -> bool {
    matches!(
        std::env::var("FOOTNOTE_EMBED_CACHE")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// Path of the global embedding cache inside a specific Footnote state directory.
#[must_use]
pub fn path_in_state(state_dir: &Path) -> PathBuf {
    state_dir.join(CACHE_FILENAME)
}

fn is_cargo_shared_test_state(dir: &Path) -> bool {
    let mut comps = dir.components().rev();
    let last = comps.next().and_then(|c| c.as_os_str().to_str());
    let prev = comps.next().and_then(|c| c.as_os_str().to_str());
    matches!((prev, last), (Some("target"), Some("test-state")))
}

/// Default cache path for the current process, respecting `FOOTNOTE_EMBED_CACHE` and
/// `FOOTNOTE_STATE_DIR`.
///
/// Under `cargo test` (`CARGO_MANIFEST_DIR` set), returns `None` when `FOOTNOTE_STATE_DIR` is
/// absent or points to `.cargo/config.toml`'s shared `target/test-state` fallback, so tests
/// never share cache state across unrelated test runs or touch the user's real state folder.
#[must_use]
pub fn default_path() -> Option<PathBuf> {
    if disabled_by_env() {
        return None;
    }
    let in_cargo = std::env::var_os("CARGO_MANIFEST_DIR").is_some();
    if let Some(dir) = std::env::var_os("FOOTNOTE_STATE_DIR").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(dir);
        if in_cargo && is_cargo_shared_test_state(&p) {
            return None;
        }
        return Some(path_in_state(&p));
    }
    if in_cargo {
        return None;
    }
    footnote_core::state::state_dir()
        .ok()
        .map(|d| path_in_state(&d))
}

/// Validate a quantized int8 unit vector blob (`[scale: f32 LE][dim x i8]`) against `expected_dim`.
pub use crate::semantic::quant::validate_vector_blob;

fn entry_checksum(model_sha256: &str, content_key: &str, blob: &[u8]) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update(model_sha256.as_bytes());
    h.update([0u8]);
    h.update(content_key.as_bytes());
    h.update([0u8]);
    h.update(blob);
    let digest = h.finalize();
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

fn entry_size_bytes(model_sha256: &str, content_key: &str, recipe: &str, blob: &[u8]) -> u64 {
    (model_sha256.len() + content_key.len() + recipe.len() + blob.len() + 64) as u64
}

fn is_corruption_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<rusqlite::Error>().is_some_and(|e| {
            matches!(
                e.sqlite_error_code(),
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            )
        })
    })
}

fn remove_db_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm"] {
        let mut s = path.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
}

fn read_meta(tx: &Connection) -> Result<(i64, usize, u64)> {
    let (mut seq, mut entry_count, mut total_bytes) = (None, None, None);
    let mut stmt = tx.prepare_cached(
        "SELECT key, value FROM cache_meta WHERE key IN ('seq', 'entry_count', 'total_bytes')",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let key = row.get_ref(0)?.as_str()?;
        let value = row.get(1)?;
        match key {
            "seq" => seq = Some(value),
            "entry_count" => entry_count = Some(value),
            "total_bytes" => total_bytes = Some(value),
            _ => {}
        }
    }
    let seq = match seq {
        Some(v) if v >= 0 => v,
        _ => tx.query_row(
            "SELECT COALESCE(MAX(last_used), 0) FROM embed_cache",
            [],
            |r| r.get(0),
        )?,
    };
    let (count, bytes) = match (entry_count, total_bytes) {
        (Some(c), Some(b)) if c >= 0 && b >= 0 => (c as usize, b as u64),
        _ => tx.query_row(
            "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM embed_cache",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?.max(0) as usize,
                    r.get::<_, i64>(1)?.max(0) as u64,
                ))
            },
        )?,
    };
    Ok((seq, count, bytes))
}

fn write_meta(tx: &Connection, seq: i64, count: usize, bytes: u64) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO cache_meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
    )?;
    stmt.execute(params!["seq", seq])?;
    stmt.execute(params!["entry_count", count as i64])?;
    stmt.execute(params!["total_bytes", bytes as i64])?;
    Ok(())
}

fn open_inner(path: &Path, config: CacheConfig) -> Result<EmbedCache> {
    footnote_core::no_links(path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        footnote_core::state::ensure_private_dir(parent)?;
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .with_context(|| format!("open embed cache {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    // Configure incremental auto-vacuum on new databases so evictions reclaim disk pages.
    let av: i64 = conn.pragma_query_value(None, "auto_vacuum", |r| r.get(0))?;
    let uv: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if let Some(page_size) = crate::store::preferred_page_size(uv, false) {
        let _ = conn.pragma_update(None, "page_size", page_size);
    }
    if uv == 0 && av == 0 {
        let _ = conn.pragma_update(None, "auto_vacuum", "INCREMENTAL");
    }
    if uv != CACHE_SCHEMA_VERSION {
        conn.pragma_update(None, "journal_mode", "WAL")?;
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    // Map up to 64 MiB of the file read-only so lookups skip the page-cache copy (cold open +
    // lookup ~8 ms -> ~6 ms, warm ~6 -> ~3 ms on a 20k-entry cache). Writes still go through the
    // WAL and `synchronous=NORMAL` is unchanged, so crash safety is as before. Best effort:
    // platforms that refuse keep 0. The cache is never encrypted (private scope is excluded by
    // callers), so the SQLCipher mmap restriction in store.rs does not apply. A larger
    // `cache_size` was measured and gave nothing on top of mmap, so it is left at the default.
    let _ = conn.pragma_update(None, "mmap_size", crate::store::preferred_mmap_size(false));
    if uv != CACHE_SCHEMA_VERSION {
        write_tx(&conn, |tx| {
            let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if version != CACHE_SCHEMA_VERSION {
                if version != 0 {
                    tx.execute_batch(
                        "DROP TABLE IF EXISTS embed_cache; DROP TABLE IF EXISTS cache_meta;",
                    )?;
                }
                tx.execute_batch(SCHEMA_SQL)?;
                write_meta(tx, 0, 0, 0)?;
                tx.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)?;
            }
            Ok(())
        })?;
    }
    // A valid page-one version says nothing about the schema or the other B-trees.
    // Step each access path without scanning every vector or taking a migration write lock.
    for probe in [
        "SELECT key,value FROM cache_meta WHERE key='seq'",
        "SELECT model_sha256,content_key,recipe,dim,vector,checksum,bytes,last_used FROM embed_cache NOT INDEXED LIMIT 1",
        "SELECT content_key FROM embed_cache WHERE model_sha256='' AND content_key=''",
        "SELECT last_used FROM embed_cache INDEXED BY idx_embed_cache_lru LIMIT 1",
    ] {
        conn.prepare(probe)?
            .exists([])
            .context("verify embedding cache")?;
    }
    Ok(EmbedCache {
        path: path.to_path_buf(),
        conn,
        config,
    })
}

impl EmbedCache {
    /// Open or create the cache at `path`. If the existing file is corrupt SQLite data,
    /// removes it and recreates a clean cache once (fail-open recovery).
    pub fn open(path: &Path, config: CacheConfig) -> Result<Self> {
        match open_inner(path, config) {
            Ok(cache) => Ok(cache),
            Err(err) if is_corruption_error(&err) => {
                remove_db_files(path);
                open_inner(path, config)
            }
            Err(err) => Err(err),
        }
    }

    /// Open the global cache inside `state_dir` using environment-configured bounds.
    /// Fails open (`None`) if disabled or if the cache cannot be opened.
    #[must_use]
    pub fn open_in_state(state_dir: &Path) -> Option<Self> {
        if disabled_by_env() {
            return None;
        }
        let path = path_in_state(state_dir);
        Self::open(&path, CacheConfig::from_env()).ok()
    }

    /// Open the default process cache when enabled and available. Fails open (`None`) on errors.
    #[must_use]
    pub fn open_default() -> Option<Self> {
        let path = default_path()?;
        Self::open(&path, CacheConfig::from_env()).ok()
    }

    /// Path of the underlying SQLite cache file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Effective capacity bounds of this cache handle.
    #[must_use]
    pub fn config(&self) -> CacheConfig {
        self.config
    }

    /// Whether a lookup must refresh LRU recency. Eviction only starts once the cache is full, so
    /// while occupancy is below [`TOUCH_BELOW_PERCENT`] of both caps the touch write (a
    /// `BEGIN IMMEDIATE` plus two dirtied B-trees per hit) is skipped. Once either cap is at or
    /// above that fill level every hit refreshes recency exactly as before, so entries near
    /// the eviction frontier are ordered correctly. Unknown occupancy touches (fail safe).
    fn needs_recency_touch(&self) -> bool {
        let Ok((_, count, bytes)) = read_meta(&self.conn) else {
            return true;
        };
        let below = |used: u128, cap: u128| used * 100 < cap * TOUCH_BELOW_PERCENT;
        !(below(count as u128, self.config.max_entries as u128)
            && below(bytes as u128, self.config.max_bytes as u128))
    }

    /// Look up quantized int8 vectors for `content_keys` under exact `(model_sha256, recipe, expected_dim)`.
    ///
    /// Fails open cleanly: corrupt or mismatched entries are ignored (counted in `corrupt` and purged
    /// best-effort), and valid hits refresh their deterministic LRU sequence number.
    pub fn get_batch(
        &self,
        model_sha256: &str,
        recipe: &str,
        expected_dim: usize,
        content_keys: &[&str],
    ) -> LookupResult {
        self.try_get_batch(model_sha256, recipe, expected_dim, content_keys)
            .unwrap_or_else(|error| LookupResult {
                error: Some(error),
                ..LookupResult::default()
            })
    }

    const TOUCH_LAST_USED_SQL: &str =
        "UPDATE embed_cache SET last_used=?1 WHERE model_sha256=?2 AND content_key=?3";

    fn try_get_batch(
        &self,
        model_sha256: &str,
        recipe: &str,
        expected_dim: usize,
        content_keys: &[&str],
    ) -> Result<LookupResult> {
        let mut out = LookupResult::default();
        if content_keys.is_empty()
            || expected_dim == 0
            || self.config.max_entries == 0
            || self.config.max_bytes == 0
        {
            return Ok(out);
        }

        // Preserve caller order while deduplicating keys for SQLite lookup.
        let mut unique: Vec<&str> = Vec::with_capacity(content_keys.len());
        let mut order: HashMap<&str, usize> = HashMap::with_capacity(content_keys.len());
        for &k in content_keys {
            if let std::collections::hash_map::Entry::Vacant(entry) = order.entry(k) {
                entry.insert(unique.len());
                unique.push(k);
            }
        }

        let mut touched: Vec<usize> = Vec::with_capacity(unique.len());
        let mut corrupt_keys: Vec<String> = Vec::new();

        for chunk in unique.chunks(LOOKUP_CHUNK) {
            // One constant statement (cached by SQLite handle) instead of a `format!`ed
            // `IN (?2,..?N)` list recompiled per chunk; keys travel as one JSON array.
            let keys_json = serde_json::to_string(chunk)?;
            let mut stmt = self.conn.prepare_cached(
                "SELECT content_key, recipe, dim, vector, checksum FROM embed_cache WHERE model_sha256=?1 AND content_key IN (SELECT value FROM json_each(?2))",
            )?;
            let mut rows = stmt.query(params![model_sha256, keys_json])?;
            while let Some(row) = rows.next()? {
                let (Ok(key), Ok(row_recipe), Ok(row_dim), Ok(blob), Ok(stored_checksum)) = (
                    row.get_ref(0)
                        .and_then(|value| value.as_str().map_err(Into::into)),
                    row.get_ref(1)
                        .and_then(|value| value.as_str().map_err(Into::into)),
                    row.get::<_, i64>(2),
                    row.get_ref(3)
                        .and_then(|value| value.as_blob().map_err(Into::into)),
                    row.get_ref(4)
                        .and_then(|value| value.as_blob().map_err(Into::into)),
                ) else {
                    out.corrupt += 1;
                    continue;
                };
                let checksum_ok = stored_checksum.len() == 8
                    && stored_checksum == entry_checksum(model_sha256, key, blob).as_slice();
                let valid = row_recipe == recipe
                    && row_dim == expected_dim as i64
                    && checksum_ok
                    && validate_vector_blob(blob, expected_dim).is_ok();
                if valid {
                    if let Some(&idx) = order.get(key) {
                        touched.push(idx);
                    }
                    out.hits.insert(key.to_owned(), blob.to_vec());
                } else {
                    out.corrupt += 1;
                    corrupt_keys.push(key.to_owned());
                }
            }
        }

        if !corrupt_keys.is_empty() || (!touched.is_empty() && self.needs_recency_touch()) {
            // Preserve deterministic touch ordering matching the caller's lookup order.
            if touched.len() > 1 {
                touched.sort_unstable();
            }
            let maintenance = write_tx(&self.conn, |tx| {
                let (mut seq, mut count, mut total_bytes) = read_meta(tx)?;
                if !corrupt_keys.is_empty() {
                    let mut find_bytes = tx.prepare_cached(
                        "SELECT bytes FROM embed_cache WHERE model_sha256=?1 AND content_key=?2",
                    )?;
                    let mut del = tx.prepare_cached(
                        "DELETE FROM embed_cache WHERE model_sha256=?1 AND content_key=?2",
                    )?;
                    for bad in &corrupt_keys {
                        if let Some(old_bytes) = find_bytes
                            .query_row(params![model_sha256, bad], |r| r.get::<_, i64>(0))
                            .optional()?
                        {
                            del.execute(params![model_sha256, bad])?;
                            count = count.saturating_sub(1);
                            total_bytes = total_bytes.saturating_sub(old_bytes.max(0) as u64);
                        }
                    }
                }
                if !touched.is_empty() {
                    let mut touch = tx.prepare_cached(Self::TOUCH_LAST_USED_SQL)?;
                    for &idx in &touched {
                        let key = unique[idx];
                        seq = seq.saturating_add(1);
                        touch.execute(params![seq, model_sha256, key])?;
                    }
                }
                write_meta(tx, seq, count, total_bytes)?;
                Ok(())
            });
            // Contention during best-effort LRU maintenance need not discard good hits.
            if let Err(err) = maintenance
                && is_corruption_error(&err)
            {
                return Err(err);
            }
        }

        Ok(out)
    }

    /// Atomically insert or refresh validated int8 vector blobs and enforce entry + byte caps
    /// via deterministic LRU eviction.
    pub fn put_batch(
        &self,
        model_sha256: &str,
        recipe: &str,
        dim: usize,
        entries: &[(&str, &[u8])],
    ) -> Result<usize> {
        if entries.is_empty()
            || dim == 0
            || self.config.max_entries == 0
            || self.config.max_bytes == 0
        {
            return Ok(0);
        }

        let (written, evicted) = write_tx(&self.conn, |tx| {
            let (mut seq, mut count, mut total_bytes) = read_meta(tx)?;
            let mut find_bytes = tx.prepare_cached(
                "SELECT bytes FROM embed_cache WHERE model_sha256=?1 AND content_key=?2",
            )?;
            let mut upsert = tx.prepare_cached(
                "INSERT INTO embed_cache(model_sha256,content_key,recipe,dim,vector,checksum,bytes,last_used)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(model_sha256,content_key) DO UPDATE SET
                    recipe=excluded.recipe,
                    dim=excluded.dim,
                    vector=excluded.vector,
                    checksum=excluded.checksum,
                    bytes=excluded.bytes,
                    last_used=excluded.last_used",
            )?;
            let mut written = 0usize;
            for &(content_key, blob) in entries {
                if validate_vector_blob(blob, dim).is_err() {
                    continue;
                }
                let size = entry_size_bytes(model_sha256, content_key, recipe, blob);
                if size > self.config.max_bytes {
                    continue;
                }
                let checksum = entry_checksum(model_sha256, content_key, blob);
                let old_bytes: Option<i64> = find_bytes
                    .query_row(params![model_sha256, content_key], |r| r.get(0))
                    .optional()?;
                match old_bytes {
                    Some(old) => {
                        total_bytes = total_bytes.saturating_sub(old.max(0) as u64) + size;
                    }
                    None => {
                        count += 1;
                        total_bytes += size;
                    }
                }
                seq = seq.saturating_add(1);
                upsert.execute(params![
                    model_sha256,
                    content_key,
                    recipe,
                    dim as i64,
                    blob,
                    checksum.as_slice(),
                    size as i64,
                    seq,
                ])?;
                written += 1;
            }

            let mut evicted = 0usize;
            while count > self.config.max_entries || total_bytes > self.config.max_bytes {
                let candidates: Vec<(i64, u64)> = {
                    let mut stmt = tx.prepare_cached(
                        "SELECT rowid, bytes FROM embed_cache ORDER BY last_used ASC, model_sha256 ASC, content_key ASC LIMIT ?1",
                    )?;
                    stmt.query_map([EVICT_BATCH as i64], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64))
                    })?
                    .collect::<rusqlite::Result<_>>()?
                };
                if candidates.is_empty() {
                    count = 0;
                    total_bytes = 0;
                    break;
                }
                let mut del = tx.prepare_cached("DELETE FROM embed_cache WHERE rowid=?1")?;
                for (rowid, b) in candidates {
                    if count <= self.config.max_entries && total_bytes <= self.config.max_bytes {
                        break;
                    }
                    del.execute([rowid])?;
                    count = count.saturating_sub(1);
                    total_bytes = total_bytes.saturating_sub(b);
                    evicted += 1;
                }
            }

            write_meta(tx, seq, count, total_bytes)?;
            Ok((written, evicted))
        })?;

        if evicted > 0 {
            let _ = self.conn.execute_batch("PRAGMA incremental_vacuum(64);");
        }
        Ok(written)
    }

    /// Exact number of cached entries and logical bytes currently stored.
    pub fn stats(&self) -> Result<CacheStats> {
        self.conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM embed_cache",
                [],
                |r| {
                    Ok(CacheStats {
                        entries: r.get::<_, i64>(0)?.max(0) as usize,
                        bytes: r.get::<_, i64>(1)?.max(0) as u64,
                    })
                },
            )
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// First 8 bytes of SHA-256 of `model\0key\0blob` (Python `hashlib`); stored rows depend on it.
    #[test]
    fn entry_checksum_golden_value() {
        let sum = entry_checksum("model-sha", "content-key", &[1, 2, 3, 4]);
        assert_eq!(footnote_core::hex_lower(&sum), "eace23e0620a5e2a");
    }

    fn unit_blob(dim: usize, seed: usize) -> Vec<u8> {
        let mut v: Vec<f64> = (0..dim)
            .map(|i| (((i * 31 + seed * 17) % 101) as f64 - 50.0) / 50.0)
            .collect();
        let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-9);
        for x in &mut v {
            *x /= norm;
        }
        crate::semantic::quantize_vector(&v)
    }

    #[test]
    fn round_trip_and_strict_model_sha256_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let cache =
            EmbedCache::open(&dir.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let b1 = unit_blob(384, 1);
        let b2 = unit_blob(384, 2);

        let written = cache
            .put_batch(
                "model-a",
                "recipe-1",
                384,
                &[("key-1", &b1), ("key-2", &b2)],
            )
            .unwrap();
        assert_eq!(written, 2);

        // Exact model + recipe + dim hits cleanly.
        let hit = cache.get_batch("model-a", "recipe-1", 384, &["key-1", "key-2", "missing"]);
        assert_eq!(hit.corrupt, 0);
        assert_eq!(hit.hits.len(), 2);
        assert_eq!(hit.hits["key-1"], b1);
        assert_eq!(hit.hits["key-2"], b2);

        // Different model_sha256 shares nothing.
        let other_model = cache.get_batch("model-b", "recipe-1", 384, &["key-1", "key-2"]);
        assert!(other_model.hits.is_empty());
        assert_eq!(other_model.corrupt, 0);

        // Same content key stored under model-b stays isolated from model-a.
        let b1_other = unit_blob(384, 99);
        cache
            .put_batch("model-b", "recipe-1", 384, &[("key-1", &b1_other)])
            .unwrap();
        assert_eq!(
            cache.get_batch("model-a", "recipe-1", 384, &["key-1"]).hits["key-1"],
            b1
        );
        assert_eq!(
            cache.get_batch("model-b", "recipe-1", 384, &["key-1"]).hits["key-1"],
            b1_other
        );
    }

    #[test]
    fn corrupt_entries_fail_open_are_purged_and_recover_on_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILENAME);
        let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
        let valid = unit_blob(384, 7);
        cache
            .put_batch(
                "model-a",
                "recipe-1",
                384,
                &[
                    ("good", &valid),
                    ("bitflip", &valid),
                    ("badscale", &valid),
                    ("wronglen", &valid),
                    ("wrongrecipe", &valid),
                ],
            )
            .unwrap();

        // Corrupt entries directly in SQLite.
        let raw = Connection::open(&path).unwrap();
        // 1. Single bit flip in quantized vector (checksum mismatch).
        let mut flipped = valid.clone();
        flipped[10] ^= 0x01;
        raw.execute(
            "UPDATE embed_cache SET vector=?1 WHERE content_key='bitflip'",
            [&flipped],
        )
        .unwrap();
        // 2. NaN scale + matching checksum (still rejected by validate_vector_blob).
        let mut nan_blob = valid.clone();
        nan_blob[..4].copy_from_slice(&f32::NAN.to_le_bytes());
        let nan_cs = entry_checksum("model-a", "badscale", &nan_blob);
        raw.execute(
            "UPDATE embed_cache SET vector=?1, checksum=?2 WHERE content_key='badscale'",
            params![&nan_blob, nan_cs.as_slice()],
        )
        .unwrap();
        // 3. Truncated blob + matching checksum.
        let short_blob = valid[..100].to_vec();
        let short_cs = entry_checksum("model-a", "wronglen", &short_blob);
        raw.execute(
            "UPDATE embed_cache SET vector=?1, checksum=?2 WHERE content_key='wronglen'",
            params![&short_blob, short_cs.as_slice()],
        )
        .unwrap();
        // 4. Stale recipe.
        raw.execute(
            "UPDATE embed_cache SET recipe='old-recipe' WHERE content_key='wrongrecipe'",
            [],
        )
        .unwrap();
        drop(raw);

        let res = cache.get_batch(
            "model-a",
            "recipe-1",
            384,
            &["good", "bitflip", "badscale", "wronglen", "wrongrecipe"],
        );
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.hits["good"], valid);
        assert_eq!(res.corrupt, 4);
        // Corrupt entries were purged, leaving only the valid entry.
        assert_eq!(cache.stats().unwrap().entries, 1);

        // Rewriting a fresh valid vector for a formerly corrupt key recovers cleanly.
        let fresh = unit_blob(384, 42);
        assert_eq!(
            cache
                .put_batch("model-a", "recipe-1", 384, &[("bitflip", &fresh)])
                .unwrap(),
            1
        );
        let recovered = cache.get_batch("model-a", "recipe-1", 384, &["bitflip"]);
        assert_eq!(recovered.corrupt, 0);
        assert_eq!(recovered.hits["bitflip"], fresh);
    }

    #[test]
    fn corrupt_sqlite_file_recovers_cleanly_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILENAME);
        std::fs::write(&path, b"not a sqlite database at all!!!").unwrap();

        let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
        assert_eq!(cache.stats().unwrap().entries, 0);
        let blob = unit_blob(384, 3);
        assert_eq!(cache.put_batch("m", "r", 384, &[("k1", &blob)]).unwrap(), 1);
        assert_eq!(cache.get_batch("m", "r", 384, &["k1"]).hits["k1"], blob);
    }

    #[test]
    fn batch_lookup_reports_sqlite_prepare_and_step_failures_as_misses() {
        let dir = tempfile::tempdir().unwrap();
        let cache =
            EmbedCache::open(&dir.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        cache.conn.execute_batch("DROP TABLE embed_cache").unwrap();
        let lookup = cache.get_batch("m", "r", 8, &["k"]);
        assert!(lookup.hits.is_empty() && lookup.error.is_some());

        cache
            .conn
            .execute_batch(
                "CREATE VIEW embed_cache AS
            SELECT 'm' model_sha256, 'k' content_key, 'r' recipe, 8 dim,
            abs(-9223372036854775808) vector, X'00' checksum",
            )
            .unwrap();
        let lookup = cache.get_batch("m", "r", 8, &["k"]);
        assert!(lookup.hits.is_empty());
        assert!(lookup.error.unwrap().to_string().contains("overflow"));
    }

    #[test]
    fn current_version_alone_does_not_prove_the_cache_schema_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILENAME);
        let c = Connection::open(&path).unwrap();
        c.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)
            .unwrap();
        drop(c);
        assert!(EmbedCache::open(&path, CacheConfig::default()).is_err());
    }

    #[test]
    fn current_version_with_corrupt_table_root_recovers_on_open() {
        use std::io::{Seek, SeekFrom, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILENAME);
        let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
        let root: u32 = cache
            .conn
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name='embed_cache'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let page: u32 = cache
            .conn
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap();
        drop(cache);
        let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.seek(SeekFrom::Start(u64::from(root - 1) * u64::from(page)))
            .unwrap();
        f.write_all(&[0xff]).unwrap();
        drop(f);
        let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
        assert_eq!(
            cache
                .put_batch("m", "r", 8, &[("k", &unit_blob(8, 1))])
                .unwrap(),
            1
        );
    }

    #[test]
    fn current_schema_open_skips_wal_switch_and_migration_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("current.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
        write_meta(&conn, 0, 0, 0).unwrap();
        conn.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)
            .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER forbid_cache_meta_insert BEFORE INSERT ON cache_meta
             BEGIN SELECT RAISE(ABORT, 'unexpected open write'); END;
             CREATE TRIGGER forbid_cache_meta_update BEFORE UPDATE ON cache_meta
             BEGIN SELECT RAISE(ABORT, 'unexpected open write'); END;",
        )
        .unwrap();
        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode, "delete");
        drop(conn);

        let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
        assert_eq!(cache.stats().unwrap().entries, 0);
        let journal_mode: String = cache
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode, "delete");
    }

    #[test]
    fn deterministic_lru_eviction_respects_entry_and_byte_caps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lru-entries.db");
        let cache = EmbedCache::open(
            &path,
            CacheConfig {
                max_entries: 3,
                max_bytes: u64::MAX,
            },
        )
        .unwrap();

        let b1 = unit_blob(384, 1);
        let b2 = unit_blob(384, 2);
        let b3 = unit_blob(384, 3);
        let b4 = unit_blob(384, 4);

        cache
            .put_batch("m", "r", 384, &[("k1", &b1), ("k2", &b2), ("k3", &b3)])
            .unwrap();
        assert_eq!(cache.stats().unwrap().entries, 3);

        // Touch k1 so k2 becomes the least-recently-used entry.
        let hit = cache.get_batch("m", "r", 384, &["k1"]);
        assert_eq!(hit.hits.len(), 1);

        // Insert k4: cap is 3, so k2 must be evicted while k1, k3, k4 survive.
        cache.put_batch("m", "r", 384, &[("k4", &b4)]).unwrap();
        assert_eq!(cache.stats().unwrap().entries, 3);
        let after = cache.get_batch("m", "r", 384, &["k1", "k2", "k3", "k4"]);
        assert!(after.hits.contains_key("k1"), "touched k1 must survive");
        assert!(!after.hits.contains_key("k2"), "oldest k2 must be evicted");
        assert!(after.hits.contains_key("k3"), "k3 must survive");
        assert!(after.hits.contains_key("k4"), "new k4 must survive");

        // Now verify byte cap eviction.
        let one_size = entry_size_bytes("m", "k1", "r", &b1);
        let byte_cache = EmbedCache::open(
            &dir.path().join("lru-bytes.db"),
            CacheConfig {
                max_entries: 100,
                max_bytes: one_size * 2,
            },
        )
        .unwrap();
        byte_cache
            .put_batch("m", "r", 384, &[("k1", &b1), ("k2", &b2), ("k3", &b3)])
            .unwrap();
        let st = byte_cache.stats().unwrap();
        assert_eq!(st.entries, 2);
        assert!(st.bytes <= one_size * 2);
        let kept = byte_cache.get_batch("m", "r", 384, &["k1", "k2", "k3"]);
        assert!(!kept.hits.contains_key("k1"));
        assert!(kept.hits.contains_key("k2"));
        assert!(kept.hits.contains_key("k3"));
    }

    #[test]
    fn concurrent_readers_and_writers_stay_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILENAME);
        // Initialize schema once.
        let _ = EmbedCache::open(
            &path,
            CacheConfig {
                max_entries: 128,
                max_bytes: 1024 * 1024,
            },
        )
        .unwrap();

        let workers: Vec<_> = (0..6)
            .map(|w| {
                let p = path.clone();
                std::thread::spawn(move || {
                    let cache = EmbedCache::open(
                        &p,
                        CacheConfig {
                            max_entries: 128,
                            max_bytes: 1024 * 1024,
                        },
                    )
                    .unwrap();
                    for i in 0..30 {
                        let key = format!("w{w}-k{i}");
                        let blob = unit_blob(64, w * 100 + i);
                        cache
                            .put_batch("m-conc", "r", 64, &[(&key, &blob)])
                            .unwrap();
                        let res = cache.get_batch("m-conc", "r", 64, &[&key]);
                        assert_eq!(res.corrupt, 0);
                        if let Some(got) = res.hits.get(&key) {
                            assert_eq!(got, &blob);
                        }
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
        let stats = cache.stats().unwrap();
        assert!(
            stats.entries <= 128,
            "cap must hold under concurrency: {stats:?}"
        );
        assert!(stats.entries > 0);
    }

    fn last_used_of(path: &Path, key: &str) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT last_used FROM embed_cache WHERE content_key=?1",
                [key],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn hits_skip_recency_writes_below_threshold_but_touch_near_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("touch.db");
        let cache = EmbedCache::open(
            &path,
            CacheConfig {
                max_entries: 10,
                max_bytes: u64::MAX,
            },
        )
        .unwrap();
        let blobs: Vec<Vec<u8>> = (0..10).map(|i| unit_blob(64, i)).collect();
        let keys: Vec<String> = (0..10).map(|i| format!("k{i}")).collect();
        cache
            .put_batch("m", "r", 64, &[(&keys[0], &blobs[0])])
            .unwrap();
        let before = last_used_of(&path, "k0");

        // 1/10 entries is below 80%: the hit returns the vector and writes nothing.
        let hit = cache.get_batch("m", "r", 64, &["k0"]);
        assert_eq!(hit.hits["k0"], blobs[0]);
        assert_eq!(last_used_of(&path, "k0"), before, "no touch below 80%");

        // 8/10 entries reaches 80%: hits refresh recency again.
        for i in 1..8 {
            cache
                .put_batch("m", "r", 64, &[(&keys[i], &blobs[i])])
                .unwrap();
        }
        let before = last_used_of(&path, "k0");
        assert!(
            cache
                .get_batch("m", "r", 64, &["k0"])
                .hits
                .contains_key("k0")
        );
        assert!(last_used_of(&path, "k0") > before, "touch at >= 80%");

        // Corrupt rows are still purged even when occupancy is low.
        let raw = Connection::open(&path).unwrap();
        raw.execute(
            "UPDATE embed_cache SET recipe='old' WHERE content_key='k1'",
            [],
        )
        .unwrap();
        drop(raw);
        let res = cache.get_batch("m", "r", 64, &["k1"]);
        assert_eq!((res.hits.len(), res.corrupt), (0, 1));
        assert_eq!(cache.stats().unwrap().entries, 7);
    }

    #[test]
    fn multi_chunk_lookup_returns_exactly_the_stored_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let cache = EmbedCache::open(&dir.path().join("many.db"), CacheConfig::default()).unwrap();
        let n = LOOKUP_CHUNK * 2 + 37;
        let keys: Vec<String> = (0..n).map(|i| format!("key-{i}\"quoted")).collect();
        let blobs: Vec<Vec<u8>> = (0..n).map(|i| unit_blob(32, i)).collect();
        let entries: Vec<(&str, &[u8])> = keys
            .iter()
            .zip(&blobs)
            .map(|(k, b)| (k.as_str(), b.as_slice()))
            .collect();
        cache.put_batch("m", "r", 32, &entries).unwrap();

        // Duplicates and misses mixed in; hits must be byte-identical to what was stored.
        let mut query: Vec<&str> = keys.iter().map(String::as_str).collect();
        query.extend(["absent-1", "absent-2"]);
        query.extend(keys.iter().take(5).map(String::as_str));
        let res = cache.get_batch("m", "r", 32, &query);
        assert_eq!(res.corrupt, 0);
        assert_eq!(res.hits.len(), n);
        for (k, b) in keys.iter().zip(&blobs) {
            assert_eq!(&res.hits[k], b);
        }
    }

    #[test]
    fn mmap_is_enabled_and_synchronous_stays_normal() {
        let dir = tempfile::tempdir().unwrap();
        let cache = EmbedCache::open(&dir.path().join("p.db"), CacheConfig::default()).unwrap();
        let mmap: i64 = cache
            .conn
            .pragma_query_value(None, "mmap_size", |r| r.get(0))
            .unwrap();
        assert!(
            mmap == crate::store::preferred_mmap_size(false) || mmap == 0,
            "mmap_size {mmap}"
        );
        let sync: i64 = cache
            .conn
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 1, "synchronous must stay NORMAL");
    }

    #[test]
    fn shared_cargo_test_state_is_detected() {
        assert!(is_cargo_shared_test_state(Path::new("target/test-state")));
        assert!(is_cargo_shared_test_state(Path::new(
            "/repo/target/test-state"
        )));
        assert!(!is_cargo_shared_test_state(Path::new(
            "/tmp/isolated-state"
        )));
        assert!(!is_cargo_shared_test_state(Path::new("/tmp/test-state")));
    }

    #[test]
    fn new_cache_sets_expected_page_size_and_preserves_existing() {
        let dir = tempfile::tempdir().unwrap();
        let fresh_path = dir.path().join("fresh_cache.db");
        let fresh = EmbedCache::open(&fresh_path, CacheConfig::default()).unwrap();
        let page_size: i64 = fresh
            .conn
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap();
        let expected = crate::store::preferred_page_size(0, false).unwrap_or(4096);
        assert_eq!(page_size, expected);
        drop(fresh);

        // Pre-existing 4 KB cache with user_version == CACHE_SCHEMA_VERSION stays 4 KB.
        let existing_path = dir.path().join("existing_cache.db");
        {
            let seed = Connection::open(&existing_path).unwrap();
            seed.pragma_update(None, "page_size", 4096_i64).unwrap();
            seed.execute_batch(SCHEMA_SQL).unwrap();
            seed.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)
                .unwrap();
        }
        let reopened = EmbedCache::open(&existing_path, CacheConfig::default()).unwrap();
        let existing_page_size: i64 = reopened
            .conn
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap();
        assert_eq!(existing_page_size, 4096);
    }

    #[test]
    fn try_get_batch_lru_update_uses_primary_key_lookup_and_preserves_order() {
        let dir = tempfile::tempdir().unwrap();
        let cache = EmbedCache::open(
            &dir.path().join("lru_pk.db"),
            CacheConfig {
                max_entries: 5,
                max_bytes: 1024 * 1024,
            },
        )
        .unwrap();
        let mut plan_stmt = cache
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                EmbedCache::TOUCH_LAST_USED_SQL
            ))
            .unwrap();
        let plan: Vec<String> = plan_stmt
            .query_map(params![1i64, "m", "k"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !plan
                .iter()
                .any(|s| s.contains("CORRELATED") || s.contains("json_each")),
            "LRU touch SQL must use primary-key UPDATE loop without correlated json_each: {plan:?}"
        );

        let vec = unit_blob(12, 1);
        let entries: Vec<(&str, &[u8])> = vec![
            ("k1", &vec),
            ("k2", &vec),
            ("k3", &vec),
            ("k4", &vec),
            ("k5", &vec),
        ];
        cache.put_batch("m", "r", 12, &entries).unwrap();
        assert!(cache.needs_recency_touch());

        let hits = cache
            .try_get_batch("m", "r", 12, &["k3", "k1", "k4"])
            .unwrap();
        assert_eq!(hits.hits.len(), 3);
        let last_used = |k: &str| -> i64 {
            cache
                .conn
                .query_row(
                    "SELECT last_used FROM embed_cache WHERE model_sha256='m' AND content_key=?1",
                    [k],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert!(last_used("k3") < last_used("k1"));
        assert!(last_used("k1") < last_used("k4"));
    }
}
