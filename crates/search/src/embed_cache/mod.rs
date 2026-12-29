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

/// Version 2 stores `embed_cache` `WITHOUT ROWID` with a covering LRU index (#965).
const CACHE_SCHEMA_VERSION: i64 = 2;
const LOOKUP_CHUNK: usize = 500;
const EVICT_BATCH: usize = 256;
/// Free pages above which (and above a quarter of the file) opening the cache reclaims them.
const RECLAIM_FREE_PAGES: i64 = 256;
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
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_embed_cache_lru
    ON embed_cache(last_used ASC, model_sha256 ASC, content_key ASC, bytes);
";

const EVICT_CANDIDATES_SQL: &str = "SELECT model_sha256, content_key, bytes FROM embed_cache
    ORDER BY last_used ASC, model_sha256 ASC, content_key ASC LIMIT ?1";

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

/// Classification of one `content_key, recipe, dim, vector, checksum` row against the lookup key.
enum RowStatus<'r> {
    Hit(&'r [u8]),
    RecipeMismatch,
    Corrupt,
}

/// Classify one `content_key, recipe, dim, vector, checksum` row for this model, recipe and
/// dimension. A different recipe string with valid column types is a normal miss, not corruption.
fn classify_row<'r>(
    row: &'r rusqlite::Row<'_>,
    model_sha256: &str,
    recipe: &str,
    expected_dim: usize,
) -> RowStatus<'r> {
    let Some(key) = row.get_ref(0).ok().and_then(|v| v.as_str().ok()) else {
        return RowStatus::Corrupt;
    };
    let Some(row_recipe) = row.get_ref(1).ok().and_then(|v| v.as_str().ok()) else {
        return RowStatus::Corrupt;
    };
    let Ok(row_dim) = row.get::<_, i64>(2) else {
        return RowStatus::Corrupt;
    };
    let Some(blob) = row.get_ref(3).ok().and_then(|v| v.as_blob().ok()) else {
        return RowStatus::Corrupt;
    };
    let Some(stored_checksum) = row.get_ref(4).ok().and_then(|v| v.as_blob().ok()) else {
        return RowStatus::Corrupt;
    };
    if row_recipe != recipe {
        return RowStatus::RecipeMismatch;
    }
    let valid = row_dim == expected_dim as i64
        && stored_checksum == entry_checksum(model_sha256, key, blob).as_slice()
        && validate_vector_blob(blob, expected_dim).is_ok();
    if valid {
        RowStatus::Hit(blob)
    } else {
        RowStatus::Corrupt
    }
}

#[derive(Debug)]
struct MissingSchemaError(rusqlite::Error);

impl std::fmt::Display for MissingSchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "verify embedding cache schema: {}", self.0)
    }
}

impl std::error::Error for MissingSchemaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

fn is_missing_schema_error(err: &rusqlite::Error) -> bool {
    let (code, msg) = match err {
        rusqlite::Error::SqliteFailure(code, Some(msg)) => (code, msg.as_str()),
        rusqlite::Error::SqlInputError { error, msg, .. } => (error, msg.as_str()),
        _ => return false,
    };
    if code.code != ErrorCode::Unknown {
        return false;
    }
    let msg = msg.to_ascii_lowercase();
    msg.contains("no such table:")
        || msg.contains("no such column:")
        || msg.contains("no such index:")
}

fn is_migration_schema_error(err: &rusqlite::Error) -> bool {
    if is_missing_schema_error(err) {
        return true;
    }
    match err.sqlite_error_code() {
        Some(ErrorCode::ConstraintViolation | ErrorCode::TypeMismatch) => true,
        Some(ErrorCode::Unknown) => {
            let msg = match err {
                rusqlite::Error::SqliteFailure(_, Some(msg)) => msg.as_str(),
                rusqlite::Error::SqlInputError { msg, .. } => msg.as_str(),
                _ => return false,
            }
            .to_ascii_lowercase();
            msg.contains("has no column named")
                || msg.contains("already another table or index with this name")
                || msg.contains("already exists")
        }
        _ => false,
    }
}

