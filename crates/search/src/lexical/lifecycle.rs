use anyhow::{Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{
    evict_all_cached, evict_cached, filesystem,
    lock::{acquire_dir_lock, lock_path_of, try_acquire_dir_lock},
};

/// `<db><suffix>`, the database name kept as it is: a lossy copy of a name that is not Unicode names other files.
fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut path = db.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

/// Remove the index an interrupted build left beside `part_db` (a `<db>.part` that no longer exists, #421, #425), under
/// its lock: an index another process holds (a crawl building or moving it) is kept, and so is one whose `<db>.part` is
/// back once the lock is held. The lock file goes only while this process holds it. Returns whether anything was removed.
pub fn remove_orphan(part_db: &Path) -> Result<bool> {
    let dir = sidecar(part_db, ".tantivy");
    let lock_path = lock_path_of(&dir);
    footnote_core::no_links(&dir)?;
    footnote_core::no_links(&lock_path)?;
    if fs::symlink_metadata(&dir).is_err() && fs::symlink_metadata(&lock_path).is_err() {
        return Ok(false);
    }
    let Some(lock) = try_acquire_dir_lock(&dir)? else {
        return Ok(false);
    };
    if fs::symlink_metadata(part_db).is_ok() {
        return Ok(false);
    }
    evict_cached(&dir, &None);
    if fs::symlink_metadata(&dir).is_ok() {
        filesystem::remove_index(&dir)
            .with_context(|| format!("remove the orphan lexical index {}", dir.display()))?;
    }
    let _ = fs::remove_file(&lock_path);
    drop(lock);
    Ok(true)
}

/// Put the database `from` (built as `<db>.part`, #422) at `to` together with its derived index, under both indexes' locks.
/// The index `to` had (an earlier version's) is removed first, but a swap never fails for want of that: another process (a
/// daemon with the corpus open) can hold it on Windows. The database `from` carries its own identity (`assign_identity`
/// runs before any index is built beside it), so a leftover index of the earlier database reads as stale and is rebuilt,
/// never served (#286). A new index that cannot take the leftover's place is dropped, or left for `sweep_orphans`; either
/// only means the next search builds one.
pub fn swap_in(from: &Path, to: &Path) -> Result<()> {
    swap_in_with(from, to, filesystem::remove_index)
}

/// Normalize `.` and `..` without touching the filesystem (fallback when a parent does not exist yet).
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(windows)]
fn fold_case(s: &std::ffi::OsStr) -> std::ffi::OsString {
    match s.to_str() {
        Some(text) => text.to_lowercase().into(),
        None => s.to_os_string(),
    }
}

pub(super) fn normalized_index_key(path: &Path) -> Result<(PathBuf, std::ffi::OsString)> {
    let abs = std::path::absolute(path)?;
    let name = abs.file_name().map(ToOwned::to_owned).unwrap_or_default();
    let parent = match abs.parent() {
        Some(p) => match fs::canonicalize(p) {
            Ok(canon) => canon,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => lexical_normalize(p),
            Err(e) => return Err(e.into()),
        },
        None => PathBuf::new(),
    };
    #[cfg(windows)]
    let (parent, name) = (
        PathBuf::from(fold_case(parent.as_os_str())),
        fold_case(&name),
    );
    Ok((parent, name))
}

#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(windows)]
type FileId = (u32, u32, u32);

/// Underlying filesystem identity of an existing file or directory without following symlinks.
fn file_id(path: &Path) -> Option<FileId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(path).ok()?;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const FILE_SHARE_ALL: u32 = 1 | 2 | 4;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        #[repr(C)]
        struct FileInfo {
            attributes: u32,
            creation_time: [u32; 2],
            access_time: [u32; 2],
            write_time: [u32; 2],
            volume: u32,
            size_high: u32,
            size_low: u32,
            links: u32,
            index_high: u32,
            index_low: u32,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetFileInformationByHandle(
                handle: *mut std::ffi::c_void,
                info: *mut FileInfo,
            ) -> i32;
        }
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let mut info = std::mem::MaybeUninit::<FileInfo>::uninit();
        // SAFETY: `file` is a live handle and `info` points to writable `FileInfo` storage.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
        if ok == 0 {
            return None;
        }
        // SAFETY: a non-zero return initializes every field of `FileInfo`.
        let info = unsafe { info.assume_init() };
        Some((info.volume, info.index_high, info.index_low))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

pub(super) fn same_existing_file(a: &Path, b: &Path) -> bool {
    matches!((file_id(a), file_id(b)), (Some(x), Some(y)) if x == y)
}

fn ensure_wal_empty(db: &Path, role: &str) -> Result<()> {
    let wal = sidecar(db, "-wal");
    footnote_core::no_links(&wal)?;
    match fs::symlink_metadata(&wal) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => Ok(()),
        Ok(meta) => anyhow::bail!(
            "refusing to swap {}: {role} WAL is not empty ({} bytes)",
            db.display(),
            meta.len()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("inspect {}", wal.display())),
    }
}

fn remove_sidecar_best_effort(path: &Path) {
    if footnote_core::no_links(path).is_ok() {
        let _ = fs::remove_file(path);
    }
}

