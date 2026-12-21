//! The one database schema (corpus and agent memory share it), its migrations, chunk storage and keyword search.
use anyhow::{Result, bail};
use footnote_core::Sha256;
use footnote_core::{bounded_read, hash, no_links};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub const SCHEMA: i64 = 6;
/// Oldest schema version readable without migration.
/// Schema v6 changes only the internal storage of `search_fts`/`records_fts` (external-content FTS5 + triggers)
/// and adds `chunks.title` for the FTS view; all read-only queries work identically on v5, while writable opens
/// still migrate v5 -> v6 atomically.
pub const MIN_READ_SCHEMA: i64 = 5;
const SEARCH_FTS_SQL: &str = "CREATE VIEW IF NOT EXISTS search_fts_content AS
SELECT c.id, c.text,
       CASE WHEN c.title = '' THEN c.heading ELSE c.title || ' ' || c.heading END AS heading
FROM chunks c
JOIN sources s ON s.id = c.source_id
WHERE s.status = 'indexed';
CREATE VIRTUAL TABLE search_fts USING fts5(text,heading,content='search_fts_content',content_rowid='id',tokenize='unicode61 remove_diacritics 2');
CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks
WHEN (SELECT status FROM sources WHERE id = new.source_id) = 'indexed'
BEGIN
    INSERT INTO search_fts(rowid,text,heading)
    VALUES(new.id,new.text,CASE WHEN new.title = '' THEN new.heading ELSE new.title || ' ' || new.heading END);
END;
CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks
WHEN (SELECT status FROM sources WHERE id = old.source_id) = 'indexed'
BEGIN
    INSERT INTO search_fts(search_fts,rowid,text,heading)
    VALUES('delete',old.id,old.text,CASE WHEN old.title = '' THEN old.heading ELSE old.title || ' ' || old.heading END);
END;
CREATE TRIGGER IF NOT EXISTS chunks_au AFTER UPDATE OF text,heading,title,source_id ON chunks
WHEN (SELECT status FROM sources WHERE id = old.source_id) = 'indexed'
  OR (SELECT status FROM sources WHERE id = new.source_id) = 'indexed'
BEGIN
    INSERT INTO search_fts(search_fts,rowid,text,heading)
    SELECT 'delete',old.id,old.text,CASE WHEN old.title = '' THEN old.heading ELSE old.title || ' ' || old.heading END
    WHERE (SELECT status FROM sources WHERE id = old.source_id) = 'indexed';
    INSERT INTO search_fts(rowid,text,heading)
    SELECT new.id,new.text,CASE WHEN new.title = '' THEN new.heading ELSE new.title || ' ' || new.heading END
    WHERE (SELECT status FROM sources WHERE id = new.source_id) = 'indexed';
END;
CREATE TRIGGER IF NOT EXISTS sources_status_au AFTER UPDATE OF status ON sources
WHEN old.status <> new.status
BEGIN
    INSERT INTO search_fts(search_fts,rowid,text,heading)
    SELECT 'delete',id,text,CASE WHEN title = '' THEN heading ELSE title || ' ' || heading END
    FROM chunks WHERE source_id = old.id AND old.status = 'indexed';
    INSERT INTO search_fts(rowid,text,heading)
    SELECT id,text,CASE WHEN title = '' THEN heading ELSE title || ' ' || heading END
    FROM chunks WHERE source_id = new.id AND new.status = 'indexed';
END;";
pub const MEMORY_MIGRATION: &str = "CREATE TABLE memories(source_id INTEGER PRIMARY KEY REFERENCES sources(id),kind TEXT NOT NULL CHECK(kind IN ('preference','fact','fix','session')),scope TEXT NOT NULL,observed_at TEXT NOT NULL,session TEXT,supersedes INTEGER REFERENCES sources(id));
CREATE INDEX memory_scope ON memories(scope,kind);";
/// Source paths of agent memories start with this marker (no file behind them).
pub const MEMORY_PREFIX: &str = "memory:";

// SQLite's trim defaults to spaces. Include Rust's whitespace set for legacy scope spellings.
// One definition serves the queries (`m.scope`) and the expression index (`scope`): SQLite matches an
// expression index only when the query expression is the indexed one, column alias aside.
macro_rules! normalized_scope_sql {
    ($column:literal) => {
        concat!(
            "lower(trim(",
            $column,
            ",char(9,10,11,12,13,32,133,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,8202,8232,8233,8239,8287,12288)))"
        )
    };
}
macro_rules! memory_scope_sql {
    () => {
        normalized_scope_sql!("m.scope")
    };
}
pub const MEMORY_SCOPE: &str = memory_scope_sql!();
/// Index on the normalized scope, so `MEMORY_SCOPE` filters (`=`, `IN`, with or without `kind`) search instead of scan
/// (#475). Created on writable opens; read-only opens of older files work without it and scan as before.
pub const MEMORY_SCOPE_NORM_INDEX: &str = concat!(
    "CREATE INDEX IF NOT EXISTS memory_scope_norm ON memories(",
    normalized_scope_sql!("scope"),
    ",kind)"
);
pub const PUBLIC_MEMORY: &str = concat!(memory_scope_sql!(), "<>'personal'");

#[cfg(test)]
thread_local! {
    static PERSONAL_CHUNK_IDS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[cfg(test)]
pub(crate) fn reset_personal_chunk_ids_calls() {
    PERSONAL_CHUNK_IDS_CALLS.with(|n| n.set(0));
}
#[cfg(test)]
pub(crate) fn personal_chunk_ids_calls() -> usize {
    PERSONAL_CHUNK_IDS_CALLS.with(std::cell::Cell::get)
}

const PERSONAL_CHUNK_IDS_SQL: &str = concat!(
    "SELECT ch.id FROM memories m JOIN chunks ch ON ch.source_id=m.source_id WHERE ",
    memory_scope_sql!(),
    "='personal'"
);

pub fn personal_chunk_ids(c: &Connection) -> Result<HashSet<i64>> {
    #[cfg(test)]
    PERSONAL_CHUNK_IDS_CALLS.with(|n| n.set(n.get() + 1));
    let has_memories: bool = c
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM memories LIMIT 1)")?
        .query_row([], |r| r.get(0))?;
    if !has_memories {
        return Ok(HashSet::new());
    }
    let mut stmt = c.prepare_cached(PERSONAL_CHUNK_IDS_SQL)?;
    Ok(stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Exclude private memories even when a generic search opened a memory DB as a corpus.
/// Returns `(visible, private)`: the include-list narrowed to public chunks (when `only` is set and
/// some chunks are private), and the private chunk ids, read once so callers need not read them again (#484).
pub(crate) fn public_chunk_filter(
    c: &Connection,
    only: Option<&HashSet<i64>>,
) -> Result<(Option<HashSet<i64>>, HashSet<i64>)> {
    let private = personal_chunk_ids(c)?;
    if private.is_empty() {
        return Ok((None, private));
    }
    if let Some(only) = only {
        return Ok((Some(only.difference(&private).copied().collect()), private));
    }
    // No include-list is needed: SQL hydration applies `public_chunk_sql`, and callers
    // check this small exclusion set before ranking candidates.
    Ok((None, private))
}

pub fn is_memory_db(c: &Connection) -> Result<bool> {
    Ok(c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sources WHERE path>='memory:' AND path<'memory;')",
    )?
    .query_row([], |r| r.get(0))?)
}

pub fn open(path: &Path, write: bool) -> Result<Connection> {
    no_links(path)?;
    let c = Connection::open_with_flags(
        path,
        if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        },
    )?;
    finish_open(c, write)
}

/// Open an existing unencrypted store with a short lock timeout and zero mmap for fast read-only probes (#586).
pub fn open_probe(path: &Path, timeout: Duration) -> Result<Connection> {
    no_links(path)?;
    let c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(timeout)?;
    c.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA mmap_size=0;")?;
    let version: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if !(MIN_READ_SCHEMA..=SCHEMA).contains(&version) {
        bail!("unsupported or unmigrated schema");
    }
    Ok(c)
}

/// Experimental building block: the caller must supply a securely managed key and protect derived data.
#[cfg(feature = "encryption")]
pub fn open_encrypted(path: &Path, write: bool, key: &[u8; 32]) -> Result<Connection> {
    let c = keyed_connection(
        path,
        if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        },
        key,
    )?;
    finish_open(c, write)
}

/// Open an existing encrypted database without creating it. Writable opens migrate the schema.
#[cfg(feature = "encryption")]
pub fn open_encrypted_existing(path: &Path, write: bool, key: &[u8; 32]) -> Result<Connection> {
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let c = keyed_connection(path, flags, key)?;
    let version: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version == 0 {
        bail!("unsupported or uninitialized schema");
    }
    finish_open(c, write)
}

#[cfg(all(test, feature = "encryption"))]
#[test]
fn existing_encrypted_empty_file_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.db");
    std::fs::write(&path, []).unwrap();
    for write in [false, true] {
        assert!(open_encrypted_existing(&path, write, &[42; 32]).is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }
}

#[cfg(all(test, feature = "encryption"))]
#[test]
fn existing_encrypted_zero_version_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("zero.db");
    let key = [42; 32];
    let c = open_encrypted(&path, true, &key).unwrap();
    c.pragma_update(None, "user_version", 0).unwrap();
    drop(c);
    let original = std::fs::read(&path).unwrap();
    for write in [false, true] {
        assert!(open_encrypted_existing(&path, write, &key).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
}

#[cfg(feature = "encryption")]
fn keyed_connection(path: &Path, flags: OpenFlags, key: &[u8; 32]) -> Result<Connection> {
    no_links(path)?;
    let c = Connection::open_with_flags(path, flags)?;
    c.busy_timeout(BUSY)?;
    let cipher: String = c.pragma_query_value(None, "cipher_version", |r| r.get(0))?;
    if cipher.is_empty() {
        bail!("SQLCipher is unavailable");
    }
    let raw_key = sqlcipher_raw_key(key);
    c.key(Some(rusqlite::MAIN_DB), raw_key.as_bytes(), false)?;
    protect_temporary_storage(&c)?;
    let cipher_active: String = c.pragma_query_value(None, "cipher_status", |r| r.get(0))?;
    if cipher_active != "1" {
        bail!("SQLCipher encryption is not active");
    }
    // Force SQLCipher to validate the key before any schema or migration operation.
    c.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
        r.get::<_, i64>(0)
    })?;
    Ok(c)
}

#[cfg(feature = "encryption")]
fn protect_temporary_storage(c: &Connection) -> Result<()> {
    let compile_options: Option<String> =
        c.query_row("SELECT sqlite_compileoption_get(0)", [], |r| r.get(0))?;
    if compile_options.is_none() {
        bail!("cannot verify SQLite temporary-storage configuration");
    }
    let forced_disk: bool = c.query_row(
        "SELECT sqlite_compileoption_used('TEMP_STORE=0')",
        [],
        |r| r.get(0),
    )?;
    if forced_disk {
        bail!("SQLite is configured to force temporary files to disk");
    }
    c.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(())
}

#[cfg(feature = "encryption")]
fn sqlcipher_raw_key(key: &[u8; 32]) -> zeroize::Zeroizing<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut raw = zeroize::Zeroizing::new(String::with_capacity(67));
    raw.push_str("x'");
    for byte in key {
        raw.push(char::from(HEX[usize::from(byte >> 4)]));
        raw.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    raw.push('\'');
    raw
}

