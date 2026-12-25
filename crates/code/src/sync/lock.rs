//! Advisory file locking for code graph builds and incremental syncs.

use super::freshness::{count_bytes_read, count_queried};
use anyhow::Result;
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Another process holds the database: wait for it, never delete it.
pub(super) fn is_busy(e: &anyhow::Error) -> bool {
    e.downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
        .is_some_and(|c| {
            matches!(
                c,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
        })
}

/// Run `f` on the blob of the first row, borrowed from SQLite without a copy.
pub(super) fn read_blob<T>(
    c: &Connection,
    sql: &str,
    p: &[&str],
    f: impl FnOnce(&[u8]) -> T,
) -> Option<T> {
    count_queried(1);
    let mut stmt = c.prepare_cached(sql).ok()?;
    let mut rows = stmt.query(rusqlite::params_from_iter(p)).ok()?;
    let b = rows.next().ok()??.get_ref(0).ok()?.as_blob().ok()?;
    count_bytes_read(b.len() as u64);
    Some(f(b))
}

pub(super) fn remove_sqlite_files(base: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut p = base.as_os_str().to_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

/// The parser facts store beside a graph: `<graph>.facts`, an SQLite file (not `.db`, so graph listings skip it).
pub fn lock_path(db: &Path) -> PathBuf {
    db.with_extension("lock")
}

/// The non-blocking lock that serialises background `--precise-upgrade` runs for `<graph>`.
#[must_use]
pub fn precise_lock_path(db: &Path) -> PathBuf {
    db.with_extension("precise.lock")
}

fn open_lock_at(path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    Ok(std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

/// A held graph lock. Dropping it unlocks the file explicitly, then closes it: on Unix the lock belongs to the open file
/// description, so a closed handle alone leaves it held for as long as any process that inherited a copy of the descriptor
/// (a `git` another thread is spawning, between fork and exec) still has one; an explicit unlock ends it at once.
pub(crate) struct GraphLock(std::fs::File);

impl Drop for GraphLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Wait for the graph's lock: held for the whole of a build or sync, released when the guard is dropped (or the process ends).
pub(crate) fn lock(db: &Path) -> Result<GraphLock> {
    let f = open_lock_at(&lock_path(db))?;
    f.lock()?;
    Ok(GraphLock(f))
}

/// The graph's lock when nobody holds it, `None` while a build or sync runs.
pub(crate) fn try_lock(db: &Path) -> Result<Option<GraphLock>> {
    try_lock_at(&lock_path(db))
}

/// `try_lock`, asked again a few times a few milliseconds apart: `updating` takes the lock for an instant just to test it, so a
/// single refusal can come from a probe and not from a build or sync (#627). A real one outlasts these retries.
pub(super) fn try_lock_settled(db: &Path) -> Result<Option<GraphLock>> {
    for _ in 0..3 {
        if let Some(lock) = try_lock(db)? {
            return Ok(Some(lock));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    try_lock(db)
}

/// Non-blocking lock for background precise upgrades (`precise.lock`); `None` when another upgrade is running.
pub(crate) fn try_lock_precise(db: &Path) -> Result<Option<GraphLock>> {
    try_lock_at(&precise_lock_path(db))
}

fn try_lock_at(path: &Path) -> Result<Option<GraphLock>> {
    let f = open_lock_at(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(GraphLock(f))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Whether a build or sync of this graph is running now.
#[must_use]
pub fn updating(db: &Path) -> bool {
    if !lock_path(db).is_file() {
        return false;
    }
    matches!(try_lock(db), Ok(None))
}
