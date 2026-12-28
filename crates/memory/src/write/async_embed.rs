// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Opt-in SQLite-backed async embedding queue for durable-first memory saves (#735).
//!
//! Default saves remain synchronous (`AsyncEmbedMode::Sync`) and never create or touch
//! `async_embed_queue`. When callers opt in with `AsyncEmbedMode::OptInAsync`, the save
//! transaction commits and `lexical::sync` runs first, then active saved chunk IDs are
//! idempotently enqueued for background embedding with bounded exponential backoff,
//! crash/restart reclamation, cancellation, and a drain-time liveness guard.

use anyhow::{Context, Result};
use footnote_search::semantic;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::SUPERSESSION_COSINE_THRESHOLD;
use crate::metadata::has_table;

pub const ASYNC_EMBED_QUEUE_TABLE: &str = "async_embed_queue";
/// Retention window for terminal `async_embed_queue` rows (`completed`, `failed`, `cancelled`, `dropped`).
pub const ASYNC_EMBED_TERMINAL_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;
/// Maximum number of expired terminal rows deleted per prune pass.
pub const ASYNC_EMBED_PRUNE_BATCH_LIMIT: usize = 512;

const ASYNC_EMBED_QUEUE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS async_embed_queue(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chunk_id INTEGER NOT NULL,
    source_id INTEGER NOT NULL,
    model_identity TEXT NOT NULL,
    batch_id TEXT NOT NULL,
    exclude_ids_json TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('pending','in_progress','completed','failed','cancelled','dropped')),
    attempts INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 3,
    next_retry_at INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    hints_json TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    started_at INTEGER,
    UNIQUE(chunk_id, model_identity)
);
CREATE INDEX IF NOT EXISTS async_embed_queue_status_retry
    ON async_embed_queue(status, next_retry_at, id);
CREATE INDEX IF NOT EXISTS async_embed_queue_model_status
    ON async_embed_queue(model_identity, status, chunk_id);
DROP INDEX IF EXISTS async_embed_queue_chunk;
CREATE INDEX IF NOT EXISTS async_embed_queue_batch
    ON async_embed_queue(batch_id, chunk_id);
";

const RECURRENCES_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_recurrences(
    source_id INTEGER NOT NULL REFERENCES sources(id),
    session_id TEXT NOT NULL,
    signal TEXT NOT NULL,
    seen_at INTEGER NOT NULL,
    PRIMARY KEY(source_id, session_id)
) WITHOUT ROWID;
DROP INDEX IF EXISTS memory_recurrences_by_source;
CREATE TABLE IF NOT EXISTS memory_guarded_at(
    source_id INTEGER PRIMARY KEY REFERENCES sources(id),
    sessions_at_guard INTEGER NOT NULL,
    guarded_at INTEGER NOT NULL
);";

pub(super) const PENDING_COUNT_SQL: &str = "SELECT COUNT(DISTINCT q.chunk_id)
             FROM async_embed_queue q
             CROSS JOIN chunks ch ON ch.id = q.chunk_id
             CROSS JOIN sources s ON s.id = ch.source_id
             WHERE q.model_identity IN (SELECT value FROM json_each(?1))
               AND q.status IN ('pending', 'in_progress')
               AND s.status = 'indexed'";

pub(super) const REQUEUE_FAILED_SQL: &str = "UPDATE async_embed_queue
             SET status = 'pending',
                 attempts = 0,
                 next_retry_at = 0,
                 started_at = NULL,
                 last_error = NULL,
                 updated_at = ?1
             WHERE status = 'failed'
               AND model_identity IN (SELECT value FROM json_each(?2))
               AND EXISTS (
                   SELECT 1
                   FROM chunks ch
                   JOIN sources s ON s.id = ch.source_id
                   WHERE ch.id = async_embed_queue.chunk_id
                     AND s.status = 'indexed'
               )";

static NEXT_BATCH_SEQ: AtomicU64 = AtomicU64::new(1);

/// Controls whether embeddings and dense supersession hints run synchronously after commit
/// or via the opt-in durable async queue (#735).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AsyncEmbedMode {
    /// Default synchronous embedding and enrichment immediately after commit.
    #[default]
    Sync,
    /// Opt-in SQLite-backed async embedding queue after durable commit and lexical sync.
    OptInAsync,
}

impl AsyncEmbedMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sync => "sync",
            Self::OptInAsync => "async",
        }
    }

    /// Parses `FOOTNOTE_MEMORY_ASYNC_EMBED`, falling back to `default` when unset or unrecognized.
    #[must_use]
    pub fn from_str_opt(raw: Option<&str>, default: Self) -> Self {
        match raw.map(str::trim) {
            Some(v)
                if v.eq_ignore_ascii_case("async")
                    || v == "1"
                    || v.eq_ignore_ascii_case("true")
                    || v.eq_ignore_ascii_case("on") =>
            {
                Self::OptInAsync
            }
            Some(v)
                if v.eq_ignore_ascii_case("sync")
                    || v == "0"
                    || v.eq_ignore_ascii_case("false")
                    || v.eq_ignore_ascii_case("off") =>
            {
                Self::Sync
            }
            _ => default,
        }
    }

    /// Mode for MCP `footnote_remember`: defaults to `OptInAsync` with `FOOTNOTE_MEMORY_ASYNC_EMBED=sync` rollback.
    #[must_use]
    pub fn for_mcp_from_env() -> Self {
        Self::from_str_opt(
            std::env::var("FOOTNOTE_MEMORY_ASYNC_EMBED").ok().as_deref(),
            Self::OptInAsync,
        )
    }

    /// Mode for CLI `footnote remember`: defaults to `Sync` so scripted `remember && search` never races.
    #[must_use]
    pub fn for_cli_from_env() -> Self {
        Self::from_str_opt(
            std::env::var("FOOTNOTE_MEMORY_ASYNC_EMBED").ok().as_deref(),
            Self::Sync,
        )
    }
}

/// Retry, backoff, and crash-recovery settings for the opt-in async embedding queue (#735).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncEmbedConfig {
    pub max_attempts: u32,
    pub base_backoff_secs: i64,
    pub max_backoff_secs: i64,
    pub stale_inflight_secs: i64,
    pub batch_limit: usize,
}

impl Default for AsyncEmbedConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_backoff_secs: 2,
            max_backoff_secs: 60,
            stale_inflight_secs: 300,
            batch_limit: 64,
        }
    }
}

/// Summary of an idempotent enqueue into `async_embed_queue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncEmbedEnqueueReport {
    pub queued_chunk_ids: Vec<i64>,
    pub enqueued_jobs: usize,
    pub deduplicated_jobs: usize,
    pub pending_count: usize,
    pub model_identities: Vec<String>,
}

/// Counts by queue state (`async_embed_queue`). All zeros when the opt-in table does not exist.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AsyncEmbedQueueCounts {
    pub pending: usize,
    pub in_progress: usize,
    pub completed: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub dropped: usize,
}

/// Outcome of draining due jobs from `async_embed_queue`.
#[derive(Debug, Clone, Default)]
pub struct AsyncEmbedDrainReport {
    pub claimed: usize,
    pub completed: usize,
    pub retried: usize,
    pub failed: usize,
    pub dropped: usize,
    pub skipped_backoff: usize,
    pub hints_by_chunk: HashMap<i64, Vec<Value>>,
    pub recurrences_recorded: usize,
}

struct ClaimedJob {
    id: i64,
    chunk_id: i64,
    model_identity: String,
    batch_id: String,
    exclude_ids_json: String,
    attempts: u32,
    max_attempts: u32,
}

struct ActiveChunkMeta {
    status: String,
    kind: String,
    scope: String,
    session: Option<String>,
}

pub(super) fn next_batch_id(saved_now: i64) -> String {
    let seq = NEXT_BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{saved_now}-{seq}")
}