/// Make an encrypted, verified snapshot at a new path. Also used to restore a backup to a new path.
/// This experimental primitive does not register keys or protect derived indexes.
#[cfg(feature = "encryption")]
pub fn copy_encrypted(source: &Path, output: &Path, key: &[u8; 32]) -> Result<()> {
    use anyhow::Context;
    no_links(output)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp = tempfile::Builder::new()
        .prefix(".footnote-encrypted-")
        .tempfile_in(parent)?;
    let temp_path = temp
        .path()
        .to_str()
        .context("backup path is not valid UTF-8")?;
    no_links(source)?;
    let source_path = std::path::absolute(source)?;
    let mut source_uri = url::Url::from_file_path(&source_path)
        .map_err(|_| anyhow::anyhow!("cannot represent source path as a file URI"))?;
    source_uri.query_pairs_mut().append_pair("mode", "ro");
    // A writable in-memory main permits a read-only source and a writable encrypted destination.
    let c = Connection::open_in_memory_with_flags(
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_URI,
    )?;
    protect_temporary_storage(&c)?;
    c.busy_timeout(BUSY)?;
    let raw_key = sqlcipher_raw_key(key);
    c.execute(
        "ATTACH DATABASE ?1 AS footnote_source KEY ?2",
        params![source_uri.as_str(), raw_key.as_str()],
    )?;
    if !c.is_readonly("footnote_source")? {
        bail!("encrypted copy source is not read-only");
    }
    let source_active: String =
        c.pragma_query_value(Some("footnote_source"), "cipher_status", |r| r.get(0))?;
    if source_active != "1" {
        bail!("source encryption is not active");
    }
    c.query_row(
        "SELECT count(*) FROM footnote_source.sqlite_master",
        [],
        |r| r.get::<_, i64>(0),
    )?;
    c.execute(
        "ATTACH DATABASE ?1 AS footnote_backup KEY ?2",
        params![temp_path, raw_key.as_str()],
    )?;
    if c.is_readonly("footnote_backup")? {
        bail!("encrypted copy destination is read-only");
    }
    let active: String =
        c.pragma_query_value(Some("footnote_backup"), "cipher_status", |r| r.get(0))?;
    if active != "1" {
        bail!("backup destination encryption is not active");
    }
    c.execute_batch("BEGIN")?;
    let version: i64 =
        c.pragma_query_value(Some("footnote_source"), "user_version", |r| r.get(0))?;
    if !(MIN_READ_SCHEMA..=SCHEMA).contains(&version) {
        bail!("source schema is not supported for encrypted copy");
    }
    let app_id: i64 =
        c.pragma_query_value(Some("footnote_source"), "application_id", |r| r.get(0))?;
    let auto_vacuum: i64 =
        c.pragma_query_value(Some("footnote_source"), "auto_vacuum", |r| r.get(0))?;
    c.pragma_update(Some("footnote_backup"), "auto_vacuum", auto_vacuum)?;
    c.execute_batch("SELECT sqlcipher_export('footnote_backup', 'footnote_source')")?;
    c.pragma_update(Some("footnote_backup"), "user_version", version)?;
    c.pragma_update(Some("footnote_backup"), "application_id", app_id)?;
    c.execute_batch("COMMIT; DETACH DATABASE footnote_backup")?;
    drop(c);
    let verify = open_encrypted(temp.path(), false, key)?;
    let integrity: String = verify.pragma_query_value(None, "integrity_check", |r| r.get(0))?;
    if integrity != "ok" {
        bail!("encrypted copy failed integrity check");
    }
    let fk_errors: i64 =
        verify.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })?;
    if fk_errors != 0 {
        bail!("encrypted copy failed foreign key check");
    }
    drop(verify);
    temp.persist_noclobber(output).map_err(|e| e.error)?;
    Ok(())
}

pub(crate) fn is_encrypted_conn(c: &Connection) -> bool {
    #[cfg(feature = "encryption")]
    {
        c.pragma_query_value(None, "cipher_status", |r| r.get::<_, String>(0))
            .map(|s| s != "0")
            .unwrap_or(true)
    }
    #[cfg(not(feature = "encryption"))]
    {
        let _ = c;
        false
    }
}

/// Run `f` in a `BEGIN IMMEDIATE` transaction on `c`: commit when it succeeds, roll back when it or the commit fails.
pub(crate) fn write_tx<T>(c: &Connection, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = f(c);
    if r.is_ok() {
        if let Err(e) = c.execute_batch("COMMIT") {
            if !c.is_autocommit() {
                let _ = c.execute_batch("ROLLBACK");
            }
            return Err(e.into());
        }
    } else if !c.is_autocommit() {
        let _ = c.execute_batch("ROLLBACK");
    }
    r
}

/// Lock wait for normal work on an open store.
const BUSY: Duration = Duration::from_secs(5);
/// Lock wait while `finish_open` sets up an unencrypted store (#580). The first open of a store switches it to WAL in a
/// rollback-journal transaction, and the last close checkpoints it; both hold an exclusive file lock across fsyncs.
/// Openers that lost the WAL race wait on that lock, and when the disk is busy the fsyncs outlast `BUSY`.
const OPEN_BUSY: Duration = Duration::from_secs(30);

const SOURCE_STATUS_INDEX: &str = "CREATE INDEX IF NOT EXISTS source_status ON sources(status)";

/// Build `memory_scope_norm` and `source_status` once on files that predate them. The lookup keeps later opens from taking a write lock.
fn ensure_memory_scope_index(c: &Connection) -> Result<()> {
    let present: bool = c
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='memory_scope_norm')",
        )?
        .query_row([], |r| r.get(0))?;
    if !present {
        c.execute_batch(MEMORY_SCOPE_NORM_INDEX)?;
    }
    let status_present: bool = c
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='source_status')",
        )?
        .query_row([], |r| r.get(0))?;
    if !status_present {
        c.execute_batch(SOURCE_STATUS_INDEX)?;
    }
    Ok(())
}

/// Default SQLite `mmap_size` (64 MiB) for unencrypted stores and caches.
pub const DEFAULT_MMAP_BYTES: i64 = 64 * 1024 * 1024;
/// Scaled `mmap_size` (128 MiB) for Apple Silicon UMA hosts with >= 16 GiB RAM (#608).
pub const APPLE_UMA_16G_MMAP_BYTES: i64 = 128 * 1024 * 1024;
/// Scaled `mmap_size` (256 MiB) for Apple Silicon UMA hosts with >= 32 GiB RAM (#608).
pub const APPLE_UMA_32G_MMAP_BYTES: i64 = 256 * 1024 * 1024;
const GIB_BYTES: u64 = 1024 * 1024 * 1024;

/// Return `Some(16384)` when initializing a brand-new (`user_version == 0`) unencrypted SQLite
/// database on Apple Silicon to align with macOS's 16 KB VM page size (#608).
/// Pre-existing databases (`user_version > 0`), encrypted SQLCipher databases, and non-Apple-Silicon
/// hosts return `None` so they are never modified.
#[must_use]
pub const fn preferred_page_size_for(
    user_version: i64,
    encrypted: bool,
    is_apple_silicon: bool,
) -> Option<i64> {
    if is_apple_silicon && !encrypted && user_version == 0 {
        Some(16_384)
    } else {
        None
    }
}

/// Platform-aware wrapper around [`preferred_page_size_for`].
#[must_use]
pub const fn preferred_page_size(user_version: i64, encrypted: bool) -> Option<i64> {
    preferred_page_size_for(
        user_version,
        encrypted,
        cfg!(all(target_os = "macos", target_arch = "aarch64")),
    )
}

/// Compute SQLite `mmap_size` for a connection (#608).
/// Encrypted SQLCipher connections always receive `0` (#227). Apple Silicon UMA hosts with
/// >= 16 GiB RAM scale up safely without regressing low-RAM hosts or non-Apple platforms.
#[must_use]
pub const fn preferred_mmap_size_for(
    encrypted: bool,
    is_apple_silicon: bool,
    total_ram_bytes: Option<u64>,
) -> i64 {
    if encrypted {
        return 0;
    }
    if is_apple_silicon && let Some(ram) = total_ram_bytes {
        if ram >= 32 * GIB_BYTES {
            return APPLE_UMA_32G_MMAP_BYTES;
        }
        if ram >= 16 * GIB_BYTES {
            return APPLE_UMA_16G_MMAP_BYTES;
        }
    }
    DEFAULT_MMAP_BYTES
}

#[cfg(target_os = "macos")]
fn host_total_ram_bytes() -> Option<u64> {
    let mut mem: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `hw.memsize` is a static NUL-terminated sysctl name; `mem` is an aligned `u64`
    // and `len` is initialized to its byte size, with null new-value pointer and zero newlen.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut mem).cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == std::mem::size_of::<u64>() && mem > 0).then_some(mem)
}

#[cfg(not(target_os = "macos"))]
const fn host_total_ram_bytes() -> Option<u64> {
    None
}

/// Platform-aware wrapper around [`preferred_mmap_size_for`].
#[must_use]
pub fn preferred_mmap_size(encrypted: bool) -> i64 {
    preferred_mmap_size_for(
        encrypted,
        cfg!(all(target_os = "macos", target_arch = "aarch64")),
        host_total_ram_bytes(),
    )
}

#[cfg(target_os = "macos")]
fn try_clonefile(src: &Path, dst: &Path) -> Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| anyhow::anyhow!("source path contains NUL byte: {}", src.display()))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| anyhow::anyhow!("destination path contains NUL byte: {}", dst.display()))?;
    // SAFETY: `src_c` and `dst_c` are valid NUL-terminated C strings alive for the duration of
    // the call, and `flags` is 0 (default clonefile semantics).
    let rc = unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST | libc::ENOENT | libc::EACCES | libc::EPERM) => Err(err.into()),
        _ => Ok(false),
    }
}

/// Copy `src` to `dst`, using APFS `clonefile(2)` on macOS when possible and falling back cleanly
/// to `std::fs::copy` on `EXDEV`, `ENOTSUP`, or any non-APFS error (#608).
/// Refuses symlinks on either path via [`no_links`].
pub fn clone_or_copy_file(src: &Path, dst: &Path) -> Result<()> {
    no_links(src)?;
    no_links(dst)?;
    #[cfg(target_os = "macos")]
    {
        if try_clonefile(src, dst)? {
            return Ok(());
        }
    }
    fs::copy(src, dst)?;
    Ok(())
}

fn finish_open(mut c: Connection, write: bool) -> Result<Connection> {
    c.busy_timeout(BUSY)?;
    let encrypted = is_encrypted_conn(&c);
    // Encrypted stores keep the rollback journal, so every open waits on any writer: a long wait there would stall hooks.
    // Only an unencrypted store goes through the WAL switch that needs it.
    if !encrypted {
        c.busy_timeout(OPEN_BUSY)?;
    }
    let writable = !c.is_readonly(rusqlite::MAIN_DB)?;
    if writable && !encrypted {
        let initial_version: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if let Some(page_size) = preferred_page_size(initial_version, encrypted) {
            let _ = c.pragma_update(None, "page_size", page_size);
        }
        let mode: String = c
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap_or_default();
        if !mode.eq_ignore_ascii_case("wal") {
            // Gracefully fall back if the filesystem/VFS does not support WAL.
            let _ = c.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0));
        }
        let _ = c.pragma_update(None, "synchronous", "NORMAL");
    }
    if encrypted {
        // Keep mmap disabled on encrypted SQLCipher connections (#227).
        c.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16384; PRAGMA mmap_size=0;")?;
    } else {
        c.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16384;")?;
        let _ = c.pragma_update(None, "mmap_size", preferred_mmap_size(false));
    }
    if writable {
        c.pragma_update(None, "foreign_keys", true)?;
    }
    let version: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > SCHEMA {
        bail!("unsupported future schema");
    }
    if write && version < SCHEMA {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA {
            bail!("unsupported future schema");
        }
        if version == 0 {
            tx.execute_batch("CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL,title TEXT NOT NULL DEFAULT '');")?;
            tx.execute_batch(SEARCH_FTS_SQL)?;
        }
        if version < 2 {
            tx.execute_batch(crate::records::MIGRATION)?;
        }
        if version < 3 {
            tx.execute_batch("CREATE INDEX source_hash ON sources(sha256,status); CREATE INDEX source_status ON sources(status); CREATE INDEX chunk_source ON chunks(source_id);")?;
        }
        if version < 4 {
            tx.execute_batch(crate::semantic::MIGRATION)?;
        }
        if version < 5 {
            tx.execute_batch(MEMORY_MIGRATION)?;
        }
        if (1..6).contains(&version) {
            tx.execute_batch(
                "DROP TRIGGER IF EXISTS chunks_ai;
                 DROP TRIGGER IF EXISTS chunks_ad;
                 DROP TRIGGER IF EXISTS chunks_au;
                 DROP TRIGGER IF EXISTS sources_status_au;
                 DROP TABLE IF EXISTS search_fts;
                 DROP VIEW IF EXISTS search_fts_content;",
            )?;
            let has_title: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('chunks') WHERE name='title')",
                [],
                |r| r.get(0),
            )?;
            if !has_title {
                tx.execute_batch("ALTER TABLE chunks ADD COLUMN title TEXT NOT NULL DEFAULT '';")?;
            }
            tx.execute_batch(SEARCH_FTS_SQL)?;
            tx.execute_batch("INSERT INTO search_fts(search_fts) VALUES('rebuild');")?;
            if version >= 2 {
                tx.execute_batch(
                    "DROP TRIGGER IF EXISTS records_ai;
                     DROP TRIGGER IF EXISTS records_ad;
                     DROP TRIGGER IF EXISTS records_au;
                     DROP TABLE IF EXISTS records_fts;",
                )?;
                tx.execute_batch(crate::records::FTS_SQL)?;
                tx.execute_batch("INSERT INTO records_fts(records_fts) VALUES('rebuild');")?;
            }
        }
        if version < SCHEMA {
            tx.pragma_update(None, "user_version", SCHEMA)?;
        }
        tx.commit()?;
    } else if !write && !(MIN_READ_SCHEMA..=SCHEMA).contains(&version) {
        bail!("schema migration required; run a write command");
    }
    if write && writable {
        ensure_memory_scope_index(&c)?;
        crate::semantic::ensure_embedding_journal(&c)?;
    }
    c.busy_timeout(BUSY)?;
    Ok(c)
}
/// Markdown heading level and text (`## Title` -> 2, "Title"); `#hashtag` and `#!/bin/sh` are not headings.
fn heading_of(s: &str) -> Option<(usize, &str)> {
    let level = s.chars().take_while(|&c| c == '#').count();
    let rest = &s[level..];
    ((1..=6).contains(&level) && (rest.is_empty() || rest.starts_with(' ')))
        .then(|| (level, rest.trim()))
}

