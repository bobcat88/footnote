// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Lazy in-process background drainer for `async_embed_queue` (#735).
//!
//! Spawns no thread until the first async save (or daemon startup recovery) requests work.
//! Coalesces concurrent wakeups onto one worker thread and shuts down/joins cleanly on `Drop`
//! (and before `daemon::run` exits) so no process leaks or locks temporary directories.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

const MAX_DRAIN_BATCHES: usize = 16;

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
}

impl AsyncEmbedDrainer {
    pub(crate) fn new() -> Self {
        Self {
            worker: Mutex::new(None),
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
        if let Some(handle) = guard.as_ref() {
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

        let shared = Arc::new((
            Mutex::new(DrainerState {
                models: models.to_vec(),
                dirty: true,
                backfill,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let db_path = db.to_path_buf();
        match std::thread::Builder::new()
            .name("footnote-mem-embed".to_string())
            .spawn(move || worker_loop(db_path, worker_shared))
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

fn worker_loop(db: PathBuf, shared: Arc<(Mutex<DrainerState>, Condvar)>) {
    let (lock, cvar) = &*shared;
    loop {
        let (models, backfill) = {
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !state.dirty && !state.shutdown {
                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if !state.dirty && state.shutdown {
                break;
            }
            state.dirty = false;
            let backfill = state.backfill;
            state.backfill = false;
            (state.models.clone(), backfill)
        };
        drain_db_once_with_mode(&db, &models, backfill);
    }
}

/// Reclaim stale in-flight rows and drain up to `MAX_DRAIN_BATCHES` batches from `async_embed_queue`.
/// When `backfill` is true (startup recovery), terminal `failed` rows for active chunks matching
/// `models` are requeued once before draining, and `semantic::rebuild` runs afterwards only if no
/// queue rows remain `pending`, `in_progress`, or `failed` while `needs_rebuild` is still true.
pub(crate) fn drain_db_once_with_mode(db: &Path, models: &[PathBuf], backfill: bool) {
    if models.is_empty() || !db.exists() {
        return;
    }
    let mut conn = match crate::app::open(db, true) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("footnote: async embed drainer could not open db: {err}");
            return;
        }
    };
    if backfill {
        let now = i64::try_from(footnote_core::now_secs()).unwrap_or(i64::MAX);
        if let Err(err) = crate::memory::requeue_failed_for_models(&mut conn, models, now) {
            eprintln!("footnote: async embed failed-row requeue failed: {err}");
        }
    }
    if let Err(err) = drain_conn_bounded(&mut conn, models) {
        eprintln!("footnote: async embed drain failed: {err}");
    }
    if backfill
        && matches!(crate::memory::has_pending_async_embeds(&conn), Ok(false))
        && matches!(crate::memory::has_failed_async_embeds(&conn), Ok(false))
        && matches!(crate::semantic::needs_rebuild(&conn, models), Ok(true))
        && let Err(err) = crate::semantic::rebuild(&mut conn, models)
    {
        eprintln!("footnote: startup vector backfill failed: {err}");
    }
}

/// Shared bounded reclaim + drain loop for both `AsyncEmbedDrainer` and `hook embed`.
pub(crate) fn drain_conn_bounded(
    conn: &mut rusqlite::Connection,
    models: &[PathBuf],
) -> anyhow::Result<usize> {
    if models.is_empty() || !crate::memory::has_pending_async_embeds(conn)? {
        return Ok(0);
    }
    let config = crate::memory::AsyncEmbedConfig::default();
    let now = i64::try_from(footnote_core::now_secs()).unwrap_or(i64::MAX);
    crate::memory::reclaim_stale_inflight(conn, now, config.stale_inflight_secs)?;
    let mut total_completed = 0usize;
    for _ in 0..MAX_DRAIN_BATCHES {
        let report = crate::memory::drain_async_embed_queue_with_models(conn, models, config, now)?;
        total_completed = total_completed.saturating_add(report.completed);
        if report.claimed == 0 {
            break;
        }
    }
    Ok(total_completed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn schedule_and_shutdown_drain_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let fake_model = dir.path().join("fake-model");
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
        let fake_model = dir.path().join("fake-model");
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
}
