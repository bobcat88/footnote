//! Whole-file writes of state files: a reader or another writer never sees half of one. In every build, so `usage` (any
//! product) and Memory's `clean` and `projects` share it. The advisory locks that guard those files live here too.
use anyhow::Result;
use footnote_core::state::{
    FileUnlockGuard, is_windows_sharing_or_lock_error, open_lock_file, retry_windows_sharing,
};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Write `bytes` to a state file whole: no link anywhere on the path, a private folder, a temporary file beside it, then an
/// atomic persist (retried while Windows reports a sharing violation).
pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    // A failed persist hands the temporary file back inside its error. The file goes here, so an error that travels on (a
    // caller may print it and exit, which runs no destructor) never keeps a `.tmp` file in the state folder.
    persist_bytes(path, bytes).map_err(|e| match e.downcast::<tempfile::PersistError>() {
        Ok(failed) => {
            anyhow::Error::from(failed.error).context(format!("replace {}", path.display()))
        }
        Err(e) => e,
    })
}

fn persist_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // Before the folder is made, so a link above a state folder that does not exist yet gets no folder made through it.
    footnote_core::no_links(path)?;
    footnote_core::state::ensure_private_dir(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    persist_temp(tmp, path)
}

/// Atomically persist a temporary file onto `path`, retrying transient Windows sharing denials (access denied, sharing
/// violation 32 or lock violation 33) for about 1 s in total. A failure is a `tempfile::PersistError` holding the file.
pub(crate) fn persist_temp(temp: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    let mut unplaced = Some(temp);
    let placed = retry_windows_sharing(
        Duration::from_secs(1),
        || {
            let Some(temp) = unplaced.take() else {
                return Err(std::io::Error::other("no temporary file to persist"));
            };
            temp.persist(path).map(drop).map_err(|failed| {
                unplaced = Some(failed.file);
                failed.error
            })
        },
        is_windows_sharing_or_lock_error,
    );
    placed.map_err(|error| match unplaced {
        Some(file) => tempfile::PersistError { error, file }.into(),
        None => error.into(),
    })
}

/// A held advisory lock, unlocked explicitly on drop.
pub(crate) type FileLock = FileUnlockGuard;

const LOCK_OPEN_RETRY_BUDGET: Duration = Duration::from_secs(1);
const MAX_LOCK_RETRIES: usize = 100;

fn is_retryable_lock_open_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(is_windows_sharing_or_lock_error)
}

/// Open a lock file, retrying transient Windows sharing, lock, and `DELETE_PENDING` access denials.
pub(crate) fn open_lock_file_retrying(lock_path: &Path) -> Result<std::fs::File> {
    retry_windows_sharing(
        LOCK_OPEN_RETRY_BUDGET,
        || open_lock_file(lock_path),
        is_retryable_lock_open_error,
    )
}

#[cfg(windows)]
fn lock_file_id(file: &std::fs::File) -> std::io::Result<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is a plain Win32 struct of integers/timestamps
    // and `GetFileInformationByHandle` initializes it when it returns non-zero.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is an open `File` handle and `info` is a valid, aligned out-pointer.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

/// Whether the locked handle `file` still matches the regular non-link file currently at `lock_path`.
/// Returns `Ok(false)` when the file was removed, replaced, or is pending deletion.
pub(crate) fn matches_lock_path(file: &std::fs::File, lock_path: &Path) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        footnote_core::no_links(lock_path)?;
        let path_meta = match std::fs::symlink_metadata(lock_path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if !path_meta.is_file() {
            anyhow::bail!("lock path must be a regular file");
        }
        let fd_meta = file.metadata()?;
        Ok(path_meta.dev() == fd_meta.dev() && path_meta.ino() == fd_meta.ino())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        footnote_core::no_links(lock_path)?;
        let fd_id = lock_file_id(file)?;
        let path_file = match std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(lock_path)
        {
            Ok(f) => f,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || is_windows_sharing_or_lock_error(&e) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        };
        let path_meta = path_file.metadata()?;
        if footnote_core::is_link_meta(&path_meta) {
            anyhow::bail!(
                "symlinks/reparse points are not allowed: {}",
                lock_path.display()
            );
        }
        if !path_meta.is_file() {
            anyhow::bail!("lock path must be a regular file");
        }
        Ok(lock_file_id(&path_file)? == fd_id)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        if !std::fs::symlink_metadata(lock_path)?.is_file() {
            anyhow::bail!("lock path must be a regular file");
        }
        Ok(true)
    }
}