pub(super) fn swap_in_with(
    from: &Path,
    to: &Path,
    remove: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<()> {
    let (src, dst) = (sidecar(from, ".tantivy"), sidecar(to, ".tantivy"));
    footnote_core::no_links(&src)?;
    footnote_core::no_links(&dst)?;
    let src_key = normalized_index_key(&src)?;
    let dst_key = normalized_index_key(&dst)?;
    anyhow::ensure!(
        src_key != dst_key
            && !same_existing_file(&src, &dst)
            && !same_existing_file(&lock_path_of(&src), &lock_path_of(&dst)),
        "cannot swap lexical index onto itself: {}",
        dst.display()
    );
    let (first, second, first_is_src) = if src_key < dst_key {
        (&src, &dst, true)
    } else {
        (&dst, &src, false)
    };
    let first_lock = acquire_dir_lock(first, i64::MAX, None)?;
    // Re-check after the first lock file exists so differently cased names on case-insensitive
    // filesystems cannot pass the pre-check (both missing) and then self-deadlock on the second lock.
    anyhow::ensure!(
        !same_existing_file(&lock_path_of(&src), &lock_path_of(&dst)),
        "cannot swap lexical index onto itself: {}",
        dst.display()
    );
    let second_lock = acquire_dir_lock(second, i64::MAX, None)?;
    let (src_lock, _dst_lock) = if first_is_src {
        (first_lock, second_lock)
    } else {
        (second_lock, first_lock)
    };
    for dir in [&src, &dst] {
        evict_all_cached(dir);
    }
    // Verify both source and destination WALs are absent or empty before mutating anything so
    // uncheckpointed WAL frames can never be dropped on a failed rename or replayed onto the new DB.
    ensure_wal_empty(from, "source")?;
    ensure_wal_empty(to, "destination")?;
    // If the database rename fails after partial cleanup, the old index must also read as stale.
    if fs::symlink_metadata(&dst).is_ok() && filesystem::mark_stale(&dst).is_ok() {
        let _ = remove(&dst);
    }
    footnote_core::state::rename_retrying(from, to, std::time::Duration::from_millis(250))
        .with_context(|| format!("move {} to {}", from.display(), to.display()))?;
    // The new database is committed at `to`; post-rename cleanup is strictly best-effort so a
    // cleanup error can never trigger caller rollback against the newly-committed database.
    for db in [to, from] {
        for suffix in ["-wal", "-shm"] {
            remove_sidecar_best_effort(&sidecar(db, suffix));
        }
    }
    if fs::symlink_metadata(&dst).is_err() {
        if src.is_dir() {
            // lint-ignore: let-underscore-write - best-effort derived index sidecar restore; rebuilt on next open if missing
            let _ = footnote_core::state::rename_retrying(
                &src,
                &dst,
                std::time::Duration::from_millis(250),
            );
        }
    } else if src.is_dir() {
        let _ = remove(&src);
    }
    let _ = fs::remove_file(lock_path_of(&src));
    drop(src_lock);
    Ok(())
}

/// Bytes under `dir`, links not followed.
fn dir_bytes(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .fold(0, |n, e| match e.file_type() {
            Ok(t) if t.is_dir() => n + dir_bytes(&e.path()),
            Ok(_) => n + e.metadata().map_or(0, |m| m.len()),
            Err(_) => n,
        })
}

/// Remove the `<db>.part.tantivy` folders directly inside `dir` whose `<db>.part` is gone and that nothing wrote to for
/// `min_age`: what an interrupted build left (#285, #286). A folder whose build still runs keeps its `.part` file, or its
/// lock (`remove_orphan`), and stays. With `dry_run` nothing is removed. Returns how many folders went (or would) and the
/// bytes they held.
pub fn sweep_orphans(dir: &Path, min_age: std::time::Duration, dry_run: bool) -> (usize, u64) {
    let (mut count, mut bytes) = (0, 0);
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        // `<db>.part.tantivy`: each extension comes off without converting the name.
        let part_db = path.with_extension("");
        if path.extension().is_none_or(|e| e != "tantivy")
            || part_db.extension().is_none_or(|e| e != "part")
        {
            continue;
        }
        let old_enough = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= min_age);
        if !entry.file_type().is_ok_and(|t| t.is_dir())
            || !old_enough
            || fs::symlink_metadata(&part_db).is_ok()
        {
            continue;
        }
        let size = dir_bytes(&path);
        if dry_run || remove_orphan(&part_db).unwrap_or(false) {
            count += 1;
            bytes += size;
        }
    }
    (count, bytes)
}

/// Drop any cached reader and mark/remove the derived `.tantivy` directory for `db_path` so the next
/// search rebuilds it from SQLite (used when existing chunk headings are updated in place).
pub fn invalidate(db_path: &Path) -> Result<()> {
    invalidate_with(db_path, filesystem::remove_index)
}

pub(super) fn invalidate_with(
    db_path: &Path,
    remove: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<()> {
    let dir = sidecar(db_path, ".tantivy");
    let lock_path = lock_path_of(&dir);
    footnote_core::no_links(&dir)?;
    footnote_core::no_links(&lock_path)?;
    evict_all_cached(&dir);
    if fs::symlink_metadata(&dir).is_err() {
        return Ok(());
    }
    let _lock = acquire_dir_lock(&dir, i64::MAX, None)?;
    evict_all_cached(&dir);
    filesystem::mark_stale(&dir)?;
    match remove(&dir) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) || footnote_core::state::is_windows_sharing_or_lock_error(&e) =>
        {
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("remove lexical index {}", dir.display())),
    }
}