/// Compute bounded exponential backoff in seconds for 1-based failed `attempt`.
#[must_use]
pub fn async_embed_backoff_secs(
    attempt: u32,
    base_backoff_secs: i64,
    max_backoff_secs: i64,
) -> i64 {
    let exp = attempt.saturating_sub(1).min(30);
    let mult = 1i64.checked_shl(exp).unwrap_or(i64::MAX);
    base_backoff_secs
        .max(0)
        .saturating_mul(mult)
        .min(max_backoff_secs.max(0))
}

/// Lazily create the opt-in `async_embed_queue` table and its indexes.
pub fn ensure_async_embed_queue(c: &Connection) -> Result<()> {
    c.execute_batch(ASYNC_EMBED_QUEUE_SCHEMA)?;
    Ok(())
}

/// Resolve deterministic model identities (`model_sha256`) for `models`.
pub(super) fn resolve_model_identities(models: &[PathBuf]) -> Result<Vec<String>> {
    let mut ids = Vec::with_capacity(models.len());
    for model in models {
        let (id, _) = semantic::identity(model)
            .with_context(|| format!("read embedding model identity from {}", model.display()))?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
}

fn chunk_ids_json(ids: &[i64]) -> Result<String> {
    Ok(serde_json::to_string(ids)?)
}

fn chunk_liveness(c: &Connection, chunk_id: i64) -> Result<Option<bool>> {
    Ok(c.prepare_cached(
        "SELECT s.status = 'indexed'
         FROM chunks ch
         JOIN sources s ON s.id = ch.source_id
         JOIN memories m ON m.source_id = ch.source_id
         WHERE ch.id = ?1",
    )?
    .query_row([chunk_id], |r| r.get::<_, bool>(0))
    .optional()?)
}

fn active_chunks_meta_batch(
    c: &Connection,
    chunk_ids: &[i64],
) -> Result<HashMap<i64, ActiveChunkMeta>> {
    let mut out = HashMap::with_capacity(chunk_ids.len());
    if chunk_ids.is_empty() {
        return Ok(out);
    }
    let ids_json = chunk_ids_json(chunk_ids)?;
    let mut stmt = c.prepare_cached(
        "SELECT ch.id, s.status, m.kind, m.scope, m.session
         FROM chunks ch
         JOIN sources s ON s.id = ch.source_id
         JOIN memories m ON m.source_id = ch.source_id
         WHERE ch.id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = stmt.query([ids_json])?;
    while let Some(r) = rows.next()? {
        let cid: i64 = r.get(0)?;
        out.insert(
            cid,
            ActiveChunkMeta {
                status: r.get(1)?,
                kind: r.get(2)?,
                scope: r.get(3)?,
                session: r.get(4)?,
            },
        );
    }
    Ok(out)
}

fn active_chunk_sources(c: &Connection, chunk_ids: &[i64]) -> Result<Vec<(i64, i64)>> {
    if chunk_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids_json = chunk_ids_json(chunk_ids)?;
    let mut stmt = c.prepare_cached(
        "SELECT ch.id, ch.source_id
         FROM chunks ch
         JOIN sources s ON s.id = ch.source_id
         WHERE ch.id IN (SELECT value FROM json_each(?1))
           AND s.status = 'indexed'
         ORDER BY ch.id ASC",
    )?;
    let rows = stmt.query_map([ids_json], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Enqueue active chunks idempotently for the given `model_identities` inside an existing
/// write transaction or savepoint. Creates `async_embed_queue` lazily on first invocation.
pub(super) fn enqueue_async_embeds_in_tx(
    tx: &Connection,
    chunk_ids: &[i64],
    model_identities: &[String],
    batch_id: &str,
    exclude_ids: &HashSet<i64>,
    config: AsyncEmbedConfig,
    now: i64,
) -> Result<AsyncEmbedEnqueueReport> {
    let mut models: Vec<String> = model_identities
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    models.sort();
    models.dedup();
    if chunk_ids.is_empty() || models.is_empty() {
        return Ok(AsyncEmbedEnqueueReport {
            queued_chunk_ids: Vec::new(),
            enqueued_jobs: 0,
            deduplicated_jobs: 0,
            pending_count: 0,
            model_identities: models,
        });
    }

    let mut unique_chunks: Vec<i64> = chunk_ids.to_vec();
    unique_chunks.sort_unstable();
    unique_chunks.dedup();

    let mut sorted_excludes: Vec<i64> = exclude_ids.iter().copied().collect();
    sorted_excludes.sort_unstable();
    sorted_excludes.dedup();
    let exclude_ids_json = chunk_ids_json(&sorted_excludes)?;
    let max_attempts = i64::from(config.max_attempts.max(1));

    if !has_table(tx, ASYNC_EMBED_QUEUE_TABLE)? {
        ensure_async_embed_queue(tx)?;
    }
    let active = active_chunk_sources(tx, &unique_chunks)?;

    let mut enqueued_jobs = 0usize;
    let mut deduplicated_jobs = 0usize;
    {
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO async_embed_queue(
                 chunk_id, source_id, model_identity, batch_id, exclude_ids_json,
                 status, attempts, max_attempts, next_retry_at, created_at, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, 0, ?7, ?7)",
        )?;
        for &(chunk_id, source_id) in &active {
            for model in &models {
                let changed = insert.execute(params![
                    chunk_id,
                    source_id,
                    model,
                    batch_id,
                    exclude_ids_json,
                    max_attempts,
                    now
                ])?;
                if changed > 0 {
                    enqueued_jobs += 1;
                } else {
                    deduplicated_jobs += 1;
                }
            }
        }
    }

    let models_json = serde_json::to_string(&models)?;
    let requested_ids: Vec<i64> = active.iter().map(|(cid, _)| *cid).collect();
    let requested_json = chunk_ids_json(&requested_ids)?;
    let queued_chunk_ids: Vec<i64> = if requested_ids.is_empty() {
        Vec::new()
    } else {
        let mut stmt = tx.prepare_cached(
            "SELECT DISTINCT q.chunk_id
             FROM async_embed_queue q
             CROSS JOIN chunks ch ON ch.id = q.chunk_id
             CROSS JOIN sources s ON s.id = ch.source_id
             WHERE q.chunk_id IN (SELECT value FROM json_each(?1))
               AND q.model_identity IN (SELECT value FROM json_each(?2))
               AND q.status IN ('pending', 'in_progress')
               AND s.status = 'indexed'
             ORDER BY q.chunk_id ASC",
        )?;
        let rows = stmt.query_map(params![requested_json, models_json], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let pending_count: i64 = tx
        .prepare_cached(PENDING_COUNT_SQL)?
        .query_row([models_json], |r| r.get(0))?;

    Ok(AsyncEmbedEnqueueReport {
        queued_chunk_ids,
        enqueued_jobs,
        deduplicated_jobs,
        pending_count: pending_count.max(0) as usize,
        model_identities: models,
    })
}

/// Enqueue active chunks idempotently for the given `model_identities`.
/// Creates `async_embed_queue` lazily on first invocation.
pub fn enqueue_async_embeds(
    c: &mut Connection,
    chunk_ids: &[i64],
    model_identities: &[String],
    batch_id: &str,
    exclude_ids: &HashSet<i64>,
    config: AsyncEmbedConfig,
    now: i64,
) -> Result<AsyncEmbedEnqueueReport> {
    if chunk_ids.is_empty() || !model_identities.iter().any(|s| !s.trim().is_empty()) {
        return Ok(AsyncEmbedEnqueueReport {
            queued_chunk_ids: Vec::new(),
            enqueued_jobs: 0,
            deduplicated_jobs: 0,
            pending_count: 0,
            model_identities: Vec::new(),
        });
    }
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let report = enqueue_async_embeds_in_tx(
        &tx,
        chunk_ids,
        model_identities,
        batch_id,
        exclude_ids,
        config,
        now,
    )?;
    tx.commit()?;
    Ok(report)
}

/// Discover live `indexed` memory chunks lacking both an `embeddings` row for
/// `(model_identity, 'chunk', ch.id)` and any `async_embed_queue` row for
/// `(ch.id, model_identity)`, and idempotently enqueue them as `'pending'`.
///
/// Returns the number of newly enqueued queue jobs.
pub fn reconcile_missing_async_embeds(
    c: &mut Connection,
    model_identities: &[String],
    config: AsyncEmbedConfig,
    now: i64,
) -> Result<usize> {
    let mut models: Vec<String> = model_identities
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    models.sort();
    models.dedup();
    if models.is_empty() || !has_table(c, "memories")? {
        return Ok(0);
    }

    let has_embeddings = has_table(c, "embeddings")?;
    let has_queue = has_table(c, ASYNC_EMBED_QUEUE_TABLE)?;
    let sql = match (has_embeddings, has_queue) {
        (true, true) => {
            "SELECT ch.id
             FROM chunks ch
             JOIN sources s ON s.id = ch.source_id
             JOIN memories m ON m.source_id = ch.source_id
             WHERE s.status = 'indexed'
               AND NOT EXISTS (
                   SELECT 1 FROM embeddings e
                   WHERE e.model = ?1 AND e.kind = 'chunk' AND e.id = ch.id
               )
               AND NOT EXISTS (
                   SELECT 1 FROM async_embed_queue q
                   WHERE q.chunk_id = ch.id AND q.model_identity = ?1
               )"
        }
        (true, false) => {
            "SELECT ch.id
             FROM chunks ch
             JOIN sources s ON s.id = ch.source_id
             JOIN memories m ON m.source_id = ch.source_id
             WHERE s.status = 'indexed'
               AND NOT EXISTS (
                   SELECT 1 FROM embeddings e
                   WHERE e.model = ?1 AND e.kind = 'chunk' AND e.id = ch.id
               )"
        }
        (false, true) => {
            "SELECT ch.id
             FROM chunks ch
             JOIN sources s ON s.id = ch.source_id
             JOIN memories m ON m.source_id = ch.source_id
             WHERE s.status = 'indexed'
               AND NOT EXISTS (
                   SELECT 1 FROM async_embed_queue q
                   WHERE q.chunk_id = ch.id AND q.model_identity = ?1
               )"
        }
        (false, false) => {
            "SELECT ch.id
             FROM chunks ch
             JOIN sources s ON s.id = ch.source_id
             JOIN memories m ON m.source_id = ch.source_id
             WHERE s.status = 'indexed'"
        }
    };

    let mut missing_by_chunk: std::collections::BTreeMap<i64, Vec<String>> =
        std::collections::BTreeMap::new();
    {
        let mut stmt = c.prepare_cached(sql)?;
        for model in &models {
            let ids: Vec<i64> = if has_embeddings || has_queue {
                stmt.query_map([model], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            } else {
                stmt.query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            for cid in ids {
                missing_by_chunk.entry(cid).or_default().push(model.clone());
            }
        }
    }

    if missing_by_chunk.is_empty() {
        return Ok(0);
    }

    let missing_ids: Vec<i64> = missing_by_chunk.keys().copied().collect();
    let max_attempts = i64::from(config.max_attempts.max(1));
    let mut total_enqueued = 0usize;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !has_table(&tx, ASYNC_EMBED_QUEUE_TABLE)? {
        ensure_async_embed_queue(&tx)?;
    }
    let active = active_chunk_sources(&tx, &missing_ids)?;
    {
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO async_embed_queue(
                 chunk_id, source_id, model_identity, batch_id, exclude_ids_json,
                 status, attempts, max_attempts, next_retry_at, created_at, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, 0, ?7, ?7)",
        )?;
        for &(chunk_id, source_id) in &active {
            let Some(chunk_models) = missing_by_chunk.get(&chunk_id) else {
                continue;
            };
            let batch_id = next_batch_id(now);
            let exclude_ids_json = format!("[{chunk_id}]");
            for model in chunk_models {
                let changed = insert.execute(params![
                    chunk_id,
                    source_id,
                    model,
                    batch_id,
                    exclude_ids_json,
                    max_attempts,
                    now
                ])?;
                if changed > 0 {
                    total_enqueued += 1;
                }
            }
        }
    }
    tx.commit()?;
    Ok(total_enqueued)
}

pub(super) fn enqueue_report_to_json(report: &AsyncEmbedEnqueueReport) -> Value {
    let status = if report.queued_chunk_ids.is_empty() && report.enqueued_jobs == 0 {
        "completed"
    } else {
        "pending"
    };
    json!({
        "mode": AsyncEmbedMode::OptInAsync.as_str(),
        "status": status,
        "queued_chunk_ids": report.queued_chunk_ids,
        "enqueued_jobs": report.enqueued_jobs,
        "deduplicated_jobs": report.deduplicated_jobs,
        "pending_count": report.pending_count,
        "model_identities": report.model_identities,
    })
}

pub(super) fn enqueue_error_to_json(err: &anyhow::Error) -> Value {
    json!({
        "mode": AsyncEmbedMode::OptInAsync.as_str(),
        "status": "enqueue_failed",
        "queued_chunk_ids": [],
        "pending_count": 0,
        "error": format!("{err:#}"),
    })
}

/// Return sorted active (`sources.status = 'indexed'`) chunk IDs whose async embedding job
/// for `model_identity` is still `pending` or `in_progress`.
///
/// Returns an empty vector without mutating the database when `async_embed_queue` does not exist.
pub fn pending_embedding_chunks(c: &Connection, model_identity: &str) -> Result<Vec<i64>> {
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(Vec::new());
    }
    let mut stmt = c.prepare_cached(
        "SELECT DISTINCT q.chunk_id
         FROM async_embed_queue q
         CROSS JOIN chunks ch ON ch.id = q.chunk_id
         CROSS JOIN sources s ON s.id = ch.source_id
         WHERE q.model_identity = ?1
           AND q.status IN ('pending', 'in_progress')
           AND s.status = 'indexed'
         ORDER BY q.chunk_id ASC",
    )?;
    let rows = stmt.query_map([model_identity], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn non_empty_models_json(model_identities: &[&str]) -> Result<Option<String>> {
    let models: Vec<&str> = model_identities
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if models.is_empty() {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string(&models)?))
}

/// Return whether `async_embed_queue` has any `pending` or `in_progress` jobs without mutating the DB.
pub fn has_pending_async_embeds(c: &Connection) -> Result<bool> {
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(false);
    }
    let exists: bool = c
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM async_embed_queue WHERE status IN ('pending', 'in_progress'))",
        )?
        .query_row([], |r| r.get(0))?;
    Ok(exists)
}

/// Return whether `async_embed_queue` has any `pending` or `in_progress` jobs matching
/// `model_identities` without mutating the DB.
pub fn has_pending_async_embeds_for_models(
    c: &Connection,
    model_identities: &[&str],
) -> Result<bool> {
    let Some(models_json) = non_empty_models_json(model_identities)? else {
        return Ok(false);
    };
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(false);
    }
    let exists: bool = c
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM async_embed_queue
                 WHERE model_identity IN (SELECT value FROM json_each(?1))
                   AND status IN ('pending', 'in_progress')
             )",
        )?
        .query_row([models_json], |r| r.get(0))?;
    Ok(exists)
}

