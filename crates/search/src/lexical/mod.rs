//! Lexical ranking with Tantivy (BM25, sub-word identifier tokens, French elision handling, English stemmer, accent folding).
//!
//! The index is *derived data*: SQLite stays the system of record and decides what exists and what is current. The Tantivy folder
//! next to the database only answers "which chunk ids match these words best". Chunk ids come from AUTOINCREMENT, so the index is
//! append-only: new chunks are added when `sqlite_sequence` moved, and chunks that were deleted or whose source is no longer
//! `indexed` are dropped by the SQL join that follows. Any failure falls back to FTS5 (`app::search`), never to a wrong answer.
//!
//! Bench evidence (bench/DECISION.md): same precision as FTS5, 0.38 ms vs 43 ms at 100k documents, 3 ms vs 423 ms at 1M.
use crate::records::Include;
use anyhow::{Context, Result};
use rusqlite::Connection;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
use tantivy::{Index, IndexReader, schema::Field};

mod analyzer;
mod build;
#[path = "fs.rs"]
mod filesystem;
mod lifecycle;
mod lock;
mod query_plan;
mod search;
pub(crate) use query_plan::{K_RERANK, SECONDARY_CHUNK_BETA, plan_query};
pub use search::IdSet;
#[cfg(test)]
mod tests;

use analyzer::{ANALYZER, analyzer, schema};
use build::{
    SchemaFields, build_fresh_in_staging, index_chunks_and_commit, is_writer_locked, payload_seq,
};
use filesystem::{
    MetaState, corrupt_index_msg, leaf_no_link, read_built, read_built_with, write_built,
};
pub use lifecycle::{invalidate, remove_orphan, swap_in, sweep_orphans};
use lock::{acquire_dir_lock, is_locked_in_process, lock_path_of, try_acquire_dir_lock};

// 3: `id` is a fast field only; it was also stored and never read back from the store (#220).
// 4: `body` indexes canonical non-duplicated `(chunks.title, chunks.heading)` matching FTS5 v6 (#819).
const SCHEMA_VERSION: u64 = 4;
const META: &str = "footnote.json";

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: std::time::SystemTime,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MetaStamp {
    footnote: FileStamp,
    tantivy_meta: FileStamp,
}

struct Open {
    dir: PathBuf,
    db_path: Option<PathBuf>,
    built_seq: i64,
    db_id: Option<i64>,
    cipher_salt: Option<String>,
    reader: IndexReader,
    body: Field,
    url: Field,
    meta_stamp: Option<MetaStamp>,
    segments: search::SegmentCache,
    has_sources: Option<bool>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        return None;
    }
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok()?,
    })
}

fn read_meta_stamp(dir: &Path) -> Option<MetaStamp> {
    let ext_dir = filesystem::extended(dir).ok()?;
    Some(MetaStamp {
        footnote: file_stamp(&ext_dir.join(META))?,
        tantivy_meta: file_stamp(&ext_dir.join("meta.json"))?,
    })
}

enum OpenMode {
    /// Inspect metadata while the caller holds the directory lock.
    Locked,
    /// Use metadata checked while the caller holds the directory lock.
    LockedWithState {
        db_id: Option<i64>,
        state: MetaState,
    },
    /// Use metadata checked without a lock; failures retry under the directory lock.
    Unlocked {
        db_id: Option<i64>,
        state: MetaState,
    },
}

/// Indexes kept open at once. Memory and every corpus a `find` visits stay open side by side, so alternating between them
/// (a hook recall, then a docs search, then the next corpus) never re-opens an index from disk (#670).
pub const MAX_OPEN: usize = 32;
/// The open indexes, least recently used first, shared: the lock only guards finding or refreshing one, searches run outside it
/// (#152; tantivy's reader and searcher are thread-safe).
static OPEN: OnceLock<Mutex<Vec<std::sync::Arc<Open>>>> = OnceLock::new();

thread_local! {
    /// Indexes this thread opened from disk, for tests and benchmarks (#670).
    static OPENED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Inside `ready_only`: searches use a derived index only when it is already current and free, else FTS5.
    static READY_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Inside `bulk_scan`: searches reuse open indexes but add none to the cache.
    static BULK_SCAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with searches on this thread that never build, extend or wait for a derived index: an index that is missing,
/// behind its database, or locked by another build is skipped for FTS5. For context added to answers that must stay fast
/// (`footnote code`'s Library and Memory passages): the first search of a corpus without its index built it inline under
/// a blocking lock, and a query that searched 357 such corpora took minutes (#421).
pub fn ready_only<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            READY_ONLY.with(|r| r.set(self.0));
        }
    }
    let _restore = Restore(READY_ONLY.with(|r| r.replace(true)));
    f()
}

/// Run `f` with searches on this thread that leave the open-index cache as it was: a cached index is reused without moving
/// it in the eviction order, any other is opened for that search and dropped. For a sweep over more corpora than the cache
/// holds, which in cycle never hits and only evicts the indexes of memory and recent docs (#1084).
pub fn bulk_scan<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            BULK_SCAN.with(|r| r.set(self.0));
        }
    }
    let _restore = Restore(BULK_SCAN.with(|r| r.replace(true)));
    f()
}

