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
use footnote_core::config::FileStamp;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Idle TTL for pooled read-only Code Graph connections (well under `replace_db`'s 2 s retry window).
pub(crate) const IDLE_EVICT: Duration = Duration::from_millis(400);
/// Handles kept per graph, so concurrent sessions do not reopen it on every call.
const MAX_CONNS_PER_DB: usize = 4;
/// Handles kept across all graphs.
const MAX_POOLED_CONNS: usize = 8;
const SYNC_COALESCE_DELAY: Duration = Duration::from_millis(300);
const MAX_SYNC_QUEUE: usize = 64;

fn read_stamp(db: &Path) -> Option<FileStamp> {
    let meta = std::fs::symlink_metadata(db).ok()?;
    if footnote_core::is_link_meta(&meta) || !meta.is_file() {
        return None;
    }
    let stamp = FileStamp::from_metadata(&meta);
    stamp.is_cacheable().then_some(stamp)
}

fn pool_key(db: &Path) -> PathBuf {
    std::fs::canonicalize(db)
        .or_else(|_| std::path::absolute(db))
        .unwrap_or_else(|_| db.to_path_buf())
}

struct PooledConn {
    conn: Connection,
    stamp: FileStamp,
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
    /// Idle handles per graph, oldest first. All handles of one graph share its stamp.
    entries: HashMap<PathBuf, Vec<PooledConn>>,
    /// Bumped on `evict` and `clear` so a checkout spanning an eviction is dropped instead of re-pooled.
    generation: u64,
    closed: bool,
}

impl Drop for CodeGraphPool {
    fn drop(&mut self) {
        let (lock, changed) = &*self.inner;
        lock.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        changed.notify_one();
    }
}

impl PoolState {
    /// Keep one more idle handle of `key`, within both caps.
    fn insert(&mut self, key: PathBuf, entry: PooledConn) {
        let handles = self.entries.entry(key).or_default();
        handles.retain(|h| h.stamp == entry.stamp);
        if handles.len() >= MAX_CONNS_PER_DB {
            handles.remove(0);
        }
        handles.push(entry);
        while self.entries.values().map(Vec::len).sum::<usize>() > MAX_POOLED_CONNS {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, h)| h.first().map(|e| e.last_used))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(handles) = self.entries.get_mut(&oldest) {
                handles.remove(0);
                if handles.is_empty() {
                    self.entries.remove(&oldest);
                }
            }
        }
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
                        guard.entries.retain(|_, handles| {
                            handles.retain(|h| now.duration_since(h.last_used) < idle);
                            !handles.is_empty()
                        });
                        let oldest = guard.entries.values().flatten().map(|h| h.last_used).min();
                        guard = match oldest {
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
        if let Err(err) = footnote_core::no_links(db) {
            self.evict(db);
            return Err(err);
        }
        if footnote_code::sync::updating(db) {
            self.evict(db);
            let conn = footnote_code::open_reader(db)?;
            return f(&conn);
        }

        let key = pool_key(db);
        let stamp_before = read_stamp(db);
        let (lock, changed) = &*self.inner;
        let (pooled, generation) = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let generation = guard.generation;
            let pooled = guard.entries.remove(&key).and_then(|mut handles| {
                changed.notify_one();
                // The newest handle: a stale stamp or an expired newest one drops the whole bucket.
                let entry = handles.pop().filter(|h| {
                    stamp_before.as_ref().is_some_and(|s| s == &h.stamp)
                        && h.last_used.elapsed() < self.idle_evict
                })?;
                if !handles.is_empty() {
                    guard.entries.insert(key.clone(), handles);
                }
                Some(entry.conn)
            });
            (pooled, generation)
        };

        let conn = match pooled {
            Some(c) => c,
            None => footnote_code::open_reader(db)?,
        };

        let out = f(&conn);

        // A build that started or a graph that changed meanwhile: no handle of `db` may stay (Windows `replace_db`).
        let stamp_after = read_stamp(db).filter(|after| {
            !footnote_code::sync::updating(db) && stamp_before.as_ref().is_some_and(|s| s == after)
        });
        match stamp_after {
            None => self.evict(db),
            Some(stamp) if out.is_ok() => {
                let mut inserted = false;
                {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.generation == generation {
                        guard.insert(
                            key,
                            PooledConn {
                                conn,
                                stamp,
                                last_used: Instant::now(),
                            },
                        );
                        changed.notify_one();
                        inserted = true;
                    }
                }
                if inserted {
                    self.ensure_reaper();
                }
            }
            Some(_) => {}
        }

        out
    }

    /// Evict every cached connection for `db` immediately (e.g. before `code-sync` / `replace_db`).
    pub(crate) fn evict(&self, db: &Path) {
        let key = pool_key(db);
        let (lock, changed) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.remove(&key);
        if key != db {
            guard.entries.remove(db);
        }
        #[cfg(windows)]
        if !guard.entries.is_empty() {
            let norm_key = footnote_core::path_map::normalize_path_key(&key.to_string_lossy());
            let norm_db = footnote_core::path_map::normalize_path_key(&db.to_string_lossy());
            guard.entries.retain(|cached, _| {
                let norm = footnote_core::path_map::normalize_path_key(&cached.to_string_lossy());
                !norm.eq_ignore_ascii_case(&norm_key) && !norm.eq_ignore_ascii_case(&norm_db)
            });
        }
        guard.generation = guard.generation.wrapping_add(1);
        changed.notify_one();
    }

    /// Drop all pooled connections (e.g. when the daemon enters idle unload).
    pub(crate) fn clear(&self) {
        let (lock, changed) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.clear();
        guard.generation = guard.generation.wrapping_add(1);
        changed.notify_one();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .values()
            .map(Vec::len)
            .sum()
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
        drop(conn);
        // Date past FileStamp's 50 ms racy window so the pool caches the handle.
        let past = std::time::SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(past)
            .unwrap();
    }

    #[test]
    fn code_graph_pool_caps_lru_invalidates_stamp_and_evicts_before_windows_replace() {
        let dir = tempfile::tempdir().unwrap();
        let pool = CodeGraphPool::new(Duration::from_millis(120));

        // 1. LRU cap evicts least recently used beyond MAX_POOLED_CONNS (8).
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
        assert!(pool.len() <= MAX_POOLED_CONNS, "len={}", pool.len());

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

    /// Hold `n` handles of `db` at once, so all of them go back to the pool.
    fn checkout_nested(pool: &CodeGraphPool, db: &Path, n: usize) {
        if n > 0 {
            pool.with_conn(db, |_| {
                checkout_nested(pool, db, n - 1);
                Ok(())
            })
            .unwrap();
        }
    }

    #[test]
    fn pool_keeps_several_handles_per_graph_within_both_caps_and_drops_them_together() {
        let dir = tempfile::tempdir().unwrap();
        let pool = CodeGraphPool::new(Duration::from_secs(60));
        let [a, b, c] = ["a.db", "b.db", "c.db"].map(|name| {
            let db = dir.path().join(name);
            write_test_sqlite(&db, name);
            db
        });

        checkout_nested(&pool, &a, MAX_CONNS_PER_DB + 2);
        assert_eq!(pool.len(), MAX_CONNS_PER_DB);
        checkout_nested(&pool, &b, MAX_CONNS_PER_DB);
        checkout_nested(&pool, &c, 2);
        assert_eq!(pool.len(), MAX_POOLED_CONNS);

        pool.evict(&b);
        pool.evict(&c);
        pool.evict(&a);
        assert_eq!(pool.len(), 0, "evict drops every handle of a graph");

        // A changed graph drops the whole bucket, not only the handle checked out.
        checkout_nested(&pool, &a, 3);
        write_test_sqlite(&a, &"longer".repeat(4_000));
        checkout_nested(&pool, &a, 1);
        assert_eq!(pool.len(), 1);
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

    #[test]
    fn pool_refuses_linked_or_junctioned_code_graph() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real_db = real_dir.join("graph.db");
        write_test_sqlite(&real_db, "ok");

        let link_dir = dir.path().join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_dir)
                .arg(&real_dir)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }

        let pool = CodeGraphPool::new(Duration::from_secs(60));
        let err = pool
            .with_conn(&link_dir.join("graph.db"), |_| Ok(()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("link") || err.contains("reparse"),
            "unexpected error: {err}"
        );
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn evict_or_clear_during_with_conn_prevents_reinsertion() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        write_test_sqlite(&db, "gen");
        let pool = CodeGraphPool::new(Duration::from_secs(60));

        // Warm the pool so `with_conn` pops a cached handle, then evict while `f` is running.
        pool.with_conn(&db, |_| Ok(())).unwrap();
        assert_eq!(pool.len(), 1);
        pool.with_conn(&db, |_| {
            pool.evict(&db);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            pool.len(),
            0,
            "evict during with_conn must drop the popped handle"
        );

        // Evict while a freshly opened handle is checked out.
        pool.with_conn(&db, |_| {
            pool.evict(&db);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            pool.len(),
            0,
            "evict during with_conn must drop a fresh handle"
        );

        // Warm again, then clear while `f` is running.
        pool.with_conn(&db, |_| Ok(())).unwrap();
        assert_eq!(pool.len(), 1);
        pool.with_conn(&db, |_| {
            pool.clear();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            pool.len(),
            0,
            "clear during with_conn must drop the popped handle"
        );

        // Subsequent checkout without eviction pools normally.
        pool.with_conn(&db, |_| Ok(())).unwrap();
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn racy_stamp_is_not_cached_and_evict_handles_missing_path_variants() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("racy.db");
        write_test_sqlite(&db, "v1");
        // Future mtime guarantees FileStamp::is_cacheable() is false regardless of scheduling delay.
        std::fs::File::options()
            .write(true)
            .open(&db)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        let pool = CodeGraphPool::new(Duration::from_secs(60));
        pool.with_conn(&db, |_| Ok(())).unwrap();
        assert_eq!(pool.len(), 0, "racy stamp must not be cached");

        // Synthetic missing path avoids Windows sharing violation on an open SQLite file.
        let missing_dir = dir.path().join("missing");
        let cached_key = std::path::absolute(missing_dir.join("CamelCase.db")).unwrap();
        let stamp = FileStamp::missing();
        pool.inner
            .0
            .lock()
            .unwrap()
            .entries
            .entry(cached_key.clone())
            .or_default()
            .push(PooledConn {
                conn: Connection::open_in_memory().unwrap(),
                stamp,
                last_used: Instant::now(),
            });
        assert_eq!(pool.len(), 1);
        #[cfg(windows)]
        let missing_alias = missing_dir.join("camelcase.db");
        #[cfg(not(windows))]
        let missing_alias = cached_key;
        pool.evict(&missing_alias);
        assert_eq!(pool.len(), 0);
    }
}