fn is_recoverable_open_error(err: &anyhow::Error) -> bool {
    is_corruption_error(err)
        || err
            .chain()
            .any(|cause| cause.downcast_ref::<MissingSchemaError>().is_some())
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
    if footnote_core::no_links(path).is_err() {
        return;
    }
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm"] {
        let mut s = path.as_os_str().to_os_string();
        s.push(suffix);
        let sidecar = PathBuf::from(s);
        if footnote_core::no_links(&sidecar).is_ok() {
            let _ = std::fs::remove_file(sidecar);
        }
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

/// Create the current schema. A version 1 table keeps its entries; any other version starts empty.
fn upgrade_schema(tx: &Connection, version: i64) -> Result<()> {
    let keep_v1 = version == 1
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='embed_cache')",
            [],
            |r| r.get::<_, bool>(0),
        )?;
    if keep_v1 {
        let migrate = || -> rusqlite::Result<()> {
            tx.execute_batch(
                "DROP INDEX IF EXISTS idx_embed_cache_lru;
                 ALTER TABLE embed_cache RENAME TO embed_cache_v1;",
            )?;
            tx.execute_batch(SCHEMA_SQL)?;
            tx.execute_batch(
                "INSERT INTO embed_cache(model_sha256,content_key,recipe,dim,vector,checksum,bytes,last_used)
                 SELECT model_sha256,content_key,recipe,dim,vector,checksum,bytes,last_used FROM embed_cache_v1;
                 DROP TABLE embed_cache_v1;",
            )?;
            Ok(())
        };
        if let Err(err) = migrate() {
            if is_migration_schema_error(&err) {
                return Err(anyhow::Error::new(MissingSchemaError(err)));
            }
            return Err(err.into());
        }
    } else {
        if version != 0 {
            tx.execute_batch("DROP TABLE IF EXISTS embed_cache; DROP TABLE IF EXISTS cache_meta;")?;
        }
        tx.execute_batch(SCHEMA_SQL)?;
        write_meta(tx, 0, 0, 0)?;
    }
    tx.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)?;
    Ok(())
}

/// Run an `incremental_vacuum` to the end: SQLite frees one page per step, and `execute_batch` steps only once.
fn drain_vacuum(conn: &Connection, sql: &str) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

/// Whether enough of the file is free pages to be worth a vacuum.
fn mostly_free(conn: &Connection) -> rusqlite::Result<bool> {
    let free: i64 = conn.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
    let pages: i64 = conn.pragma_query_value(None, "page_count", |r| r.get(0))?;
    Ok(free > RECLAIM_FREE_PAGES && free > pages / 4)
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
    conn.set_prepared_statement_cache_capacity(64);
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
                upgrade_schema(tx, version)?;
            }
            Ok(())
        })?;
        // Give back the pages of a migrated version 1 table.
        let _ = drain_vacuum(&conn, "PRAGMA incremental_vacuum");
    }
    // A valid page-one version says nothing about the schema or the other B-trees.
    // Step each access path without scanning every vector or taking a migration write lock.
    for probe in [
        "SELECT key,value FROM cache_meta WHERE key='seq'",
        "SELECT model_sha256,content_key,recipe,dim,vector,checksum,bytes,last_used FROM embed_cache NOT INDEXED LIMIT 1",
        "SELECT content_key FROM embed_cache WHERE model_sha256='' AND content_key=''",
        "SELECT last_used FROM embed_cache INDEXED BY idx_embed_cache_lru LIMIT 1",
    ] {
        if let Err(err) = conn.prepare(probe).and_then(|mut s| s.exists([])) {
            if is_missing_schema_error(&err) {
                return Err(anyhow::Error::new(MissingSchemaError(err)));
            }
            return Err(anyhow::Error::new(err).context("verify embedding cache"));
        }
    }
    // A file that piled up free pages gives them back without waiting for a schema upgrade. Best effort: a busy
    // cache is left for a later open.
    if mostly_free(&conn).unwrap_or(false) {
        let _ = drain_vacuum(&conn, "PRAGMA incremental_vacuum");
    }
    Ok(EmbedCache {
        path: path.to_path_buf(),
        conn,
        config,
    })
}