/// Whether this thread is inside [`bulk_scan`].
pub fn is_bulk_scan() -> bool {
    BULK_SCAN.with(std::cell::Cell::get)
}

/// Whether this thread is inside [`ready_only`].
pub fn is_ready_only() -> bool {
    READY_ONLY.with(std::cell::Cell::get)
}

/// How many times this thread opened an index from disk since it started.
pub fn opened() -> u64 {
    OPENED.with(std::cell::Cell::get)
}

/// Tests only (#368): the cache is shared by every test thread, so a test that counts what it holds takes the write side
/// (`exclusive_cache`); every other use of the cache takes the read side and runs side by side with the rest.
#[cfg(test)]
static CACHE_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());
#[cfg(test)]
thread_local! {
    /// This thread holds the write side, so its own cache calls must not ask for the read side.
    static HOLDS_GATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(test)]
fn shared_cache() -> Option<std::sync::RwLockReadGuard<'static, ()>> {
    if HOLDS_GATE.with(std::cell::Cell::get) {
        None
    } else {
        Some(CACHE_GATE.read().unwrap_or_else(|e| e.into_inner()))
    }
}
#[cfg(test)]
struct ExclusiveCache(#[allow(dead_code)] std::sync::RwLockWriteGuard<'static, ()>);
#[cfg(test)]
impl Drop for ExclusiveCache {
    fn drop(&mut self) {
        HOLDS_GATE.with(|h| h.set(false));
    }
}
#[cfg(test)]
fn exclusive_cache() -> ExclusiveCache {
    let g = CACHE_GATE.write().unwrap_or_else(|e| e.into_inner());
    HOLDS_GATE.with(|h| h.set(true));
    ExclusiveCache(g)
}

/// Close every open index (a resident daemon left unused): returns how many were open. One in use is freed when its search ends.
pub fn unload() -> usize {
    #[cfg(test)]
    let _shared = shared_cache();
    OPEN.get()
        .and_then(|cache| cache.lock().ok())
        .map_or(0, |mut cache| std::mem::take(&mut *cache).len())
}

/// Folder of the derived index: `<database file>.tantivy`. None for in-memory databases.
fn dir_of(c: &Connection) -> Option<PathBuf> {
    let p = c.path().filter(|p| !p.is_empty())?;
    Some(PathBuf::from(format!("{p}.tantivy")))
}

// Fail closed if SQLCipher cannot report its state: never select an on-disk index by guessing.
fn cipher_salt(c: &Connection) -> Result<Option<String>> {
    #[cfg(feature = "encryption")]
    {
        let active: String = c.pragma_query_value(None, "cipher_status", |r| r.get(0))?;
        match active.as_str() {
            "0" => Ok(None),
            "1" => Ok(Some(
                c.pragma_query_value(None, "cipher_salt", |r| r.get(0))?,
            )),
            _ => anyhow::bail!("cannot determine database encryption state"),
        }
    }
    #[cfg(not(feature = "encryption"))]
    {
        let _ = c;
        Ok(None)
    }
}

pub(crate) fn sequence(c: &Connection) -> Result<i64> {
    Ok(c.query_row(
        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='chunks'),0)",
        [],
        |r| r.get(0),
    )?)
}

/// Which database an index was built from (#286): the database's `application_id`, a random number a crawl or `index` gives
/// the database it builds from scratch. `None` for a database without one (all made before #286), whose index has none either.
/// shortcut: 31 random bits, so a re-fetch matches its predecessor's identity one time in two billion; the chunk
/// sequence check still applies on top.
fn db_identity(c: &Connection) -> Result<Option<i64>> {
    let id: i64 = c.pragma_query_value(None, "application_id", |r| r.get(0))?;
    Ok((id != 0).then_some(id))
}

/// Give a database being built from scratch (a crawl's `<db>.part`) its identity, before its index is built, so a leftover index
/// of the database it replaces never reads as this one's (#286). A database that has one keeps it.
pub fn assign_identity(c: &Connection) -> Result<()> {
    if db_identity(c)?.is_none() {
        let id: i64 = c.query_row("SELECT (random() & 2147483646) + 1", [], |r| r.get(0))?;
        c.pragma_update(None, "application_id", id)?;
    }
    Ok(())
}

fn same_dir_key(a: &Path, a_key: Option<&(PathBuf, std::ffi::OsString)>, b: &Path) -> bool {
    match (a_key, lifecycle::normalized_index_key(b).ok()) {
        (Some(ka), Some(kb)) => ka == &kb,
        _ => a == b,
    }
}

fn evict_cached(dir: &Path, cipher_salt: &Option<String>) {
    let key = lifecycle::normalized_index_key(dir).ok();
    let removed = OPEN
        .get()
        .and_then(|cell| cell.lock().ok())
        .and_then(|mut cache| {
            cache
                .iter()
                .position(|o| {
                    same_dir_key(dir, key.as_ref(), &o.dir) && &o.cipher_salt == cipher_salt
                })
                .map(|pos| cache.remove(pos))
        });
    drop(removed);
}

