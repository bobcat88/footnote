//! Opt-in, generation-bound resident retrieval snapshot prototype (#733).
//!
//! All snapshot components (SQLite `data_version`, embedding/corpus/rebuild fingerprints,
//! lexical sequence marker, privacy-scoped eligible chunk IDs, dense `Arc<Matrix>`, and
//! aligned `Arc<Verified>`) are built inside a single `DEFERRED` SQLite read transaction
//! and published atomically as an immutable [`Arc<ResidentSnapshot>`].
//!
//! Disabled by default ([`SnapshotConfig::default`]) for explicit one-switch rollback.

use super::super::quant::{blob_i8, check_blob};
use super::super::rebuild::rebuild_fingerprint;
use super::super::{chunk_signature_matches, chunk_text, record_signature};
use super::{
    ConnStateKey, CorpusState, EmbeddingFingerprint, Matrix, SigStore, Verified, conn_state_key,
    corpus_state, db_application_id, embedding_fingerprint, next_tick,
};
use anyhow::{Result, bail};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Default total byte budget for [`SnapshotCache`] (64 MiB).
pub(in crate::semantic) const DEFAULT_SNAPSHOT_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Default entry count cap for the opt-in [`SnapshotCache`].
const DEFAULT_SNAPSHOT_MAX_ENTRIES: usize = 8;

/// Copy of the corpus/embedding rebuild fingerprint stored on [`ResidentSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::semantic) struct SnapshotRebuildFingerprint {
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

/// Configuration for [`SnapshotCache`]. Defaults to `enabled: false` (explicit rollback switch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::semantic) struct SnapshotConfig {
    pub(in crate::semantic) enabled: bool,
    pub(in crate::semantic) max_entries: usize,
    pub(in crate::semantic) max_bytes: usize,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_entries: DEFAULT_SNAPSHOT_MAX_ENTRIES,
            max_bytes: DEFAULT_SNAPSHOT_MAX_BYTES,
        }
    }
}

/// Explicit privacy and workspace boundary bound into [`SnapshotKey`].
///
/// - [`PrivacyScope::Public`]: indexed chunks satisfying [`crate::store::public_chunk_sql()`];
///   personal-memory chunk IDs and vectors are excluded from `eligible_chunk_ids`, `matrix`, and
///   `verified` so a public snapshot never holds or leaks personal data.
/// - [`PrivacyScope::Personal`]: isolated personal/workspace scope. When `workspace` is non-empty,
///   only indexed chunks with `sources.root = workspace` are eligible. When `workspace` is empty,
///   only indexed personal-memory chunks are eligible. Different workspace names never share an
///   entry and never share an entry with [`PrivacyScope::Public`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub(in crate::semantic) enum PrivacyScope {
    Public,
    Personal { workspace: String },
}

/// Cache key binding canonical DB path, `application_id`, model identity, and privacy scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(in crate::semantic) struct SnapshotKey {
    pub(in crate::semantic) db_path_canon: PathBuf,
    pub(in crate::semantic) application_id: i64,
    pub(in crate::semantic) model_identity: String,
    pub(in crate::semantic) privacy_scope: PrivacyScope,
}

/// Why a snapshot lookup fell back to lexical retrieval instead of serving resident state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::semantic) enum FallbackReason {
    Disabled,
    InMemoryDb,
    ActiveTransaction,
    SchemaUnavailable,
    BudgetExceeded,
    Poisoned,
    BusyOrError(String),
    UncertainState(String),
}

impl fmt::Display for FallbackReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => write!(f, "resident snapshot cache disabled"),
            Self::InMemoryDb => write!(f, "in-memory or unnamed database is not cached"),
            Self::ActiveTransaction => {
                write!(f, "connection has an active transaction; refusing publish")
            }
            Self::SchemaUnavailable => write!(f, "required corpus or embedding tables missing"),
            Self::BudgetExceeded => write!(f, "snapshot exceeds configured memory budget"),
            Self::Poisoned => write!(f, "snapshot cache lock poisoned"),
            Self::BusyOrError(msg) => write!(f, "database read error: {msg}"),
            Self::UncertainState(msg) => write!(f, "uncertain database state: {msg}"),
        }
    }
}

/// Result of querying [`SnapshotCache`].
#[allow(dead_code)]
pub(in crate::semantic) enum SnapshotLookup {
    Hit(Arc<ResidentSnapshot>),
    FallbackLexical { reason: FallbackReason },
}