fn open_locked(lock_path: &Path) -> Result<FileLock> {
    let file = open_lock_file_retrying(lock_path)?;
    file.lock()?;
    Ok(FileUnlockGuard(file))
}

fn lock_file_exclusive_with<F>(lock_path: &Path, mut matches: F) -> Result<FileLock>
where
    F: FnMut(&std::fs::File, &Path) -> Result<bool>,
{
    for _ in 0..MAX_LOCK_RETRIES {
        let guard = open_locked(lock_path)?;
        if matches(&guard.0, lock_path)? {
            let _ = guard.0.set_modified(SystemTime::now());
            return Ok(guard);
        }
    }
    anyhow::bail!(
        "failed to acquire exclusive lock on {} after {MAX_LOCK_RETRIES} retries",
        lock_path.display()
    );
}

/// Acquire an exclusive blocking lock on `lock_path` (rejecting symlinks and refreshing mtime).
pub(crate) fn lock_file_exclusive(lock_path: &Path) -> Result<FileLock> {
    lock_file_exclusive_with(lock_path, matches_lock_path)
}

/// Acquire a shared blocking lock on `lock_path` when the lock file already exists.
/// Prevents readers on Windows from racing with atomic `persist` replacements without creating
/// orphan lock files on read-only lookups.
#[cfg(feature = "memory")]
pub(crate) fn lock_file_shared_if_exists(lock_path: &Path) -> Option<FileLock> {
    if footnote_core::no_links(lock_path).is_err() {
        return None;
    }
    let file = footnote_core::state::open_regular_read(lock_path).ok()?;
    file.lock_shared().ok()?;
    Some(FileUnlockGuard(file))
}

fn nonlink_meta(path: &Path) -> Option<std::fs::Metadata> {
    footnote_core::no_links_leaf_meta(path)
        .ok()?
        .ok()
        .filter(|m| !footnote_core::is_link_meta(m))
}

/// Whether `path` is a regular file with no link anywhere on it.
pub(crate) fn is_real_nonlink_file(path: &Path) -> bool {
    nonlink_meta(path).is_some_and(|m| m.is_file())
}