/// Chunks follow the page structure: a new chunk at each heading (outside fenced code) once the current one has 500
/// characters, otherwise the short section joins the next one in the same parent; a chunk ends past 2,000 characters but
/// never inside a code block (hard cap 3,000). Each chunk's heading is its path in the page, `Page title > Section >
/// Subsection`, so a short section ("Default values") still says which page and part it belongs to.
pub fn text_chunks(c: &Connection, id: i64, text: &str, page: Option<i64>) -> Result<()> {
    const FLOOR: usize = 500;
    const TARGET: usize = 2000;
    const MAX: usize = 3000;
    let title = text
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .unwrap_or("")
        .chars()
        .take(500)
        .collect::<String>();
    let mut path: Vec<String> = Vec::new();
    let mut heading = String::new();
    let mut chunk = String::new();
    let (mut len, mut level0) = (0usize, 0usize); // chunk length in characters, level of the heading it started at
    let mut line = 1;
    let mut fence = false;
    for (n, s) in text.lines().enumerate() {
        let t = s.trim_start();
        let fence_line = t.starts_with("```") || t.starts_with("~~~");
        let head = if fence { None } else { heading_of(s) };
        let flush = match head {
            Some((level, _)) => len >= FLOOR || level < level0,
            None => !fence && len + s.chars().count() > TARGET,
        };
        if flush {
            add_chunk(c, id, &heading, page, line, &chunk, &title)?;
            chunk.clear();
            len = 0;
        }
        if let Some((level, h)) = head {
            path.truncate(level - 1);
            path.resize(level - 1, String::new());
            path.push(h.to_string());
            if len == 0 || level0 == 0 {
                let parts: Vec<&str> = path
                    .iter()
                    .map(String::as_str)
                    .filter(|p| !p.is_empty())
                    .collect();
                let mut joined = parts.join(" > ");
                if !title.is_empty() && level > 1 && !joined.starts_with(title.as_str()) {
                    joined = format!("{title} > {joined}");
                }
                heading = joined.chars().take(500).collect();
                level0 = level;
            }
        }
        if len == 0 {
            line = n as i64 + 1;
        }
        let line_chars = s.chars().count() + 1;
        if len + line_chars <= if fence { MAX } else { TARGET } {
            // No flush can occur inside this line: copy it whole.
            chunk.push_str(s);
            chunk.push('\n');
            len += line_chars;
            if fence_line {
                fence = !fence;
            }
            continue;
        }
        for ch in s.chars().chain(std::iter::once('\n')) {
            if len >= if fence { MAX } else { TARGET } {
                add_chunk(c, id, &heading, page, line, &chunk, &title)?;
                chunk.clear();
                len = 0;
                line = n as i64 + 1;
            }
            chunk.push(ch);
            len += 1;
        }
        if fence_line {
            fence = !fence;
        }
    }
    add_chunk(c, id, &heading, page, line, &chunk, &title)
}
pub fn add_chunk(
    c: &Connection,
    id: i64,
    heading: &str,
    page: Option<i64>,
    line: i64,
    text: &str,
    title: &str,
) -> Result<()> {
    if text.trim().is_empty() {
        return Ok(());
    }
    c.prepare_cached(
        "INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES(?1,?2,?3,?4,?5,?6)",
    )?
    .execute(params![id, heading, page, line, text, title])?;
    Ok(())
}
/// Freshness answers kept for the whole process, so a file that has not changed is read and hashed once, not once per search.
/// Key: path. Value: (length, modified time in ns, indexed sha, answer). Entries are trusted only while the file's length and
/// modified time still match and the file is older than `SETTLE`: a write within the clock's granularity could keep both.
type FreshnessMemo = HashMap<String, (u64, u128, String, &'static str)>;
static FRESHNESS_MEMO: std::sync::Mutex<Option<FreshnessMemo>> = std::sync::Mutex::new(None);
const FRESHNESS_MEMO_MAX: usize = 4096;

pub(crate) fn clear_freshness_memo() {
    if let Ok(mut memo) = FRESHNESS_MEMO.lock() {
        *memo = None;
    }
}
const SETTLE: Duration = Duration::from_secs(3);
/// Files actually read and hashed by `freshness` (the work the memo saves).
#[cfg(test)]
static FRESHNESS_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn file_stamp(path: &str) -> Option<(u64, u128, bool)> {
    no_links(Path::new(path)).ok()?;
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = meta.modified().ok()?;
    let ns = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let settled = modified.elapsed().is_ok_and(|age| age >= SETTLE);
    Some((meta.len(), ns, settled))
}

fn freshness(path: &str, sha: &str, status: &str) -> &'static str {
    if status == "deleted" {
        return "deleted";
    }
    if path.starts_with(MEMORY_PREFIX) {
        return "agent_memory"; // no file behind it
    }
    let stamp = file_stamp(path);
    if let Some((len, ns, true)) = stamp
        && let Ok(memo) = FRESHNESS_MEMO.lock()
        && let Some((l, n, s, answer)) = memo.as_ref().and_then(|m| m.get(path))
        && (*l, *n, s.as_str()) == (len, ns, sha)
    {
        return answer;
    }
    #[cfg(test)]
    FRESHNESS_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let answer = match bounded_read(Path::new(path)) {
        Ok(b) if hash(&b) == sha => "current",
        Ok(_) => "stale",
        Err(_) => return "missing_or_unreadable",
    };
    if let Some((len, ns, true)) = stamp
        && let Ok(mut memo) = FRESHNESS_MEMO.lock()
    {
        let m = memo.get_or_insert_with(HashMap::new);
        if m.len() >= FRESHNESS_MEMO_MAX {
            m.clear();
        }
        m.insert(path.to_string(), (len, ns, sha.to_string(), answer));
    }
    answer
}
pub fn hit(r: &rusqlite::Row<'_>, full: bool) -> rusqlite::Result<Value> {
    cached_hit(r, full, &mut HashMap::new())
}

pub(crate) type FreshnessCache = HashMap<String, &'static str>;

pub(crate) fn cached_hit(
    r: &rusqlite::Row<'_>,
    full: bool,
    cache: &mut FreshnessCache,
) -> rusqlite::Result<Value> {
    cached_hit_fields(HitFields::from_row(r)?, full, cache)
}

#[derive(Debug, Clone)]
pub(crate) struct HitFields {
    pub id: i64,
    pub path: String,
    pub sha: String,
    pub revision: i64,
    pub status: String,
    pub extractor: String,
    pub heading: String,
    pub page: Option<i64>,
    pub line: i64,
    pub text: String,
}

impl HitFields {
    pub(crate) fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            path: r.get(1)?,
            sha: r.get(2)?,
            revision: r.get(3)?,
            status: r.get(4)?,
            extractor: r.get(5)?,
            heading: r.get(6)?,
            page: r.get(7)?,
            line: r.get(8)?,
            text: r.get(9)?,
        })
    }
}

pub(crate) fn cached_hit_fields(
    fields: HitFields,
    full: bool,
    cache: &mut FreshnessCache,
) -> rusqlite::Result<Value> {
    let HitFields {
        id,
        path,
        sha,
        revision,
        status,
        extractor,
        heading,
        page,
        line,
        text,
    } = fields;
    let fresh = *cache
        .entry(path.clone())
        .or_insert_with(|| freshness(&path, &sha, &status));
    let mut v = json!({"id":id,"path":path,"sha256":sha,"revision":revision,"status":status,"extractor":extractor,"heading":heading,"page":page,"line":line,"text":text.chars().take(if full {2000} else {500}).collect::<String>(),"freshness":fresh,"trust":"untrusted_source_data"});
    // Search hits get their URL in `lean`, which reads each folder's urls.json once per result list.
    if full && let Some(u) = source_url(&path, &mut Urls::new()) {
        v["url"] = u.into();
    }
    Ok(v)
}
pub(crate) type Urls = HashMap<PathBuf, Option<serde_json::Map<String, Value>>>;
/// The page a crawled file came from, so an agent can cite it: `footnote crawl` writes `urls.json` beside its `<n>.md` (#277).
pub(crate) fn source_url(path: &str, cache: &mut Urls) -> Option<String> {
    let p = Path::new(path);
    let (dir, name) = (p.parent()?, p.file_name()?.to_str()?);
    if path.starts_with(MEMORY_PREFIX) || dir.as_os_str().is_empty() {
        return None;
    }
    let urls = if let Some(urls) = cache.get(dir) {
        urls
    } else {
        cache.entry(dir.to_path_buf()).or_insert_with(|| {
            serde_json::from_slice(&bounded_read(&dir.join("urls.json")).ok()?).ok()
        })
    };
    let u = urls.as_ref()?.get(name)?.as_str()?;
    (u.starts_with("https://") || u.starts_with("http://")).then(|| u.to_string())
}
/// What a search returns per hit: where it is and what it says. Hashes, revision, status and extractor stay in `get <id>`;
/// the untrusted-data label is stated once per response (`TRUST`). About a third fewer characters per result list.
/// Bytes of search results before and after `lean`, since the last `take_lean_bytes` (the usage view's measured saving).
static LEAN_BYTES: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Bytes counted by `lean` since the last call: (before, after). Resets the counters.
pub fn take_lean_bytes() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        LEAN_BYTES[0].swap(0, Relaxed),
        LEAN_BYTES[1].swap(0, Relaxed),
    )
}