#[allow(dead_code)]
impl SnapshotLookup {
    pub(in crate::semantic) fn is_hit(&self) -> bool {
        matches!(self, Self::Hit(_))
    }

    pub(in crate::semantic) fn snapshot(&self) -> Option<&Arc<ResidentSnapshot>> {
        match self {
            Self::Hit(s) => Some(s),
            Self::FallbackLexical { .. } => None,
        }
    }

    pub(in crate::semantic) fn fallback_reason(&self) -> Option<&FallbackReason> {
        match self {
            Self::Hit(_) => None,
            Self::FallbackLexical { reason } => Some(reason),
        }
    }
}

/// Immutable, single-generation retrieval snapshot built in one `DEFERRED` read transaction.
#[allow(dead_code)]
pub(in crate::semantic) struct ResidentSnapshot {
    pub(in crate::semantic) key: SnapshotKey,
    pub(in crate::semantic) snapshot_generation: u64,
    pub(in crate::semantic) data_version: i64,
    pub(in crate::semantic) writer_total_changes: u64,
    pub(in crate::semantic) embedding_generation: i64,
    pub(in crate::semantic) embedding_fp: EmbeddingFingerprint,
    pub(in crate::semantic) corpus_state: CorpusState,
    pub(in crate::semantic) rebuild_fp: SnapshotRebuildFingerprint,
    pub(in crate::semantic) lexical_seq: i64,
    pub(in crate::semantic) eligible_chunk_ids: HashSet<i64>,
    pub(in crate::semantic) matrix: Arc<Matrix>,
    pub(in crate::semantic) verified: Arc<Verified>,
    pub(in crate::semantic) estimated_bytes: usize,
}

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

impl ResidentSnapshot {
    /// Conservative estimate of heap memory retained by this snapshot.
    pub(in crate::semantic) fn estimate_bytes(
        key: &SnapshotKey,
        eligible_chunk_ids: &HashSet<i64>,
        matrix: &Matrix,
        verified: &Verified,
    ) -> usize {
        let key_bytes = key
            .db_path_canon
            .as_os_str()
            .len()
            .saturating_add(key.model_identity.capacity())
            .saturating_add(match &key.privacy_scope {
                PrivacyScope::Public => 0,
                PrivacyScope::Personal { workspace } => workspace.capacity(),
            });
        let eligible_bytes = eligible_chunk_ids
            .capacity()
            .saturating_mul(std::mem::size_of::<i64>().saturating_add(1));
        std::mem::size_of::<Self>()
            .saturating_add(key_bytes)
            .saturating_add(eligible_bytes)
            .saturating_add(estimate_matrix_bytes(matrix))
            .saturating_add(estimate_verified_bytes(verified))
    }
}

/// Snapshot cache counters for diagnostics and benchmarks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::semantic) struct SnapshotStats {
    pub(in crate::semantic) entries: usize,
    pub(in crate::semantic) total_bytes: usize,
    pub(in crate::semantic) hits: u64,
    pub(in crate::semantic) misses: u64,
    pub(in crate::semantic) builds: u64,
    pub(in crate::semantic) invalidations: u64,
    pub(in crate::semantic) evictions: u64,
    pub(in crate::semantic) fallbacks: u64,
}

struct SnapshotEntry {
    used: u64,
    conn_check: ConnStateKey,
    snapshot: Arc<ResidentSnapshot>,
}

struct CacheState {
    config: SnapshotConfig,
    map: HashMap<SnapshotKey, SnapshotEntry>,
    total_bytes: usize,
    next_generation: u64,
    epoch: u64,
    hits: u64,
    misses: u64,
    builds: u64,
    invalidations: u64,
    evictions: u64,
    fallbacks: u64,
}

impl CacheState {
    fn new(config: SnapshotConfig) -> Self {
        Self {
            config,
            map: HashMap::new(),
            total_bytes: 0,
            next_generation: 1,
            epoch: 0,
            hits: 0,
            misses: 0,
            builds: 0,
            invalidations: 0,
            evictions: 0,
            fallbacks: 0,
        }
    }

    fn remove_key(&mut self, key: &SnapshotKey) -> bool {
        if let Some(removed) = self.map.remove(key) {
            self.total_bytes = self
                .total_bytes
                .saturating_sub(removed.snapshot.estimated_bytes);
            true
        } else {
            false
        }
    }

