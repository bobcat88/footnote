//! Experimental SQLCipher-encrypted store opening and snapshot helpers.
use super::{BUSY, MIN_READ_SCHEMA, SCHEMA, finish_open};
use anyhow::{Result, bail};
use footnote_core::no_links;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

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

#[cfg(feature = "encryption")]
fn keyed_connection(path: &Path, flags: OpenFlags, key: &[u8; 32]) -> Result<Connection> {
    keyed_connection_with_timeout(path, flags, key, BUSY)
}

#[cfg(feature = "encryption")]
pub(super) fn keyed_connection_with_timeout(
    path: &Path,
    flags: OpenFlags,
    key: &[u8; 32],
    timeout: std::time::Duration,
) -> Result<Connection> {
    no_links(path)?;
    let c = Connection::open_with_flags(path, flags)?;
    c.busy_timeout(timeout)?;
    let cipher: String = c.pragma_query_value(None, "cipher_version", |r| r.get(0))?;
    if cipher.is_empty() {
        bail!("SQLCipher is unavailable");
    }
    enable_cipher_memory_security(&c)?;
    protect_temporary_storage(&c)?;
    let raw_key = sqlcipher_raw_key(key);
    c.key(Some(rusqlite::MAIN_DB), raw_key.as_bytes(), false)?;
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
fn enable_cipher_memory_security(c: &Connection) -> Result<()> {
    c.pragma_update(None, "cipher_memory_security", "ON")?;
    let mem_security: String =
        c.pragma_query_value(None, "cipher_memory_security", |r| r.get(0))?;
    if mem_security != "1" {
        bail!("SQLCipher memory security is not active");
    }
    Ok(())
}

#[cfg(feature = "encryption")]
fn protect_temporary_storage(c: &Connection) -> Result<()> {
    let mut saw_compile_options = false;
    let mut forced_disk = false;
    c.pragma_query(None, "compile_options", |r| {
        let opt: String = r.get(0)?;
        saw_compile_options = true;
        if opt.eq_ignore_ascii_case("TEMP_STORE=0") {
            forced_disk = true;
        }
        Ok(())
    })?;
    if !saw_compile_options {
        bail!("cannot verify SQLite temporary-storage configuration");
    }
    if forced_disk {
        bail!("SQLite is configured to force temporary files to disk");
    }
    c.pragma_update(None, "temp_store", "MEMORY")?;
    let temp_store: i64 = c.pragma_query_value(None, "temp_store", |r| r.get(0))?;
    if temp_store != 2 {
        bail!("SQLite temporary storage is not set to MEMORY (temp_store={temp_store})");
    }
    Ok(())
}

#[cfg(feature = "encryption")]
pub(super) fn sqlcipher_raw_key(key: &[u8; 32]) -> zeroize::Zeroizing<String> {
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

#[cfg(feature = "encryption")]
fn file_uri(path: &Path, label: &str) -> Result<url::Url> {
    let abs = std::path::absolute(path)?;
    url::Url::from_file_path(&abs)
        .map_err(|_| anyhow::anyhow!("cannot represent {label} path as a file URI"))
}

/// Make an encrypted, verified snapshot at a new path. Also used to restore a backup to a new path.
/// This experimental primitive does not register keys or protect derived indexes.
#[cfg(feature = "encryption")]
pub fn copy_encrypted(source: &Path, output: &Path, key: &[u8; 32]) -> Result<()> {
    no_links(output)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp = tempfile::Builder::new()
        .prefix(".footnote-encrypted-")
        .tempfile_in(parent)?;
    let temp_uri = file_uri(temp.path(), "backup")?;
    no_links(source)?;
    let mut source_uri = file_uri(source, "source")?;
    source_uri.query_pairs_mut().append_pair("mode", "ro");
    // A writable in-memory main permits a read-only source and a writable encrypted destination.
    let c = Connection::open_in_memory_with_flags(
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_URI,
    )?;
    protect_temporary_storage(&c)?;
    c.busy_timeout(BUSY)?;
    enable_cipher_memory_security(&c)?;
    let raw_key = sqlcipher_raw_key(key);
    // Key main via sqlite3_key_v2 so ATTACH inherits the key without binding it as a SQL parameter.
    c.key(Some(rusqlite::MAIN_DB), raw_key.as_bytes(), false)?;
    c.execute(
        "ATTACH DATABASE ?1 AS footnote_source",
        [source_uri.as_str()],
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
    c.execute("ATTACH DATABASE ?1 AS footnote_backup", [temp_uri.as_str()])?;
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

#[cfg(test)]
mod tests {
    use super::{open_encrypted, open_encrypted_existing};
    use anyhow::Result;
    use rusqlite::Connection;

    fn assert_keyed_security_pragmas(c: &Connection) -> Result<()> {
        let mem_security: String =
            c.pragma_query_value(None, "cipher_memory_security", |r| r.get(0))?;
        assert_eq!(mem_security, "1");
        let temp_store: i64 = c.pragma_query_value(None, "temp_store", |r| r.get(0))?;
        assert_eq!(temp_store, 2);
        Ok(())
    }

    #[test]
    fn open_encrypted_enables_memory_security_and_memory_temp_store() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("store.db");
        let key = [0x5au8; 32];

        let rw = open_encrypted(&path, true, &key)?;
        assert_keyed_security_pragmas(&rw)?;
        drop(rw);

        let ro = open_encrypted(&path, false, &key)?;
        assert_keyed_security_pragmas(&ro)?;
        Ok(())
    }

    #[test]
    fn open_encrypted_existing_enables_memory_security_and_memory_temp_store() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("store.db");
        let key = [0x3cu8; 32];

        let init = open_encrypted(&path, true, &key)?;
        drop(init);

        let rw = open_encrypted_existing(&path, true, &key)?;
        assert_keyed_security_pragmas(&rw)?;
        drop(rw);

        let ro = open_encrypted_existing(&path, false, &key)?;
        assert_keyed_security_pragmas(&ro)?;
        Ok(())
    }

    #[test]
    fn copy_encrypted_uses_file_uri_for_backup_destination() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let sub = dir.path().join("backup #1 %20");
        std::fs::create_dir(&sub)?;
        let src = sub.join("src.db");
        let dst = sub.join("dst.db");
        let key = [0x42u8; 32];

        let init = open_encrypted(&src, true, &key)?;
        init.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h1',1,'indexed','md')",
            [],
        )?;
        drop(init);

        super::copy_encrypted(&src, &dst, &key)?;
        let copied = open_encrypted_existing(&dst, false, &key)?;
        let count: i64 = copied.query_row("SELECT count(*) FROM sources", [], |r| r.get(0))?;
        assert_eq!(count, 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn file_uri_escapes_leading_file_colon_dir() -> Result<()> {
        let uri = super::file_uri(std::path::Path::new("file:weird/backup.db"), "backup")?;
        assert_eq!(uri.scheme(), "file");
        assert!(uri.as_str().contains("file:weird/backup.db"));
        Ok(())
    }
}
