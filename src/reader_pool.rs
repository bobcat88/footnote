//! A small cache of resident daemon readers. Each checkout owns its connection.

use anyhow::Result;
use footnote_core::config::FileStamp;
use rusqlite::Connection;
use std::collections::VecDeque;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

const MAX_READERS: usize = 8;
static POOL: OnceLock<Mutex<ReaderPool>> = OnceLock::new();

#[derive(Default)]
struct ReaderPool {
    idle: VecDeque<(PathBuf, FileStamp, Connection)>,
    // A checkout spanning an eviction must not put its reader back afterward.
    generation: u64,
}

impl ReaderPool {
    fn evict(&mut self, key: &Path) {
        self.idle.retain(|(cached, _, _)| cached != key);
        self.generation = self.generation.wrapping_add(1);
    }

    fn take(&mut self, key: &Path, stamp: &FileStamp) -> Option<Connection> {
        self.idle.retain(|(p, s, _)| p != key || s == stamp);
        let idx = self.idle.iter().rposition(|(p, _, _)| p == key)?;
        self.idle.remove(idx).map(|(_, _, conn)| conn)
    }
}

pub(crate) fn enable() {
    POOL.get_or_init(Mutex::default);
}

#[cfg(feature = "code")]
pub(crate) fn enabled() -> bool {
    POOL.get().is_some()
}

fn lock() -> Option<MutexGuard<'static, ReaderPool>> {
    POOL.get()
        .map(|p| p.lock().unwrap_or_else(|e| e.into_inner()))
}

pub(crate) fn clear() {
    if let Some(mut pool) = lock() {
        pool.idle.clear();
        pool.generation = pool.generation.wrapping_add(1);
    }
}

pub(crate) fn evict(path: &Path) {
    if POOL.get().is_some()
        && let Ok(key) = std::fs::canonicalize(path)
        && let Some(mut pool) = lock()
    {
        pool.evict(&key);
    }
}

pub(crate) struct Reader {
    conn: Option<Connection>,
    ticket: Option<(PathBuf, FileStamp, u64)>,
}

impl Deref for Reader {
    type Target = Connection;

    #[allow(clippy::expect_used, reason = "only Drop takes the connection")]
    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("reader owns its connection")
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some((key, stamp, generation)) = self.ticket.take()
            && let Some(mut pool) = lock()
            && pool.generation == generation
            && file_stamp(&key).as_ref() == Some(&stamp)
            && super::personal_dir(&key).is_none()
            && self.is_autocommit()
            && let Some(conn) = self.conn.take()
        {
            if pool.idle.len() == MAX_READERS {
                pool.idle.pop_front();
            }
            pool.idle.push_back((key, stamp, conn));
        }
    }
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let stamp = FileStamp::from_metadata(&std::fs::symlink_metadata(path).ok()?);
    (stamp.is_file && stamp.is_cacheable()).then_some(stamp)
}

fn pool_key(path: &Path) -> Option<PathBuf> {
    footnote_core::no_links(path).ok()?;
    let key = std::fs::canonicalize(path).ok()?;
    if super::personal_dir(path).is_some()
        || super::personal_dir(&key).is_some()
        || super::refuse_plain_open_of_marked_store(&key).is_err()
    {
        return None;
    }
    // A parked SQLite reader can block replacement by a separate CLI process on Windows.
    // Corpora and Windows skill indexes are published or removed by those processes.
    let stable = key.file_name().is_some_and(|n| n == "memory.db");
    let skill = !cfg!(windows)
        && key
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "skills")
        && key.extension().is_some_and(|ext| ext == "db");
    (stable || skill).then_some(key)
}

pub(crate) fn open(path: &Path) -> Result<Reader> {
    if POOL.get().is_some()
        && let Some(key) = pool_key(path)
        && let Some(stamp) = file_stamp(&key)
        && let Some(mut pool) = lock()
    {
        let cached = pool.take(&key, &stamp);
        let generation = pool.generation;
        drop(pool);
        // Only this unkeyed open can issue a pool ticket. Personal opens always go through app::open below.
        let conn = match cached {
            Some(conn) => conn,
            None => footnote_search::store::open(&key, false)?,
        };
        return Ok(Reader {
            conn: Some(conn),
            ticket: Some((key, stamp, generation)),
        });
    }
    Ok(Reader {
        conn: Some(super::open(path, false)?),
        ticket: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_evicts_parked_readers_and_invalidates_outstanding_tickets() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        let writer = super::super::open(&db, true).unwrap();
        drop(writer);
        let key = pool_key(&db).unwrap();
        // Date past FileStamp's 50 ms racy window (#1027) so the pool caches the handle.
        std::fs::File::options()
            .write(true)
            .open(&key)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        let stamp = file_stamp(&key).unwrap();
        let mut pool = ReaderPool::default();
        let park = |pool: &mut ReaderPool| {
            let conn = footnote_search::store::open(&db, false).unwrap();
            pool.idle.push_back((key.clone(), stamp.clone(), conn));
        };
        park(&mut pool);
        assert!(pool.take(&key, &stamp).is_some());
        park(&mut pool);
        assert!(pool.take(&key, &FileStamp::missing()).is_none());
        assert!(pool.idle.is_empty());
        park(&mut pool);
        let generation = pool.generation;
        pool.evict(&key);
        assert!(pool.idle.is_empty());
        assert_ne!(generation, pool.generation);
    }

    #[test]
    fn pool_excludes_personal_sqlcipher_paths() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        drop(super::super::open(&db, true).unwrap());
        assert!(pool_key(&db).is_some());
        std::fs::write(dir.path().join("ready"), "").unwrap();
        std::fs::write(dir.path().join("key.id"), "").unwrap();
        assert!(super::super::personal_dir(&db).is_some());
        assert!(pool_key(&db).is_none());
    }

    #[test]
    fn pool_excludes_marked_store_without_ready_marker() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        drop(super::super::open(&db, true).unwrap());
        assert!(pool_key(&db).is_some());
        std::fs::write(dir.path().join("key.id"), "").unwrap();
        assert!(super::super::personal_dir(&db).is_none());
        assert!(pool_key(&db).is_none());
        let Err(err) = open(&db) else {
            panic!("expected plain open refusal for marked store");
        };
        assert!(
            err.to_string()
                .contains("encrypted personal-store metadata"),
            "{err}"
        );
    }
}
