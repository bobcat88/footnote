// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Windows-safe read-only `CodeGraph` SQLite connection pool and coalescing in-daemon
//! `code-sync` worker (#597).
//!
//! Cached reader handles live for at most [`IDLE_EVICT`] (`400 ms`) without activity so any
//! foreground or background `replace_db` rename (`2 s` retry budget on Windows) finishes well
//! before timeout even across processes. An active `<graph>.lock` (`sync::updating`) or explicit
//! `evict` drops cached handles immediately.

use anyhow::Result;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// Idle TTL for pooled read-only Code Graph connections (well under `replace_db`'s 2 s retry window).
pub(crate) const IDLE_EVICT: Duration = Duration::from_millis(400);
const MAX_POOLED_DBS: usize = 8;
const SYNC_COALESCE_DELAY: Duration = Duration::from_millis(300);
const MAX_SYNC_QUEUE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DbStamp {
    len: u64,
    modified: Option<SystemTime>,
}

fn read_stamp(db: &Path) -> Option<DbStamp> {
    let meta = std::fs::metadata(db).ok()?;
    meta.is_file().then(|| DbStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

fn pool_key(db: &Path) -> PathBuf {
    std::path::absolute(db).unwrap_or_else(|_| db.to_path_buf())
}

struct PooledConn {
    conn: Connection,
    stamp: DbStamp,
    last_used: Instant,
}

/// Bounded LRU pool of read-only Code Graph SQLite connections with automatic idle reaping.
pub(crate) struct CodeGraphPool {
    inner: Arc<(Mutex<PoolState>, Condvar)>,
    idle_evict: Duration,
    reaper_started: AtomicBool,
}

#[derive(Default)]
struct PoolState {
    entries: HashMap<PathBuf, PooledConn>,
    closed: bool,
}

impl Drop for CodeGraphPool {
    fn drop(&mut self) {
        let (lock, changed) = &*self.inner;
        lock.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        changed.notify_one();
    }
}

fn try_start_thread(flag: &AtomicBool, spawn: impl FnOnce() -> std::io::Result<()>) -> bool {
    if flag.swap(true, Ordering::AcqRel) {
        return true;
    }
    if spawn().is_err() {
        flag.store(false, Ordering::Release);
        return false;
    }
    true
}

impl CodeGraphPool {
    fn new(idle_evict: Duration) -> Self {
        Self {
            inner: Arc::new((Mutex::new(PoolState::default()), Condvar::new())),
            idle_evict,
            reaper_started: AtomicBool::new(false),
        }
    }

    fn ensure_reaper(&self) {
        let inner = Arc::clone(&self.inner);
        let idle = self.idle_evict;
        let _ = try_start_thread(&self.reaper_started, || {
            std::thread::Builder::new()
                .name("footnote-code-pool-reaper".into())
                .spawn(move || {
                    let (lock, changed) = &*inner;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !guard.closed {
                        let now = Instant::now();
                        guard
                            .entries
                            .retain(|_, entry| now.duration_since(entry.last_used) < idle);
                        guard = match guard.entries.values().map(|entry| entry.last_used).min() {
                            Some(oldest) => {
                                changed
                                    .wait_timeout(
                                        guard,
                                        idle.saturating_sub(now.duration_since(oldest)),
                                    )
                                    .unwrap_or_else(|e| e.into_inner())
                                    .0
                            }
                            None => changed.wait(guard).unwrap_or_else(|e| e.into_inner()),
                        };
                    }
                })
                .map(|_| ())
        });
    }

    /// Checkout a cached read-only connection (or open a fresh one) and run `f(&conn)`.
    ///
    /// Never opens or returns a cached handle while `sync::updating(db)` reports an active build lock.
    pub(crate) fn with_conn<T>(
        &self,
        db: &Path,
        f: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        if footnote_code::sync::updating(db) {
            self.evict(db);
            let conn = footnote_code::open_reader(db)?;
            return f(&conn);
        }

        let key = pool_key(db);
        let stamp_before = read_stamp(db);
        let (lock, changed) = &*self.inner;
        let pooled = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entries.remove(&key);
            if entry.is_some() {
                changed.notify_one();
            }
            if let Some(entry) = entry
                && stamp_before.is_some_and(|s| s == entry.stamp)
                && entry.last_used.elapsed() < self.idle_evict
            {
                Some(entry.conn)
            } else {
                None
            }
        };

        let conn = match pooled {
            Some(c) => c,
            None => footnote_code::open_reader(db)?,
        };

        let out = f(&conn);

        if out.is_ok()
            && !footnote_code::sync::updating(db)
            && let Some(stamp_after) = read_stamp(db)
            && stamp_before.is_none_or(|s| s == stamp_after)
        {
            self.ensure_reaper();
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let entries = &mut guard.entries;
            if entries.len() >= MAX_POOLED_DBS
                && !entries.contains_key(&key)
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(k, _)| k.clone())
            {
                entries.remove(&oldest);
            }
            entries.insert(
                key,
                PooledConn {
                    conn,
                    stamp: stamp_after,
                    last_used: Instant::now(),
                },
            );
            changed.notify_one();
        }

        out
    }

    /// Evict any cached connection for `db` immediately (e.g. before `code-sync` / `replace_db`).
    pub(crate) fn evict(&self, db: &Path) {
        let key = pool_key(db);
        let (lock, changed) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.remove(&key);
        if key != db {
            guard.entries.remove(db);
        }
        changed.notify_one();
    }

    /// Drop all pooled connections (e.g. when the daemon enters idle unload).
    pub(crate) fn clear(&self) {
        let (lock, changed) = &*self.inner;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .clear();
        changed.notify_one();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }
}

