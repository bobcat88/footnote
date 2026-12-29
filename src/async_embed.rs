// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Lazy in-process background drainer for `async_embed_queue` (#735).
//!
//! Spawns no thread until the first async save (or daemon startup recovery) requests work.
//! Coalesces concurrent wakeups onto one worker thread and shuts down/joins cleanly on `Drop`
//! (and before `daemon::run` exits) so no process leaks or locks temporary directories.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Background embedding drains currently running, separate from `mcp::IN_FLIGHT` so daemon exit
/// timing is unaffected while idle cache unloading waits for active drains (#1190).
pub(crate) static ACTIVE_DRAINS: AtomicUsize = AtomicUsize::new(0);
/// When the last background embedding drain that claimed work ended (Unix seconds, #1190).
pub(crate) static LAST_ACTIVITY: AtomicU64 = AtomicU64::new(0);

/// Panic-safe guard counting an active drain pass for `daemon::trim_idle_caches` (#1190).
/// Refreshes `LAST_ACTIVITY` before decrementing `ACTIVE_DRAINS` so a watcher that observes
/// `ACTIVE_DRAINS == 0` always sees the updated timestamp.
struct DrainActivityGuard {
    claimed: bool,
}

impl DrainActivityGuard {
    fn enter() -> Self {
        ACTIVE_DRAINS.fetch_add(1, Ordering::SeqCst);
        Self { claimed: false }
    }

    fn mark_claimed(&mut self) {
        self.claimed = true;
    }
}

impl Drop for DrainActivityGuard {
    fn drop(&mut self) {
        if self.claimed || std::thread::panicking() {
            LAST_ACTIVITY.store(footnote_core::now_secs(), Ordering::SeqCst);
        }
        ACTIVE_DRAINS.fetch_sub(1, Ordering::SeqCst);
    }
}

