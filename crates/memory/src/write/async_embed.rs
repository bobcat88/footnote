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
CREATE INDEX IF NOT EXISTS async_embed_queue_chunk
    ON async_embed_queue(chunk_id);
CREATE INDEX IF NOT EXISTS async_embed_queue_batch
    ON async_embed_queue(batch_id, chunk_id);
";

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

fn active_chunk_meta(c: &Connection, chunk_id: i64) -> Result<Option<ActiveChunkMeta>> {
    Ok(c.prepare_cached(
        "SELECT s.status, m.kind, m.scope, m.session
         FROM chunks ch
         JOIN sources s ON s.id = ch.source_id
         JOIN memories m ON m.source_id = ch.source_id
         WHERE ch.id = ?1",
    )?
    .query_row([chunk_id], |r| {
        Ok(ActiveChunkMeta {
            status: r.get(0)?,
            kind: r.get(1)?,
            scope: r.get(2)?,
            session: r.get(3)?,
        })
    })
    .optional()?)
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

    ensure_async_embed_queue(tx)?;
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
             JOIN chunks ch ON ch.id = q.chunk_id
             JOIN sources s ON s.id = ch.source_id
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
        .prepare_cached(
            "SELECT COUNT(DISTINCT q.chunk_id)
             FROM async_embed_queue q
             JOIN chunks ch ON ch.id = q.chunk_id
             JOIN sources s ON s.id = ch.source_id
             WHERE q.model_identity IN (SELECT value FROM json_each(?1))
               AND q.status IN ('pending', 'in_progress')
               AND s.status = 'indexed'",
        )?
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
               )
             ORDER BY ch.id ASC"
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
               )
             ORDER BY ch.id ASC"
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
               )
             ORDER BY ch.id ASC"
        }
        (false, false) => {
            "SELECT ch.id
             FROM chunks ch
             JOIN sources s ON s.id = ch.source_id
             JOIN memories m ON m.source_id = ch.source_id
             WHERE s.status = 'indexed'
             ORDER BY ch.id ASC"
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

    let mut total_enqueued = 0usize;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for (chunk_id, chunk_models) in missing_by_chunk {
        let batch_id = next_batch_id(now);
        let exclude_ids = HashSet::from([chunk_id]);
        let enq = enqueue_async_embeds_in_tx(
            &tx,
            &[chunk_id],
            &chunk_models,
            &batch_id,
            &exclude_ids,
            config,
            now,
        )?;
        total_enqueued += enq.enqueued_jobs;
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
         JOIN chunks ch ON ch.id = q.chunk_id
         JOIN sources s ON s.id = ch.source_id
         WHERE q.model_identity = ?1
           AND q.status IN ('pending', 'in_progress')
           AND s.status = 'indexed'
         ORDER BY q.chunk_id ASC",
    )?;
    let rows = stmt.query_map([model_identity], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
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

/// Reset terminal `failed` queue jobs for active chunks matching `models` back to `pending`.
/// Call only on explicit recovery entrypoints (startup, plugin refresh, or `hook embed`),
/// never inside the retry loop.
pub fn requeue_failed_for_models(
    c: &mut Connection,
    models: &[PathBuf],
    now: i64,
) -> Result<usize> {
    if models.is_empty() || !has_table(c, ASYNC_EMBED_QUEUE_TABLE)? {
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
    let models_json = serde_json::to_string(&model_ids)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let changed = tx
        .prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'pending',
                 attempts = 0,
                 next_retry_at = 0,
                 started_at = NULL,
                 last_error = NULL,
                 updated_at = ?1
             WHERE status = 'failed'
               AND model_identity IN (SELECT value FROM json_each(?2))
               AND chunk_id IN (
                   SELECT ch.id
                   FROM chunks ch
                   JOIN sources s ON s.id = ch.source_id
                   WHERE s.status = 'indexed'
               )",
        )?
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
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let failed = tx
        .prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'failed',
                 started_at = NULL,
                 next_retry_at = 0,
                 last_error = 'reclaimed_after_max_attempts',
                 updated_at = ?1
             WHERE status = 'in_progress'
               AND COALESCE(started_at, updated_at) <= ?2
               AND attempts >= max_attempts",
        )?
        .execute(params![now, cutoff])?;
    let requeued = tx
        .prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'pending',
                 started_at = NULL,
                 next_retry_at = ?1,
                 last_error = 'reclaimed_stale_inflight',
                 updated_at = ?1
             WHERE status = 'in_progress'
               AND COALESCE(started_at, updated_at) <= ?2
               AND attempts < max_attempts",
        )?
        .execute(params![now, cutoff])?;
    tx.commit()?;
    Ok(failed + requeued)
}

fn recurrence_row_count(c: &Connection) -> Result<usize> {
    if !has_table(c, "memory_recurrences")? {
        return Ok(0);
    }
    let n: i64 = c
        .prepare_cached("SELECT COUNT(*) FROM memory_recurrences")?
        .query_row([], |r| r.get(0))?;
    Ok(n.max(0) as usize)
}

