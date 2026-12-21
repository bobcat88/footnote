//! Platform-specific SQLite sizing defaults and APFS copy/backup helpers (#608).
#[cfg(target_os = "macos")]
use super::is_encrypted_conn;
use anyhow::Result;
use footnote_core::no_links;
#[cfg(target_os = "macos")]
use rusqlite::Connection;
use std::{fs, path::Path};

/// Default SQLite `mmap_size` (64 MiB) for unencrypted stores and caches.
pub const DEFAULT_MMAP_BYTES: i64 = 64 * 1024 * 1024;
/// Scaled `mmap_size` (128 MiB) for Apple Silicon UMA hosts with >= 16 GiB RAM (#608).
pub const APPLE_UMA_16G_MMAP_BYTES: i64 = 128 * 1024 * 1024;
/// Scaled `mmap_size` (256 MiB) for Apple Silicon UMA hosts with >= 32 GiB RAM (#608).
pub const APPLE_UMA_32G_MMAP_BYTES: i64 = 256 * 1024 * 1024;
pub(super) const GIB_BYTES: u64 = 1024 * 1024 * 1024;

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

#[cfg(target_os = "macos")]
pub(super) fn try_apfs_backup(c: &Connection, output: &Path) -> bool {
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