const MAX_DRAIN_BATCHES: usize = 16;
const MAX_WAKE_WAIT_SECS: u64 = 86_400;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DrainOutcome {
    completed: usize,
    claimed: usize,
    next_wake_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DrainPass {
    claimed: usize,
    next_wake_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackfillPhase {
    None,
    /// Requeue terminal failed rows once and rebuild vectors once the queue drains.
    Start,
    /// Continuation of an active backfill: rebuild once the queue drains without requeuing again.
    Continue,
}

#[derive(Debug, Clone, Copy)]
struct DrainerRuntimeConfig {
    queue: crate::memory::AsyncEmbedConfig,
    idle_retry_wait: Duration,
}

impl Default for DrainerRuntimeConfig {
    fn default() -> Self {
        Self {
            queue: crate::memory::AsyncEmbedConfig::default(),
            idle_retry_wait: Duration::from_secs(1),
        }
    }
}

struct DrainerState {
    models: Vec<PathBuf>,
    dirty: bool,
    backfill: bool,
    shutdown: bool,
}

struct WorkerHandle {
    shared: Arc<(Mutex<DrainerState>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

/// Filter configured models to those with a manifest that this installation can currently load.
pub(crate) fn loadable_models(state: &Path, models: &[PathBuf]) -> Vec<PathBuf> {
    models
        .iter()
        .filter(|p| {
            p.join("manifest.json").is_file()
                && (!p.join("model.gguf").exists() || footnote_search::gguf_runtime_ready_in(state))
        })
        .cloned()
        .collect()
}

pub(crate) struct AsyncEmbedDrainer {
    worker: Mutex<Option<WorkerHandle>>,
    config: DrainerRuntimeConfig,
}

impl AsyncEmbedDrainer {
    pub(crate) fn new() -> Self {
        Self {
            worker: Mutex::new(None),
            config: DrainerRuntimeConfig::default(),
        }
    }

    #[cfg(test)]
    fn with_config(config: DrainerRuntimeConfig) -> Self {
        Self {
            worker: Mutex::new(None),
            config,
        }
    }

    /// Wake (or lazily start) the background drainer for `db` with `models`.
    pub(crate) fn schedule(&self, db: &Path, models: &[PathBuf]) {
        self.schedule_inner(db, models, false);
    }

    /// Wake (or lazily start) the background drainer for startup recovery and vector backfill.
    pub(crate) fn schedule_startup_backfill(&self, db: &Path, models: &[PathBuf]) {
        self.schedule_inner(db, models, true);
    }

    fn schedule_inner(&self, db: &Path, models: &[PathBuf], backfill: bool) {
        if models.is_empty() || !db.exists() {
            return;
        }
        let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        let mut merged_models = Vec::new();
        let mut merged_backfill = backfill;
        if guard
            .as_ref()
            .is_some_and(|h| h.join.as_ref().is_none_or(JoinHandle::is_finished))
            && let Some(mut dead) = guard.take()
        {
            let was_shutdown = {
                let (lock, _) = &*dead.shared;
                let state = lock.lock().unwrap_or_else(|e| e.into_inner());
                merged_models.extend(state.models.iter().cloned());
                merged_backfill |= state.backfill;
                state.shutdown
            };
            if let Some(join) = dead.join.take() {
                match join.join() {
                    Ok(()) => {
                        if !was_shutdown {
                            eprintln!(
                                "footnote: async memory embed drainer exited unexpectedly; respawning"
                            );
                        }
                    }
                    Err(_) => {
                        eprintln!("footnote: async memory embed drainer panicked; respawning");
                    }
                }
            }
            if was_shutdown {
                return;
            }
        } else if let Some(handle) = guard.as_ref() {
            let (lock, cvar) = &*handle.shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                return;
            }
            for model in models {
                if !state.models.contains(model) {
                    state.models.push(model.clone());
                }
            }
            state.dirty = true;
            state.backfill |= backfill;
            cvar.notify_one();
            return;
        }

        for model in models {
            if !merged_models.contains(model) {
                merged_models.push(model.clone());
            }
        }
        let shared = Arc::new((
            Mutex::new(DrainerState {
                models: merged_models,
                dirty: true,
                backfill: merged_backfill,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let db_path = db.to_path_buf();
        let config = self.config;
        match std::thread::Builder::new()
            .name("footnote-mem-embed".to_string())
            .spawn(move || worker_loop_with_config(db_path, worker_shared, config))
        {
            Ok(join) => {
                *guard = Some(WorkerHandle {
                    shared,
                    join: Some(join),
                });
            }
            Err(err) => {
                eprintln!("footnote: could not start async memory embed drainer: {err}");
            }
        }
    }

    /// Signal shutdown and join the worker thread if it was started.
    pub(crate) fn shutdown(&self) {
        let handle = {
            let mut guard = self.worker.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut handle) = handle {
            let (lock, cvar) = &*handle.shared;
            {
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                state.shutdown = true;
                cvar.notify_one();
            }
            if let Some(join) = handle.join.take()
                && join.join().is_err()
            {
                eprintln!("footnote: async memory embed drainer panicked during shutdown");
            }
        }
    }
}

impl Drop for AsyncEmbedDrainer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn take_dirty(state: &mut DrainerState) -> (Vec<PathBuf>, bool) {
    state.dirty = false;
    let backfill = state.backfill;
    state.backfill = false;
    (state.models.clone(), backfill)
}

fn worker_loop_with_config(
    db: PathBuf,
    shared: Arc<(Mutex<DrainerState>, Condvar)>,
    config: DrainerRuntimeConfig,
) {
    worker_loop_with_runner(db, shared, config, drain_db_once_with_config);
}

fn worker_loop_with_runner<F>(
    db: PathBuf,
    shared: Arc<(Mutex<DrainerState>, Condvar)>,
    config: DrainerRuntimeConfig,
    mut drain_pass: F,
) where
    F: FnMut(&Path, &[PathBuf], BackfillPhase, crate::memory::AsyncEmbedConfig) -> DrainPass,
{
    let (lock, cvar) = &*shared;
    let mut last_pass = DrainPass::default();
    let mut has_run = false;
    let mut pending_backfill = false;
    let mut pending_requeue = false;
    loop {
        let models = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.dirty {
                    let (models, backfill) = take_dirty(&mut state);
                    if backfill {
                        pending_backfill = true;
                        pending_requeue = true;
                    }
                    break models;
                }
                if state.shutdown {
                    return;
                }
                let Some(wake_ts) = (if has_run {
                    last_pass.next_wake_at
                } else {
                    None
                }) else {
                    pending_backfill = false;
                    pending_requeue = false;
                    state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
                    continue;
                };
                let now = now_i64();
                let wait = if wake_ts <= now {
                    if last_pass.claimed > 0 {
                        drop(state);
                        std::thread::yield_now();
                        state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if state.dirty {
                            let (models, backfill) = take_dirty(&mut state);
                            if backfill {
                                pending_backfill = true;
                                pending_requeue = true;
                            }
                            break models;
                        }
                        if state.shutdown {
                            return;
                        }
                        break state.models.clone();
                    }
                    config.idle_retry_wait
                } else {
                    let wait_secs = u64::try_from(wake_ts.saturating_sub(now))
                        .unwrap_or(u64::MAX)
                        .min(MAX_WAKE_WAIT_SECS);
                    Duration::from_secs(wait_secs)
                };
                let (guard, wait_res) = cvar
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|e| e.into_inner());
                state = guard;
                if state.dirty {
                    continue;
                }
                if state.shutdown {
                    return;
                }
                if wait_res.timed_out() {
                    break state.models.clone();
                }
            }
        };
        let phase = if pending_requeue {
            BackfillPhase::Start
        } else if pending_backfill {
            BackfillPhase::Continue
        } else {
            BackfillPhase::None
        };
        pending_requeue = false;
        last_pass = drain_pass(&db, &models, phase, config.queue);
        has_run = true;
        if last_pass.next_wake_at.is_none() {
            pending_backfill = false;
        }
    }
}

/// Unix seconds as the queue stores them.
fn now_i64() -> i64 {
    i64::try_from(footnote_core::now_secs()).unwrap_or(i64::MAX)
}

/// Reclaim stale in-flight rows and drain up to `MAX_DRAIN_BATCHES` batches from `async_embed_queue`.
/// On `BackfillPhase::Start` (startup recovery), terminal `failed` rows for active chunks matching
/// `models` are requeued once before draining; on `Start` and `Continue`, `semantic::rebuild` runs
/// afterwards only if no queue rows remain `pending`, `in_progress`, or `failed` while
/// `needs_rebuild` is still true.
fn drain_db_once_with_config(
    db: &Path,
    models: &[PathBuf],
    backfill: BackfillPhase,
    config: crate::memory::AsyncEmbedConfig,
) -> DrainPass {
    if models.is_empty() || !db.exists() {
        return DrainPass::default();
    }
    let resolved = crate::memory::resolve_drain_models(models);
    if resolved.is_empty() {
        return DrainPass::default();
    }
    let model_ids: Vec<&str> = resolved.iter().map(|(id, _)| id.as_str()).collect();
    let mut conn = match crate::app::open(db, true) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("footnote: async embed drainer could not open db: {err}");
            return DrainPass::default();
        }
    };
    if backfill == BackfillPhase::Start {
        let now = now_i64();
        if let Err(err) = crate::memory::requeue_failed_for_models(&mut conn, models, now) {
            eprintln!("footnote: async embed failed-row requeue failed: {err}");
        }
    }
    let pass = match drain_conn_bounded_with_resolved(&mut conn, models, &resolved, config) {
        Ok(outcome) => DrainPass {
            claimed: outcome.claimed,
            next_wake_at: outcome.next_wake_at,
        },
        Err(err) => {
            eprintln!("footnote: async embed drain failed: {err}");
            DrainPass {
                claimed: 0,
                next_wake_at: crate::memory::next_async_embed_wake_at_for_models(
                    &conn,
                    &model_ids,
                    config.stale_inflight_secs,
                )
                .ok()
                .flatten(),
            }
        }
    };
    if backfill != BackfillPhase::None
        && matches!(
            crate::memory::has_pending_async_embeds_for_models(&conn, &model_ids),
            Ok(false)
        )
        && matches!(
            crate::memory::has_failed_async_embeds_for_models(&conn, &model_ids),
            Ok(false)
        )
        && matches!(crate::semantic::needs_rebuild(&conn, models), Ok(true))
    {
        let mut activity = DrainActivityGuard::enter();
        activity.mark_claimed();
        if let Err(err) = crate::semantic::rebuild(&mut conn, models) {
            eprintln!("footnote: startup vector backfill failed: {err}");
        }
    }
    pass
}

/// Shared bounded reclaim + drain loop for both `AsyncEmbedDrainer` and `hook embed`.
pub(crate) fn drain_conn_bounded(
    conn: &mut rusqlite::Connection,
    models: &[PathBuf],
) -> anyhow::Result<usize> {
    drain_conn_bounded_with_config(conn, models, crate::memory::AsyncEmbedConfig::default())
        .map(|outcome| outcome.completed)
}

fn drain_conn_bounded_with_config(
    conn: &mut rusqlite::Connection,
    models: &[PathBuf],
    config: crate::memory::AsyncEmbedConfig,
) -> anyhow::Result<DrainOutcome> {
    if models.is_empty() || !crate::memory::has_pending_async_embeds(conn)? {
        return Ok(DrainOutcome::default());
    }
    let resolved = crate::memory::resolve_drain_models(models);
    drain_conn_bounded_with_resolved(conn, models, &resolved, config)
}

fn drain_conn_bounded_with_resolved(
    conn: &mut rusqlite::Connection,
    models: &[PathBuf],
    resolved: &[(String, PathBuf)],
    config: crate::memory::AsyncEmbedConfig,
) -> anyhow::Result<DrainOutcome> {
    if resolved.is_empty() {
        return Ok(DrainOutcome::default());
    }
    let model_ids: Vec<&str> = resolved.iter().map(|(id, _)| id.as_str()).collect();
    drain_conn_bounded_with_runner(conn, models, &model_ids, config, |c, _models, cfg, now| {
        crate::memory::drain_async_embed_queue_with_resolved_models(c, resolved, cfg, now)
    })
}

fn drain_conn_bounded_with_runner<F>(
    conn: &mut rusqlite::Connection,
    models: &[PathBuf],
    model_ids: &[&str],
    config: crate::memory::AsyncEmbedConfig,
    mut drain_batch: F,
) -> anyhow::Result<DrainOutcome>
where
    F: FnMut(
        &mut rusqlite::Connection,
        &[PathBuf],
        crate::memory::AsyncEmbedConfig,
        i64,
    ) -> anyhow::Result<crate::memory::AsyncEmbedDrainReport>,
{
    if models.is_empty()
        || model_ids.is_empty()
        || !crate::memory::has_pending_async_embeds_for_models(conn, model_ids)?
    {
        return Ok(DrainOutcome::default());
    }
    let mut activity = DrainActivityGuard::enter();
    let mut total_completed = 0usize;
    let mut total_claimed = 0usize;
    let mut last_now: Option<i64> = None;
    for _ in 0..MAX_DRAIN_BATCHES {
        let now = now_i64();
        if last_now != Some(now) {
            crate::memory::reclaim_stale_inflight(conn, now, config.stale_inflight_secs)?;
            last_now = Some(now);
        }
        let report = match drain_batch(conn, models, config, now) {
            Ok(report) => report,
            Err(err) => {
                activity.mark_claimed();
                return Err(err);
            }
        };
        total_completed = total_completed.saturating_add(report.completed);
        total_claimed = total_claimed.saturating_add(report.claimed);
        if total_claimed > 0 {
            activity.mark_claimed();
        }
        if report.claimed == 0 {
            break;
        }
    }
    let next_wake_at = crate::memory::next_async_embed_wake_at_for_models(
        conn,
        model_ids,
        config.stale_inflight_secs,
    )?;
    Ok(DrainOutcome {
        completed: total_completed,
        claimed: total_claimed,
        next_wake_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_fake_model(dir: &Path) -> PathBuf {
        let fake_model = dir.join("fake-model");
        std::fs::create_dir_all(&fake_model).unwrap();
        std::fs::write(
            fake_model.join("manifest.json"),
            json!({
                "runtime": "unsupported-test-runtime",
                "files": {},
                "pooling": "attention-mask-mean-l2",
                "query_prefix": "",
                "passage_prefix": "",
                "max_length": 512,
                "dimension": 384
            })
            .to_string(),
        )
        .unwrap();
        fake_model
    }

    #[test]
    fn schedule_and_shutdown_drain_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let fake_model = write_fake_model(dir.path());

        let mut conn = crate::app::open(&db, true).unwrap();
        let report = crate::memory::remember_with_embed_mode(
            &mut conn,
            &json!([{"kind": "fact", "scope": "demo", "text": "drain smoke", "observed_at": "2026-12-21"}]),
            std::slice::from_ref(&fake_model),
            "mcp",
            Some("demo"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        assert_eq!(report["embeddings"]["mode"], "async");
        drop(conn);

        let drainer = AsyncEmbedDrainer::new();
        drainer.schedule(&db, std::slice::from_ref(&fake_model));
        drainer.shutdown();

        let conn = crate::app::open(&db, false).unwrap();
        let err: Option<String> = conn
            .query_row(
                "SELECT last_error FROM async_embed_queue LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            err.unwrap_or_default()
                .contains("unsupported embedding runtime: unsupported-test-runtime")
        );
    }

    #[test]
    fn schedule_startup_backfill_requeues_failed_row_without_looping() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let fake_model = write_fake_model(dir.path());

        let mut conn = crate::app::open(&db, true).unwrap();
        crate::memory::remember_with_embed_mode(
            &mut conn,
            &json!([{"kind": "fact", "scope": "demo", "text": "failed backfill smoke", "observed_at": "2026-12-22"}]),
            std::slice::from_ref(&fake_model),
            "mcp",
            Some("demo"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        conn.execute(
            "UPDATE async_embed_queue SET status = 'failed', attempts = 3, next_retry_at = 999, last_error = 'old error'",
            [],
        )
        .unwrap();
        drop(conn);

        let drainer = AsyncEmbedDrainer::new();
        drainer.schedule_startup_backfill(&db, std::slice::from_ref(&fake_model));
        drainer.shutdown();

        let conn = crate::app::open(&db, false).unwrap();
        let (status, attempts, err): (String, i64, Option<String>) = conn
            .query_row(
                "SELECT status, attempts, last_error FROM async_embed_queue LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(attempts, 1);
        assert!(
            err.unwrap_or_default()
                .contains("unsupported embedding runtime: unsupported-test-runtime")
        );
    }

    #[test]
    fn autonomous_retry_wakes_without_second_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let fake_model = write_fake_model(dir.path());

        let mut conn = crate::app::open(&db, true).unwrap();
        crate::memory::remember_with_embed_mode(
            &mut conn,
            &json!([{"kind": "fact", "scope": "demo", "text": "retry wakeup probe", "observed_at": "2026-12-22"}]),
            std::slice::from_ref(&fake_model),
            "mcp",
            Some("demo"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        drop(conn);

        let cfg = DrainerRuntimeConfig {
            queue: crate::memory::AsyncEmbedConfig {
                max_attempts: 3,
                base_backoff_secs: 1,
                max_backoff_secs: 1,
                stale_inflight_secs: 300,
                batch_limit: 64,
            },
            idle_retry_wait: Duration::from_millis(50),
        };
        let drainer = AsyncEmbedDrainer::with_config(cfg);
        drainer.schedule(&db, std::slice::from_ref(&fake_model));

        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let mut status = String::new();
        let mut attempts = 0i64;
        while std::time::Instant::now() < deadline {
            let conn = crate::app::open(&db, false).unwrap();
            (status, attempts) = conn
                .query_row(
                    "SELECT status, attempts FROM async_embed_queue LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            if status == "failed" && attempts == 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        drainer.shutdown();

        assert_eq!(
            (status.as_str(), attempts),
            ("failed", 3),
            "expected autonomous retry wakeups through max_attempts without another schedule()"
        );
    }

    #[test]
    fn stale_inflight_reclaims_and_completes_autonomously() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let fake_model = write_fake_model(dir.path());

        let mut conn = crate::app::open(&db, true).unwrap();
        crate::memory::remember_with_embed_mode(
            &mut conn,
            &json!([{"kind": "fact", "scope": "demo", "text": "stale inflight probe", "observed_at": "2026-12-22"}]),
            std::slice::from_ref(&fake_model),
            "mcp",
            Some("demo"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        let now = now_i64();
        conn.execute(
            "UPDATE async_embed_queue SET status = 'in_progress', attempts = 1, started_at = ?1, updated_at = ?1",
            [now],
        )
        .unwrap();
        drop(conn);

        let shared = Arc::new((
            Mutex::new(DrainerState {
                models: vec![fake_model],
                dirty: true,
                backfill: false,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let db_path = db.clone();
        let cfg = DrainerRuntimeConfig {
            queue: crate::memory::AsyncEmbedConfig {
                max_attempts: 3,
                base_backoff_secs: 1,
                max_backoff_secs: 1,
                stale_inflight_secs: 1,
                batch_limit: 64,
            },
            idle_retry_wait: Duration::from_millis(50),
        };
        let join = std::thread::spawn(move || {
            worker_loop_with_runner(db_path, worker_shared, cfg, |db, models, _bf, qcfg| {
                let mut conn = crate::app::open(db, true).unwrap();
                let resolved = crate::memory::resolve_drain_models(models);
                let model_ids: Vec<&str> = resolved.iter().map(|(id, _)| id.as_str()).collect();
                let outcome = drain_conn_bounded_with_runner(
                    &mut conn,
                    models,
                    &model_ids,
                    qcfg,
                    |c, _ms, ccfg, t| {
                        crate::memory::drain_async_embed_queue_for_models(
                            c,
                            Some(&model_ids),
                            ccfg,
                            t,
                            |_, _, _| Ok(()),
                        )
                    },
                )
                .unwrap();
                DrainPass {
                    claimed: outcome.claimed,
                    next_wake_at: outcome.next_wake_at,
                }
            });
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        let mut status = String::new();
        while std::time::Instant::now() < deadline {
            let conn = crate::app::open(&db, false).unwrap();
            status = conn
                .query_row("SELECT status FROM async_embed_queue LIMIT 1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            if status == "completed" {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        {
            let (lock, cvar) = &*shared;
            let mut state = lock.lock().unwrap();
            state.shutdown = true;
            cvar.notify_one();
        }
        join.join().unwrap();

        assert_eq!(
            status, "completed",
            "expected fresh in_progress row to reclaim and complete autonomously"
        );
    }

    #[test]
    fn drains_more_than_max_batches_across_passes() {
        const TOTAL_JOBS: usize = 1_100;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let fake_model = write_fake_model(dir.path());
        let (model_id, _) = footnote_search::semantic::identity(&fake_model).unwrap();

        let mut conn = crate::app::open(&db, true).unwrap();
        crate::memory::ensure_async_embed_queue(&conn).unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "INSERT INTO sources(root, path, sha256, revision, status, extractor) VALUES ('memory:personal', 'memory://bulk', 'bulk-h', 1, 'indexed', 'memory-v1')",
            [],
        )
        .unwrap();
        let source_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO memories(source_id, kind, scope, observed_at, session, supersedes) VALUES (?1, 'fact', 'personal', '2026-12-22', NULL, NULL)",
            [source_id],
        )
        .unwrap();
        {
            let mut ins_chunk = tx
                .prepare(
                    "INSERT INTO chunks(source_id, heading, line, text) VALUES (?1, '', ?2, ?3)",
                )
                .unwrap();
            let mut ins_job = tx
                .prepare(
                    "INSERT INTO async_embed_queue(chunk_id, source_id, model_identity, batch_id, exclude_ids_json, status, attempts, max_attempts, next_retry_at, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, '[]', 'pending', 0, 3, 0, 0, 0)",
                )
                .unwrap();
            for i in 0..TOTAL_JOBS {
                ins_chunk
                    .execute(rusqlite::params![
                        source_id,
                        i as i64 + 1,
                        format!("job {i}")
                    ])
                    .unwrap();
                let chunk_id = tx.last_insert_rowid();
                ins_job
                    .execute(rusqlite::params![
                        chunk_id,
                        source_id,
                        model_id,
                        format!("b-{i}")
                    ])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
        drop(conn);

        let shared = Arc::new((
            Mutex::new(DrainerState {
                models: vec![fake_model],
                dirty: true,
                backfill: false,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let db_path = db.clone();
        let pass_claims = Arc::new(Mutex::new(Vec::<usize>::new()));
        let pass_claims_worker = Arc::clone(&pass_claims);
        let cfg = DrainerRuntimeConfig::default();
        let join = std::thread::spawn(move || {
            worker_loop_with_runner(db_path, worker_shared, cfg, |db, models, _bf, qcfg| {
                let mut conn = crate::app::open(db, true).unwrap();
                let resolved = crate::memory::resolve_drain_models(models);
                let model_ids: Vec<&str> = resolved.iter().map(|(id, _)| id.as_str()).collect();
                let outcome = drain_conn_bounded_with_runner(
                    &mut conn,
                    models,
                    &model_ids,
                    qcfg,
                    |c, _ms, ccfg, t| {
                        crate::memory::drain_async_embed_queue_for_models(
                            c,
                            Some(&model_ids),
                            ccfg,
                            t,
                            |_, _, _| Ok(()),
                        )
                    },
                )
                .unwrap();
                pass_claims_worker.lock().unwrap().push(outcome.claimed);
                DrainPass {
                    claimed: outcome.claimed,
                    next_wake_at: outcome.next_wake_at,
                }
            });
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut completed = 0i64;
        while std::time::Instant::now() < deadline {
            let conn = crate::app::open(&db, false).unwrap();
            completed = conn
                .query_row(
                    "SELECT COUNT(*) FROM async_embed_queue WHERE status = 'completed'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if completed == TOTAL_JOBS as i64 {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        {
            let (lock, cvar) = &*shared;
            let mut state = lock.lock().unwrap();
            state.shutdown = true;
            cvar.notify_one();
        }
        join.join().unwrap();

        assert_eq!(completed, TOTAL_JOBS as i64);
        assert_eq!(*pass_claims.lock().unwrap(), vec![1_024, 76]);
        let conn = crate::app::open(&db, false).unwrap();
        assert_eq!(
            crate::memory::next_async_embed_wake_at(&conn, 300).unwrap(),
            None
        );
    }

    #[test]
    fn shutdown_returns_immediately_with_future_retry_pending() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let fake_model = write_fake_model(dir.path());

        let mut conn = crate::app::open(&db, true).unwrap();
        crate::memory::remember_with_embed_mode(
            &mut conn,
            &json!([{"kind": "fact", "scope": "demo", "text": "shutdown backoff probe", "observed_at": "2026-12-22"}]),
            std::slice::from_ref(&fake_model),
            "mcp",
            Some("demo"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        drop(conn);

        let cfg = DrainerRuntimeConfig {
            queue: crate::memory::AsyncEmbedConfig {
                max_attempts: 3,
                base_backoff_secs: 60,
                max_backoff_secs: 60,
                stale_inflight_secs: 300,
                batch_limit: 64,
            },
            idle_retry_wait: Duration::from_secs(1),
        };
        let drainer = AsyncEmbedDrainer::with_config(cfg);
        drainer.schedule(&db, std::slice::from_ref(&fake_model));

        // Wait for the first failed attempt to schedule a 60s future retry.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut next_retry_at = 0i64;
        while std::time::Instant::now() < deadline {
            let conn = crate::app::open(&db, false).unwrap();
            let (attempts, retry_at): (i64, i64) = conn
                .query_row(
                    "SELECT attempts, next_retry_at FROM async_embed_queue LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            if attempts >= 1 && retry_at > 0 {
                next_retry_at = retry_at;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let now = now_i64();
        assert!(
            next_retry_at > now + 30,
            "expected future retry backoff, got next_retry_at={next_retry_at}, now={now}"
        );

        let start = std::time::Instant::now();
        drainer.shutdown();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown stalled waiting on future retry backoff: {elapsed:?}"
        );
    }

    fn write_named_fake_model(dir: &Path, name: &str) -> PathBuf {
        let model_dir = dir.join(name);
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(
            model_dir.join("manifest.json"),
            json!({
                "name": name,
                "runtime": "unsupported-test-runtime",
                "files": {},
                "pooling": "attention-mask-mean-l2",
                "query_prefix": "",
                "passage_prefix": "",
                "max_length": 512,
                "dimension": 384
            })
            .to_string(),
        )
        .unwrap();
        model_dir
    }

    #[test]
    fn drainer_only_claims_configured_model_and_clears_next_wake_at() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let model_a = write_named_fake_model(dir.path(), "model-a");
        let model_b = write_named_fake_model(dir.path(), "model-b");
        let (id_a, _) = footnote_search::semantic::identity(&model_a).unwrap();
        let (id_b, _) = footnote_search::semantic::identity(&model_b).unwrap();
        assert_ne!(id_a, id_b);

        let mut conn = crate::app::open(&db, true).unwrap();
        crate::memory::remember_with_embed_mode(
            &mut conn,
            &json!([{"kind": "fact", "scope": "demo", "text": "saved with model a", "observed_at": "2026-12-22"}]),
            std::slice::from_ref(&model_a),
            "mcp",
            Some("demo"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        crate::memory::remember_with_embed_mode(
            &mut conn,
            &json!([{"kind": "fact", "scope": "demo", "text": "saved with explicit model b", "observed_at": "2026-12-22"}]),
            std::slice::from_ref(&model_b),
            "mcp",
            Some("demo"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();

        // Drain with only model A configured in the drainer: model A completes, model B stays
        // pending with attempts == 0, and next_wake_at is None (preventing infinite wake-up spin).
        let cfg = crate::memory::AsyncEmbedConfig::default();
        let model_ids = [id_a.as_str()];
        let outcome = drain_conn_bounded_with_runner(
            &mut conn,
            std::slice::from_ref(&model_a),
            &model_ids,
            cfg,
            |c, _ms, ccfg, t| {
                crate::memory::drain_async_embed_queue_for_models(
                    c,
                    Some(&model_ids),
                    ccfg,
                    t,
                    |_, _, _| Ok(()),
                )
            },
        )
        .unwrap();
        assert_eq!(outcome.claimed, 1);
        assert_eq!(outcome.completed, 1);
        assert_eq!(outcome.next_wake_at, None);

        let (st_a, att_a): (String, i64) = conn
            .query_row(
                "SELECT status, attempts FROM async_embed_queue WHERE model_identity = ?1",
                [&id_a],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((st_a.as_str(), att_a), ("completed", 1));

        let (st_b, att_b, err_b): (String, i64, Option<String>) = conn
            .query_row(
                "SELECT status, attempts, last_error FROM async_embed_queue WHERE model_identity = ?1",
                [&id_b],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((st_b.as_str(), att_b, err_b), ("pending", 0, None));
        drop(conn);

        // Running the full db pass with only model A when only model B remains pending returns
        // claimed = 0 and next_wake_at = None, leaving model B completely untouched.
        let pass = drain_db_once_with_config(
            &db,
            std::slice::from_ref(&model_a),
            BackfillPhase::None,
            cfg,
        );
        assert_eq!(pass.claimed, 0);
        assert_eq!(pass.next_wake_at, None);

        let conn = crate::app::open(&db, false).unwrap();
        let (st_b2, att_b2, err_b2): (String, i64, Option<String>) = conn
            .query_row(
                "SELECT status, attempts, last_error FROM async_embed_queue WHERE model_identity = ?1",
                [&id_b],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((st_b2.as_str(), att_b2, err_b2), ("pending", 0, None));
    }

    #[test]
    fn schedule_respawns_after_worker_panics() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let fake_model = write_named_fake_model(dir.path(), "respawn-model");
        let prior_model = write_named_fake_model(dir.path(), "prior-model");

        let mut conn = crate::app::open(&db, true).unwrap();
        crate::memory::remember_with_embed_mode(
            &mut conn,
            &json!([{"kind": "fact", "scope": "demo", "text": "respawn drain probe", "observed_at": "2026-12-25"}]),
            std::slice::from_ref(&fake_model),
            "mcp",
            Some("demo"),
            None,
            crate::memory::AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        drop(conn);

        let drainer = AsyncEmbedDrainer::new();
        let panicked = std::thread::spawn(|| panic!("simulated async embed worker panic"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !panicked.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(panicked.is_finished(), "panicking thread did not finish");

        *drainer.worker.lock().unwrap() = Some(WorkerHandle {
            shared: Arc::new((
                Mutex::new(DrainerState {
                    models: vec![prior_model.clone()],
                    dirty: false,
                    backfill: false,
                    shutdown: false,
                }),
                Condvar::new(),
            )),
            join: Some(panicked),
        });

        drainer.schedule(&db, std::slice::from_ref(&fake_model));
        {
            let guard = drainer.worker.lock().unwrap();
            let handle = guard
                .as_ref()
                .expect("expected a respawned worker handle after panic");
            let state = handle.shared.0.lock().unwrap();
            assert!(state.models.contains(&prior_model));
            assert!(state.models.contains(&fake_model));
        }
        drainer.shutdown();

        let conn = crate::app::open(&db, false).unwrap();
        let (attempts, err): (i64, Option<String>) = conn
            .query_row(
                "SELECT attempts, last_error FROM async_embed_queue LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(attempts >= 1, "expected respawned worker to drain queue");
        assert!(
            err.unwrap_or_default()
                .contains("unsupported embedding runtime: unsupported-test-runtime")
        );
    }

    #[test]
    fn drain_activity_guard_tracks_active_and_refreshes_on_claim_or_panic() {
        let before_active = ACTIVE_DRAINS.load(Ordering::SeqCst);
        let before_last = LAST_ACTIVITY.load(Ordering::SeqCst);
        let before_in_flight = crate::mcp::IN_FLIGHT.load(Ordering::SeqCst);

        // No claimed work: increments while held, decrements on drop, leaves LAST_ACTIVITY alone.
        LAST_ACTIVITY.store(0, Ordering::SeqCst);
        {
            let _guard = DrainActivityGuard::enter();
            assert_eq!(ACTIVE_DRAINS.load(Ordering::SeqCst), before_active + 1);
            assert_eq!(
                crate::mcp::IN_FLIGHT.load(Ordering::SeqCst),
                before_in_flight
            );
        }
        assert_eq!(ACTIVE_DRAINS.load(Ordering::SeqCst), before_active);
        assert_eq!(LAST_ACTIVITY.load(Ordering::SeqCst), 0);

        // Claimed work: refreshes LAST_ACTIVITY before decrementing ACTIVE_DRAINS.
        {
            let mut guard = DrainActivityGuard::enter();
            assert_eq!(ACTIVE_DRAINS.load(Ordering::SeqCst), before_active + 1);
            guard.mark_claimed();
        }
        assert_eq!(ACTIVE_DRAINS.load(Ordering::SeqCst), before_active);
        assert_ne!(LAST_ACTIVITY.load(Ordering::SeqCst), 0);

        // Panic during drain: decrements ACTIVE_DRAINS and refreshes LAST_ACTIVITY.
        LAST_ACTIVITY.store(0, Ordering::SeqCst);
        let res = std::panic::catch_unwind(|| {
            let _guard = DrainActivityGuard::enter();
            assert_eq!(ACTIVE_DRAINS.load(Ordering::SeqCst), before_active + 1);
            panic!("simulated drain panic");
        });
        assert!(res.is_err());
        assert_eq!(ACTIVE_DRAINS.load(Ordering::SeqCst), before_active);
        assert_ne!(LAST_ACTIVITY.load(Ordering::SeqCst), 0);

        LAST_ACTIVITY.store(before_last, Ordering::SeqCst);
    }

    #[test]
    fn drain_conn_bounded_tracks_claimed_activity_without_touching_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("drain-activity.db");
        let model = write_fake_model(dir.path());
        let model_id = crate::memory::resolve_drain_models(std::slice::from_ref(&model))[0]
            .0
            .clone();
        let mut conn = crate::app::open(&db, true).unwrap();
        crate::memory::ensure_async_embed_queue(&conn).unwrap();
        conn.execute(
            "INSERT INTO sources(root, path, sha256, revision, status, extractor) VALUES ('memory:personal', 'memory://activity', 'act-h', 1, 'indexed', 'memory-v1')",
            [],
        )
        .unwrap();
        let source_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO memories(source_id, kind, scope, observed_at, session, supersedes) VALUES (?1, 'fact', 'personal', '2026-12-28', NULL, NULL)",
            [source_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chunks(source_id, heading, line, text) VALUES (?1, '', 1, 'activity test')",
            [source_id],
        )
        .unwrap();
        let chunk_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO async_embed_queue(chunk_id, source_id, model_identity, batch_id, exclude_ids_json, status, attempts, max_attempts, next_retry_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'batch-1', '[]', 'pending', 0, 3, 0, 0, 0)",
            rusqlite::params![chunk_id, source_id, model_id],
        )
        .unwrap();

        let before_in_flight = crate::mcp::IN_FLIGHT.load(Ordering::SeqCst);
        let before_last = LAST_ACTIVITY.swap(0, Ordering::SeqCst);
        let mut saw_active = false;
        let mut calls = 0usize;
        let _outcome = drain_conn_bounded_with_runner(
            &mut conn,
            std::slice::from_ref(&model),
            &[model_id.as_str()],
            crate::memory::AsyncEmbedConfig::default(),
            |_c, _models, _cfg, _now| {
                calls += 1;
                saw_active = saw_active || ACTIVE_DRAINS.load(Ordering::SeqCst) > 0;
                assert_eq!(
                    crate::mcp::IN_FLIGHT.load(Ordering::SeqCst),
                    before_in_flight
                );
                Ok(crate::memory::AsyncEmbedDrainReport {
                    claimed: usize::from(calls == 1),
                    ..Default::default()
                })
            },
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert!(saw_active, "ACTIVE_DRAINS must be nonzero during drain");
        assert_ne!(
            LAST_ACTIVITY.load(Ordering::SeqCst),
            0,
            "LAST_ACTIVITY must refresh when drain claims work"
        );
        assert_eq!(ACTIVE_DRAINS.load(Ordering::SeqCst), 0);
        assert_eq!(
            crate::mcp::IN_FLIGHT.load(Ordering::SeqCst),
            before_in_flight
        );
        LAST_ACTIVITY.store(before_last, Ordering::SeqCst);
    }

    #[test]
    fn worker_loop_persists_backfill_across_continuation_passes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let model = write_fake_model(dir.path());
        let shared = Arc::new((
            Mutex::new(DrainerState {
                models: vec![model],
                dirty: true,
                backfill: true,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let phases = Arc::new(Mutex::new(Vec::<BackfillPhase>::new()));
        let phases_worker = Arc::clone(&phases);
        let cfg = DrainerRuntimeConfig {
            idle_retry_wait: Duration::from_millis(20),
            ..DrainerRuntimeConfig::default()
        };
        let join = std::thread::spawn(move || {
            worker_loop_with_runner(db, worker_shared, cfg, |_db, _models, phase, _qcfg| {
                let mut seen = phases_worker.lock().unwrap();
                seen.push(phase);
                match seen.len() {
                    // Simulate a full 1,024-row pass with immediate continuation.
                    1 => DrainPass {
                        claimed: 1_024,
                        next_wake_at: Some(now_i64()),
                    },
                    // Simulate an idle backoff wait continuation.
                    2 => DrainPass {
                        claimed: 0,
                        next_wake_at: Some(now_i64()),
                    },
                    // Final drain pass clears pending_backfill once next_wake_at is None.
                    _ => DrainPass {
                        claimed: 76,
                        next_wake_at: None,
                    },
                }
            });
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while phases.lock().unwrap().len() < 3 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        // A later non-backfill schedule after next_wake_at == None must see BackfillPhase::None.
        {
            let (lock, cvar) = &*shared;
            let mut state = lock.lock().unwrap();
            state.dirty = true;
            state.backfill = false;
            cvar.notify_one();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while phases.lock().unwrap().len() < 4 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let (lock, cvar) = &*shared;
            let mut state = lock.lock().unwrap();
            state.shutdown = true;
            cvar.notify_one();
        }
        join.join().unwrap();

        assert_eq!(
            *phases.lock().unwrap(),
            vec![
                BackfillPhase::Start,
                BackfillPhase::Continue,
                BackfillPhase::Continue,
                BackfillPhase::None,
            ]
        );
    }
}