fn claim_due_jobs(c: &mut Connection, limit: usize, now: i64) -> Result<(Vec<ClaimedJob>, usize)> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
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
    drop(stmt);

    let mut mark = tx.prepare_cached(
        "UPDATE async_embed_queue
         SET status = 'in_progress',
             attempts = ?2,
             started_at = ?3,
             updated_at = ?3
         WHERE id = ?1",
    )?;
    for job in &claimed {
        mark.execute(params![job.id, i64::from(job.attempts), now])?;
    }
    drop(mark);
    tx.commit()?;
    Ok((claimed, skipped_backoff.max(0) as usize))
}

fn mark_dropped(c: &Connection, id: i64, reason: &str, now: i64) -> Result<()> {
    c.prepare_cached(
        "UPDATE async_embed_queue
         SET status = 'dropped',
             started_at = NULL,
             next_retry_at = 0,
             last_error = ?2,
             updated_at = ?3
         WHERE id = ?1",
    )?
    .execute(params![id, reason, now])?;
    Ok(())
}

fn mark_failure(
    c: &Connection,
    job: &ClaimedJob,
    err: &anyhow::Error,
    config: AsyncEmbedConfig,
    now: i64,
) -> Result<bool> {
    let msg = format!("{err:#}");
    if job.attempts >= job.max_attempts {
        c.prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'failed',
                 started_at = NULL,
                 next_retry_at = 0,
                 last_error = ?2,
                 updated_at = ?3
             WHERE id = ?1",
        )?
        .execute(params![job.id, msg, now])?;
        Ok(true)
    } else {
        let delay = async_embed_backoff_secs(
            job.attempts,
            config.base_backoff_secs,
            config.max_backoff_secs,
        );
        let next_retry = now.saturating_add(delay);
        c.prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'pending',
                 started_at = NULL,
                 next_retry_at = ?2,
                 last_error = ?3,
                 updated_at = ?4
             WHERE id = ?1",
        )?
        .execute(params![job.id, next_retry, msg, now])?;
        Ok(false)
    }
}

fn completed_models_if_batch_ready(
    c: &Connection,
    batch_id: &str,
    chunk_id: i64,
    excluding_job_id: i64,
) -> Result<Option<Vec<String>>> {
    let incomplete: i64 = c
        .prepare_cached(
            "SELECT COUNT(*)
             FROM async_embed_queue
             WHERE batch_id = ?1 AND chunk_id = ?2 AND id <> ?3 AND status <> 'completed'",
        )?
        .query_row(params![batch_id, chunk_id, excluding_job_id], |r| r.get(0))?;
    if incomplete > 0 {
        return Ok(None);
    }
    let mut stmt = c.prepare_cached(
        "SELECT model_identity
         FROM async_embed_queue
         WHERE batch_id = ?1 AND chunk_id = ?2 AND (status = 'completed' OR id = ?3)
         ORDER BY model_identity ASC",
    )?;
    let rows = stmt.query_map(params![batch_id, chunk_id, excluding_job_id], |r| {
        r.get::<_, String>(0)
    })?;
    Ok(Some(rows.collect::<rusqlite::Result<Vec<_>>>()?))
}

fn enrich_completed_chunk(
    c: &mut Connection,
    job: &ClaimedJob,
    meta: &ActiveChunkMeta,
) -> Result<(Option<Vec<Value>>, Option<String>, usize)> {
    let Some(model_ids) = completed_models_if_batch_ready(c, &job.batch_id, job.chunk_id, job.id)?
    else {
        return Ok((None, None, 0));
    };
    if model_ids.is_empty() || meta.scope == "personal" {
        return Ok((None, None, 0));
    }

    let mut exclude_ids: HashSet<i64> = serde_json::from_str::<Vec<i64>>(&job.exclude_ids_json)
        .unwrap_or_default()
        .into_iter()
        .collect();
    exclude_ids.insert(job.chunk_id);

    let mut stored = vec![json!({
        "id": job.chunk_id,
        "kind": meta.kind,
        "scope": meta.scope,
    })];
    let active_saved = vec![(0usize, job.chunk_id, meta.scope.clone())];
    super::attach_possible_supersedes(
        c,
        &mut stored,
        &active_saved,
        &exclude_ids,
        &model_ids,
        SUPERSESSION_COSINE_THRESHOLD,
    )?;

    let hints = stored[0]["possible_supersedes"].as_array().cloned();
    let mut hints_json = None;
    let mut recurrences_recorded = 0usize;
    if let Some(ref items) = hints
        && !items.is_empty()
    {
        hints_json = Some(serde_json::to_string(items)?);
        if meta.kind == "fix" {
            let before = recurrence_row_count(c)?;
            let mut fix_sessions = HashMap::new();
            fix_sessions.insert(job.chunk_id, meta.session.as_deref());
            super::record_fix_recurrences_checked(c, &stored, &fix_sessions)?;
            let after = recurrence_row_count(c)?;
            recurrences_recorded = after.saturating_sub(before);
        }
    }
    Ok((hints, hints_json, recurrences_recorded))
}