fn evict_all_cached(dir: &Path) {
    #[cfg(test)]
    let _shared = shared_cache();
    let key = lifecycle::normalized_index_key(dir).ok();
    let mut removed = Vec::new();
    if let Some(mut cache) = OPEN.get().and_then(|cell| cell.lock().ok()) {
        let mut i = 0;
        while i < cache.len() {
            if same_dir_key(dir, key.as_ref(), &cache[i].dir) {
                removed.push(cache.remove(i));
            } else {
                i += 1;
            }
        }
    }
    drop(removed);
}

#[cfg(test)]
/// Open the derived index, creating it or appending the chunks it has not seen yet.
/// Caller holds `DirLock` when `cipher_salt.is_none()`.
fn open_locked(c: &Connection, dir: PathBuf, cipher_salt: Option<String>) -> Result<Option<Open>> {
    let seq = sequence(c)?;
    open_with_state(c, dir, cipher_salt, seq, OpenMode::Locked)
}

fn find_cached(
    dir: &Path,
    cipher_salt: &Option<String>,
    db_id: Option<i64>,
) -> Option<std::sync::Arc<Open>> {
    let key = lifecycle::normalized_index_key(dir).ok();
    OPEN.get()
        .and_then(|cell| cell.lock().ok())
        .and_then(|cache| {
            cache
                .iter()
                .find(|o| {
                    same_dir_key(dir, key.as_ref(), &o.dir)
                        && &o.cipher_salt == cipher_salt
                        && o.db_id == db_id
                })
                .cloned()
        })
}

fn open_with_state(
    c: &Connection,
    dir: PathBuf,
    cipher_salt: Option<String>,
    seq: i64,
    mode: OpenMode,
) -> Result<Option<Open>> {
    OPENED.with(|n| n.set(n.get() + 1));
    let (schema, id, body, url) = schema();
    let fields = SchemaFields { id, body, url };
    if cipher_salt.is_some() {
        if let Some(cached) = find_cached(&dir, &cipher_salt, None)
            && seq > cached.built_seq
        {
            let index = cached.reader.searcher().index().clone();
            let metas = index
                .load_metas()
                .with_context(|| corrupt_index_msg("", &dir, &dir, None))?;
            // Check commit payload so a prior failed `reload()` never re-appends already-committed chunks in RAM.
            let committed_seq = match payload_seq(&metas, &dir)? {
                Some(p) => cached.built_seq.max(p),
                None => cached.built_seq,
            };
            let (committed, has_sources) = if seq > committed_seq {
                let outcome = index_chunks_and_commit(
                    c,
                    &index,
                    fields,
                    committed_seq,
                    seq,
                    cached.has_sources,
                )?;
                (outcome.committed, outcome.has_sources)
            } else {
                (false, cached.has_sources)
            };
            let segments = if committed || committed_seq > cached.built_seq {
                cached.reader.reload()?;
                search::SegmentCache::from_reader(&cached.reader, url)
            } else {
                cached.segments.clone()
            };
            return Ok(Some(Open {
                dir,
                db_path: None,
                built_seq: seq.max(committed_seq),
                db_id: None,
                cipher_salt,
                reader: cached.reader.clone(),
                body,
                url,
                meta_stamp: None,
                segments,
                has_sources,
            }));
        }
        let index = Index::create_in_ram(schema);
        index.tokenizers().register(ANALYZER, analyzer());
        let has_sources = index_chunks_and_commit(c, &index, fields, 0, seq, None)?.has_sources;
        let reader = index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()?;
        let segments = search::SegmentCache::from_reader(&reader, url);
        return Ok(Some(Open {
            dir,
            db_path: None,
            built_seq: seq,
            db_id: None,
            cipher_salt,
            reader,
            body,
            url,
            meta_stamp: None,
            segments,
            has_sources,
        }));
    }

    let (db_id, state, locked) = match mode {
        OpenMode::Locked => {
            let db_id = db_identity(c)?;
            let state = read_built_with(&dir, leaf_no_link, db_id)?;
            (db_id, state, true)
        }
        OpenMode::LockedWithState { db_id, state } => (db_id, state, true),
        OpenMode::Unlocked { db_id, state } => (db_id, state, false),
    };
    let built = match state {
        MetaState::Absent => None,
        MetaState::Ready(meta_seq) => Some(meta_seq),
        MetaState::Stale | MetaState::Incomplete => {
            evict_cached(&dir, &cipher_salt);
            if is_writer_locked(&dir) {
                if matches!(state, MetaState::Stale) {
                    return Ok(None);
                }
                anyhow::bail!("lexical index is locked");
            }
            if let Err(err) = filesystem::remove_index(&dir) {
                // A process of the previous version may still hold it open (Windows): use FTS5 until the folder can go.
                if matches!(state, MetaState::Stale) {
                    return Ok(None);
                }
                return Err(err).with_context(|| {
                    format!(
                        "clean up incomplete derived lexical index at {}",
                        dir.display()
                    )
                });
            }
            None
        }
    };

    let mut reused_reader: Option<(IndexReader, Option<search::SegmentCache>)> = None;
    let (index, built_seq, has_sources) = match built {
        Some(meta_seq) => {
            let cached = find_cached(&dir, &cipher_salt, db_id);
            let known_has_sources = cached.as_ref().and_then(|o| o.has_sources);
            let index = match &cached {
                Some(c_open) => c_open.reader.searcher().index().clone(),
                None => {
                    let open_dir = filesystem::extended(&dir)
                        .with_context(|| corrupt_index_msg("", &dir, &dir, None))?;
                    Index::open_in_dir(&open_dir)
                        .with_context(|| corrupt_index_msg("", &dir, &dir, None))?
                }
            };
            if meta_seq >= seq && (!locked || is_ready_only()) {
                (index, meta_seq, known_has_sources)
            } else {
                index.tokenizers().register(ANALYZER, analyzer());
                let metas = index
                    .load_metas()
                    .with_context(|| corrupt_index_msg("", &dir, &dir, None))?;
                // Commit payload advances atomically with Tantivy's `meta.json`; prefer it over a lagging `footnote.json`
                // after a crash between `commit()` and `write_built()` so chunks are never appended twice (#189).
                let committed_seq = match payload_seq(&metas, &dir)? {
                    Some(p) => meta_seq.max(p),
                    None => meta_seq,
                };
                if seq > committed_seq {
                    // The database grew since the caller checked (#286): a search that must not write leaves it for the next build.
                    if is_ready_only() {
                        return Ok(None);
                    }
                    let outcome = index_chunks_and_commit(
                        c,
                        &index,
                        fields,
                        committed_seq,
                        seq,
                        known_has_sources,
                    )?;
                    write_built(&dir, seq, db_id)?;
                    if let Some(cached) = cached {
                        if !outcome.committed && committed_seq == cached.built_seq {
                            reused_reader =
                                Some((cached.reader.clone(), Some(cached.segments.clone())));
                        } else if cached.reader.reload().is_ok() {
                            reused_reader = Some((cached.reader.clone(), None));
                        }
                    }
                    (index, seq, outcome.has_sources)
                } else {
                    if committed_seq > meta_seq && locked && !is_ready_only() {
                        write_built(&dir, committed_seq, db_id)?;
                    }
                    if let Some(cached) = cached {
                        if committed_seq == cached.built_seq {
                            reused_reader =
                                Some((cached.reader.clone(), Some(cached.segments.clone())));
                        } else if cached.reader.reload().is_ok() {
                            reused_reader = Some((cached.reader.clone(), None));
                        }
                    }
                    (index, committed_seq, known_has_sources)
                }
            }
        }
        None => {
            let (index, has_sources) = build_fresh_in_staging(c, &dir, schema, fields, seq)?;
            (index, seq, has_sources)
        }
    };
    let (reader, segments) = match reused_reader {
        Some((r, Some(seg))) => (r, seg),
        Some((r, None)) => {
            let seg = search::SegmentCache::from_reader(&r, url);
            (r, seg)
        }
        None => {
            let r = index
                .reader_builder()
                .reload_policy(tantivy::ReloadPolicy::Manual)
                .try_into()?;
            let seg = search::SegmentCache::from_reader(&r, url);
            (r, seg)
        }
    };
    let meta_stamp = read_meta_stamp(&dir);
    if !locked {
        let still_ready = meta_stamp.is_some()
            && matches!(
                read_built_with(&dir, leaf_no_link, db_id),
                Ok(MetaState::Ready(built)) if built >= seq
            )
            && read_meta_stamp(&dir) == meta_stamp;
        if !still_ready {
            anyhow::bail!("lexical metadata changed during unlocked open");
        }
    }
    Ok(Some(Open {
        dir,
        db_path: c.path().map(PathBuf::from),
        built_seq: seq.max(built_seq),
        db_id,
        cipher_salt,
        reader,
        body,
        url,
        meta_stamp,
        segments,
        has_sources,
    }))
}