/// Return whether `async_embed_queue` has any terminal `failed` jobs without mutating the DB.
pub fn has_failed_async_embeds(c: &Connection) -> Result<bool> {
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(false);
    }
    let exists: bool = c
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM async_embed_queue WHERE status = 'failed')")?
        .query_row([], |r| r.get(0))?;
    Ok(exists)
}

/// Return whether `async_embed_queue` has any terminal `failed` jobs matching
/// `model_identities` without mutating the DB.
pub fn has_failed_async_embeds_for_models(
    c: &Connection,
    model_identities: &[&str],
) -> Result<bool> {
    let Some(models_json) = non_empty_models_json(model_identities)? else {
        return Ok(false);
    };
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(false);
    }
    let exists: bool = c
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM async_embed_queue
                 WHERE model_identity IN (SELECT value FROM json_each(?1))
                   AND status = 'failed'
             )",
        )?
        .query_row([models_json], |r| r.get(0))?;
    Ok(exists)
}

/// Return the earliest Unix timestamp (seconds) when a queued job becomes eligible to run
/// or have a stale `in_progress` lease reclaimed.
///
/// Returns `Ok(None)` without mutating the database when `async_embed_queue` does not exist
/// or has no `pending` or `in_progress` rows.
pub fn next_async_embed_wake_at(c: &Connection, stale_inflight_secs: i64) -> Result<Option<i64>> {
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(None);
    }
    let next_pending: Option<i64> = c
        .prepare_cached(
            "SELECT MIN(next_retry_at) FROM async_embed_queue WHERE status = 'pending'",
        )?
        .query_row([], |r| r.get(0))?;
    let oldest_inflight: Option<i64> = c
        .prepare_cached(
            "SELECT MIN(COALESCE(started_at, updated_at)) FROM async_embed_queue WHERE status = 'in_progress'",
        )?
        .query_row([], |r| r.get(0))?;
    let next_inflight = oldest_inflight.map(|ts| ts.saturating_add(stale_inflight_secs.max(0)));
    Ok(match (next_pending, next_inflight) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    })
}