    fn remove_db(&mut self, db_path_canon: &Path, application_id: i64) -> usize {
        let stale_keys: Vec<SnapshotKey> = self
            .map
            .keys()
            .filter(|k| k.db_path_canon == db_path_canon && k.application_id == application_id)
            .cloned()
            .collect();
        let count = stale_keys.len();
        for k in stale_keys {
            let _ = self.remove_key(&k);
        }
        if count > 0 {
            self.epoch = self.epoch.saturating_add(1);
            self.invalidations = self.invalidations.saturating_add(count as u64);
        }
        count
    }

    fn evict_for(&mut self, incoming_bytes: usize) {
        let max_entries = self.config.max_entries;
        let max_bytes = self.config.max_bytes;
        while self.map.len() >= max_entries
            || self.total_bytes.saturating_add(incoming_bytes) > max_bytes
        {
            let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if self.remove_key(&oldest) {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
    }

    fn evict_to_budget(&mut self) {
        let max_entries = self.config.max_entries;
        let max_bytes = self.config.max_bytes;
        while self.map.len() > max_entries || self.total_bytes > max_bytes {
            let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if self.remove_key(&oldest) {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
    }

    fn clear_entries(&mut self) {
        self.map.clear();
        self.total_bytes = 0;
        self.epoch = self.epoch.saturating_add(1);
    }

    fn stats(&self) -> SnapshotStats {
        SnapshotStats {
            entries: self.map.len(),
            total_bytes: self.total_bytes,
            hits: self.hits,
            misses: self.misses,
            builds: self.builds,
            invalidations: self.invalidations,
            evictions: self.evictions,
            fallbacks: self.fallbacks,
        }
    }
}

/// Thread-safe, opt-in LRU cache of coherent [`ResidentSnapshot`] values.
///
/// Warm hits take only the short `state` mutex and return an `Arc<ResidentSnapshot>` without
/// blocking on cold builds. Rebuilds are serialized by `build_gate` so an older snapshot can
/// never overwrite a newer one, and existing `Arc` holders always observe a single complete
/// generation.
pub(in crate::semantic) struct SnapshotCache {
    state: Mutex<CacheState>,
    build_gate: Mutex<()>,
}

impl Default for SnapshotCache {
    fn default() -> Self {
        Self::new(SnapshotConfig::default())
    }
}

#[allow(dead_code)]
impl SnapshotCache {
    pub(in crate::semantic) fn new(config: SnapshotConfig) -> Self {
        Self {
            state: Mutex::new(CacheState::new(config)),
            build_gate: Mutex::new(()),
        }
    }

    pub(in crate::semantic) fn config(&self) -> SnapshotConfig {
        self.state
            .lock()
            .map(|g| g.config)
            .unwrap_or_else(|_| SnapshotConfig::default())
    }

    pub(in crate::semantic) fn is_enabled(&self) -> bool {
        self.config().enabled
    }

    /// Update configuration dynamically. Disabling clears all resident snapshots immediately;
    /// shrinking `max_entries` or `max_bytes` evicts least-recently-used entries to fit.
    pub(in crate::semantic) fn set_config(&self, config: SnapshotConfig) {
        if let Ok(mut g) = self.state.lock() {
            g.config = config;
            if !config.enabled || config.max_entries == 0 || config.max_bytes == 0 {
                g.clear_entries();
            } else {
                g.evict_to_budget();
            }
        }
    }

    pub(in crate::semantic) fn clear(&self) {
        if let Ok(mut g) = self.state.lock() {
            g.clear_entries();
        }
    }

    pub(in crate::semantic) fn invalidate_db(
        &self,
        db_path_canon: &Path,
        application_id: i64,
    ) -> usize {
        self.state
            .lock()
            .map(|mut g| g.remove_db(db_path_canon, application_id))
            .unwrap_or(0)
    }

    pub(in crate::semantic) fn stats(&self) -> SnapshotStats {
        self.state
            .lock()
            .map(|g| g.stats())
            .unwrap_or_else(|_| SnapshotStats::default())
    }

    fn record_fallback(&self, reason: FallbackReason) -> SnapshotLookup {
        if let Ok(mut g) = self.state.lock() {
            g.fallbacks = g.fallbacks.saturating_add(1);
        }
        SnapshotLookup::FallbackLexical { reason }
    }

    /// Look up a valid resident snapshot for `(c, model_identity, privacy_scope)`, or build and
    /// atomically publish a new one inside a single `DEFERRED` SQLite read transaction.
    ///
    /// Never returns stale or mixed-generation state: any disabled switch, in-memory DB, active
    /// transaction, schema gap, read/busy error, or budget overflow falls back cleanly to lexical.
    pub(in crate::semantic) fn lookup_or_build(
        &self,
        c: &Connection,
        model_identity: &str,
        privacy_scope: PrivacyScope,
    ) -> SnapshotLookup {
        let config = match self.state.lock() {
            Ok(g) => g.config,
            Err(_) => {
                return SnapshotLookup::FallbackLexical {
                    reason: FallbackReason::Poisoned,
                };
            }
        };
        if !config.enabled {
            return self.record_fallback(FallbackReason::Disabled);
        }
        if config.max_entries == 0 || config.max_bytes == 0 {
            return self.record_fallback(FallbackReason::BudgetExceeded);
        }
        if !c.is_autocommit() {
            return self.record_fallback(FallbackReason::ActiveTransaction);
        }
        let Some(raw_path) = c.path().filter(|p| !p.is_empty()) else {
            return self.record_fallback(FallbackReason::InMemoryDb);
        };
        let db_path_canon = match std::fs::canonicalize(raw_path) {
            Ok(p) => p,
            Err(err) => {
                return self.record_fallback(FallbackReason::UncertainState(format!(
                    "cannot canonicalize database path: {err}"
                )));
            }
        };
        let conn_check = match conn_state_key(c) {
            Ok(k) => k,
            Err(err) => {
                return self.record_fallback(FallbackReason::BusyOrError(err.to_string()));
            }
        };
        let application_id = match db_application_id(c) {
            Ok(id) => id,
            Err(err) => {
                return self.record_fallback(FallbackReason::BusyOrError(err.to_string()));
            }
        };
        let key = SnapshotKey {
            db_path_canon,
            application_id,
            model_identity: model_identity.to_string(),
            privacy_scope,
        };

        // Fast path: warm hit for this exact connection state (no SQL table scans).
        match self.state.lock() {
            Ok(mut g) => {
                if !g.config.enabled {
                    g.fallbacks = g.fallbacks.saturating_add(1);
                    return SnapshotLookup::FallbackLexical {
                        reason: FallbackReason::Disabled,
                    };
                }
                if let Some(entry) = g.map.get_mut(&key)
                    && entry.conn_check == conn_check
                {
                    entry.used = next_tick();
                    let snap = Arc::clone(&entry.snapshot);
                    g.hits = g.hits.saturating_add(1);
                    return SnapshotLookup::Hit(snap);
                }
                // Detect committed write on this connection token (same-conn `total_changes()` or
                // separate-conn `PRAGMA data_version`): drop all cached scopes for this DB so no
                // stale entry remains visible or resident.
                let saw_write = g.map.iter().any(|(k, e)| {
                    k.db_path_canon == key.db_path_canon
                        && k.application_id == key.application_id
                        && e.conn_check.0 == conn_check.0
                        && e.conn_check != conn_check
                });
                if saw_write {
                    let _ = g.remove_db(&key.db_path_canon, key.application_id);
                }
                g.misses = g.misses.saturating_add(1);
            }
            Err(_) => {
                return SnapshotLookup::FallbackLexical {
                    reason: FallbackReason::Poisoned,
                };
            }
        }

        // Serialized rebuild path (does not hold `self.state`, so warm `Arc` holders never block).
        let _build_guard = match self.build_gate.lock() {
            Ok(g) => g,
            Err(_) => {
                return self.record_fallback(FallbackReason::Poisoned);
            }
        };

        // Double-check after acquiring `build_gate`.
        let start_config = match self.state.lock() {
            Ok(mut g) => {
                if !g.config.enabled {
                    g.fallbacks = g.fallbacks.saturating_add(1);
                    return SnapshotLookup::FallbackLexical {
                        reason: FallbackReason::Disabled,
                    };
                }
                if let Some(entry) = g.map.get_mut(&key)
                    && entry.conn_check == conn_check
                {
                    entry.used = next_tick();
                    let snap = Arc::clone(&entry.snapshot);
                    g.hits = g.hits.saturating_add(1);
                    return SnapshotLookup::Hit(snap);
                }
                g.config
            }
            Err(_) => {
                return SnapshotLookup::FallbackLexical {
                    reason: FallbackReason::Poisoned,
                };
            }
        };

        if start_config.max_entries == 0 || start_config.max_bytes == 0 {
            return self.record_fallback(FallbackReason::BudgetExceeded);
        }

        let built = match build_snapshot_in_read_tx(c, &key, conn_check.2) {
            Ok(parts) => parts,
            Err(reason) => {
                if let Ok(mut g) = self.state.lock() {
                    let _ = g.remove_key(&key);
                    g.fallbacks = g.fallbacks.saturating_add(1);
                }
                return SnapshotLookup::FallbackLexical { reason };
            }
        };

        let estimated_bytes = ResidentSnapshot::estimate_bytes(
            &key,
            &built.eligible_chunk_ids,
            &built.matrix,
            &built.verified,
        );
        if estimated_bytes > start_config.max_bytes {
            if let Ok(mut g) = self.state.lock() {
                let _ = g.remove_key(&key);
                g.fallbacks = g.fallbacks.saturating_add(1);
            }
            return SnapshotLookup::FallbackLexical {
                reason: FallbackReason::BudgetExceeded,
            };
        }

        let post_check = match conn_state_key(c) {
            Ok(k) => k,
            Err(err) => {
                return self.record_fallback(FallbackReason::BusyOrError(err.to_string()));
            }
        };
        if post_check != conn_check {
            // Connection state changed between lookup start and transaction commit; do not publish
            // an ambiguous generation.
            if let Ok(mut g) = self.state.lock() {
                let _ = g.remove_db(&key.db_path_canon, key.application_id);
                g.fallbacks = g.fallbacks.saturating_add(1);
            }
            return SnapshotLookup::FallbackLexical {
                reason: FallbackReason::UncertainState(
                    "connection state changed during snapshot build".to_string(),
                ),
            };
        }

        // Atomic publish under `self.state`.
        let mut g = match self.state.lock() {
            Ok(g) => g,
            Err(_) => {
                return SnapshotLookup::FallbackLexical {
                    reason: FallbackReason::Poisoned,
                };
            }
        };
        if !g.config.enabled {
            g.fallbacks = g.fallbacks.saturating_add(1);
            return SnapshotLookup::FallbackLexical {
                reason: FallbackReason::Disabled,
            };
        }
        if g.config.max_entries == 0 || estimated_bytes > g.config.max_bytes {
            let _ = g.remove_key(&key);
            g.fallbacks = g.fallbacks.saturating_add(1);
            return SnapshotLookup::FallbackLexical {
                reason: FallbackReason::BudgetExceeded,
            };
        }

        let generation = g.next_generation;
        g.next_generation = g.next_generation.saturating_add(1);
        let snapshot = Arc::new(ResidentSnapshot {
            key: key.clone(),
            snapshot_generation: generation,
            data_version: built.data_version,
            writer_total_changes: built.writer_total_changes,
            embedding_generation: built.embedding_fp.generation,
            embedding_fp: built.embedding_fp,
            corpus_state: built.corpus_state,
            rebuild_fp: built.rebuild_fp,
            lexical_seq: built.lexical_seq,
            eligible_chunk_ids: built.eligible_chunk_ids,
            matrix: built.matrix,
            verified: built.verified,
            estimated_bytes,
        });

        let _ = g.remove_key(&key);
        g.evict_for(estimated_bytes);
        g.total_bytes = g.total_bytes.saturating_add(estimated_bytes);
        g.builds = g.builds.saturating_add(1);
        g.epoch = g.epoch.saturating_add(1);
        g.map.insert(
            key,
            SnapshotEntry {
                used: next_tick(),
                conn_check: post_check,
                snapshot: Arc::clone(&snapshot),
            },
        );
        SnapshotLookup::Hit(snapshot)
    }
}

struct SnapshotParts {
    data_version: i64,
    writer_total_changes: u64,
    embedding_fp: EmbeddingFingerprint,
    corpus_state: CorpusState,
    rebuild_fp: SnapshotRebuildFingerprint,
    lexical_seq: i64,
    eligible_chunk_ids: HashSet<i64>,
    matrix: Arc<Matrix>,
    verified: Arc<Verified>,
}

fn has_required_tables(c: &Connection) -> Result<bool> {
    for table in ["embeddings", "chunks", "sources", "records", "memories"] {
        if !crate::store::table_exists(c, table)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn lexical_sequence(c: &Connection) -> Result<i64> {
    Ok(c.query_row(
        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='chunks'),0)",
        [],
        |r| r.get(0),
    )?)
}

fn load_eligible_chunks_and_verify(
    c: &Connection,
    identity: &str,
    scope: &PrivacyScope,
    embedding_fp: &EmbeddingFingerprint,
) -> Result<(HashSet<i64>, Arc<Matrix>, Arc<Verified>)> {
    // 1. Collect all eligible live chunk rows for `scope` along with their verification metadata.
    struct ChunkMeta {
        sha256: String,
        revision: i64,
        heading: String,
        text: String,
    }
    let mut eligible_chunks: HashMap<i64, ChunkMeta> = HashMap::new();
    match scope {
        PrivacyScope::Public => {
            let public = crate::store::public_chunk_sql();
            let mut stmt = c.prepare(&format!(
                "SELECT c.id,s.sha256,s.revision,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' AND {public}"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                eligible_chunks.insert(
                    id,
                    ChunkMeta {
                        sha256: r.get(1)?,
                        revision: r.get(2)?,
                        heading: r.get(3)?,
                        text: r.get(4)?,
                    },
                );
            }
        }
        PrivacyScope::Personal { workspace } => {
            if workspace.is_empty() {
                let public = crate::store::public_chunk_sql();
                let mut stmt = c.prepare(&format!(
                    "SELECT c.id,s.sha256,s.revision,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' AND NOT ({public})"
                ))?;
                let mut rows = stmt.query([])?;
                while let Some(r) = rows.next()? {
                    let id: i64 = r.get(0)?;
                    eligible_chunks.insert(
                        id,
                        ChunkMeta {
                            sha256: r.get(1)?,
                            revision: r.get(2)?,
                            heading: r.get(3)?,
                            text: r.get(4)?,
                        },
                    );
                }
            } else {
                let mut stmt = c.prepare(
                    "SELECT c.id,s.sha256,s.revision,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' AND s.root=?1",
                )?;
                let mut rows = stmt.query([workspace])?;
                while let Some(r) = rows.next()? {
                    let id: i64 = r.get(0)?;
                    eligible_chunks.insert(
                        id,
                        ChunkMeta {
                            sha256: r.get(1)?,
                            revision: r.get(2)?,
                            heading: r.get(3)?,
                            text: r.get(4)?,
                        },
                    );
                }
            }
        }
    }

    // 2. Collect live records and their expected signatures.
    let mut record_sigs: HashMap<i64, String> = HashMap::new();
    let mut record_stmt = c.prepare("SELECT id,payload_sha256,revision FROM records")?;
    let mut record_rows = record_stmt.query([])?;
    while let Some(r) = record_rows.next()? {
        let id: i64 = r.get(0)?;
        let sha = r.get_ref(1)?.as_str()?;
        let rev: i64 = r.get(2)?;
        record_sigs.insert(id, record_signature(sha, rev));
    }

    // 3. Stream stored vectors for `identity`, retaining ONLY rows eligible for `scope` (never
    // holding out-of-scope personal chunk IDs or vectors in a public snapshot).
    let cap = usize::try_from(embedding_fp.total)
        .unwrap_or(0)
        .min(eligible_chunks.len().saturating_add(record_sigs.len()));
    let mut m = Matrix {
        dim: 0,
        keys: Vec::with_capacity(cap),
        sigs: SigStore::with_capacity(cap),
        scale: Vec::with_capacity(cap),
        q: Vec::new(),
    };
    let mut current = Vec::with_capacity(cap);

    let mut emb_stmt = c.prepare(
        "SELECT kind,id,signature,vector FROM embeddings WHERE model=?1 ORDER BY kind,id",
    )?;
    let mut emb_rows = emb_stmt.query([identity])?;
    while let Some(r) = emb_rows.next()? {
        let kind = r.get_ref(0)?.as_str()?;
        let id: i64 = r.get(1)?;
        let is_record = kind == "record";
        let is_current = if is_record {
            let Some(expected_sig) = record_sigs.get(&id) else {
                continue;
            };
            let sig = r.get_ref(2)?.as_str()?;
            sig == expected_sig
        } else {
            let Some(meta) = eligible_chunks.get(&id) else {
                continue;
            };
            let sig = r.get_ref(2)?.as_str()?;
            let text = chunk_text(&meta.heading, &meta.text);
            chunk_signature_matches(sig, &text, &meta.sha256, meta.revision)
        };
        let sig = r.get_ref(2)?.as_str()?;
        let blob = r.get_ref(3)?.as_blob()?;
        let scale = check_blob(blob)?;
        if m.dim == 0 {
            m.dim = blob.len().saturating_sub(4);
            m.q.reserve(cap.saturating_mul(m.dim));
        } else if blob.len().saturating_sub(4) != m.dim {
            bail!("corrupt derived vector; rebuild embeddings");
        }
        m.keys.push((u8::from(is_record), id));
        m.sigs.push(sig);
        m.scale.push(scale);
        m.q.extend_from_slice(blob_i8(blob));
        current.push(is_current);
    }

    let eligible_chunk_ids: HashSet<i64> = eligible_chunks.keys().copied().collect();
    let verified = Verified {
        current,
        chunks: eligible_chunk_ids.clone(),
        records: record_sigs.into_keys().collect(),
    };
    Ok((eligible_chunk_ids, Arc::new(m), Arc::new(verified)))
}

fn build_snapshot_in_read_tx(
    c: &Connection,
    key: &SnapshotKey,
    writer_total_changes: u64,
) -> std::result::Result<SnapshotParts, FallbackReason> {
    let tx = Transaction::new_unchecked(c, TransactionBehavior::Deferred)
        .map_err(|e| FallbackReason::BusyOrError(e.to_string()))?;

    // First SQL SELECT acquires SQLite's shared read snapshot for the whole DEFERRED transaction.
    let tables_ok =
        has_required_tables(&tx).map_err(|e| FallbackReason::BusyOrError(e.to_string()))?;
    if !tables_ok {
        let _ = tx.rollback();
        return Err(FallbackReason::SchemaUnavailable);
    }

    let embedding_fp = embedding_fingerprint(&tx, &key.model_identity)
        .map_err(|e| FallbackReason::BusyOrError(e.to_string()))?;
    let data_version: i64 = tx
        .pragma_query_value(None, "data_version", |r| r.get(0))
        .map_err(|e| FallbackReason::BusyOrError(e.to_string()))?;
    let app_id_in_tx =
        db_application_id(&tx).map_err(|e| FallbackReason::BusyOrError(e.to_string()))?;
    if app_id_in_tx != key.application_id {
        let _ = tx.rollback();
        return Err(FallbackReason::UncertainState(
            "database application_id changed while opening snapshot".to_string(),
        ));
    }
    let corpus_state = corpus_state(&tx).map_err(|e| FallbackReason::BusyOrError(e.to_string()))?;
    let rfp = rebuild_fingerprint(&tx, &key.model_identity)
        .map_err(|e| FallbackReason::BusyOrError(e.to_string()))?;
    let rebuild_fp = SnapshotRebuildFingerprint {
        live_chunks: rfp.live_chunks,
        max_chunk_id: rfp.max_chunk_id,
        chunk_seq: rfp.chunk_seq,
        source_count: rfp.source_count,
        source_rev: rfp.source_rev,
        record_count: rfp.record_count,
        max_record_id: rfp.max_record_id,
        record_rev: rfp.record_rev,
        emb_chunks: rfp.emb_chunks,
        max_emb_chunk_id: rfp.max_emb_chunk_id,
        emb_records: rfp.emb_records,
        max_emb_record_id: rfp.max_emb_record_id,
    };
    let lexical_seq =
        lexical_sequence(&tx).map_err(|e| FallbackReason::BusyOrError(e.to_string()))?;

    let (eligible_chunk_ids, matrix, verified) = load_eligible_chunks_and_verify(
        &tx,
        &key.model_identity,
        &key.privacy_scope,
        &embedding_fp,
    )
    .map_err(|e| FallbackReason::BusyOrError(e.to_string()))?;

    // Cleanly close the read view before publishing.
    tx.commit()
        .map_err(|e| FallbackReason::BusyOrError(e.to_string()))?;

    Ok(SnapshotParts {
        data_version,
        writer_total_changes,
        embedding_fp,
        corpus_state,
        rebuild_fp,
        lexical_seq,
        eligible_chunk_ids,
        matrix,
        verified,
    })
}