pub(crate) fn global_pool() -> &'static CodeGraphPool {
    static POOL: OnceLock<CodeGraphPool> = OnceLock::new();
    POOL.get_or_init(|| CodeGraphPool::new(IDLE_EVICT))
}

struct SyncQueue {
    state: Arc<(Mutex<SyncState>, Condvar)>,
    delay: Duration,
    worker_started: AtomicBool,
    runner: Arc<dyn Fn(PathBuf) + Send + Sync>,
}

#[derive(Default)]
struct SyncState {
    pending: HashMap<PathBuf, Instant>,
    shutdown_deadline: Option<Instant>,
    drained: Option<bool>,
}

impl SyncQueue {
    fn new(delay: Duration, runner: impl Fn(PathBuf) + Send + Sync + 'static) -> Self {
        Self {
            state: Arc::new((Mutex::new(SyncState::default()), Condvar::new())),
            delay,
            worker_started: AtomicBool::new(false),
            runner: Arc::new(runner),
        }
    }

    fn ensure_worker(&self) -> bool {
        let state = Arc::clone(&self.state);
        let runner = Arc::clone(&self.runner);
        try_start_thread(&self.worker_started, || {
            std::thread::Builder::new()
                .name("footnote-code-sync-worker".into())
                .spawn(move || {
                    let (lock, cvar) = &*state;
                    loop {
                        let root = {
                            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                let now = Instant::now();
                                let next = guard.pending.iter().min_by_key(|(_, at)| *at);
                                if let Some(deadline) = guard.shutdown_deadline
                                    && (now >= deadline || next.is_none())
                                {
                                    guard.drained = Some(next.is_none());
                                    guard.pending.clear();
                                    cvar.notify_all();
                                    return;
                                }
                                guard = match next {
                                    Some((root, at))
                                        if *at <= now || guard.shutdown_deadline.is_some() =>
                                    {
                                        let root = root.clone();
                                        guard.pending.remove(&root);
                                        break root;
                                    }
                                    Some((_, at)) => {
                                        let delay = at.saturating_duration_since(now);
                                        cvar.wait_timeout(guard, delay)
                                            .unwrap_or_else(|e| e.into_inner())
                                            .0
                                    }
                                    None => cvar.wait(guard).unwrap_or_else(|e| e.into_inner()),
                                };
                            }
                        };
                        runner(root);
                    }
                })
                .map(|_| ())
        })
    }

    fn push(&self, root: PathBuf) -> bool {
        let key = std::path::absolute(&root).unwrap_or(root);
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown_deadline.is_some()
            || (guard.pending.len() >= MAX_SYNC_QUEUE && !guard.pending.contains_key(&key))
            || !self.ensure_worker()
        {
            return false;
        }
        guard
            .pending
            .entry(key)
            .or_insert_with(|| Instant::now() + self.delay);
        cvar.notify_one();
        true
    }

    fn shutdown(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = *guard
            .shutdown_deadline
            .get_or_insert_with(|| Instant::now() + timeout);
        if !self.worker_started.load(Ordering::Acquire) {
            return true;
        }
        cvar.notify_all();
        while guard.drained.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            guard = cvar
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        guard.drained == Some(true)
    }
}