/// Return the earliest Unix timestamp (seconds) when a queued job matching `model_identities`
/// becomes eligible to run or have a stale `in_progress` lease reclaimed.
///
/// Returns `Ok(None)` without mutating the database when `model_identities` is empty,
/// `async_embed_queue` does not exist, or no matching `pending` or `in_progress` rows remain.
pub fn next_async_embed_wake_at_for_models(
    c: &Connection,
    model_identities: &[&str],
    stale_inflight_secs: i64,
) -> Result<Option<i64>> {
    let Some(models_json) = non_empty_models_json(model_identities)? else {
        return Ok(None);
    };
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(None);
    }
    let next_pending: Option<i64> = c
        .prepare_cached(
            "SELECT MIN(next_retry_at)
             FROM async_embed_queue
             WHERE status = 'pending'
               AND model_identity IN (SELECT value FROM json_each(?1))",
        )?
        .query_row([&models_json], |r| r.get(0))?;
    let oldest_inflight: Option<i64> = c
        .prepare_cached(
            "SELECT MIN(COALESCE(started_at, updated_at))
             FROM async_embed_queue
             WHERE status = 'in_progress'
               AND model_identity IN (SELECT value FROM json_each(?1))",
        )?
        .query_row([&models_json], |r| r.get(0))?;
    let next_inflight = oldest_inflight.map(|ts| ts.saturating_add(stale_inflight_secs.max(0)));
    Ok(match (next_pending, next_inflight) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    })
}

/// Reset terminal `failed` queue jobs for active chunks matching `models` back to `pending`.
/// Call only on explicit recovery entrypoints (startup, plugin refresh, or `hook embed`),
/// never inside the retry loop.
pub fn requeue_failed_for_models(
    c: &mut Connection,
    models: &[PathBuf],
    now: i64,
) -> Result<usize> {
    if models.is_empty() || !has_failed_async_embeds(c)? {
        return Ok(0);
    }
    let mut model_ids: Vec<String> = models
        .iter()
        .filter_map(|m| semantic::identity(m).ok().map(|(id, _)| id))
        .collect();
    model_ids.sort();
    model_ids.dedup();
    if model_ids.is_empty() {
        return Ok(0);
    }
    let model_id_refs: Vec<&str> = model_ids.iter().map(String::as_str).collect();
    if !has_failed_async_embeds_for_models(c, &model_id_refs)? {
        return Ok(0);
    }
    let models_json = serde_json::to_string(&model_ids)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let changed = tx
        .prepare_cached(REQUEUE_FAILED_SQL)?
        .execute(params![now, models_json])?;
    tx.commit()?;
    Ok(changed)
}

/// Return queue counts by status without creating `async_embed_queue`.
pub fn async_embed_queue_counts(c: &Connection) -> Result<AsyncEmbedQueueCounts> {
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(AsyncEmbedQueueCounts::default());
    }
    let mut counts = AsyncEmbedQueueCounts::default();
    let mut stmt =
        c.prepare_cached("SELECT status, COUNT(*) FROM async_embed_queue GROUP BY status")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (status, n) = row?;
        let n = n.max(0) as usize;
        match status.as_str() {
            "pending" => counts.pending = n,
            "in_progress" => counts.in_progress = n,
            "completed" => counts.completed = n,
            "failed" => counts.failed = n,
            "cancelled" => counts.cancelled = n,
            "dropped" => counts.dropped = n,
            _ => {}
        }
    }
    Ok(counts)
}

/// Return persisted `possible_supersedes` hints recorded for `chunk_id` during async drain.
/// Returns `None` when the queue table does not exist or no hints were persisted.
pub fn persisted_async_hints(c: &Connection, chunk_id: i64) -> Result<Option<Vec<Value>>> {
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(None);
    }
    let raw: Option<String> = c
        .prepare_cached(
            "SELECT hints_json
             FROM async_embed_queue
             WHERE chunk_id = ?1 AND status = 'completed' AND hints_json IS NOT NULL
             ORDER BY updated_at DESC, id DESC
             LIMIT 1",
        )?
        .query_row([chunk_id], |r| r.get(0))
        .optional()?;
    match raw {
        Some(s) => Ok(Some(serde_json::from_str(&s)?)),
        None => Ok(None),
    }
}

pub(super) fn cancel_for_chunks_in_tx(
    tx: &Connection,
    chunk_ids: &[i64],
    now: i64,
) -> Result<usize> {
    if chunk_ids.is_empty() || !has_table(tx, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(0);
    }
    let ids_json = chunk_ids_json(chunk_ids)?;
    let changed = tx
        .prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'cancelled',
                 started_at = NULL,
                 last_error = 'cancelled',
                 updated_at = ?1
             WHERE chunk_id IN (SELECT value FROM json_each(?2))
               AND status IN ('pending', 'in_progress')",
        )?
        .execute(params![now, ids_json])?;
    Ok(changed)
}

pub(super) fn clear_terminal_for_chunks_in_tx(tx: &Connection, chunk_ids: &[i64]) -> Result<usize> {
    if chunk_ids.is_empty() || !has_table(tx, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(0);
    }
    let ids_json = chunk_ids_json(chunk_ids)?;
    let deleted = tx
        .prepare_cached(
            "DELETE FROM async_embed_queue
             WHERE chunk_id IN (SELECT value FROM json_each(?1))
               AND status IN ('completed', 'cancelled', 'dropped')",
        )?
        .execute(params![ids_json])?;
    Ok(deleted)
}

/// Cancel pending or in-progress async embedding jobs for `chunk_ids`.
pub fn cancel_for_chunks(c: &mut Connection, chunk_ids: &[i64], now: i64) -> Result<usize> {
    if chunk_ids.is_empty() || !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(0);
    }
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let changed = cancel_for_chunks_in_tx(&tx, chunk_ids, now)?;
    tx.commit()?;
    Ok(changed)
}