fn mark_completed_with_hints(
    c: &mut Connection,
    job: &ClaimedJob,
    hints_json: Option<&str>,
    now: i64,
) -> Result<()> {
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if let Some(hj) = hints_json {
        tx.prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'completed',
                 hints_json = ?2,
                 started_at = NULL,
                 last_error = NULL,
                 updated_at = ?3
             WHERE id = ?1",
        )?
        .execute(params![job.id, hj, now])?;
        tx.prepare_cached(
            "UPDATE async_embed_queue
             SET hints_json = ?1,
                 updated_at = ?2
             WHERE batch_id = ?3 AND chunk_id = ?4 AND id <> ?5 AND status = 'completed'",
        )?
        .execute(params![hj, now, job.batch_id, job.chunk_id, job.id])?;
    } else {
        tx.prepare_cached(
            "UPDATE async_embed_queue
             SET status = 'completed',
                 started_at = NULL,
                 last_error = NULL,
                 updated_at = ?2
             WHERE id = ?1",
        )?
        .execute(params![job.id, now])?;
    }
    tx.commit()?;
    Ok(())
}

/// Drain due jobs from `async_embed_queue` using `embed_fn(conn, chunk_id, model_identity)`.
///
/// Enforces:
/// - Liveness guard: inactive (superseded/deleted/pending) sources are marked `dropped` and never resurrected.
/// - Bounded retries with exponential backoff and terminal `failed` state.
/// - Exact supersession & fix-recurrence parity with synchronous `write::post_commit_enrich`,
///   computed before marking the job `completed` so enrichment failures retry cleanly.
pub fn drain_async_embed_queue<F>(
    c: &mut Connection,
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
    let (claimed, skipped_backoff) = claim_due_jobs(c, config.batch_limit, now)?;
    let mut report = AsyncEmbedDrainReport {
        claimed: claimed.len(),
        skipped_backoff,
        ..AsyncEmbedDrainReport::default()
    };

    for job in claimed {
        let Some(meta) = active_chunk_meta(c, job.chunk_id)? else {
            mark_dropped(c, job.id, "source_missing", now)?;
            report.dropped += 1;
            continue;
        };
        if meta.status != "indexed" {
            mark_dropped(c, job.id, "source_inactive", now)?;
            report.dropped += 1;
            continue;
        }

        if let Err(err) = embed_fn(c, job.chunk_id, &job.model_identity) {
            if mark_failure(c, &job, &err, config, now)? {
                report.failed += 1;
            } else {
                report.retried += 1;
            }
            continue;
        }

        let Some(after_meta) = active_chunk_meta(c, job.chunk_id)? else {
            mark_dropped(c, job.id, "source_missing_after_embed", now)?;
            report.dropped += 1;
            continue;
        };
        if after_meta.status != "indexed" {
            mark_dropped(c, job.id, "source_inactive_after_embed", now)?;
            report.dropped += 1;
            continue;
        }

        let (hints, hints_json, recs) = match enrich_completed_chunk(c, &job, &after_meta) {
            Ok(outcome) => outcome,
            Err(err) => {
                if mark_failure(c, &job, &err, config, now)? {
                    report.failed += 1;
                } else {
                    report.retried += 1;
                }
                continue;
            }
        };

        if let Err(err) = mark_completed_with_hints(c, &job, hints_json.as_deref(), now) {
            if mark_failure(c, &job, &err, config, now)? {
                report.failed += 1;
            } else {
                report.retried += 1;
            }
            continue;
        }

        report.completed += 1;
        if let Some(hints) = hints {
            report.hints_by_chunk.insert(job.chunk_id, hints);
        }
        report.recurrences_recorded += recs;
    }

    Ok(report)
}

/// Drain due jobs using real embedding models on disk via `footnote_search::semantic::rebuild`.
pub fn drain_async_embed_queue_with_models(
    c: &mut Connection,
    models: &[PathBuf],
    config: AsyncEmbedConfig,
    now: i64,
) -> Result<AsyncEmbedDrainReport> {
    let mut by_id: HashMap<String, PathBuf> = HashMap::new();
    for model in models {
        if let Ok((id, _)) = semantic::identity(model) {
            by_id.insert(id, model.clone());
        }
    }
    if !by_id.is_empty() {
        let mut model_ids: Vec<String> = by_id.keys().cloned().collect();
        model_ids.sort();
        reconcile_missing_async_embeds(c, &model_ids, config, now)?;
    }
    let mut rebuilt: HashSet<String> = HashSet::new();
    drain_async_embed_queue(c, config, now, |conn, _chunk_id, model_identity| {
        let model_path = by_id
            .get(model_identity)
            .with_context(|| format!("model {model_identity} is not configured for drain"))?;
        if rebuilt.contains(model_identity) {
            return Ok(());
        }
        semantic::rebuild(conn, std::slice::from_ref(model_path))?;
        rebuilt.insert(model_identity.to_string());
        Ok(())
    })
}