/// Where a database's derived index stands, for listings (#425).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexState {
    /// Current: searches use it at once.
    Built,
    /// Built, but behind the database (or by another analyzer): the next search extends or rebuilds it.
    Stale,
    /// None yet (or only an interrupted build, or one left at the `<db>.part` name): the first search builds it.
    Missing,
    /// Another thread or process holds its lock (a build or an extension).
    Building,
    /// Its metadata could not be read or parsed (e.g. a corrupt `footnote.json`).
    Unreadable,
}

impl IndexState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Built => "built",
            Self::Stale => "stale",
            Self::Missing => "missing",
            Self::Building => "building",
            Self::Unreadable => "unreadable",
        }
    }
}

/// Whether a build or an extension holds `dir`'s lock, in this process or another, read without taking or creating it.
fn is_building(dir: &Path) -> bool {
    if is_locked_in_process(dir) {
        return true;
    }
    // A shared lock for an instant: it fails only while a holder has the exclusive one. A missing lock file: nobody built.
    // The caller checked the lock path is no link.
    let lock_path = lock_path_of(dir);
    let Ok(open_path) = filesystem::extended(&lock_path) else {
        return false;
    };
    let Ok(file) = fs::File::open(&open_path) else {
        return false;
    };
    matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
}

/// The state of `c`'s derived index, without building, extending, opening for write or waiting for it, as `ready_only`
/// searches read it. `Ok(None)`: this database has no derived index on disk (in-memory or encrypted).
///
/// Only the index folder and its `footnote.json` are checked for links: the folder sits beside the database, whose path
/// `store::open` already checked, and walking every ancestor again for each of 400 corpora made `docs list` 15 % slower.
pub fn index_state(c: &Connection) -> Result<Option<IndexState>> {
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    if cipher_salt(c)?.is_some() {
        return Ok(None);
    }
    leaf_no_link(&dir)?;
    leaf_no_link(&lock_path_of(&dir))?;
    if is_building(&dir) {
        return Ok(Some(IndexState::Building));
    }
    let seq = sequence(c)?;
    Ok(Some(
        match read_built_with(&dir, leaf_no_link, db_identity(c)?) {
            Ok(MetaState::Ready(built)) if built >= seq => IndexState::Built,
            Ok(MetaState::Ready(_) | MetaState::Stale) => IndexState::Stale,
            Ok(MetaState::Absent | MetaState::Incomplete) => IndexState::Missing,
            // A corrupt or unreadable `footnote.json` is reported as unreadable, not missing.
            Err(_) => IndexState::Unreadable,
        },
    ))
}