/// Recover stuck `in_progress` rows older than `stale_after_secs` after a crash or restart.
/// Rows that already consumed `max_attempts` transition to terminal `failed`; others return
/// to `pending` with `next_retry_at = now`.
pub fn reclaim_stale_inflight(
    c: &mut Connection,
    now: i64,
    stale_after_secs: i64,
) -> Result<usize> {
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(0);
    }
    let cutoff = now.saturating_sub(stale_after_secs.max(0));
    let has_stale: bool = c
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM async_embed_queue
                 WHERE status = 'in_progress'
                   AND COALESCE(started_at, updated_at) <= ?1
             )",
        )?
        .query_row([cutoff], |r| r.get(0))?;
    if !has_stale {
        return Ok(0);
    }
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let reclaimed = tx
        .prepare_cached(
            "UPDATE async_embed_queue
             SET status = CASE WHEN attempts >= max_attempts THEN 'failed' ELSE 'pending' END,
                 started_at = NULL,
                 next_retry_at = CASE WHEN attempts >= max_attempts THEN 0 ELSE ?1 END,
                 last_error = CASE
                     WHEN attempts >= max_attempts THEN 'reclaimed_after_max_attempts'
                     ELSE 'reclaimed_stale_inflight'
                 END,
                 updated_at = ?1
             WHERE status = 'in_progress'
               AND COALESCE(started_at, updated_at) <= ?2",
        )?
        .execute(params![now, cutoff])?;
    tx.commit()?;
    Ok(reclaimed)
}

fn claim_due_jobs_for_models(
    c: &mut Connection,
    allowed_models: Option<&[&str]>,
    limit: usize,
    now: i64,
) -> Result<(Vec<ClaimedJob>, usize)> {
    let models_json = match allowed_models {
        None => None,
        Some(models) => {
            let Some(json) = non_empty_models_json(models)? else {
                return Ok((Vec::new(), 0));
            };
            Some(json)
        }
    };
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (skipped_backoff, claimed): (i64, Vec<ClaimedJob>) = if let Some(ref models_json) =
        models_json
    {
        let skipped_backoff: i64 = tx
            .prepare_cached(
                "SELECT COUNT(*)
                 FROM async_embed_queue
                 WHERE status = 'pending'
                   AND next_retry_at > ?1
                   AND model_identity IN (SELECT value FROM json_each(?2))",
            )?
            .query_row(params![now, models_json], |r| r.get(0))?;
        let mut stmt = tx.prepare_cached(
            "SELECT id, chunk_id, model_identity, batch_id, exclude_ids_json, attempts, max_attempts
             FROM async_embed_queue
             WHERE status = 'pending'
               AND next_retry_at <= ?1
               AND model_identity IN (SELECT value FROM json_each(?3))
             ORDER BY next_retry_at ASC, id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit.max(1) as i64, models_json], |r| {
            Ok(ClaimedJob {
                id: r.get(0)?,
                chunk_id: r.get(1)?,
                model_identity: r.get(2)?,
                batch_id: r.get(3)?,
                exclude_ids_json: r.get(4)?,
                attempts: r.get::<_, i64>(5)?.max(0) as u32 + 1,
                max_attempts: r.get::<_, i64>(6)?.max(1) as u32,
            })
        })?;
        let claimed: Vec<ClaimedJob> = rows.collect::<rusqlite::Result<_>>()?;
        (skipped_backoff, claimed)
    } else {
        let skipped_backoff: i64 = tx
            .prepare_cached(
                "SELECT COUNT(*) FROM async_embed_queue WHERE status = 'pending' AND next_retry_at > ?1",
            )?
            .query_row([now], |r| r.get(0))?;
        let mut stmt = tx.prepare_cached(
            "SELECT id, chunk_id, model_identity, batch_id, exclude_ids_json, attempts, max_attempts
             FROM async_embed_queue
             WHERE status = 'pending' AND next_retry_at <= ?1
             ORDER BY next_retry_at ASC, id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit.max(1) as i64], |r| {
            Ok(ClaimedJob {
                id: r.get(0)?,
                chunk_id: r.get(1)?,
                model_identity: r.get(2)?,
                batch_id: r.get(3)?,
                exclude_ids_json: r.get(4)?,
                attempts: r.get::<_, i64>(5)?.max(0) as u32 + 1,
                max_attempts: r.get::<_, i64>(6)?.max(1) as u32,
            })
        })?;
        let claimed: Vec<ClaimedJob> = rows.collect::<rusqlite::Result<_>>()?;
        (skipped_backoff, claimed)
    };

    if !claimed.is_empty() {
        let claimed_ids: Vec<i64> = claimed.iter().map(|j| j.id).collect();
        let ids_json = chunk_ids_json(&claimed_ids)?;
        tx.prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'in_progress',
                 attempts = MAX(attempts, 0) + 1,
                 started_at = ?1,
                 updated_at = ?1
             WHERE id IN (SELECT value FROM json_each(?2))",
        )?
        .execute(params![now, ids_json])?;
    }
    tx.commit()?;
    Ok((claimed, skipped_backoff.max(0) as usize))
}

fn mark_dropped(c: &Connection, job: &ClaimedJob, reason: &str, now: i64) -> Result<bool> {
    let changed = c
        .prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'dropped',
                 started_at = NULL,
                 next_retry_at = 0,
                 last_error = ?2,
                 updated_at = ?3
             WHERE id = ?1
               AND status = 'in_progress'
               AND attempts = ?4",
        )?
        .execute(params![job.id, reason, now, i64::from(job.attempts)])?;
    Ok(changed == 1)
}

fn mark_failure(
    c: &Connection,
    job: &ClaimedJob,
    err: &anyhow::Error,
    config: AsyncEmbedConfig,
    now: i64,
) -> Result<Option<bool>> {
    let msg = format!("{err:#}");
    if job.attempts >= job.max_attempts {
        let changed = c
            .prepare_cached(
                "UPDATE async_embed_queue
                 SET status = 'failed',
                     started_at = NULL,
                     next_retry_at = 0,
                     last_error = ?2,
                     updated_at = ?3
                 WHERE id = ?1
                   AND status = 'in_progress'
                   AND attempts = ?4",
            )?
            .execute(params![job.id, msg, now, i64::from(job.attempts)])?;
        Ok((changed == 1).then_some(true))
    } else {
        let delay = async_embed_backoff_secs(
            job.attempts,
            config.base_backoff_secs,
            config.max_backoff_secs,
        );
        let next_retry = now.saturating_add(delay);
        let changed = c
            .prepare_cached(
                "UPDATE async_embed_queue
                 SET status = 'pending',
                     started_at = NULL,
                     next_retry_at = ?2,
                     last_error = ?3,
                     updated_at = ?4
                 WHERE id = ?1
                   AND status = 'in_progress'
                   AND attempts = ?5",
            )?
            .execute(params![
                job.id,
                next_retry,
                msg,
                now,
                i64::from(job.attempts)
            ])?;
        Ok((changed == 1).then_some(false))
    }
}

struct BatchChunkReadiness {
    total_rows: usize,
    all_ready: bool,
    models: Vec<String>,
}

struct PreparedChunkEnrichment {
    hints: Option<Vec<Value>>,
    hints_json: Option<String>,
    hit_ids: Vec<i64>,
    is_fix: bool,
    session_key: Option<String>,
    batch_row_count: usize,
}

fn non_self_exclude_key(raw: &str, chunk_id: i64) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed == "[]" {
        return None;
    }
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
        && inner.trim().parse::<i64>().ok() == Some(chunk_id)
    {
        return None;
    }
    Some(trimmed)
}