impl EmbedCache {
    /// Open or create the cache at `path`. If the existing file is corrupt SQLite data or is
    /// missing required schema objects (table/column/index), removes it and recreates a clean
    /// cache once (fail-open recovery). Never deletes or recreates on busy, locked, permission,
    /// or I/O errors.
    pub fn open(path: &Path, config: CacheConfig) -> Result<Self> {
        match open_inner(path, config) {
            Ok(cache) => Ok(cache),
            Err(err) if is_recoverable_open_error(&err) => {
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
    /// Fails open cleanly: corrupt entries are ignored (counted in `corrupt` and purged
    /// best-effort), recipe mismatches are treated as normal misses without purging, and valid
    /// hits refresh their deterministic LRU sequence number.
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
                let key = row.get_ref(0).ok().and_then(|value| value.as_str().ok());
                match classify_row(row, model_sha256, recipe, expected_dim) {
                    RowStatus::Hit(blob) => {
                        if let Some(key) = key {
                            if let Some(&idx) = order.get(key) {
                                touched.push(idx);
                            }
                            out.hits.insert(key.to_owned(), blob.to_vec());
                        }
                    }
                    RowStatus::RecipeMismatch => {}
                    RowStatus::Corrupt => {
                        out.corrupt += 1;
                        corrupt_keys.extend(key.map(str::to_owned));
                    }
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
                    let mut recheck = tx.prepare_cached(
                        "SELECT content_key, recipe, dim, vector, checksum, bytes FROM embed_cache WHERE model_sha256=?1 AND content_key=?2",
                    )?;
                    let mut del = tx.prepare_cached(
                        "DELETE FROM embed_cache WHERE model_sha256=?1 AND content_key=?2",
                    )?;
                    for bad in &corrupt_keys {
                        // Another connection may have rewritten the row since the unlocked read (#890).
                        let still_bad = recheck
                            .query_row(params![model_sha256, bad], |r| {
                                Ok(matches!(
                                    classify_row(r, model_sha256, recipe, expected_dim),
                                    RowStatus::Corrupt
                                )
                                .then(|| r.get::<_, i64>(5).unwrap_or(0)))
                            })
                            .optional()?
                            .flatten();
                        if let Some(old_bytes) = still_bad {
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
            let mut existing = HashMap::new();
            let mut find_bytes = tx.prepare_cached(
                "SELECT content_key, bytes FROM embed_cache WHERE model_sha256=?1 AND content_key IN (SELECT value FROM json_each(?2))",
            )?;
            for chunk in entries.chunks(LOOKUP_CHUNK) {
                let keys: Vec<&str> = chunk.iter().map(|(key, _)| *key).collect();
                let keys_json = serde_json::to_string(&keys)?;
                let mut rows = find_bytes.query(params![model_sha256, keys_json])?;
                while let Some(row) = rows.next()? {
                    existing.insert(row.get::<_, String>(0)?, row.get::<_, i64>(1)?);
                }
            }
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
                let old_bytes = existing.insert(content_key.to_owned(), size as i64);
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
                let candidates: Vec<(String, String, u64)> = {
                    let mut stmt = tx.prepare_cached(EVICT_CANDIDATES_SQL)?;
                    stmt.query_map([EVICT_BATCH as i64], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)?.max(0) as u64))
                    })?
                    .collect::<rusqlite::Result<_>>()?
                };
                if candidates.is_empty() {
                    count = 0;
                    total_bytes = 0;
                    break;
                }
                let mut del = tx.prepare_cached(
                    "DELETE FROM embed_cache WHERE model_sha256=?1 AND content_key=?2",
                )?;
                for (model, key, b) in candidates {
                    if count <= self.config.max_entries && total_bytes <= self.config.max_bytes {
                        break;
                    }
                    del.execute(params![model, key])?;
                    count = count.saturating_sub(1);
                    total_bytes = total_bytes.saturating_sub(b);
                    evicted += 1;
                }
            }

            write_meta(tx, seq, count, total_bytes)?;
            Ok((written, evicted))
        })?;

        if evicted > 0 {
            let _ = drain_vacuum(&self.conn, "PRAGMA incremental_vacuum(64)");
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
mod tests;

#[cfg(test)]
mod batch_accounting_tests {
    use super::*;

    #[test]
    fn version_1_cache_migrates_with_its_entries_and_evicts_from_a_covering_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILENAME);
        let blob = crate::semantic::quantize_vector(&[1.0, 0.0]);
        let size = entry_size_bytes("m", "k", "r", &blob);
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                &SCHEMA_SQL
                    .replace(" WITHOUT ROWID", "")
                    .replace("content_key ASC, bytes)", "content_key ASC)"),
            )
            .unwrap();
            c.execute(
                "INSERT INTO embed_cache VALUES('m','k','r',2,?1,?2,?3,7)",
                params![
                    blob,
                    entry_checksum("m", "k", &blob).as_slice(),
                    size as i64
                ],
            )
            .unwrap();
            write_meta(&c, 7, 1, size).unwrap();
            c.pragma_update(None, "user_version", 1).unwrap();
        }
        let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
        assert_eq!(cache.get_batch("m", "r", 2, &["k"]).hits["k"], blob);
        assert_eq!(cache.stats().unwrap().entries, 1);
        assert!(cache.conn.prepare("SELECT rowid FROM embed_cache").is_err());
        let plan: Vec<String> = cache
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {EVICT_CANDIDATES_SQL}"))
            .unwrap()
            .query_map([1], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|s| s.contains("COVERING INDEX idx_embed_cache_lru"))
                && !plan.iter().any(|s| s.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }

    #[test]
    fn duplicate_keys_across_lookup_chunks_count_once() {
        let dir = tempfile::tempdir().unwrap();
        let cache =
            EmbedCache::open(&dir.path().join(CACHE_FILENAME), CacheConfig::default()).unwrap();
        let blob = crate::semantic::quantize_vector(&[1.0, 0.0]);
        let entries = vec![("same", blob.as_slice()); LOOKUP_CHUNK + 1];
        assert_eq!(
            cache.put_batch("model", "recipe", 2, &entries).unwrap(),
            LOOKUP_CHUNK + 1
        );
        let stats = cache.stats().unwrap();
        let (_, count, bytes) = read_meta(&cache.conn).unwrap();
        assert_eq!(count, 1);
        assert_eq!(stats.entries, 1);
        assert_eq!(bytes, stats.bytes);
    }

    #[test]
    fn existing_cache_drains_its_whole_freelist_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILENAME);
        drop(EmbedCache::open(&path, CacheConfig::default()).unwrap());
        let pages = |c: &Connection, name: &str| -> i64 {
            c.pragma_query_value(None, name, |r| r.get(0)).unwrap()
        };
        {
            let c = Connection::open(&path).unwrap();
            assert_eq!(pages(&c, "auto_vacuum"), 2);
            c.execute_batch(
                "CREATE TABLE junk(b BLOB);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<400)
                 INSERT INTO junk SELECT zeroblob(16384) FROM n;
                 DROP TABLE junk;",
            )
            .unwrap();
            assert!(pages(&c, "freelist_count") > 256);
        }
        let cache = EmbedCache::open(&path, CacheConfig::default()).unwrap();
        assert_eq!(pages(&cache.conn, "freelist_count"), 0);
    }

    #[test]
    fn damaged_version_1_cache_recreates_on_open() {
        let blob = crate::semantic::quantize_vector(&[1.0, 0.0]);
        for (name, setup_sql) in [
            (
                "missing_column",
                "CREATE TABLE embed_cache(model_sha256 TEXT, content_key TEXT);",
            ),
            (
                "null_constraint",
                "CREATE TABLE embed_cache(
                    model_sha256 TEXT,
                    content_key TEXT,
                    recipe TEXT,
                    dim INTEGER,
                    vector BLOB,
                    checksum BLOB,
                    bytes INTEGER,
                    last_used INTEGER
                );
                INSERT INTO embed_cache VALUES(NULL, 'k', 'r', 2, X'00', X'00', 1, 1);",
            ),
            (
                "stale_v1_table",
                "CREATE TABLE embed_cache(
                    model_sha256 TEXT NOT NULL,
                    content_key TEXT NOT NULL,
                    recipe TEXT NOT NULL,
                    dim INTEGER NOT NULL,
                    vector BLOB NOT NULL,
                    checksum BLOB NOT NULL,
                    bytes INTEGER NOT NULL,
                    last_used INTEGER NOT NULL
                );
                CREATE TABLE embed_cache_v1(x INTEGER);",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(CACHE_FILENAME);
            {
                let c = Connection::open(&path).unwrap();
                c.execute_batch(setup_sql).unwrap();
                c.pragma_update(None, "user_version", 1).unwrap();
            }
            let cache = EmbedCache::open(&path, CacheConfig::default())
                .unwrap_or_else(|e| panic!("{name}: expected recreate recovery, got {e:#}"));
            assert_eq!(cache.stats().unwrap().entries, 0, "{name}");
            assert_eq!(
                cache.put_batch("m", "r", 2, &[("k", &blob)]).unwrap(),
                1,
                "{name}"
            );
            assert_eq!(cache.get_batch("m", "r", 2, &["k"]).hits["k"], blob);
        }
    }
}