/// Build or extend the derived index now, so the first query does not pay for it (at one million chunks that is about 35 s).
/// `Ok(None)`: this database has no derived index (in-memory).
pub fn sync(c: &Connection) -> Result<Option<i64>> {
    sync_with_lock(c, acquire_dir_lock)
}

fn sync_with_lock(
    c: &Connection,
    acquire: impl FnOnce(&Path, i64, Option<i64>) -> Result<lock::DirLock>,
) -> Result<Option<i64>> {
    #[cfg(test)]
    let _shared = shared_cache();
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    let cipher_salt = cipher_salt(c)?;
    let cell = OPEN.get_or_init(|| Mutex::new(Vec::new()));
    if cipher_salt.is_some() {
        let _lock = lock::acquire_in_proc_lock(&dir)?;
        let seq = sequence(c)?;
        if let Some(cached) = take_current_cached(cell, &dir, &cipher_salt, seq, None)? {
            return Ok(Some(cached.built_seq));
        }
        let Some(o) = open_with_state(c, dir, cipher_salt, seq, OpenMode::Locked)? else {
            return Ok(None);
        };
        let built_seq = o.built_seq;
        insert_cached(cell, std::sync::Arc::new(o))?;
        return Ok(Some(built_seq));
    }
    footnote_core::no_links(&dir)?;
    let seq = sequence(c)?;
    let db_id = db_identity(c)?;
    if matches!(
        read_built_with(&dir, leaf_no_link, db_id),
        Ok(MetaState::Ready(built)) if built >= seq
    ) && let Some(cached) = take_current_cached(cell, &dir, &cipher_salt, seq, db_id)?
    {
        return Ok(Some(cached.built_seq));
    }
    let lock = acquire(&dir, seq, db_id)?;
    let seq = sequence(c)?;
    if matches!(
        read_built_with(&dir, leaf_no_link, db_id),
        Ok(MetaState::Ready(built)) if built >= seq
    ) && let Some(cached) = take_current_cached(cell, &dir, &cipher_salt, seq, db_id)?
    {
        return Ok(Some(cached.built_seq));
    }
    if !lock.os_locked {
        // Without the OS lock, never enter `OpenMode::Locked`; fall back to FTS5.
        return Ok(None);
    }
    let Some(o) = open_with_state(c, dir, cipher_salt, seq, OpenMode::Locked)? else {
        return Ok(None);
    };
    let built_seq = o.built_seq;
    insert_cached(cell, std::sync::Arc::new(o))?;
    Ok(Some(built_seq))
}

fn tail_flush_threshold() -> usize {
    std::env::var("FOOTNOTE_LEXICAL_TAIL_MAX")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(64)
}

pub fn maybe_sync(c: &Connection) -> Result<Option<i64>> {
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    let max = tail_flush_threshold();
    if cipher_salt(c)?.is_some() || max == 0 {
        return sync(c);
    }
    footnote_core::no_links(&dir)?;
    let seq = sequence(c)?;
    let db_id = db_identity(c)?;
    if let MetaState::Ready(built) = read_built_with(&dir, leaf_no_link, db_id)?
        && built >= 0
        && seq
            .checked_sub(built)
            .is_some_and(|gap| gap >= 0 && gap < i64::try_from(max).unwrap_or(i64::MAX))
    {
        return Ok(Some(built));
    }
    sync(c)
}

