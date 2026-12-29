use anyhow::{Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, OnceLock, Weak},
};

type DirGate = (Mutex<bool>, Condvar);
type DirLockMap = Mutex<std::collections::HashMap<(PathBuf, std::ffi::OsString), Weak<DirGate>>>;

/// Per-directory in-process gates so threads synchronize before taking the OS `.tantivy.lock`.
static DIR_LOCKS: OnceLock<DirLockMap> = OnceLock::new();

pub(super) struct InProcDirLock {
    gate: Arc<DirGate>,
}

impl Drop for InProcDirLock {
    fn drop(&mut self) {
        let (lock, cv) = &*self.gate;
        let mut busy = lock.lock().unwrap_or_else(|e| e.into_inner());
        *busy = false;
        cv.notify_one();
    }
}

pub(super) struct DirLock {
    _in_proc: InProcDirLock,
    // OS lock sits beside `dir` (`<db>.tantivy.lock`) rather than inside it so Windows can remove/rename `dir` while locked.
    _file: Option<fs::File>,
    // True only while holding the OS lock file; false on read-only/permission-denied fallback.
    pub(super) os_locked: bool,
}

pub(super) fn lock_path_of(dir: &Path) -> PathBuf {
    let mut os = dir.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn gate_for(dir: &Path) -> Result<Arc<DirGate>> {
    let key = super::lifecycle::normalized_index_key(dir)?;
    let map = DIR_LOCKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, w| w.strong_count() > 0);
    Ok(guard.get(&key).and_then(Weak::upgrade).unwrap_or_else(|| {
        let created = Arc::new((Mutex::new(false), Condvar::new()));
        guard.insert(key, Arc::downgrade(&created));
        created
    }))
}

pub(super) fn acquire_in_proc_lock(dir: &Path) -> Result<InProcDirLock> {
    let gate = gate_for(dir)?;
    let (lock, cv) = &*gate;
    let mut busy = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *busy {
        busy = cv.wait(busy).unwrap_or_else(|e| e.into_inner());
    }
    *busy = true;
    drop(busy);
    Ok(InProcDirLock { gate })
}

fn lock_matches_path(file: &fs::File, lock_path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(fd_meta) = file.metadata() else {
            return false;
        };
        let Ok(path_meta) = fs::symlink_metadata(lock_path) else {
            return false;
        };
        fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (file, lock_path);
        true
    }
}

/// `acquire_dir_lock` without waiting: `None` while another thread or process holds the directory (a build or extension).
pub(super) fn try_acquire_dir_lock(dir: &Path) -> Result<Option<DirLock>> {
    let gate = gate_for(dir)?;
    {
        let mut busy = gate.0.lock().unwrap_or_else(|e| e.into_inner());
        if *busy {
            return Ok(None);
        }
        *busy = true;
    }
    let in_proc = InProcDirLock { gate };
    let lock_path = lock_path_of(dir);
    for _ in 0..8 {
        footnote_core::no_links(&lock_path)?;
        let file = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(f) => f,
            // A genuinely read-only filesystem: nobody can be building here either.
            Err(e) if e.kind() == std::io::ErrorKind::ReadOnlyFilesystem => {
                return Ok(Some(DirLock {
                    _in_proc: in_proc,
                    _file: None,
                    os_locked: false,
                }));
            }
            // Windows STATUS_DELETE_PENDING or ACL denial must not be mistaken for lockless-ready.
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || footnote_core::state::is_windows_sharing_or_lock_error(&e) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e).with_context(|| format!("open lock {}", lock_path.display())),
        };
        match file.try_lock() {
            Ok(()) => {
                if lock_matches_path(&file, &lock_path) {
                    return Ok(Some(DirLock {
                        _in_proc: in_proc,
                        _file: Some(file),
                        os_locked: true,
                    }));
                }
            }
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("lock {}", lock_path.display()));
            }
        }
    }
    Ok(None)
}

pub(super) fn acquire_dir_lock(dir: &Path, seq: i64, id: Option<i64>) -> Result<DirLock> {
    let in_proc = acquire_in_proc_lock(dir)?;
    let lock_path = lock_path_of(dir);
    let mut delete_pending_retries: u8 = 0;
    loop {
        footnote_core::no_links(&lock_path)?;
        match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(f) => {
                f.lock()
                    .with_context(|| format!("lock {}", lock_path.display()))?;
                if lock_matches_path(&f, &lock_path) {
                    return Ok(DirLock {
                        _in_proc: in_proc,
                        _file: Some(f),
                        os_locked: true,
                    });
                }
            }
            Err(e) => {
                if cfg!(windows)
                    && footnote_core::state::is_windows_sharing_or_lock_error(&e)
                    && delete_pending_retries < 20
                {
                    let is_readonly_or_missing = match fs::symlink_metadata(&lock_path) {
                        Ok(m) => m.permissions().readonly(),
                        Err(me) => me.kind() == std::io::ErrorKind::NotFound,
                    };
                    if !is_readonly_or_missing {
                        delete_pending_retries += 1;
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                }
                if (footnote_core::state::is_windows_sharing_or_lock_error(&e)
                    || matches!(
                        e.kind(),
                        std::io::ErrorKind::PermissionDenied
                            | std::io::ErrorKind::ReadOnlyFilesystem
                    ))
                    && matches!(super::read_built(dir, id), Ok(super::MetaState::Ready(b)) if seq <= b)
                {
                    return Ok(DirLock {
                        _in_proc: in_proc,
                        _file: None,
                        os_locked: false,
                    });
                }
                return Err(e).with_context(|| format!("open lock {}", lock_path.display()));
            }
        }
    }
}

pub(super) fn is_locked_in_process(dir: &Path) -> bool {
    DIR_LOCKS.get().is_some_and(|map| {
        super::lifecycle::normalized_index_key(dir)
            .ok()
            .is_some_and(|key| {
                map.lock()
                    .ok()
                    .and_then(|m| m.get(&key)?.upgrade())
                    .is_some_and(|gate| *gate.0.lock().unwrap_or_else(|e| e.into_inner()))
            })
    })
}

#[cfg(test)]
pub(super) fn unlocked_for_test(dir: &Path) -> Result<DirLock> {
    Ok(DirLock {
        _in_proc: acquire_in_proc_lock(dir)?,
        _file: None,
        os_locked: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_acquire_dir_lock_returns_none_on_permission_denied() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("k.db.tantivy");
        let lock_path = lock_path_of(&dir);
        fs::write(&lock_path, b"").unwrap();
        let mut perms = fs::metadata(&lock_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&lock_path, perms).unwrap();

        let res = try_acquire_dir_lock(&dir).unwrap();
        // Restore writable so TempDir cleanup succeeds cleanly on Windows.
        let mut perms = fs::metadata(&lock_path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(&lock_path, perms);

        assert!(
            res.is_none(),
            "PermissionDenied on lock open must not be treated as lockless-ready"
        );
    }

    #[test]
    fn unlink_while_holding_lock_removes_file_on_drop_and_reacquires_cleanly() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("k.db.tantivy");
        let lock_path = lock_path_of(&dir);

        let lock = acquire_dir_lock(&dir, 0, None).unwrap();
        assert!(lock.os_locked);
        assert!(lock_path.exists());
        fs::remove_file(&lock_path).unwrap();
        drop(lock);
        assert!(
            !lock_path.exists(),
            "lock file unlinked while held must be absent after drop"
        );

        let reacquired = acquire_dir_lock(&dir, 0, None).unwrap();
        assert!(reacquired.os_locked);
        assert!(lock_path.exists());
        drop(reacquired);
    }
}