fn batch_chunk_readiness(
    c: &Connection,
    live_chunk_ids: &[i64],
    succeeded_job_ids: &HashSet<i64>,
) -> Result<HashMap<(String, i64), BatchChunkReadiness>> {
    let mut out: HashMap<(String, i64), BatchChunkReadiness> = HashMap::new();
    if live_chunk_ids.is_empty() {
        return Ok(out);
    }
    let ids_json = chunk_ids_json(live_chunk_ids)?;
    let mut stmt = c.prepare_cached(
        "SELECT id, batch_id, chunk_id, model_identity, status
         FROM async_embed_queue
         WHERE chunk_id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = stmt.query([ids_json])?;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let batch_id: String = r.get(1)?;
        let chunk_id: i64 = r.get(2)?;
        let model_identity: String = r.get(3)?;
        let status: String = r.get(4)?;
        let entry = out
            .entry((batch_id, chunk_id))
            .or_insert_with(|| BatchChunkReadiness {
                total_rows: 0,
                all_ready: true,
                models: Vec::new(),
            });
        entry.total_rows += 1;
        if status == "completed" || succeeded_job_ids.contains(&id) {
            entry.models.push(model_identity);
        } else {
            entry.all_ready = false;
        }
    }
    for state in out.values_mut() {
        if state.all_ready {
            state.models.sort();
        }
    }
    Ok(out)
}

fn live_fix_sources_in_tx(tx: &Connection, chunk_ids: &[i64]) -> Result<HashMap<i64, i64>> {
    let mut out = HashMap::new();
    if chunk_ids.is_empty() {
        return Ok(out);
    }
    let ids_json = chunk_ids_json(chunk_ids)?;
    let mut stmt = tx.prepare_cached(
        "SELECT c.id, s.id
         FROM chunks c
         CROSS JOIN memories m ON m.source_id = c.source_id
         CROSS JOIN sources s ON s.id = c.source_id
         WHERE c.id IN (SELECT value FROM json_each(?1))
           AND s.status = 'indexed'
           AND m.kind = 'fix'",
    )?;
    let mut rows = stmt.query([ids_json])?;
    while let Some(r) = rows.next()? {
        out.insert(r.get::<_, i64>(0)?, r.get::<_, i64>(1)?);
    }
    Ok(out)
}

fn mark_job_completed_in_sp(
    sp: &Connection,
    job: &ClaimedJob,
    hints_json: Option<&str>,
    now: i64,
) -> Result<bool> {
    let changed = if let Some(hj) = hints_json {
        sp.prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'completed',
                 hints_json = ?2,
                 started_at = NULL,
                 last_error = NULL,
                 updated_at = ?3
             WHERE id = ?1
               AND status = 'in_progress'
               AND attempts = ?4",
        )?
        .execute(params![job.id, hj, now, i64::from(job.attempts)])?
    } else {
        sp.prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'completed',
                 started_at = NULL,
                 last_error = NULL,
                 updated_at = ?2
             WHERE id = ?1
               AND status = 'in_progress'
               AND attempts = ?3",
        )?
        .execute(params![job.id, now, i64::from(job.attempts)])?
    };
    Ok(changed == 1)
}

/// Drain due jobs from `async_embed_queue` using `embed_fn(conn, chunk_id, model_identity)`.
///
/// Enforces:
/// - Liveness guard: inactive (superseded/deleted/pending) sources are marked `dropped` and never resurrected.
/// - Bounded retries with exponential backoff and terminal `failed` state.
/// - Exact supersession & fix-recurrence parity with synchronous `write::post_commit_enrich`,
///   computed before marking the job `completed` and committed in a single transaction with
///   per-chunk `SAVEPOINT`s so enrichment failures retry cleanly (#822, #976).
pub fn drain_async_embed_queue<F>(
    c: &mut Connection,
    config: AsyncEmbedConfig,
    now: i64,
    embed_fn: F,
) -> Result<AsyncEmbedDrainReport>
where
    F: FnMut(&mut Connection, i64, &str) -> Result<()>,
{
    drain_async_embed_queue_for_models(c, None, config, now, embed_fn)
}

fn has_prunable_terminal(c: &Connection, cutoff: i64) -> Result<bool> {
    let found: bool = c
        .prepare_cached(
            "SELECT EXISTS(
                 SELECT 1 FROM async_embed_queue
                 WHERE status IN ('completed', 'failed', 'cancelled', 'dropped')
                   AND updated_at <= ?1
             )",
        )?
        .query_row([cutoff], |r| r.get(0))?;
    Ok(found)
}

fn prune_terminal_in_tx(
    tx: &Connection,
    now: i64,
    retention_secs: i64,
    limit: usize,
) -> Result<usize> {
    if retention_secs <= 0 || limit == 0 || !has_table(tx, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(0);
    }
    let cutoff = now.saturating_sub(retention_secs);
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let deleted = tx
        .prepare_cached(
            "DELETE FROM async_embed_queue
             WHERE id IN (
                 SELECT id FROM async_embed_queue
                 WHERE status IN ('completed', 'failed', 'cancelled', 'dropped')
                   AND updated_at <= ?1
                 ORDER BY updated_at ASC, id ASC
                 LIMIT ?2
             )",
        )?
        .execute(params![cutoff, limit_i64])?;
    Ok(deleted)
}

/// Prune expired terminal rows (`completed`, `failed`, `cancelled`, `dropped`) from
/// `async_embed_queue` in bounded batches while preserving active and recent rows (#909).
pub fn prune_terminal_async_embed_jobs(
    c: &mut Connection,
    now: i64,
    retention_secs: i64,
    limit: usize,
) -> Result<usize> {
    if retention_secs <= 0 || limit == 0 || !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(0);
    }
    let cutoff = now.saturating_sub(retention_secs);
    if !has_prunable_terminal(c, cutoff)? {
        return Ok(0);
    }
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let deleted = prune_terminal_in_tx(&tx, now, retention_secs, limit)?;
    tx.commit()?;
    Ok(deleted)
}