pub fn flush_idle_tails() {
    let entries = OPEN
        .get()
        .and_then(|cell| cell.lock().ok())
        .map(|cache| {
            cache
                .iter()
                .filter_map(|open| open.db_path.clone().map(|path| (path, open.built_seq)))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for (path, built) in entries {
        if !path.is_file() || footnote_core::no_links(&path).is_err() {
            continue;
        }
        if let Ok(c) =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            && cipher_salt(&c).is_ok_and(|salt| salt.is_none())
            && sequence(&c).is_ok_and(|seq| seq > built)
        {
            let _ = sync(&c);
        }
    }
}

/// Chunk ids and BM25 scores matching any of the query's words, best first. `Ok(None)`: no derived index here, use FTS5.
pub fn top_hits(c: &Connection, query: &str, n: usize) -> Result<Option<Vec<(i64, f32)>>> {
    filtered_hits(c, query, n, None, None)
}

fn insert_cached(cell: &Mutex<Vec<std::sync::Arc<Open>>>, o: std::sync::Arc<Open>) -> Result<()> {
    let key = lifecycle::normalized_index_key(&o.dir).ok();
    let evicted = {
        let mut cache = cell
            .lock()
            .map_err(|_| anyhow::anyhow!("lexical cache poisoned"))?;
        let same = cache.iter().position(|existing| {
            same_dir_key(&o.dir, key.as_ref(), &existing.dir)
                && existing.cipher_salt == o.cipher_salt
        });
        // A bulk scan only refreshes an index already cached, in its place. Encrypted RAM indexes are outside the LRU
        // and costly to rebuild, so they are always kept.
        if o.cipher_salt.is_none() && is_bulk_scan() {
            let dropped = match same {
                Some(i) => std::mem::replace(&mut cache[i], o),
                None => o,
            };
            drop(cache);
            drop(dropped);
            return Ok(());
        }
        if let Some(i) = same {
            cache.remove(i);
        }
        cache.push(o);
        // Pin encrypted RAM indexes out of the disk-corpus LRU so browsing >32 unencrypted corpora
        // never evicts an encrypted RAM index and forces a full 0..seq rebuild.
        let disk_count = cache.iter().filter(|e| e.cipher_salt.is_none()).count();
        if disk_count > MAX_OPEN {
            cache
                .iter()
                .position(|e| e.cipher_salt.is_none())
                .map(|pos| cache.remove(pos))
        } else {
            None
        }
    };
    drop(evicted);
    Ok(())
}

fn evict_if_same(
    cell: &Mutex<Vec<std::sync::Arc<Open>>>,
    cached: &std::sync::Arc<Open>,
) -> Result<()> {
    let removed = {
        let mut cache = cell
            .lock()
            .map_err(|_| anyhow::anyhow!("lexical cache poisoned"))?;
        cache
            .iter()
            .position(|o| std::sync::Arc::ptr_eq(o, cached))
            .map(|i| cache.remove(i))
    };
    drop(removed);
    Ok(())
}

fn promote_cached(
    cell: &Mutex<Vec<std::sync::Arc<Open>>>,
    cached: &std::sync::Arc<Open>,
) -> Result<()> {
    if is_bulk_scan() {
        return Ok(());
    }
    let mut cache = cell
        .lock()
        .map_err(|_| anyhow::anyhow!("lexical cache poisoned"))?;
    if let Some(i) = cache.iter().position(|o| std::sync::Arc::ptr_eq(o, cached)) {
        cache.remove(i);
        cache.push(cached.clone());
    }
    Ok(())
}

fn take_current_cached(
    cell: &Mutex<Vec<std::sync::Arc<Open>>>,
    dir: &Path,
    cipher_salt: &Option<String>,
    seq: i64,
    db_id: Option<i64>,
) -> Result<Option<std::sync::Arc<Open>>> {
    let key = lifecycle::normalized_index_key(dir).ok();
    let found = {
        let cache = cell
            .lock()
            .map_err(|_| anyhow::anyhow!("lexical cache poisoned"))?;
        cache
            .iter()
            .position(|o| {
                same_dir_key(dir, key.as_ref(), &o.dir)
                    && &o.cipher_salt == cipher_salt
                    && o.db_id == db_id
            })
            .map(|i| (cache[i].clone(), i + 1 == cache.len()))
    };
    let Some((cached, was_last)) = found else {
        return Ok(None);
    };
    // Validate on-disk identity and metadata without holding OPEN: searches for other corpora
    // must not wait on filesystem reads. The caller checked the index directory and its ancestors.
    if cached.cipher_salt.is_some() {
        if cached.built_seq == seq {
            if !was_last {
                promote_cached(cell, &cached)?;
            }
            return Ok(Some(cached));
        }
        if seq > cached.built_seq {
            return Ok(None);
        }
        evict_if_same(cell, &cached)?;
        return Ok(None);
    }

    let current_stamp = read_meta_stamp(dir);
    if cached.meta_stamp.is_some() && current_stamp == cached.meta_stamp {
        if cached.built_seq == seq {
            if !was_last {
                promote_cached(cell, &cached)?;
            }
            return Ok(Some(cached));
        }
        if seq > cached.built_seq {
            return Ok(None);
        }
        evict_if_same(cell, &cached)?;
        return Ok(None);
    }

    // Metadata stamp changed: reload the existing IndexReader in place for incremental appends
    // instead of destroying and reopening it; evict on same-seq rewrites, stale/corrupt state, or reload errors.
    if let (Some(stamp), Ok(MetaState::Ready(built))) =
        (current_stamp, read_built_with(dir, leaf_no_link, db_id))
        && built > cached.built_seq
    {
        if built >= seq {
            if cached.reader.reload().is_ok() && read_meta_stamp(dir) == Some(stamp) {
                let segments = search::SegmentCache::from_reader(&cached.reader, cached.url);
                let refreshed = std::sync::Arc::new(Open {
                    dir: cached.dir.clone(),
                    db_path: cached.db_path.clone(),
                    built_seq: built,
                    db_id: cached.db_id,
                    cipher_salt: cached.cipher_salt.clone(),
                    reader: cached.reader.clone(),
                    body: cached.body,
                    url: cached.url,
                    meta_stamp: Some(stamp),
                    segments,
                    has_sources: cached.has_sources,
                });
                let mut cache = cell
                    .lock()
                    .map_err(|_| anyhow::anyhow!("lexical cache poisoned"))?;
                if let Some(i) = cache
                    .iter()
                    .position(|o| std::sync::Arc::ptr_eq(o, &cached))
                {
                    if is_bulk_scan() {
                        cache[i] = refreshed.clone();
                    } else {
                        cache.remove(i);
                        cache.push(refreshed.clone());
                    }
                }
                return Ok(Some(refreshed));
            }
        } else {
            // Disk index advanced past cached.built_seq, and DB grew further: keep cached for open_with_state reload.
            return Ok(None);
        }
    }

    evict_if_same(cell, &cached)?;
    Ok(None)
}

pub(crate) fn filtered_hits(
    c: &Connection,
    query: &str,
    n: usize,
    only: Option<&std::collections::HashSet<i64>>,
    except: Option<&std::collections::HashSet<i64>>,
) -> Result<Option<Vec<(i64, f32)>>> {
    filtered_hits_in(c, query, n, only.map(Include::Hash), except)
}

/// [`filtered_hits`] with an include-list that may be a shared [`IdSet`] (#971).
pub(crate) fn filtered_hits_in(
    c: &Connection,
    query: &str,
    n: usize,
    only: Option<Include<'_>>,
    except: Option<&std::collections::HashSet<i64>>,
) -> Result<Option<Vec<(i64, f32)>>> {
    #[cfg(test)]
    let _shared = shared_cache();
    let seq = sequence(c)?;
    let Some(dir) = dir_of(c) else {
        return Ok(None);
    };
    let cipher_salt = cipher_salt(c)?;
    let db_id = if cipher_salt.is_none() {
        // This API also accepts SQLite connections opened outside store::open.
        footnote_core::no_links(&dir)?;
        if is_ready_only() {
            leaf_no_link(&lock_path_of(&dir))?;
            if is_building(&dir) {
                return Ok(None);
            }
        }
        db_identity(c)?
    } else {
        None
    };
    let cell = OPEN.get_or_init(|| Mutex::new(Vec::new()));
    let tail_max = tail_flush_threshold();
    if cipher_salt.is_none()
        && !is_ready_only()
        && tail_max > 0
        && let MetaState::Ready(built) = read_built_with(&dir, leaf_no_link, db_id)?
        && built >= 0
        && seq
            .checked_sub(built)
            .is_some_and(|gap| gap > 0 && gap <= i64::try_from(tail_max).unwrap_or(i64::MAX))
    {
        let cached = take_current_cached(cell, &dir, &cipher_salt, built, db_id)?;
        let open = if let Some(cached) = cached {
            Some(cached)
        } else {
            match open_with_state(
                c,
                dir.clone(),
                None,
                built,
                OpenMode::Unlocked {
                    db_id,
                    state: MetaState::Ready(built),
                },
            ) {
                Ok(Some(open)) => {
                    let open = std::sync::Arc::new(open);
                    insert_cached(cell, open.clone())?;
                    Some(open)
                }
                _ => None,
            }
        };
        if let Some(open) = open {
            let searcher = open.reader.searcher();
            // A crash can leave Tantivy's commit ahead of footnote.json. Recover under the
            // normal lock rather than overlaying rows already present in that commit.
            let committed = searcher
                .index()
                .load_metas()
                .map_err(anyhow::Error::from)
                .and_then(|metas| payload_seq(&metas, &dir));
            if matches!(committed, Ok(None))
                || matches!(committed, Ok(Some(value)) if value <= built)
            {
                return search::tail_hits(c, (&open, &searcher), seq, query, n, only, except)
                    .map(Some);
            }
        }
    }
    let o = match take_current_cached(cell, &dir, &cipher_salt, seq, db_id)? {
        Some(o) => o,
        None => {
            enum ActiveLock {
                Dir(#[allow(dead_code)] lock::DirLock),
                InProc(#[allow(dead_code)] lock::InProcDirLock),
            }
            let (_lock, seq, mode) = if is_ready_only() {
                // Never build, extend or wait (#421): only an index that is current and free is opened.
                if cipher_salt.is_some() {
                    return Ok(None);
                }
                let Some(lock) = try_acquire_dir_lock(&dir)? else {
                    return Ok(None);
                };
                // The one reading of the sequence this search acts on (#286): `open_locked` never extends under `ready_only`.
                let state = read_built_with(&dir, leaf_no_link, db_id)?;
                if !matches!(state, MetaState::Ready(built) if built >= seq) {
                    return Ok(None);
                }
                (
                    Some(ActiveLock::Dir(lock)),
                    sequence(c)?,
                    OpenMode::LockedWithState { db_id, state },
                )
            } else if cipher_salt.is_none() {
                let state = read_built_with(&dir, leaf_no_link, db_id)?;
                if matches!(state, MetaState::Ready(built) if built >= seq) {
                    (None, seq, OpenMode::Unlocked { db_id, state })
                } else {
                    let lock = acquire_dir_lock(&dir, seq, db_id)?;
                    (Some(ActiveLock::Dir(lock)), sequence(c)?, OpenMode::Locked)
                }
            } else {
                let lock = lock::acquire_in_proc_lock(&dir)?;
                (
                    Some(ActiveLock::InProc(lock)),
                    sequence(c)?,
                    OpenMode::Locked,
                )
            };
            match take_current_cached(cell, &dir, &cipher_salt, seq, db_id)? {
                Some(o) => o,
                None => {
                    let mut from_cache = false;
                    let was_unlocked = matches!(mode, OpenMode::Unlocked { .. });
                    let o = match open_with_state(c, dir.clone(), cipher_salt.clone(), seq, mode) {
                        Ok(Some(o)) => std::sync::Arc::new(o),
                        Ok(None) => return Ok(None),
                        Err(_) if was_unlocked => {
                            let _lock = acquire_dir_lock(&dir, seq, db_id)?;
                            let seq = sequence(c)?;
                            if let Some(cached) =
                                take_current_cached(cell, &dir, &cipher_salt, seq, db_id)?
                            {
                                from_cache = true;
                                cached
                            } else {
                                let Some(o) = open_with_state(
                                    c,
                                    dir.clone(),
                                    cipher_salt.clone(),
                                    seq,
                                    OpenMode::Locked,
                                )?
                                else {
                                    return Ok(None);
                                };
                                std::sync::Arc::new(o)
                            }
                        }
                        Err(err) => return Err(err),
                    };
                    if from_cache {
                        o
                    } else {
                        insert_cached(cell, o.clone())?;
                        o
                    }
                }
            }
        }
    };
    search::query_hits(&o, query, n, only, except).map(Some)
}

/// Same as `top_hits`, ids only.
pub fn top_ids(c: &Connection, query: &str, n: usize) -> Result<Option<Vec<i64>>> {
    Ok(top_hits(c, query, n)?.map(|h| h.into_iter().map(|(id, _)| id).collect()))
}

#[cfg(test)]
mod bulk_tests {
    use super::*;

    fn corpus(dir: &Path, name: &str) -> Connection {
        let c = crate::store::open(&dir.join(name), true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','alpha beta')",
            [],
        )
        .unwrap();
        sync(&c).unwrap();
        c
    }

    /// #1084: a bulk scan of more corpora than the cache holds leaves the hot indexes open and keeps none of its own.
    #[test]
    fn bulk_scan_reuses_hot_indexes_and_evicts_none() {
        let t = tempfile::tempdir().unwrap();
        let dbs: Vec<Connection> = (0..MAX_OPEN + 4)
            .map(|i| corpus(t.path(), &format!("c{i}.db")))
            .collect();
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let _cache = exclusive_cache();
        unload();
        let hits = |c: &Connection| top_hits(c, "alpha", 5).unwrap().unwrap().len();
        let (hot, cold) = dbs.split_at(2);
        for c in hot {
            assert_eq!(hits(c), 1);
        }
        let start = opened();
        bulk_scan(|| {
            for c in &dbs {
                assert_eq!(hits(c), 1);
            }
        });
        assert_eq!(opened() - start, cold.len() as u64, "hot ones are reused");
        assert!(!is_bulk_scan(), "the flag is restored");
        let after = opened();
        for c in hot {
            assert_eq!(hits(c), 1);
        }
        assert_eq!(opened(), after, "hot indexes survived the sweep");
        assert_eq!(hits(&cold[0]), 1);
        assert_eq!(opened(), after + 1, "a bulk scan keeps nothing it opened");
    }

    #[test]
    fn sync_without_os_lock_never_mutates_and_falls_back() {
        let t = tempfile::tempdir().unwrap();
        let db_path = t.path().join("nolock.db");
        let dir = PathBuf::from(format!("{}.tantivy", db_path.display()));
        let c = crate::store::open(&db_path, true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h',1,'indexed','md')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','1','alpha beta')",
            [],
        )
        .unwrap();
        let _g = crate::CACHES.lock().unwrap_or_else(|e| e.into_inner());
        let _cache = exclusive_cache();
        unload();

        // Missing index + !os_locked must return Ok(None) without creating the index directory.
        assert_eq!(
            sync_with_lock(&c, |d, _, _| lock::unlocked_for_test(d)).unwrap(),
            None
        );
        assert!(!dir.exists(), "sync without OS lock must not create index");

        // Build normally, advance sequence, evict cache: !os_locked must leave `footnote.json` unchanged.
        assert_eq!(sync(&c).unwrap(), Some(1));
        let meta_before = fs::read(dir.join(META)).unwrap();
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(1,'H','2','gamma delta')",
            [],
        )
        .unwrap();
        unload();
        assert_eq!(
            sync_with_lock(&c, |d, _, _| lock::unlocked_for_test(d)).unwrap(),
            None
        );
        assert_eq!(
            fs::read(dir.join(META)).unwrap(),
            meta_before,
            "sync without OS lock must not mutate index metadata"
        );
    }
}