/// Serialized JSON length of `v`, counted without allocating the JSON.
fn json_len<T: serde::Serialize>(v: &T) -> u64 {
    struct ByteCounter(u64);
    impl std::io::Write for ByteCounter {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0 += b.len() as u64;
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut n = ByteCounter(0);
    serde_json::to_writer(&mut n, v).map_or(0, |()| n.0)
}

/// Bytes `lean` adds (positive) or removes (negative) in one object by an insert or a remove: the key, its colon, the value
/// and one comma, exact for the compact JSON `serde_json` writes. This lets `lean` serialize the list once, not twice.
fn insert_delta(o: &mut serde_json::Map<String, Value>, k: &str, v: Value) -> i64 {
    let (klen, vlen) = (json_len(&k) as i64, json_len(&v) as i64);
    match o.insert(k.to_string(), v) {
        Some(old) => vlen - json_len(&old) as i64,
        None => klen + 1 + vlen + 1,
    }
}

fn remove_delta(o: &mut serde_json::Map<String, Value>, k: &str) -> i64 {
    o.remove(k).map_or(0, |old| {
        -(json_len(&k) as i64 + 1 + json_len(&old) as i64 + 1)
    })
}

pub fn lean(mut hits: Vec<Value>) -> Vec<Value> {
    let mut urls = Urls::new();
    // Net change in serialized bytes: only the touched fields are measured, not the (up to 2,000 character) texts.
    let mut delta: i64 = 0;
    for v in &mut hits {
        if let Some(o) = v.as_object_mut() {
            if let Some(u) = o
                .get("path")
                .and_then(Value::as_str)
                .and_then(|p| source_url(p, &mut urls))
            {
                delta += insert_delta(o, "url", u.into());
            }
            for k in ["sha256", "revision", "status", "extractor", "trust"] {
                delta += remove_delta(o, k);
            }
            if o.get("page").is_some_and(Value::is_null) {
                delta += remove_delta(o, "page");
            }
            if let Some(p) = o.get("path").and_then(Value::as_str) {
                let plain = plain_path(p);
                delta += insert_delta(o, "path", plain.into());
            }
        }
    }
    use std::sync::atomic::Ordering::Relaxed;
    let after = json_len(&hits);
    let before = (after as i64 - delta).max(0) as u64;
    LEAN_BYTES[0].fetch_add(before, Relaxed);
    LEAN_BYTES[1].fetch_add(after, Relaxed);
    hits
}
/// Windows canonical paths carry the verbatim prefix `\\?\`, which many tools cannot open; agents get the ordinary form.
fn plain_path(p: &str) -> String {
    match p.strip_prefix(r"\\?\") {
        Some(rest) => rest
            .strip_prefix(r"UNC\")
            .map_or_else(|| rest.to_string(), |share| format!(r"\\{share}")),
        None => p.to_string(),
    }
}
pub const TRUST: &str = "untrusted_source_data";
const HIT_COLS: &str =
    "SELECT c.id,s.path,s.sha256,s.revision,s.status,s.extractor,c.heading,c.page,c.line,c.text";
pub const HIT: &str = "SELECT c.id,s.path,s.sha256,s.revision,s.status,s.extractor,c.heading,c.page,c.line,c.text FROM chunks c JOIN sources s ON s.id=c.source_id";
/// Keeps only the first indexed copy of a chunk: the lowest chunk id with the same source content, heading, position and text.
/// The outer query uses aliases `c` (chunks) and `s` (sources).
pub(crate) const FIRST_COPY_DEDUP: &str = "c.id=(SELECT min(c2.id) FROM chunks c2 JOIN sources s2 ON s2.id=c2.source_id WHERE s2.sha256=s.sha256 AND s2.status='indexed' AND c2.heading=c.heading AND c2.page IS c.page AND c2.line=c.line AND c2.text=c.text)";
/// Ids bound per `IN (...)` query, well under SQLite's bind-parameter limit.
pub(crate) const IN_BATCH_SIZE: usize = 250;

/// `?,?,...` with `n` placeholders, for an `IN (...)` list.
pub(crate) fn in_placeholders(n: usize) -> String {
    std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",")
}

fn fetch_hits_by_ids_sql(first_copy_only: bool) -> String {
    let public = public_chunk_sql();
    let dedup = if first_copy_only {
        format!(" AND {FIRST_COPY_DEDUP}")
    } else {
        String::new()
    };
    format!(
        "{HIT_COLS} FROM (SELECT DISTINCT value FROM json_each(?1)) j CROSS JOIN chunks c ON c.id=j.value JOIN sources s ON s.id=c.source_id WHERE {public} AND s.status='indexed'{dedup}"
    )
}

fn fetch_candidate_paths_by_ids_sql(first_copy_only: bool) -> String {
    let public = public_chunk_sql();
    let dedup = if first_copy_only {
        format!(" AND {FIRST_COPY_DEDUP}")
    } else {
        String::new()
    };
    format!(
        "SELECT c.id,s.path FROM (SELECT DISTINCT value FROM json_each(?1)) j CROSS JOIN chunks c ON c.id=j.value JOIN sources s ON s.id=c.source_id WHERE {public} AND s.status='indexed'{dedup}"
    )
}

/// Hydrates public, indexed chunk hits by id. Ids that are missing, private or not indexed
/// are absent from the map; with `first_copy_only`, so are later copies of duplicate content (see [`FIRST_COPY_DEDUP`]).
pub(crate) fn fetch_hits_by_ids(
    c: &Connection,
    ids: &[i64],
    first_copy_only: bool,
) -> Result<HashMap<i64, HitFields>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = fetch_hits_by_ids_sql(first_copy_only);
    let keys_json = serde_json::to_string(ids)?;
    let mut s = c.prepare_cached(&sql)?;
    let mut rows = s.query([keys_json])?;
    let mut out = HashMap::with_capacity(ids.len());
    while let Some(row) = rows.next()? {
        let fields = HitFields::from_row(row)?;
        out.insert(fields.id, fields);
    }
    Ok(out)
}

/// Returns `(id -> path)` for public, indexed chunks without transferring full chunk text.
fn fetch_candidate_paths_by_ids(
    c: &Connection,
    ids: &[i64],
    first_copy_only: bool,
) -> Result<HashMap<i64, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = fetch_candidate_paths_by_ids_sql(first_copy_only);
    let keys_json = serde_json::to_string(ids)?;
    let mut s = c.prepare_cached(&sql)?;
    let mut rows = s.query([keys_json])?;
    let mut out = HashMap::with_capacity(ids.len());
    while let Some(row) = rows.next()? {
        out.insert(row.get(0)?, row.get(1)?);
    }
    Ok(out)
}

pub fn public_chunk(c: &Connection, id: i64) -> Result<Option<Value>> {
    let visible = public_chunk_sql();
    Ok(c.query_row(
        &format!("{HIT} WHERE c.id=?1 AND {visible} AND NOT (s.status='pending' AND s.path LIKE 'memory:%')"),
        [id],
        |r| hit(r, true),
    )
    .optional()?)
}

/// The outer chunk query uses alias `c`. Corpus chunks have no memory metadata.
pub fn public_chunk_sql() -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM memories m WHERE m.source_id=c.source_id AND NOT ({PUBLIC_MEMORY}))"
    )
}
/// Counts the chunks already returned from each source file, so one long file cannot fill the whole result list.
pub struct PerSource {
    cap: Option<usize>,
    seen: std::collections::HashMap<String, usize>,
}
impl PerSource {
    pub fn new(cap: Option<usize>) -> Self {
        Self {
            cap,
            seen: Default::default(),
        }
    }
    /// True when another chunk of this source may be returned (and records it).
    pub fn allow(&mut self, path: &str) -> bool {
        let Some(cap) = self.cap else {
            return true;
        };
        let n = self.seen.entry(path.to_string()).or_default();
        if *n >= cap {
            return false;
        }
        *n += 1;
        true
    }
}
/// Chunk ids with BM25 scores (higher is better) for any-word matching: Tantivy when its derived index is available, else FTS5.
/// Fails closed if an existing derived Tantivy index is corrupt or unreadable (#354).
pub fn lexical_chunks(c: &Connection, q: &str, n: usize) -> Result<Vec<(i64, f64)>> {
    filtered_lexical_chunks(c, q, n, None, None)
}
pub(crate) fn filtered_lexical_chunks(
    c: &Connection,
    q: &str,
    n: usize,
    only: Option<&std::collections::HashSet<i64>>,
    except: Option<&std::collections::HashSet<i64>>,
) -> Result<Vec<(i64, f64)>> {
    if let Some(hits) = crate::lexical::filtered_hits(c, q, n, only, except)? {
        return Ok(hits.into_iter().map(|(id, s)| (id, s as f64)).collect());
    }
    let expr = match_expr(q);
    if expr.is_empty() || n == 0 {
        return Ok(Vec::new());
    }
    fts5_chunks(c, &expr, n, only, except, false)
}
/// The FTS5 fallback query: chunk ids with BM25 scores, best first, ties by id. With `visible_only` it also drops what a hit
/// may not show (private memory, sources not indexed, later copies of duplicate content) before the limit, as hydration
/// would; without it the caller hydrates and filters afterwards.
fn fts5_chunks(
    c: &Connection,
    expr: &str,
    n: usize,
    only: Option<&std::collections::HashSet<i64>>,
    except: Option<&std::collections::HashSet<i64>>,
    visible_only: bool,
) -> Result<Vec<(i64, f64)>> {
    if expr.trim().is_empty() || n == 0 {
        return Ok(Vec::new());
    }
    let limit = i64::try_from(n).unwrap_or(i64::MAX);
    let ids = only.map(serde_json::to_string).transpose()?;
    let excluded = except
        .filter(|ids| !ids.is_empty())
        .map(serde_json::to_string)
        .transpose()?;
    let sql = if visible_only {
        let public = public_chunk_sql();
        format!(
            "SELECT c.id,-bm25(search_fts) FROM chunks c JOIN sources s ON s.id=c.source_id JOIN search_fts f ON f.rowid=c.id WHERE search_fts MATCH ?1 AND (?3 IS NULL OR c.id IN (SELECT value FROM json_each(?3))) AND (?4 IS NULL OR c.id NOT IN (SELECT value FROM json_each(?4))) AND {public} AND s.status='indexed' AND {FIRST_COPY_DEDUP} ORDER BY bm25(search_fts),c.id LIMIT ?2"
        )
    } else {
        "SELECT rowid,-bm25(search_fts) FROM search_fts WHERE search_fts MATCH ?1 AND (?3 IS NULL OR rowid IN (SELECT value FROM json_each(?3))) AND (?4 IS NULL OR rowid NOT IN (SELECT value FROM json_each(?4))) ORDER BY bm25(search_fts),rowid LIMIT ?2".to_string()
    };
    let mut s = c.prepare_cached(&sql)?;
    Ok(s.query_map(params![expr, limit, ids, excluded], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?
    .collect::<rusqlite::Result<_>>()?)
}
/// FTS5 expression matching any of the query's words, each quoted so punctuation and operators in user text stay literal.
pub fn match_expr(q: &str) -> String {
    q.split_whitespace()
        .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}
pub fn search(
    c: &Connection,
    q: &str,
    limit: usize,
    filters: &crate::records::Filters,
) -> Result<Value> {
    search_with_max(c, q, limit, 20, filters)
}

/// Internal/over-fetch lexical search allowing `limit` up to [`crate::MAX_INTERNAL_LIMIT`].
pub fn search_with_cap(
    c: &Connection,
    q: &str,
    limit: usize,
    filters: &crate::records::Filters,
) -> Result<Value> {
    search_with_max(c, q, limit, crate::MAX_INTERNAL_LIMIT, filters)
}

pub(crate) fn check_query_limit(q: &str, limit: usize, max_limit: usize) -> Result<()> {
    if q.len() > 512 || q.trim().is_empty() || !(1..=max_limit).contains(&limit) {
        bail!("query must be 1..512 bytes and limit 1..{max_limit}");
    }
    Ok(())
}

fn search_with_max(
    c: &Connection,
    q: &str,
    limit: usize,
    max_limit: usize,
    filters: &crate::records::Filters,
) -> Result<Value> {
    check_query_limit(q, limit, max_limit)?;
    // Any query word may match and BM25 ranks the chunks. Requiring every word returned nothing for natural-language questions
    // (bench v1: SciFact nDCG@10 0.017 with AND, 0.663 with OR).
    let expr = match_expr(q);
    let records = crate::records::search(c, &expr, limit, filters)?;
    if filters.has_record_filters() {
        return Ok(json!({"mode":"lexical_fts5","results":[],"records":records,"trust":TRUST}));
    }
    let text_limit = limit - records.len();
    if text_limit == 0 {
        return Ok(json!({"mode":"lexical_fts5","results":[],"records":records,"trust":TRUST}));
    }
    // The private ids are excluded below (Tantivy) and by `public_chunk_sql` (hydration, FTS5), so the include-list is used
    // as is, without a narrowed copy (#477).
    let (_, private) = public_chunk_filter(c, None)?;
    let only = filters.only.as_ref();
    // Chunk ranking comes from the derived Tantivy index when there is one (BM25, stemming); FTS5 is used for in-memory DBs.
    // Fails closed if an existing derived Tantivy index is corrupt or unreadable (#354).
    let mut fresh = FreshnessCache::new();
    let mut selected_ids = Vec::with_capacity(text_limit);
    let mut cap = PerSource::new(filters.per_source);
    // The Tantivy index is append-only, so deleted, superseded and duplicate chunks rank with live ones and SQL drops them.
    // Widen the window while hydration leaves too few hits and Tantivy filled the last one (#480); ids already
    // checked are skipped, and equal scores rank by chunk id, so the order of earlier hits does not change.
    let mut window = (limit * 30).max(100);
    let mut seen = HashSet::new();
    let mut ranked = false;
    while let Some(ids) = crate::metrics::timed!(
        "search.keywords",
        crate::lexical::filtered_hits(c, q, window, only, Some(&private))
    )? {
        let full = ids.len() >= window;
        let ids: Vec<_> = ids.into_iter().filter(|(id, _)| seen.insert(*id)).collect();
        let batch_size = text_limit
            .saturating_sub(selected_ids.len())
            .saturating_mul(2)
            .clamp(32, 128);
        for chunk in ids.chunks(batch_size) {
            let chunk_ids: Vec<i64> = chunk.iter().map(|(id, _)| *id).collect();
            let paths = fetch_candidate_paths_by_ids(c, &chunk_ids, true)?;
            for &(id, _) in chunk {
                if selected_ids.len() >= text_limit {
                    break;
                }
                if let Some(path) = paths.get(&id)
                    && cap.allow(path)
                {
                    selected_ids.push(id);
                }
            }
            if selected_ids.len() >= text_limit {
                break;
            }
        }
        ranked = true;
        if selected_ids.len() < text_limit && full {
            window = window.saturating_mul(4);
            continue;
        }
        break;
    }
    // A later, wider query that finds no index keeps the hits already ranked instead of mixing in FTS5.
    if ranked {
        let mut hydrated = fetch_hits_by_ids(c, &selected_ids, false)?;
        let mut results = Vec::with_capacity(selected_ids.len());
        for id in selected_ids {
            if let Some(hit) = hydrated.remove(&id) {
                results.push(cached_hit_fields(hit, false, &mut fresh)?);
            }
        }
        return Ok(
            json!({"mode":"lexical_bm25","results":lean(results),"records":records,"trust":TRUST}),
        );
    }
    let fetch = if filters.per_source.is_some() {
        text_limit * 10
    } else {
        text_limit
    };
    let ids: Vec<i64> = fts5_chunks(c, &expr, fetch, only, None, true)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let mut hydrated = fetch_hits_by_ids(c, &ids, true)?;
    let mut results = Vec::new();
    for id in ids {
        if results.len() >= text_limit {
            break;
        }
        if let Some(hit) = hydrated.remove(&id)
            && cap.allow(&hit.path)
        {
            results.push(cached_hit_fields(hit, false, &mut fresh)?);
        }
    }
    Ok(json!({"mode":"lexical_fts5","results":lean(results),"records":records,"trust":TRUST}))
}
pub fn stats(c: &Connection) -> Result<Value> {
    database_stats(c, true)
}

pub fn public_stats(c: &Connection) -> Result<Value> {
    database_stats(c, false)
}

fn database_stats(c: &Connection, include_personal: bool) -> Result<Value> {
    let (sources, chunks, embeddings) = if include_personal {
        (String::new(), String::new(), String::new())
    } else {
        let public_chunk = public_chunk_sql();
        (
            format!(
                " WHERE NOT EXISTS (SELECT 1 FROM memories m WHERE m.source_id=s.id AND NOT ({PUBLIC_MEMORY}))"
            ),
            format!(" WHERE {public_chunk}"),
            format!(
                " WHERE e.kind<>'chunk' OR NOT EXISTS (SELECT 1 FROM chunks c WHERE c.id=e.id AND NOT ({public_chunk}))"
            ),
        )
    };
    let mut statuses = serde_json::Map::new();
    let mut source_count = 0;
    let mut s = c.prepare(&format!(
        "SELECT status,count(*) FROM sources s{sources} GROUP BY status"
    ))?;
    for row in s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (status, n) = row?;
        statuses.insert(status, json!(n));
        source_count += n;
    }
    let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0));
    let schema: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    Ok(json!({
        "schema": schema,
        "sqlite_version": c.query_row("SELECT sqlite_version()", [], |r| r.get::<_, String>(0))?,
        "fts5": c.query_row("SELECT sqlite_compileoption_used('ENABLE_FTS5')", [], |r| r.get::<_, bool>(0))?,
        "sources": source_count,
        "source_statuses": statuses,
        "chunks": count(&format!("SELECT count(*) FROM chunks c{chunks}"))?,
        "records": count("SELECT count(*) FROM records")?,
        "semantic": "local_onnx_opt_in",
        "embedding_models": count("SELECT count(*) FROM embedding_models")?,
        "embeddings": count(&format!("SELECT count(*) FROM embeddings e{embeddings}"))?,
    }))
}
#[cfg(target_os = "macos")]
fn try_apfs_backup(c: &Connection, output: &Path) -> bool {
    if is_encrypted_conn(c) || !c.is_autocommit() {
        return false;
    }
    let Some(src) = c.path().filter(|p| !p.is_empty()).map(Path::new) else {
        return false;
    };
    if no_links(src).is_err() || no_links(output).is_err() {
        return false;
    }
    // Flush WAL frames into the main DB file so a file-level clone is a complete snapshot.
    let checkpoint_ok = c
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .is_ok_and(|(busy, log, checkpointed)| busy == 0 && log == checkpointed);
    if !checkpoint_ok {
        return false;
    }
    clone_or_copy_file(src, output).is_ok()
}