/// Drain due jobs from `async_embed_queue`, optionally restricted to `allowed_models` (#823).
/// Jobs for models outside `allowed_models` remain untouched in their current state.
pub fn drain_async_embed_queue_for_models<F>(
    c: &mut Connection,
    allowed_models: Option<&[&str]>,
    config: AsyncEmbedConfig,
    now: i64,
    mut embed_fn: F,
) -> Result<AsyncEmbedDrainReport>
where
    F: FnMut(&mut Connection, i64, &str) -> Result<()>,
{
    if !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
        return Ok(AsyncEmbedDrainReport::default());
    }
    let (claimed, skipped_backoff) =
        claim_due_jobs_for_models(c, allowed_models, config.batch_limit, now)?;
    let mut report = AsyncEmbedDrainReport {
        claimed: claimed.len(),
        skipped_backoff,
        ..AsyncEmbedDrainReport::default()
    };
    if claimed.is_empty() {
        let cutoff = now.saturating_sub(ASYNC_EMBED_TERMINAL_RETENTION_SECS);
        if has_prunable_terminal(c, cutoff)? {
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            prune_terminal_in_tx(
                &tx,
                now,
                ASYNC_EMBED_TERMINAL_RETENTION_SECS,
                ASYNC_EMBED_PRUNE_BATCH_LIMIT,
            )?;
            tx.commit()?;
        }
        return Ok(report);
    }

    // Phase 1: pre-embed liveness check + embedding in claimed order.
    let mut succeeded: Vec<ClaimedJob> = Vec::with_capacity(claimed.len());
    for job in claimed {
        match chunk_liveness(c, job.chunk_id)? {
            None => {
                if mark_dropped(c, &job, "source_missing", now)? {
                    report.dropped += 1;
                }
                continue;
            }
            Some(false) => {
                if mark_dropped(c, &job, "source_inactive", now)? {
                    report.dropped += 1;
                }
                continue;
            }
            Some(true) => {}
        }

        if let Err(err) = embed_fn(c, job.chunk_id, &job.model_identity) {
            match mark_failure(c, &job, &err, config, now)? {
                Some(true) => report.failed += 1,
                Some(false) => report.retried += 1,
                None => {}
            }
            continue;
        }
        succeeded.push(job);
    }
    if succeeded.is_empty() {
        return Ok(report);
    }

    // Phase 2a: batch post-embed liveness check in 1 query.
    let mut unique_chunks: Vec<i64> = succeeded.iter().map(|j| j.chunk_id).collect();
    unique_chunks.sort_unstable();
    unique_chunks.dedup();
    let post_meta = active_chunks_meta_batch(c, &unique_chunks)?;

    let mut live_succeeded: Vec<ClaimedJob> = Vec::with_capacity(succeeded.len());
    let mut dropped_after_embed: Vec<(ClaimedJob, &'static str)> = Vec::new();
    for job in succeeded {
        match post_meta.get(&job.chunk_id) {
            None => dropped_after_embed.push((job, "source_missing_after_embed")),
            Some(meta) if meta.status != "indexed" => {
                dropped_after_embed.push((job, "source_inactive_after_embed"));
            }
            Some(_) => live_succeeded.push(job),
        }
    }

    // Phase 2b: batch readiness + grouped `possible_supersedes` per `(scope, model_ids, excludes)`
    // before any completion `UPDATE` mutates `c.total_changes()`.
    let mut enriched_by_idx: HashMap<usize, PreparedChunkEnrichment> = HashMap::new();
    let mut enrich_errors: HashMap<usize, anyhow::Error> = HashMap::new();
    if !live_succeeded.is_empty() {
        let mut live_chunk_ids: Vec<i64> = live_succeeded.iter().map(|j| j.chunk_id).collect();
        live_chunk_ids.sort_unstable();
        live_chunk_ids.dedup();
        let succeeded_job_ids: HashSet<i64> = live_succeeded.iter().map(|j| j.id).collect();
        let readiness = batch_chunk_readiness(c, &live_chunk_ids, &succeeded_job_ids)?;

        // For a chunk with multiple models in the same drain pass, only its final job carries
        // enrichment and sibling `hints_json` backfill; earlier jobs simply transition to `completed`.
        let mut last_idx_by_key: HashMap<(&str, i64), usize> =
            HashMap::with_capacity(live_succeeded.len());
        for (idx, job) in live_succeeded.iter().enumerate() {
            last_idx_by_key.insert((job.batch_id.as_str(), job.chunk_id), idx);
        }

        // Group ready non-personal chunks by `(scope, model_ids, non_self_excludes_key)`.
        type GroupKey<'a> = (&'a str, &'a [String], Option<&'a str>);
        let mut groups: HashMap<GroupKey<'_>, Vec<(usize, i64, usize)>> = HashMap::new();
        for (idx, job) in live_succeeded.iter().enumerate() {
            if last_idx_by_key.get(&(job.batch_id.as_str(), job.chunk_id)) != Some(&idx) {
                continue;
            }
            let Some(state) = readiness.get(&(job.batch_id.clone(), job.chunk_id)) else {
                continue;
            };
            if !state.all_ready || state.models.is_empty() {
                continue;
            }
            let Some(meta) = post_meta.get(&job.chunk_id) else {
                continue;
            };
            if meta.scope == "personal" {
                continue;
            }
            let excl_key = non_self_exclude_key(&job.exclude_ids_json, job.chunk_id);
            groups
                .entry((meta.scope.as_str(), state.models.as_slice(), excl_key))
                .or_default()
                .push((idx, job.chunk_id, state.total_rows));
        }

        for ((scope, model_ids, excl_key), entries) in groups {
            let exclude_ids: HashSet<i64> = match excl_key {
                Some(raw) => match serde_json::from_str::<Vec<i64>>(raw) {
                    Ok(ids) => ids.into_iter().collect(),
                    Err(err) => {
                        let msg = format!("invalid exclude_ids_json: {err}");
                        for (idx, _, _) in entries {
                            enrich_errors.insert(idx, anyhow::anyhow!("{msg}"));
                        }
                        continue;
                    }
                },
                None => HashSet::new(),
            };
            let targets: Vec<i64> = entries.iter().map(|(_, cid, _)| *cid).collect();
            match crate::supersedes::possible_supersedes_inner(
                c,
                scope,
                &targets,
                &exclude_ids,
                false,
                model_ids,
                SUPERSESSION_COSINE_THRESHOLD,
            ) {
                Ok(mut hints_map) => {
                    for (idx, cid, total_rows) in entries {
                        let meta = &post_meta[&cid];
                        let hints = hints_map.remove(&cid);
                        let (hints_json, hit_ids) = match hints.as_ref() {
                            Some(items) if !items.is_empty() => {
                                let serialized = match serde_json::to_string(items) {
                                    Ok(s) => s,
                                    Err(err) => {
                                        enrich_errors.insert(idx, err.into());
                                        continue;
                                    }
                                };
                                let ids = if meta.kind == "fix" {
                                    items.iter().filter_map(|h| h["id"].as_i64()).collect()
                                } else {
                                    Vec::new()
                                };
                                (Some(serialized), ids)
                            }
                            _ => (None, Vec::new()),
                        };
                        let is_fix = meta.kind == "fix" && !hit_ids.is_empty();
                        let session_key = if is_fix {
                            Some(
                                meta.session
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map_or_else(|| format!("save:{cid}"), str::to_string),
                            )
                        } else {
                            None
                        };
                        enriched_by_idx.insert(
                            idx,
                            PreparedChunkEnrichment {
                                hints,
                                hints_json,
                                hit_ids,
                                is_fix,
                                session_key,
                                batch_row_count: total_rows,
                            },
                        );
                    }
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    for (idx, _, _) in entries {
                        enrich_errors.insert(idx, anyhow::anyhow!("{msg}"));
                    }
                }
            }
        }
    }

    // Phase 2c: single `BEGIN IMMEDIATE` commit with per-chunk `SAVEPOINT`s (#822, #976).
    let mut tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for (job, reason) in dropped_after_embed {
        if mark_dropped(&tx, &job, reason, now)? {
            report.dropped += 1;
        }
    }

    let mut all_fix_hit_ids: Vec<i64> = enriched_by_idx
        .values()
        .filter(|e| e.is_fix)
        .flat_map(|e| e.hit_ids.iter().copied())
        .collect();
    all_fix_hit_ids.sort_unstable();
    all_fix_hit_ids.dedup();
    let live_fix_sources = live_fix_sources_in_tx(&tx, &all_fix_hit_ids)?;
    if !live_fix_sources.is_empty() && !has_table(&tx, "memory_recurrences")? {
        tx.execute_batch(RECURRENCES_SCHEMA)?;
    }
    let rec_seen_at = crate::dates::now_secs();

    enum CompleteOutcome {
        Completed { recs: usize },
        Skipped,
        Dropped(&'static str),
    }

    for (idx, job) in live_succeeded.into_iter().enumerate() {
        if let Some(err) = enrich_errors.remove(&idx) {
            match mark_failure(&tx, &job, &err, config, now)? {
                Some(true) => report.failed += 1,
                Some(false) => report.retried += 1,
                None => {}
            }
            continue;
        }
        let enrichment = enriched_by_idx.remove(&idx);
        let sp = tx.savepoint()?;
        let outcome: Result<CompleteOutcome> = (|| {
            // Update the job row first; record hints and recurrences only if we still own
            // the lease (`rows_changed == 1`) and the source is still `indexed`.
            let hints_json = enrichment.as_ref().and_then(|e| e.hints_json.as_deref());
            if !mark_job_completed_in_sp(&sp, &job, hints_json, now)? {
                return Ok(CompleteOutcome::Skipped);
            }
            match chunk_liveness(&sp, job.chunk_id)? {
                None => return Ok(CompleteOutcome::Dropped("source_missing_after_embed")),
                Some(false) => {
                    return Ok(CompleteOutcome::Dropped("source_inactive_after_embed"));
                }
                Some(true) => {}
            }
            let mut recs = 0usize;
            if let Some(ref enr) = enrichment {
                if let Some(hj) = enr.hints_json.as_deref()
                    && enr.batch_row_count > 1
                {
                    sp.prepare_cached(
                        "UPDATE async_embed_queue
                         SET hints_json = ?1,
                             updated_at = ?2
                         WHERE batch_id = ?3 AND chunk_id = ?4 AND id <> ?5 AND status = 'completed'",
                    )?
                    .execute(params![hj, now, job.batch_id, job.chunk_id, job.id])?;
                }
                if enr.is_fix
                    && let Some(ref session_key) = enr.session_key
                    && !live_fix_sources.is_empty()
                {
                    let mut ins = sp.prepare_cached(
                        "INSERT INTO memory_recurrences(source_id, session_id, signal, seen_at)
                         VALUES(?1, ?2, 'possible_supersedes', ?3)
                         ON CONFLICT(source_id, session_id) DO NOTHING",
                    )?;
                    for &hit_id in &enr.hit_ids {
                        if let Some(&source_id) = live_fix_sources.get(&hit_id) {
                            recs += ins.execute(params![source_id, session_key, rec_seen_at])?;
                        }
                    }
                }
            }
            Ok(CompleteOutcome::Completed { recs })
        })();
        match outcome {
            Ok(CompleteOutcome::Completed { recs }) => {
                sp.commit()?;
                report.completed += 1;
                report.recurrences_recorded += recs;
                if let Some(enr) = enrichment
                    && let Some(hints) = enr.hints
                {
                    report.hints_by_chunk.insert(job.chunk_id, hints);
                }
            }
            Ok(CompleteOutcome::Skipped) => {
                drop(sp);
            }
            Ok(CompleteOutcome::Dropped(reason)) => {
                drop(sp);
                if mark_dropped(&tx, &job, reason, now)? {
                    report.dropped += 1;
                }
            }
            Err(err) => {
                drop(sp);
                match mark_failure(&tx, &job, &err, config, now)? {
                    Some(true) => report.failed += 1,
                    Some(false) => report.retried += 1,
                    None => {}
                }
            }
        }
    }
    prune_terminal_in_tx(
        &tx,
        now,
        ASYNC_EMBED_TERMINAL_RETENTION_SECS,
        ASYNC_EMBED_PRUNE_BATCH_LIMIT,
    )?;
    tx.commit()?;

    Ok(report)
}

