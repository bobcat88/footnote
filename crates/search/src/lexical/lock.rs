use anyhow::{Context, Result};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, OnceLock, Weak},
};

type DirGate = (Mutex<bool>, Condvar);
type DirLockMap = Mutex<std::collections::HashMap<PathBuf, Weak<DirGate>>>;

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
}

pub(super) fn lock_path_of(dir: &Path) -> PathBuf {
    let mut os = dir.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn gate_for(dir: &Path) -> Result<Arc<DirGate>> {
    let key = std::path::absolute(dir)?;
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
    footnote_core::no_links(&lock_path)?;
    let file = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(f) => f,
        // A read-only state folder: nobody can be building here either.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            return Ok(Some(DirLock {
                _in_proc: in_proc,
                _file: None,
            }));
        }
        Err(e) => return Err(e).with_context(|| format!("open lock {}", lock_path.display())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(DirLock {
            _in_proc: in_proc,
            _file: Some(file),
        })),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("lock {}", lock_path.display()))
        }
    }
}

pub(super) fn acquire_dir_lock(dir: &Path, seq: i64, id: Option<i64>) -> Result<DirLock> {
    let in_proc = acquire_in_proc_lock(dir)?;
    let lock_path = lock_path_of(dir);
    super::leaf_no_link(&lock_path)?;
    let file = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(f) => {
            f.lock()
                .with_context(|| format!("lock {}", lock_path.display()))?;
            Some(f)
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) && matches!(super::read_built(dir, id), Ok(super::MetaState::Ready(b)) if seq <= b) =>
        {
            None
        }
        Err(e) => {
            return Err(e).with_context(|| format!("open lock {}", lock_path.display()));
        }
    };
    Ok(DirLock {
        _in_proc: in_proc,
        _file: file,
    })
}

pub(super) fn is_locked_in_process(dir: &Path) -> bool {
    DIR_LOCKS.get().is_some_and(|map| {
        std::path::absolute(dir).ok().is_some_and(|key| {
            map.lock()
                .ok()
                .and_then(|m| m.get(&key)?.upgrade())
                .is_some_and(|gate| *gate.0.lock().unwrap_or_else(|e| e.into_inner()))
        })
    })
}