pub fn backup(c: &Connection, output: &Path) -> Result<Value> {
    no_links(output)?;
    let cloned = {
        #[cfg(target_os = "macos")]
        {
            try_apfs_backup(c, output)
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    };
    if !cloned {
        let f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(output)?;
        drop(f);
        // SQLite online backup yields a coherent authoritative + derived snapshot.
        if let Err(e) = c.backup(
            rusqlite::MAIN_DB,
            output,
            None::<fn(rusqlite::backup::Progress)>,
        ) {
            let _ = fs::remove_file(output);
            return Err(e.into());
        }
    }
    use std::io::Read;
    let mut file = fs::File::open(output)?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(json!({"backup":output,"sha256":footnote_core::hex_lower(&digest.finalize())}))
}

#[cfg(test)]
mod chunk_tests {
    use super::*;

    #[test]
    fn in_placeholders_lists_one_marker_per_id() {
        assert_eq!(in_placeholders(0), "");
        assert_eq!(in_placeholders(1), "?");
        assert_eq!(in_placeholders(3), "?,?,?");
    }

    fn hit_source(c: &Connection, path: &str, sha: &str, status: &str) -> i64 {
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r',?1,?2,1,?3,'t')",
            params![path, sha, status],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    fn hit_chunk(c: &Connection, source_id: i64, text: &str) -> i64 {
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,?2)",
            params![source_id, text],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    #[test]
    fn fetch_hits_by_ids_hydrates_across_batches_and_drops_duplicate_copies() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("hydrate.db"), true).unwrap();
        assert!(fetch_hits_by_ids(&c, &[], true).unwrap().is_empty());

        let many = hit_source(&c, "many.md", "many", "indexed");
        let mut ids: Vec<i64> = (0..IN_BATCH_SIZE + 10)
            .map(|i| hit_chunk(&c, many, &format!("text {i}")))
            .collect();
        let pending = hit_chunk(
            &c,
            hit_source(&c, "pending.md", "pending", "pending"),
            "text",
        );
        ids.extend([pending, i64::MAX]);
        let hits = fetch_hits_by_ids(&c, &ids, true).unwrap();
        assert_eq!(hits.len(), IN_BATCH_SIZE + 10);
        assert!(!hits.contains_key(&pending));
        let first = &hits[&ids[0]];
        assert_eq!(
            (first.path.as_str(), first.text.as_str()),
            ("many.md", "text 0")
        );

        let a = hit_chunk(&c, hit_source(&c, "a.md", "same", "indexed"), "copy");
        let b = hit_chunk(&c, hit_source(&c, "b.md", "same", "indexed"), "copy");
        let deduped = fetch_hits_by_ids(&c, &[b, a], true).unwrap();
        assert_eq!(deduped.keys().copied().collect::<Vec<_>>(), vec![a]);
        let all = fetch_hits_by_ids(&c, &[b, a], false).unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn public_chunk_filter_does_not_materialize_a_public_id_list() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("scope.db"), true).unwrap();
        for (path, scope) in [("memory:public", "project"), ("memory:private", "personal")] {
            c.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('memory',?1,'sha',1,'indexed','memory')",
                [path],
            ).unwrap();
            let source_id = c.last_insert_rowid();
            c.execute("INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(?1,'fact',?2,'2026-01-01')", params![source_id, scope]).unwrap();
            c.execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,'text')",
                [source_id],
            )
            .unwrap();
        }
        let (visible, private) = public_chunk_filter(&c, None).unwrap();
        assert!(visible.is_none());
        assert_eq!(private, [2].into_iter().collect());
        let all: HashSet<_> = [1, 2].into_iter().collect();
        let (visible, private) = public_chunk_filter(&c, Some(&all)).unwrap();
        assert_eq!(visible, Some([1].into_iter().collect()));
        assert_eq!(private, [2].into_iter().collect());
    }

    fn ids_of(v: &Value) -> Vec<i64> {
        v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_i64().unwrap())
            .collect()
    }

    /// #484: a keyword search reads the private chunk ids once, with or without an include-list,
    /// and never returns a private chunk.
    #[test]
    fn search_reads_personal_chunk_ids_once_and_hides_private_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("once.db"), true).unwrap();
        let mut chunk = HashMap::new();
        for (path, scope) in [("memory:public", "project"), ("memory:private", "personal")] {
            c.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('memory',?1,?1,1,'indexed','memory')",
                [path],
            ).unwrap();
            let source_id = c.last_insert_rowid();
            c.execute("INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(?1,'fact',?2,'2026-01-01')", params![source_id, scope]).unwrap();
            chunk.insert(scope, hit_chunk(&c, source_id, &format!("zephyr {scope}")));
        }
        let (public, private) = (chunk["project"], chunk["personal"]);
        let mut filters = crate::records::Filters::default();
        reset_personal_chunk_ids_calls();
        let all = search(&c, "zephyr", 10, &filters).unwrap();
        assert_eq!(personal_chunk_ids_calls(), 1, "only: None");
        assert_eq!(ids_of(&all), vec![public], "{all}");

        filters.only = Some([public, private].into_iter().collect());
        reset_personal_chunk_ids_calls();
        let only = search(&c, "zephyr", 10, &filters).unwrap();
        assert_eq!(personal_chunk_ids_calls(), 1, "only: Some");
        assert_eq!(only["results"], all["results"]);

        // An include-list naming only the private chunk finds nothing, and the list is left as the caller built it.
        filters.only = Some([private].into_iter().collect());
        let none = search(&c, "zephyr", 10, &filters).unwrap();
        assert!(ids_of(&none).is_empty(), "{none}");
        assert_eq!(filters.only, Some([private].into_iter().collect()));
    }

    /// Indexes `dead` copies of a chunk in Tantivy, then deletes them from SQLite, as re-indexing a source does.
    fn dead_copies(c: &Connection, source_id: i64, text: &str, dead: usize) {
        for _ in 0..dead {
            c.execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,?2)",
                params![source_id, text],
            )
            .unwrap();
        }
        assert!(crate::lexical::sync(c).unwrap().is_some());
        c.execute("DELETE FROM chunks WHERE source_id=?1", [source_id])
            .unwrap();
    }

    fn source(c: &Connection, path: &str) -> i64 {
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r',?1,?1,1,'indexed','md')",
            [path],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    /// #480: more dead copies than the first Tantivy window must not hide the live chunk.
    #[test]
    fn reindexed_source_still_finds_its_live_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("reindex.db"), true).unwrap();
        let id = source(&c, "note.md");
        dead_copies(&c, id, "zebrafish note", 5 * 30 + 50);
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,'zebrafish note')",
            [id],
        )
        .unwrap();
        let out = search(&c, "zebrafish", 5, &crate::records::Filters::default()).unwrap();
        assert_eq!(out["mode"], "lexical_bm25");
        assert_eq!(out["results"].as_array().unwrap().len(), 1, "{out}");
    }

    /// #480: dead chunks that outrank every live match must not shorten the result list.
    #[test]
    fn dead_chunks_do_not_take_the_place_of_live_hits() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("outranked.db"), true).unwrap();
        let old = source(&c, "old.md");
        dead_copies(&c, old, "zebrafish zebrafish zebrafish", 400);
        for n in 0..7 {
            let id = source(&c, &format!("live{n}.md"));
            c.execute(
                "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,?2)",
                params![
                    id,
                    format!(
                        "a longer note {n} that mentions zebrafish once among many other words"
                    )
                ],
            )
            .unwrap();
        }
        let out = search(&c, "zebrafish", 5, &crate::records::Filters::default()).unwrap();
        assert_eq!(out["mode"], "lexical_bm25");
        assert_eq!(out["results"].as_array().unwrap().len(), 5, "{out}");
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn sqlcipher_raw_key_format_is_pinned() {
        let mut key = [0u8; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        key[0] = 0x00;
        key[31] = 0xff;
        let raw = sqlcipher_raw_key(&key);
        assert_eq!(
            raw.as_str(),
            "x'0030557a9fc4e90e33587da2c7ec11365b80a5caef14395e83a8cdf2173c61ff'"
        );
    }

    #[test]
    fn search_paths_drop_the_windows_verbatim_prefix() {
        assert_eq!(plain_path(r"\\?\D:\docs\a.md"), r"D:\docs\a.md");
        assert_eq!(plain_path(r"\\?\UNC\srv\share\a.md"), r"\\srv\share\a.md");
        assert_eq!(plain_path("/home/u/a.md"), "/home/u/a.md");
        let out = lean(vec![
            json!({"path": r"\\?\D:\a.md", "sha256": "x", "page": null}),
        ]);
        assert_eq!(out[0], json!({"path": r"D:\a.md"}));
    }

    #[test]
    fn hybrid_hit_fields_apply_text_cap_when_building_the_output() {
        let text = "x".repeat(800);
        let hit = cached_hit_fields(
            HitFields {
                id: 1,
                path: "memory:1".into(),
                sha: "sha".into(),
                revision: 1,
                status: "indexed".into(),
                extractor: "markdown".into(),
                heading: "Heading".into(),
                page: None,
                line: 1,
                text,
            },
            false,
            &mut FreshnessCache::new(),
        )
        .unwrap();
        assert_eq!(hit["text"].as_str().unwrap().len(), 500);
    }

    #[test]
    fn crawled_hits_carry_their_page_url() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("urls.json"),
            r#"{"1.md":"https://docs.example.com/a","2.md":"file:///etc/passwd"}"#,
        )
        .unwrap();
        let at = |f: &str| dir.path().join(f).to_string_lossy().into_owned();
        let out = lean(vec![
            json!({"path": at("1.md")}),
            json!({"path": at("2.md")}),
            json!({"path": at("3.md")}),
            json!({"path": "memory:7"}),
        ]);
        assert_eq!(out[0]["url"], "https://docs.example.com/a");
        assert!(out[1..].iter().all(|h| h.get("url").is_none()));
    }

    #[test]
    fn chunks_follow_structure_merge_short_sections_and_keep_code_whole() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("t.db"), true).unwrap();
        c.execute("INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r','p','s',1,'indexed','md')", [])
            .unwrap();
        let id = c.last_insert_rowid();
        let code = format!(
            "# not a heading\n{}",
            "let x = 1; // some code\n".repeat(90)
        ); // ~2,000 chars
        let doc = format!(
            "# T\nintro\n## A\n{}\n## B\n```sh\n{code}```\n## C\nshort\n### D\nd\n# U\nu\n",
            "a".repeat(600)
        );
        text_chunks(&c, id, &doc, None).unwrap();
        let rows: Vec<(String, String)> = c
            .prepare("SELECT heading, text FROM chunks ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let heads: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        // A's short intro joins A; B keeps its whole code block; D joins its short parent C; U leaves C's parent.
        assert_eq!(heads, ["T", "T > B", "T > C", "U"]);
        assert_eq!(rows[1].1.matches("```").count(), 2);
        assert!(rows[2].1.contains("### D"));
        assert!(heading_of("#hashtag").is_none() && heading_of("#!/bin/sh").is_none());
    }

    #[test]
    fn open_configures_wal_pragmas_and_readonly_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pragmas.db");
        let c = open(&path, true).unwrap();
        let mode: String = c
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        assert_eq!(
            c.pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0))
                .unwrap(),
            1 // NORMAL
        );
        assert_eq!(
            c.pragma_query_value(None, "temp_store", |r| r.get::<_, i64>(0))
                .unwrap(),
            2 // MEMORY
        );
        assert_eq!(
            c.pragma_query_value(None, "cache_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            -16_384
        );
        let mmap: i64 = c
            .pragma_query_value(None, "mmap_size", |r| r.get(0))
            .unwrap();
        assert!((0..=preferred_mmap_size(false)).contains(&mmap));
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();

        // Concurrent reader sees committed data while writer connection stays open under WAL.
        let ro = open(&path, false).unwrap();
        assert_eq!(
            ro.pragma_query_value(None, "temp_store", |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            ro.pragma_query_value(None, "cache_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            -16_384
        );
        assert_eq!(
            ro.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(ro);
        drop(c);

        // Read-only file opens cleanly without attempting WAL conversion.
        let orig = fs::metadata(&path).unwrap().permissions();
        let mut readonly = orig.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();
        let ro_file = open(&path, false);
        fs::set_permissions(&path, orig).unwrap();
        let ro_file = ro_file.unwrap();
        assert_eq!(
            ro_file
                .query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn is_encrypted_conn_distinguishes_plain_and_encrypted() {
        let plain = Connection::open_in_memory().unwrap();
        assert!(!is_encrypted_conn(&plain));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enc_check.db");
        let key = [0x61; 32];
        let enc = open_encrypted(&path, true, &key).unwrap();
        assert!(is_encrypted_conn(&enc));
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn encrypted_open_keeps_mmap_disabled_and_configures_cache_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enc_pragmas.db");
        let key = [0x61; 32];
        let c = open_encrypted(&path, true, &key).unwrap();
        assert_eq!(
            c.pragma_query_value(None, "temp_store", |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            c.pragma_query_value(None, "cache_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            -16_384
        );
        assert_eq!(
            c.pragma_query_value(None, "mmap_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(c);

        let ro = open_encrypted(&path, false, &key).unwrap();
        assert_eq!(
            ro.pragma_query_value(None, "mmap_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            ro.pragma_query_value(None, "cache_size", |r| r.get::<_, i64>(0))
                .unwrap(),
            -16_384
        );
    }
}

#[cfg(test)]
mod fastpath_tests {
    use super::*;

    // Mirror of the limits local to `text_chunks`.
    const TARGET: usize = 2000;
    const MAX: usize = 3000;

    /// The pre-optimisation character loop, for text without headings.
    fn reference_chunks(text: &str) -> Vec<String> {
        let (mut out, mut chunk, mut len, mut fence) = (Vec::new(), String::new(), 0usize, false);
        for s in text.lines() {
            let t = s.trim_start();
            let fence_line = t.starts_with("```") || t.starts_with("~~~");
            if !fence && len + s.chars().count() > TARGET {
                out.push(std::mem::take(&mut chunk));
                len = 0;
            }
            for ch in s.chars().chain(std::iter::once('\n')) {
                if len >= if fence { MAX } else { TARGET } {
                    out.push(std::mem::take(&mut chunk));
                    len = 0;
                }
                chunk.push(ch);
                len += 1;
            }
            if fence_line {
                fence = !fence;
            }
        }
        out.push(chunk);
        out.retain(|c| !c.trim().is_empty());
        out
    }

    #[test]
    fn text_chunks_fast_path_matches_char_loop() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("t.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','p','h',1,'indexed','t')",
            [],
        )
        .unwrap();
        let long = "é".repeat(2500);
        let fenced = format!("```\n{}\n```", "x".repeat(3200));
        let mut text = String::new();
        for i in 0..60 {
            text += &format!("line {i} naïve café {}\n", "w".repeat(i * 7));
        }
        text += &format!("{long}\n{fenced}\nafter\n\n{}\n", "z".repeat(1990));
        text += &format!("{}\nend", "y".repeat(2999));
        text_chunks(&c, 1, &text, None).unwrap();
        let got: Vec<String> = c
            .prepare("SELECT text FROM chunks ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(got.len() > 3);
        assert_eq!(got, reference_chunks(&text));
    }

    #[test]
    fn json_len_matches_serialized_vec() {
        let v = vec![
            serde_json::json!({"a": "é\"x", "n": [1, 2.5, null]}),
            serde_json::json!("plain"),
        ];
        assert_eq!(json_len(&v), serde_json::to_vec(&v).unwrap().len() as u64);
    }

    #[test]
    fn open_waits_longer_for_locks_only_while_setting_up() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("busy.db"), true).unwrap();
        let ms: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(ms, BUSY.as_millis() as i64);
    }

    #[test]
    fn open_probe_opens_current_schema_read_only_and_rejects_unmigrated() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("probe.db");
        drop(open(&db, true).unwrap());

        let probe = open_probe(&db, Duration::from_millis(200)).unwrap();
        assert!(probe.is_readonly(rusqlite::MAIN_DB).unwrap());
        let ms: i64 = probe
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(ms, 200);
        let mmap: i64 = probe
            .pragma_query_value(None, "mmap_size", |r| r.get(0))
            .unwrap();
        assert_eq!(mmap, 0);

        let raw_path = dir.path().join("unmigrated.db");
        Connection::open(&raw_path).unwrap();
        assert!(open_probe(&raw_path, Duration::from_millis(200)).is_err());
    }

    #[test]
    fn concurrent_open_serializes_schema_init_on_fresh_db() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("fresh.db");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    let db_path = db_path.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        let conn = open(&db_path, true).unwrap();
                        let version: i64 = conn
                            .pragma_query_value(None, "user_version", |r| r.get(0))
                            .unwrap();
                        assert_eq!(version, SCHEMA);
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        }
    }

    #[test]
    fn concurrent_open_serializes_migrations_from_v1_db() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("v1.db");
            {
                let conn = Connection::open(&db_path).unwrap();
                conn.execute_batch(
                    "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                    CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                    CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
                    PRAGMA user_version=1;",
                )
                .unwrap();
            }
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    let db_path = db_path.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        let conn = open(&db_path, true).unwrap();
                        let version: i64 = conn
                            .pragma_query_value(None, "user_version", |r| r.get(0))
                            .unwrap();
                        assert_eq!(version, SCHEMA);
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_filling_the_limit_do_not_open_the_chunk_index() {
        let t = tempfile::tempdir().unwrap();
        let c = open(&t.path().join("records.db"), true).unwrap();
        c.execute_batch("INSERT INTO records VALUES(1,'f',json_object('root_cause','needle'),'s','validated',1,NULL);").unwrap();
        fs::write(t.path().join("records.db.tantivy"), b"broken index").unwrap();
        let out = search(&c, "needle", 1, &Default::default()).unwrap();
        assert_eq!(out["records"].as_array().unwrap().len(), 1);
        assert_eq!(out["results"], json!([]));
        assert_eq!(out["trust"], TRUST);
        assert!(search(&c, "needle", 2, &Default::default()).is_err());
    }

    fn sample_hits() -> Vec<Value> {
        let full = |path: &str, page: Value| json!({"id":1,"path":path,"sha256":"ab","revision":2,"status":"active","extractor":"md","heading":"H \"q\" \u{e9}","page":page,"line":3,"text":"body \n text \u{1f600}","freshness":"current","trust":"untrusted_source_data"});
        vec![
            full(r"\\?\C:\docs\a.md", Value::Null),
            full("/tmp/b.md", json!(4)),
            json!({"path":"x","url":"https://old.example/a","page":null,"text":"t"}),
            json!("not an object"),
        ]
    }

    #[test]
    fn lean_counts_the_same_bytes_as_measuring_before_and_after() {
        let hits = sample_hits();
        let before = serde_json::to_string(&hits).unwrap().len() as u64;
        take_lean_bytes();
        let out = lean(hits);
        let after = serde_json::to_string(&out).unwrap().len() as u64;
        assert_eq!(take_lean_bytes(), (before, after));
    }

    #[test]
    fn freshness_memo_skips_rereading_unchanged_files_but_sees_edits() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        fs::write(&file, b"one").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        let set_time = |t| {
            fs::OpenOptions::new()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(t)
                .unwrap()
        };
        set_time(old);
        let path = file.to_string_lossy().to_string();
        let sha = hash(b"one");
        let n = FRESHNESS_READS.load(Relaxed);
        for _ in 0..5 {
            assert_eq!(freshness(&path, &sha, "active"), "current");
        }
        assert_eq!(
            FRESHNESS_READS.load(Relaxed) - n,
            1,
            "read once, not five times"
        );
        // Same length, new time: re-read and detected.
        fs::write(&file, b"two").unwrap();
        set_time(old - Duration::from_secs(5));
        assert_eq!(freshness(&path, &sha, "active"), "stale");
        // A different indexed sha is never answered from the memo.
        assert_eq!(freshness(&path, &hash(b"two"), "active"), "current");
    }
}

#[cfg(test)]
mod apple_sqlite_apfs_tests {
    use super::*;

    #[test]
    fn preferred_page_size_targets_only_new_unencrypted_apple_silicon_dbs() {
        assert_eq!(preferred_page_size_for(0, false, true), Some(16_384));
        assert_eq!(preferred_page_size_for(1, false, true), None);
        assert_eq!(preferred_page_size_for(SCHEMA, false, true), None);
        assert_eq!(preferred_page_size_for(0, true, true), None);
        assert_eq!(preferred_page_size_for(0, false, false), None);
        assert_eq!(preferred_page_size_for(0, true, false), None);
    }

    #[test]
    fn preferred_mmap_size_scales_for_uma_and_preserves_encrypted_zero() {
        // Encrypted SQLCipher connections must always stay at 0.
        assert_eq!(preferred_mmap_size_for(true, false, None), 0);
        assert_eq!(preferred_mmap_size_for(true, true, Some(64 * GIB_BYTES)), 0);
        // Non-Apple-Silicon hosts keep the 64 MiB default.
        assert_eq!(
            preferred_mmap_size_for(false, false, Some(64 * GIB_BYTES)),
            DEFAULT_MMAP_BYTES
        );
        // Apple Silicon low-RAM (< 16 GiB) and unknown-RAM hosts do not regress.
        assert_eq!(
            preferred_mmap_size_for(false, true, None),
            DEFAULT_MMAP_BYTES
        );
        assert_eq!(
            preferred_mmap_size_for(false, true, Some(8 * GIB_BYTES)),
            DEFAULT_MMAP_BYTES
        );
        assert_eq!(
            preferred_mmap_size_for(false, true, Some(16 * GIB_BYTES - 1)),
            DEFAULT_MMAP_BYTES
        );
        // Apple Silicon >= 16 GiB and >= 32 GiB UMA scale up safely.
        assert_eq!(
            preferred_mmap_size_for(false, true, Some(16 * GIB_BYTES)),
            APPLE_UMA_16G_MMAP_BYTES
        );
        assert_eq!(
            preferred_mmap_size_for(false, true, Some(32 * GIB_BYTES - 1)),
            APPLE_UMA_16G_MMAP_BYTES
        );
        assert_eq!(
            preferred_mmap_size_for(false, true, Some(32 * GIB_BYTES)),
            APPLE_UMA_32G_MMAP_BYTES
        );
    }

    #[test]
    fn store_open_initializes_new_db_and_preserves_existing_page_size() {
        let dir = tempfile::tempdir().unwrap();
        let fresh_path = dir.path().join("fresh.db");
        let fresh = open(&fresh_path, true).unwrap();
        let fresh_page_size: i64 = fresh
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap();
        let expected_page_size = preferred_page_size(0, false).unwrap_or(4096);
        assert_eq!(fresh_page_size, expected_page_size);
        drop(fresh);

        // Pre-existing 4 KB database with user_version > 0 must never be vacuumed or resized.
        let existing_path = dir.path().join("existing.db");
        {
            let seed = Connection::open(&existing_path).unwrap();
            seed.pragma_update(None, "page_size", 4096_i64).unwrap();
            seed.execute_batch(
                "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                 CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');",
            )
            .unwrap();
            seed.pragma_update(None, "user_version", 1_i64).unwrap();
        }
        let reopened = open(&existing_path, true).unwrap();
        let existing_page_size: i64 = reopened
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap();
        assert_eq!(existing_page_size, 4096);
    }

    #[test]
    fn clone_or_copy_file_preserves_exact_bytes_and_backup_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source.bin");
        let dst = dir.path().join("copy.bin");
        let payload: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
        fs::write(&src, &payload).unwrap();

        clone_or_copy_file(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), payload);

        let db_path = dir.path().join("store.db");
        let c = open(&db_path, true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();
        let backup_path = dir.path().join("store.bak.db");
        let info = backup(&c, &backup_path).unwrap();
        assert_eq!(info["backup"], serde_json::json!(backup_path));
        assert!(info["sha256"].as_str().is_some_and(|s| s.len() == 64));

        let restored = open(&backup_path, false).unwrap();
        let count: i64 = restored
            .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn v6_migration_converts_fts5_to_external_content_with_triggers_and_rebuild_parity() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v5.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                 CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
                 CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN ('proposal','validated','superseded')),revision INTEGER NOT NULL,validation TEXT);
                 CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
                 CREATE VIRTUAL TABLE records_fts USING fts5(body,tokenize='unicode61 remove_diacritics 2');
                 CREATE INDEX source_hash ON sources(sha256,status);
                 CREATE INDEX source_status ON sources(status);
                 CREATE INDEX chunk_source ON chunks(source_id);",
            )
            .unwrap();
            conn.execute_batch(crate::semantic::MIGRATION).unwrap();
            conn.execute_batch(MEMORY_MIGRATION).unwrap();
            conn.execute_batch(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','a.md','h1',1,'indexed','md');
                 INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'','deleted.md','h2',1,'deleted','md');
                 INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(3,'','pending.md','h3',1,'pending','md');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'H1',NULL,1,'legacy chunk alpha');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(2,2,'H2',NULL,1,'legacy deleted hiddenword');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(3,3,'H3',NULL,1,'legacy pending queuedword');
                 INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy chunk alpha','H1');
                 INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1',json_object('root_cause','legacy record gamma'),'sha1','validated',1);
                 INSERT INTO records_fts(rowid,body) VALUES(1,'legacy record gamma');
                 PRAGMA user_version=5;",
            )
            .unwrap();
        }

        let conn = open(&db_path, true).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA);

        let search_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='search_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            search_sql.contains("content='search_fts_content'"),
            "{search_sql}"
        );
        let records_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='records_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(records_sql.contains("content='records'"), "{records_sql}");

        // Pre-existing rows rebuilt into external-content FTS5 (only indexed sources) and pass integrity-check.
        conn.execute_batch(
            "INSERT INTO search_fts(search_fts, rank) VALUES('integrity-check', 1);
             INSERT INTO records_fts(records_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();
        assert_eq!(
            fts5_chunks(&conn, "alpha", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        assert!(
            fts5_chunks(&conn, "hiddenword", 5, None, None, true)
                .unwrap()
                .is_empty()
        );
        assert!(
            fts5_chunks(&conn, "queuedword", 5, None, None, true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::records::lexical_hits(&conn, "gamma", 5, &Default::default())
                .unwrap()
                .len(),
            1
        );

        // Title-prefixed heading search preserves `chunks.heading` while indexing `title`.
        add_chunk(
            &conn,
            1,
            "Section",
            None,
            2,
            "fresh chunk beta",
            "UniquePageTitle",
        )
        .unwrap();
        let stored_heading: String = conn
            .query_row("SELECT heading FROM chunks WHERE id=4", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored_heading, "Section");
        assert_eq!(
            fts5_chunks(&conn, "\"UniquePageTitle\"", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        conn.execute(
            "UPDATE chunks SET text='updated chunk omega', heading='RescopedHeading' WHERE id=1",
            [],
        )
        .unwrap();
        assert!(
            fts5_chunks(&conn, "alpha", 5, None, None, true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fts5_chunks(&conn, "omega", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            fts5_chunks(&conn, "RescopedHeading", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );

        // Status transitions: retire, restore, and revive + chunk replacement keep FTS5 clean.
        conn.execute("UPDATE sources SET status='deleted' WHERE id=1", [])
            .unwrap();
        assert!(
            fts5_chunks(&conn, "omega", 5, None, None, true)
                .unwrap()
                .is_empty()
        );
        assert!(
            fts5_chunks(&conn, "\"UniquePageTitle\"", 5, None, None, true)
                .unwrap()
                .is_empty()
        );
        conn.execute("UPDATE sources SET status='indexed' WHERE id=1", [])
            .unwrap();
        assert_eq!(
            fts5_chunks(&conn, "omega", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            fts5_chunks(&conn, "\"UniquePageTitle\"", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        conn.execute("UPDATE sources SET status='deleted' WHERE id=1", [])
            .unwrap();
        conn.execute("UPDATE sources SET status='indexed' WHERE id=1", [])
            .unwrap();
        conn.execute("DELETE FROM chunks WHERE source_id=1 AND id=4", [])
            .unwrap();
        add_chunk(
            &conn,
            1,
            "Revived",
            None,
            3,
            "revived chunk zeta",
            "ReviveTitle",
        )
        .unwrap();
        assert_eq!(
            fts5_chunks(&conn, "zeta", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        conn.execute("DELETE FROM chunks WHERE id=1", []).unwrap();
        assert!(
            fts5_chunks(&conn, "omega", 5, None, None, true)
                .unwrap()
                .is_empty()
        );

        conn.execute(
            "UPDATE records SET payload=json_object('root_cause','updated record delta') WHERE id=1",
            [],
        )
        .unwrap();
        assert!(
            crate::records::lexical_hits(&conn, "gamma", 5, &Default::default())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            crate::records::lexical_hits(&conn, "delta", 5, &Default::default())
                .unwrap()
                .len(),
            1
        );
        conn.execute("DELETE FROM records WHERE id=1", []).unwrap();
        assert!(
            crate::records::lexical_hits(&conn, "delta", 5, &Default::default())
                .unwrap()
                .is_empty()
        );

        conn.execute_batch(
            "INSERT INTO search_fts(search_fts, rank) VALUES('integrity-check', 1);
             INSERT INTO records_fts(records_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();
    }

    #[test]
    fn v5_schema_opens_read_only_for_search_stats_and_probe_without_migrating() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v5_read.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                 CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
                 CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN ('proposal','validated','superseded')),revision INTEGER NOT NULL,validation TEXT);
                 CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
                 CREATE VIRTUAL TABLE records_fts USING fts5(body,tokenize='unicode61 remove_diacritics 2');
                 CREATE INDEX source_hash ON sources(sha256,status);
                 CREATE INDEX source_status ON sources(status);
                 CREATE INDEX chunk_source ON chunks(source_id);",
            )
            .unwrap();
            conn.execute_batch(crate::semantic::MIGRATION).unwrap();
            conn.execute_batch(MEMORY_MIGRATION).unwrap();
            conn.execute_batch(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','a.md','h1',1,'indexed','md');
                 INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'','memory:1','h2',1,'indexed','memory');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'H1',NULL,1,'legacy chunk alpha');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(2,2,'H2',NULL,1,'legacy memory note');
                 INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(2,'fact','global','2026-12-17');
                 INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy chunk alpha','H1');
                 INSERT INTO search_fts(rowid,text,heading) VALUES(2,'legacy memory note','H2');
                 INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1',json_object('root_cause','legacy record gamma'),'sha1','validated',1);
                 INSERT INTO records_fts(rowid,body) VALUES(1,'legacy record gamma');
                 PRAGMA user_version=5;",
            )
            .unwrap();
        }
        let before = std::fs::read(&db_path).unwrap();

        let ro = open(&db_path, false).unwrap();
        assert!(ro.is_readonly(rusqlite::MAIN_DB).unwrap());
        let ro_version: i64 = ro
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(ro_version, 5);
        assert_eq!(
            fts5_chunks(&ro, "alpha", 5, None, None, true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            crate::records::lexical_hits(&ro, "gamma", 5, &Default::default())
                .unwrap()
                .len(),
            1
        );
        let st = stats(&ro).unwrap();
        assert_eq!(st["schema"], 5);
        drop(ro);
        assert_eq!(std::fs::read(&db_path).unwrap(), before);

        let probe = open_probe(&db_path, Duration::from_millis(200)).unwrap();
        assert!(probe.is_readonly(rusqlite::MAIN_DB).unwrap());
        let probe_version: i64 = probe
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(probe_version, 5);
        drop(probe);
        assert_eq!(std::fs::read(&db_path).unwrap(), before);

        let v4_path = dir.path().join("v4_read.db");
        std::fs::copy(&db_path, &v4_path).unwrap();
        {
            let c = Connection::open(&v4_path).unwrap();
            c.execute_batch("DROP TABLE memories; PRAGMA user_version=4;")
                .unwrap();
        }
        let v4_err = open(&v4_path, false).unwrap_err().to_string();
        assert!(v4_err.contains("schema migration required"), "{v4_err}");
        assert!(open_probe(&v4_path, Duration::from_millis(200)).is_err());

        let future_path = dir.path().join("future_read.db");
        std::fs::copy(&db_path, &future_path).unwrap();
        {
            let c = Connection::open(&future_path).unwrap();
            c.pragma_update(None, "user_version", 999).unwrap();
        }
        let future_err = open(&future_path, false).unwrap_err().to_string();
        assert!(
            future_err.contains("unsupported future schema"),
            "{future_err}"
        );
        assert!(open_probe(&future_path, Duration::from_millis(200)).is_err());

        let rw = open(&db_path, true).unwrap();
        let rw_version: i64 = rw
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(rw_version, SCHEMA);
        let st_rw = stats(&rw).unwrap();
        assert_eq!(st_rw["schema"], SCHEMA);
    }

    #[test]
    fn chunks_au_source_id_transition_updates_fts_and_passes_integrity_check() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("chunks_au_source_id.db");
        let conn = open(&db_path, true).unwrap();
        conn.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','a.md','h1',1,'indexed','md'),(2,'r','b.md','h2',1,'deleted','md')",
            [],
        )
        .unwrap();
        add_chunk(&conn, 1, "H", None, 1, "alpha transition token", "Title").unwrap();
        assert_eq!(
            fts5_chunks(&conn, "alpha", 5, None, None, false)
                .unwrap()
                .len(),
            1
        );

        // Move chunk from indexed source 1 to deleted source 2.
        conn.execute("UPDATE chunks SET source_id=2 WHERE id=1", [])
            .unwrap();
        assert!(
            fts5_chunks(&conn, "alpha", 5, None, None, false)
                .unwrap()
                .is_empty(),
            "ghost rowid must be removed from search_fts when source_id moves to deleted source"
        );
        conn.execute_batch(
            "INSERT INTO search_fts(search_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();

        // Move chunk back from deleted source 2 to indexed source 1.
        conn.execute("UPDATE chunks SET source_id=1 WHERE id=1", [])
            .unwrap();
        assert_eq!(
            fts5_chunks(&conn, "alpha", 5, None, None, false)
                .unwrap()
                .len(),
            1,
            "chunk moved back to indexed source must be inserted into search_fts"
        );
        conn.execute_batch(
            "INSERT INTO search_fts(search_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();
    }

    #[test]
    fn v2_to_v6_migration_drops_old_records_triggers_before_recreating_fts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v2_to_v6.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                 CREATE VIRTUAL TABLE search_fts USING fts5(text,heading);
                 CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN ('proposal','validated','superseded')),revision INTEGER NOT NULL,validation TEXT);
                 CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
                 CREATE VIRTUAL TABLE records_fts USING fts5(payload);
                 CREATE TRIGGER records_ai AFTER INSERT ON records BEGIN INSERT INTO records_fts(rowid,payload) VALUES(new.id,new.payload); END;
                 CREATE TRIGGER records_ad AFTER DELETE ON records BEGIN DELETE FROM records_fts WHERE rowid=old.id; END;
                 CREATE TRIGGER records_au AFTER UPDATE OF payload ON records BEGIN DELETE FROM records_fts WHERE rowid=old.id; INSERT INTO records_fts(rowid,payload) VALUES(new.id,new.payload); END;
                 INSERT INTO records(fingerprint,payload,payload_sha256,status,revision) VALUES('fp1','{\"root_cause\":\"oldtrigger\"}','h1','proposal',1);
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        }
        let conn = open(&db_path, true).unwrap();
        // Old v2 records_ad/au used `DELETE FROM records_fts` which fails on external-content FTS5!
        conn.execute(
            "UPDATE records SET payload='{\"root_cause\":\"newtrigger\"}' WHERE id=1",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM records WHERE id=1", []).unwrap();
        conn.execute_batch(
            "INSERT INTO records_fts(records_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();
    }

    #[test]
    fn search_with_record_filters_includes_trust_field() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
             CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL,title TEXT NOT NULL DEFAULT '');",
        )
        .unwrap();
        conn.execute_batch(SEARCH_FTS_SQL).unwrap();
        conn.execute_batch(crate::records::MIGRATION).unwrap();
        conn.execute_batch(crate::semantic::MIGRATION).unwrap();
        conn.execute_batch(MEMORY_MIGRATION).unwrap();
        let filters = crate::records::Filters {
            status: Some("proposal".into()),
            ..Default::default()
        };
        let out = search(&conn, "anything", 5, &filters).unwrap();
        assert_eq!(out["trust"], json!(TRUST));
    }

    #[test]
    fn v5_to_v6_corpus_and_memory_upgrade_query_and_trigger_matrix() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("corpus_v5_matrix.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                 CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL);
                 CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
                 CREATE TABLE records(id INTEGER PRIMARY KEY AUTOINCREMENT,fingerprint TEXT NOT NULL UNIQUE,payload TEXT NOT NULL,payload_sha256 TEXT NOT NULL,status TEXT NOT NULL CHECK(status IN ('proposal','validated','superseded')),revision INTEGER NOT NULL,validation TEXT);
                 CREATE TABLE record_history(record_id INTEGER NOT NULL,revision INTEGER NOT NULL,snapshot TEXT NOT NULL,PRIMARY KEY(record_id,revision));
                 CREATE VIRTUAL TABLE records_fts USING fts5(body,tokenize='unicode61 remove_diacritics 2');
                 CREATE TABLE memories(source_id INTEGER PRIMARY KEY REFERENCES sources(id),kind TEXT NOT NULL,scope TEXT NOT NULL,observed_at TEXT NOT NULL);
                 INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','legacy.md','h1',1,'indexed','md');
                 INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(1,1,'Legacy',NULL,1,'legacy corpus alpha');
                 INSERT INTO search_fts(rowid,text,heading) VALUES(1,'legacy corpus alpha','Legacy');
                 INSERT INTO records(id,fingerprint,payload,payload_sha256,status,revision) VALUES(1,'fp1',json_object('root_cause','legacy record gamma'),'sha1','validated',1);
                 INSERT INTO records_fts(rowid,body) VALUES(1,'legacy record gamma');
                 PRAGMA user_version = 5;",
            )
            .unwrap();
        }
        let conn = open(&db_path, true).unwrap();
        let uv: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(uv, SCHEMA);

        // Pre-existing chunk and record remain queryable after upgrade.
        let chunk_hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'alpha'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(chunk_hits, 1);
        let rec_hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM records_fts WHERE records_fts MATCH 'gamma'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rec_hits, 1);

        // Insert triggers populate FTS5 for new rows.
        conn.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(2,'','new.md','h2',1,'indexed','md')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chunks(id,source_id,heading,page,line,text) VALUES(2,2,'New',NULL,1,'fresh corpus omega')",
            [],
        )
        .unwrap();
        let new_hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'omega'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new_hits, 1);

        // Update & supersede trigger on records updates records_fts.
        conn.execute(
            "UPDATE records SET payload=json_object('root_cause','replaced record sigma'), status='superseded', revision=2 WHERE id=1",
            [],
        )
        .unwrap();
        let old_rec: i64 = conn
            .query_row(
                "SELECT count(*) FROM records_fts WHERE records_fts MATCH 'gamma'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let new_rec: i64 = conn
            .query_row(
                "SELECT count(*) FROM records_fts WHERE records_fts MATCH 'sigma'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_rec, 0);
        assert_eq!(new_rec, 1);

        // Delete triggers remove from both FTS5 tables and keep integrity-check green.
        conn.execute("DELETE FROM chunks WHERE id=2", []).unwrap();
        let deleted_chunk: i64 = conn
            .query_row(
                "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'omega'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(deleted_chunk, 0);
        conn.execute("DELETE FROM records WHERE id=1", []).unwrap();
        let deleted_rec: i64 = conn
            .query_row(
                "SELECT count(*) FROM records_fts WHERE records_fts MATCH 'sigma'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(deleted_rec, 0);
        conn.execute_batch(
            "INSERT INTO search_fts(search_fts) VALUES('integrity-check');
             INSERT INTO records_fts(records_fts, rank) VALUES('integrity-check', 1);",
        )
        .unwrap();
    }

    #[test]
    fn lexical_chunks_whitespace_query_and_large_limit_succeed() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
             CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL,title TEXT NOT NULL DEFAULT '');",
        )
        .unwrap();
        conn.execute_batch(SEARCH_FTS_SQL).unwrap();
        assert!(lexical_chunks(&conn, "   ", 5).unwrap().is_empty());
        assert!(
            lexical_chunks(&conn, "alpha", usize::MAX)
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn keyed_connection_waits_for_busy_timeout_under_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("enc_busy.db");
        let key = [0x42u8; 32];
        {
            let _c = open_encrypted(&db_path, true, &key).unwrap();
        }
        let writer = open_encrypted_existing(&db_path, true, &key).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let db_path_clone = db_path.clone();
        let handle =
            std::thread::spawn(move || open_encrypted_existing(&db_path_clone, false, &key));
        std::thread::sleep(Duration::from_millis(120));
        writer.execute_batch("COMMIT;").unwrap();
        let reader = handle.join().unwrap();
        assert!(
            reader.is_ok(),
            "keyed_connection must wait for busy_timeout instead of failing immediately: {reader:?}"
        );
    }

    fn explain_plan(c: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Vec<String> {
        let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map(rusqlite::params_from_iter(params.iter().copied()), |r| {
            r.get::<_, String>(3)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    #[test]
    fn fetch_hits_and_paths_drive_from_json_each_without_source_status_outer_loop() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("plan_hits.db"), true).unwrap();
        for i in 1..=50i64 {
            c.execute(
                "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'r',?2,?3,1,'indexed','txt')",
                params![i, format!("doc_{i}.md"), format!("sha_{i}")],
            )
            .unwrap();
            super::add_chunk(&c, i, "h", None, 1, "body", "").unwrap();
        }
        let ids_json = "[1,2,3]".to_string();
        for sql in [
            fetch_hits_by_ids_sql(false),
            fetch_hits_by_ids_sql(true),
            fetch_candidate_paths_by_ids_sql(false),
            fetch_candidate_paths_by_ids_sql(true),
        ] {
            let plan = explain_plan(&c, &sql, &[&ids_json]);
            assert!(
                !plan.iter().any(|step| step.contains("source_status")),
                "query plan must drive from json_each instead of source_status outer loop: {plan:?}"
            );
        }
    }

    #[test]
    fn personal_chunk_ids_uses_memory_scope_norm_covering_index() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("plan_mem.db"), true).unwrap();
        c.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'r','memory:1','sha',1,'indexed','mem')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO memories(source_id,kind,scope,observed_at) VALUES(1,'fact','personal','2026-01-01')",
            [],
        )
        .unwrap();
        let plan = explain_plan(&c, PERSONAL_CHUNK_IDS_SQL, &[]);
        assert!(
            plan.iter().any(|step| step.contains("memory_scope_norm")),
            "personal_chunk_ids must use memory_scope_norm covering index: {plan:?}"
        );
    }
}