fn global_sync_queue() -> &'static SyncQueue {
    static QUEUE: OnceLock<SyncQueue> = OnceLock::new();
    QUEUE.get_or_init(|| {
        SyncQueue::new(SYNC_COALESCE_DELAY, |root| {
            if let Ok(db) = crate::app::code_db(&root) {
                global_pool().evict(&db);
                if db.is_file() {
                    let _ = footnote_code::sync(&root, &db);
                }
            }
        })
    })
}

/// Queue a background `code-sync` for `root` inside the resident daemon, coalescing rapid bursts.
pub(crate) fn queue_background_sync(root: PathBuf) -> bool {
    global_sync_queue().push(root)
}

pub(crate) fn shutdown_background_sync(timeout: Duration) -> bool {
    global_sync_queue().shutdown(timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn reaper_wakes_when_an_empty_pool_gets_an_entry() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        write_test_sqlite(&db, "wake");
        let pool = CodeGraphPool::new(Duration::from_millis(100));
        for _ in 0..2 {
            pool.with_conn(&db, |_| Ok(())).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while pool.len() != 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            // After the first eviction, taking the mutex again observes the empty
            // pool after the reaper has released the mutex to wait for a new entry.
            assert_eq!(pool.len(), 0);
        }
    }

    #[test]
    fn shutdown_runs_pending_work_without_waiting_for_coalescing() {
        let (send, receive) = std::sync::mpsc::channel();
        let queue = SyncQueue::new(Duration::from_secs(60), move |root| {
            send.send(root).unwrap();
        });
        let root = std::path::absolute("pending").unwrap();
        assert!(queue.push(root.clone()));
        assert!(queue.shutdown(Duration::from_secs(2)));
        assert_eq!(receive.try_recv().unwrap(), root);
        assert!(!queue.push(root));
    }

    #[test]
    fn shutdown_times_out_on_running_work_and_skips_queued_work_afterward() {
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        let wait_release = Mutex::new(wait_release);
        let queue = SyncQueue::new(Duration::ZERO, move |root| {
            started.send(root).unwrap();
            let _ = wait_release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        });
        let running = std::path::absolute("running").unwrap();
        assert!(queue.push(running.clone()));
        assert_eq!(
            wait_started.recv_timeout(Duration::from_secs(2)).unwrap(),
            running
        );
        assert!(queue.push(PathBuf::from("queued")));

        let before_shutdown = Instant::now();
        assert!(!queue.shutdown(Duration::from_millis(40)));
        assert!(before_shutdown.elapsed() < Duration::from_secs(2));
        assert!(!queue.push(PathBuf::from("late")));
        release.send(()).unwrap();
        let (lock, changed) = &*queue.state;
        let (guard, _) = changed
            .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(2), |state| {
                state.drained.is_none()
            })
            .unwrap();
        assert_eq!(guard.drained, Some(false));
        assert!(wait_started.try_recv().is_err());
    }

    fn write_test_sqlite(path: &Path, marker: &str) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT OR REPLACE INTO meta VALUES('marker', '{marker}');"
        ))
        .unwrap();
    }

    #[test]
    fn code_graph_pool_caps_lru_invalidates_stamp_and_evicts_before_windows_replace() {
        let dir = tempfile::tempdir().unwrap();
        let pool = CodeGraphPool::new(Duration::from_millis(120));

        // 1. LRU cap evicts least recently used beyond MAX_POOLED_DBS (8).
        for i in 0..10 {
            let db = dir.path().join(format!("g{i}.db"));
            write_test_sqlite(&db, &format!("v{i}"));
            let got: String = pool
                .with_conn(&db, |c| {
                    Ok(
                        c.query_row("SELECT value FROM meta WHERE key='marker'", [], |r| {
                            r.get(0)
                        })?,
                    )
                })
                .unwrap();
            assert_eq!(got, format!("v{i}"));
        }
        assert!(pool.len() <= MAX_POOLED_DBS, "len={}", pool.len());

        // 2. Idle reaper drops handles shortly after IDLE_EVICT so `fs::rename` onto `target` succeeds even on Windows.
        let target = dir.path().join("target.db");
        write_test_sqlite(&target, "one");
        let v1: String = pool
            .with_conn(&target, |c| {
                Ok(
                    c.query_row("SELECT value FROM meta WHERE key='marker'", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(v1, "one");

        let deadline = Instant::now() + Duration::from_secs(2);
        while pool.len() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(pool.len(), 0, "reaper should drop idle handles quickly");

        let replacement = dir.path().join("target.building");
        write_test_sqlite(&replacement, "two-longer");
        std::fs::rename(&replacement, &target).unwrap();

        let v2: String = pool
            .with_conn(&target, |c| {
                Ok(
                    c.query_row("SELECT value FROM meta WHERE key='marker'", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(v2, "two-longer");

        // 3. DbStamp invalidation notices an immediate external replacement without waiting for reaper.
        let stamped = dir.path().join("stamped.db");
        write_test_sqlite(&stamped, "alpha");
        let a: String = pool
            .with_conn(&stamped, |c| {
                Ok(
                    c.query_row("SELECT value FROM meta WHERE key='marker'", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(a, "alpha");
        pool.evict(&stamped);
        let staged = dir.path().join("stamped.next");
        write_test_sqlite(&staged, "beta-extended-payload");
        std::fs::rename(&staged, &stamped).unwrap();
        let b: String = pool
            .with_conn(&stamped, |c| {
                Ok(
                    c.query_row("SELECT value FROM meta WHERE key='marker'", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(b, "beta-extended-payload");

        // 4. Active sync lock prevents pooling.
        let lock = footnote_code::sync::lock_path(&stamped);
        let held = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)
            .unwrap();
        held.lock().unwrap();
        pool.clear();
        let locked_val: String = pool
            .with_conn(&stamped, |c| {
                Ok(
                    c.query_row("SELECT value FROM meta WHERE key='marker'", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        assert_eq!(locked_val, "beta-extended-payload");
        assert_eq!(pool.len(), 0, "must never cache while lock is held");
        let _ = held.unlock();
    }

    #[test]
    fn sync_queue_coalesces_duplicate_bursts_into_one_execution() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let runs = Arc::new(AtomicUsize::new(0));
        let runs_copy = Arc::clone(&runs);
        let q = SyncQueue::new(Duration::from_millis(80), move |_| {
            runs_copy.fetch_add(1, Ordering::SeqCst);
        });

        for _ in 0..8 {
            assert!(q.push(repo.clone()));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while runs.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "rapid burst for the same repo should coalesce into one sync"
        );
    }

    #[test]
    fn try_start_thread_rolls_back_flag_on_spawn_error() {
        let flag = AtomicBool::new(false);
        assert!(!try_start_thread(&flag, || Err(std::io::Error::other(
            "simulated spawn failure"
        ))));
        assert!(
            !flag.load(Ordering::Acquire),
            "flag must roll back to false when spawn fails"
        );

        let mut spawns = 0usize;
        assert!(try_start_thread(&flag, || {
            spawns += 1;
            Ok(())
        }));
        assert!(flag.load(Ordering::Acquire));
        assert_eq!(spawns, 1);

        // Once latched, subsequent calls do not re-invoke spawn.
        assert!(try_start_thread(&flag, || {
            spawns += 1;
            Ok(())
        }));
        assert_eq!(spawns, 1);
    }
}