/// Resolve `(model_identity, model_path)` pairs once outside multi-batch drain loops (#976).
#[must_use]
pub fn resolve_drain_models(models: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let mut by_id: std::collections::BTreeMap<String, PathBuf> = std::collections::BTreeMap::new();
    for model in models {
        if let Ok((id, _)) = semantic::identity(model) {
            by_id.insert(id, model.clone());
        }
    }
    by_id.into_iter().collect()
}

/// Drain due jobs using pre-resolved `(model_identity, model_path)` pairs.
/// Only reconciles models for which `semantic::needs_rebuild` reports work is needed.
pub fn drain_async_embed_queue_with_resolved_models(
    c: &mut Connection,
    resolved_models: &[(String, PathBuf)],
    config: AsyncEmbedConfig,
    now: i64,
) -> Result<AsyncEmbedDrainReport> {
    if resolved_models.is_empty() {
        return Ok(AsyncEmbedDrainReport::default());
    }
    let reconcile_ids: Vec<String> = resolved_models
        .iter()
        .filter(|(_, model_path)| {
            semantic::needs_rebuild(c, std::slice::from_ref(model_path)).unwrap_or(true)
        })
        .map(|(id, _)| id.clone())
        .collect();
    if !reconcile_ids.is_empty() {
        reconcile_missing_async_embeds(c, &reconcile_ids, config, now)?;
    }
    let allowed_models: Vec<&str> = resolved_models.iter().map(|(id, _)| id.as_str()).collect();
    let by_id: HashMap<&str, &PathBuf> = resolved_models
        .iter()
        .map(|(id, p)| (id.as_str(), p))
        .collect();
    let mut rebuilt: HashSet<String> = HashSet::new();
    drain_async_embed_queue_for_models(
        c,
        Some(&allowed_models),
        config,
        now,
        |conn, _chunk_id, model_identity| {
            let model_path = by_id
                .get(model_identity)
                .with_context(|| format!("model {model_identity} is not configured for drain"))?;
            if rebuilt.contains(model_identity) {
                return Ok(());
            }
            semantic::rebuild(conn, std::slice::from_ref(*model_path))?;
            rebuilt.insert(model_identity.to_string());
            Ok(())
        },
    )
}

/// Drain due jobs using real embedding models on disk via `footnote_search::semantic::rebuild`.
pub fn drain_async_embed_queue_with_models(
    c: &mut Connection,
    models: &[PathBuf],
    config: AsyncEmbedConfig,
    now: i64,
) -> Result<AsyncEmbedDrainReport> {
    let resolved = resolve_drain_models(models);
    drain_async_embed_queue_with_resolved_models(c, &resolved, config, now)
}

#[cfg(test)]
mod index_tests {
    /// The dropped `async_embed_queue_chunk` only repeated the first column of `UNIQUE(chunk_id, model_identity)`.
    #[test]
    fn queue_plans_match_the_old_index_with_the_unique_index_in_its_place() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE sources(id INTEGER PRIMARY KEY,status TEXT);
             CREATE TABLE chunks(id INTEGER PRIMARY KEY,source_id INTEGER);",
        )
        .unwrap();
        super::ensure_async_embed_queue(&c).unwrap();
        let queries = [
            "SELECT hints_json FROM async_embed_queue
             WHERE chunk_id = ?1 AND status = 'completed' AND hints_json IS NOT NULL
             ORDER BY updated_at DESC, id DESC LIMIT 1",
            "UPDATE async_embed_queue SET updated_at = ?1
             WHERE chunk_id IN (SELECT value FROM json_each(?2)) AND status IN ('pending', 'in_progress')",
            "SELECT id, batch_id, chunk_id, model_identity, status FROM async_embed_queue
             WHERE chunk_id IN (SELECT value FROM json_each(?1))",
            "SELECT DISTINCT q.chunk_id FROM async_embed_queue q
             CROSS JOIN chunks ch ON ch.id = q.chunk_id CROSS JOIN sources s ON s.id = ch.source_id
             WHERE q.chunk_id IN (SELECT value FROM json_each(?1))
               AND q.model_identity IN (SELECT value FROM json_each(?2))
               AND q.status IN ('pending', 'in_progress') AND s.status = 'indexed'
             ORDER BY q.chunk_id ASC",
            "UPDATE async_embed_queue SET hints_json = ?1
             WHERE batch_id = ?2 AND chunk_id = ?3 AND id <> ?4 AND status = 'completed'",
        ];
        let plans = || -> Vec<Vec<String>> {
            queries
                .iter()
                .map(|sql| {
                    let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                    let params = vec![1i64; stmt.parameter_count()];
                    stmt.query_map(rusqlite::params_from_iter(params), |r| r.get(3))
                        .unwrap()
                        .collect::<rusqlite::Result<_>>()
                        .unwrap()
                })
                .collect()
        };
        let without = plans();
        c.execute_batch("CREATE INDEX async_embed_queue_chunk ON async_embed_queue(chunk_id)")
            .unwrap();
        let with: Vec<Vec<String>> = plans()
            .into_iter()
            .map(|plan| {
                plan.into_iter()
                    .map(|d| {
                        d.replace(
                            "async_embed_queue_chunk ",
                            "sqlite_autoindex_async_embed_queue_1 ",
                        )
                    })
                    .collect()
            })
            .collect();
        assert_eq!(with, without);
        super::ensure_async_embed_queue(&c).unwrap();
        let left: i64 = c
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'async_embed_queue_chunk'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "the old index is dropped from existing stores");
    }
}