/// Whether `path` is a folder with no link anywhere on it.
pub(crate) fn is_real_nonlink_dir(path: &Path) -> bool {
    nonlink_meta(path).is_some_and(|m| m.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_persist_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        // A file cannot be renamed over a folder that holds something, on any platform.
        let taken = dir.path().join("taken");
        std::fs::create_dir(&taken).unwrap();
        std::fs::write(taken.join("inside"), "").unwrap();
        let err = write_bytes_atomic(&taken, b"{}").unwrap_err();
        // The error is still alive (a caller may print it and exit, running no destructor): no temporary file is left.
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .filter(|n| n != "taken")
            .collect();
        assert!(left.is_empty(), "{left:?} left by: {err:#}");
    }

    /// A failure past the retry budget still hands the temporary file back, so callers can name and remove it.
    #[test]
    fn a_failed_persist_returns_the_temporary_file_in_its_error() {
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join("taken");
        std::fs::create_dir(&taken).unwrap();
        std::fs::write(taken.join("inside"), "").unwrap();
        let temp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let temp_path = temp.path().to_path_buf();
        let err = persist_temp(temp, &taken).unwrap_err();
        let failed = err.downcast::<tempfile::PersistError>().unwrap();
        assert_eq!(failed.file.path(), temp_path);
        assert!(temp_path.exists());
    }

    /// #944: a byte-range lock on the destination (`ERROR_LOCK_VIOLATION`, 33) counts as transient, as 32 does.
    #[cfg(windows)]
    #[test]
    fn lock_violations_are_retried_like_sharing_violations() {
        for code in [5, 32, 33] {
            let mut calls = 0;
            let done = retry_windows_sharing(
                Duration::from_secs(1),
                || {
                    calls += 1;
                    if calls == 1 {
                        Err(std::io::Error::from_raw_os_error(code))
                    } else {
                        Ok(())
                    }
                },
                is_windows_sharing_or_lock_error,
            );
            assert!(done.is_ok(), "{code}");
            assert_eq!(calls, 2, "{code}");
        }
    }

    #[test]
    fn an_exclusive_lock_is_free_again_once_its_guard_drops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.lock");
        let guard = lock_file_exclusive(&path).unwrap();
        let other = open_lock_file(&path).unwrap();
        assert!(other.try_lock().is_err());
        drop(guard);
        other.try_lock().unwrap();
        assert!(lock_file_exclusive(dir.path()).is_err(), "a folder");
    }

    #[cfg(feature = "memory")]
    #[test]
    fn shared_lock_if_exists_skips_missing_and_links_and_locks_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let lock_path = real_dir.join("state.lock");

        // Missing lock file returns None without creating an orphan file.
        assert!(lock_file_shared_if_exists(&lock_path).is_none());
        assert!(!lock_path.exists());

        // Directory is rejected.
        assert!(lock_file_shared_if_exists(&real_dir).is_none());

        // Existing regular lock file acquires a shared lock (concurrent shared allowed, exclusive blocked).
        std::fs::write(&lock_path, "").unwrap();
        let shared_a = lock_file_shared_if_exists(&lock_path).unwrap();
        let shared_b = lock_file_shared_if_exists(&lock_path).unwrap();
        let probe = open_lock_file(&lock_path).unwrap();
        assert!(probe.try_lock().is_err());
        drop(shared_a);
        assert!(probe.try_lock().is_err());
        drop(shared_b);
        probe.try_lock().unwrap();
        let _ = probe.unlock();

        // Linked parent directory is rejected.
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
        assert!(lock_file_shared_if_exists(&link_dir.join("state.lock")).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn open_lock_file_retrying_waits_out_a_pending_delete() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("pending-delete.lock");
        let held = open_lock_file(&lock_path).unwrap();
        std::fs::remove_file(&lock_path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let closer = std::thread::spawn(move || {
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        rx.recv().unwrap();
        let reopened = open_lock_file_retrying(&lock_path).unwrap();
        assert!(reopened.metadata().unwrap().is_file());
        drop(reopened);
        closer.join().unwrap();
    }

    #[test]
    fn exclusive_lock_caps_retries_and_propagates_match_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry.lock");

        let mut mismatch_attempts = 0;
        let err = match lock_file_exclusive_with(&path, |_, _| {
            mismatch_attempts += 1;
            Ok(false)
        }) {
            Ok(_) => panic!("expected retry cap error"),
            Err(err) => err,
        };
        assert_eq!(mismatch_attempts, MAX_LOCK_RETRIES);
        let msg = format!("{err:#}");
        assert!(msg.contains(&MAX_LOCK_RETRIES.to_string()), "{msg}");

        let mut error_attempts = 0;
        let err = match lock_file_exclusive_with(&path, |_, _| {
            error_attempts += 1;
            Err(anyhow::anyhow!("boom"))
        }) {
            Ok(_) => panic!("expected propagated error"),
            Err(err) => err,
        };
        assert_eq!(error_attempts, 1);
        assert!(format!("{err:#}").contains("boom"), "{err:#}");
    }
}
