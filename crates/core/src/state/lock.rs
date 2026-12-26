//! Advisory lock files and bounded retries of Windows sharing violations.
use anyhow::Result;
use std::borrow::Borrow;
use std::fs::File;
use std::path::Path;
use std::time::Duration;

/// Releases an advisory/mandatory file lock on drop. It unlocks explicitly before the file closes: on Unix the lock
/// belongs to the open file description, so closing alone leaves it held while a concurrently forked child still has a
/// copy of the descriptor.
#[derive(Debug)]
pub struct FileUnlockGuard<F: Borrow<File> = File>(pub F);

impl<F: Borrow<File>> Drop for FileUnlockGuard<F> {
    fn drop(&mut self) {
        let _ = self.0.borrow().unlock();
    }
}

/// Open the lock file at `path` for a caller to lock, creating it empty when missing. Refuses links on the path and
/// anything but a regular file.
pub fn open_lock_file(path: &Path) -> Result<File> {
    crate::no_links(path)?;
    super::open_regular(
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
        path,
    )
}

/// Whether `err` is a Windows sharing violation / lock conflict / transient permission error.
#[must_use]
pub fn is_windows_sharing_or_lock_error(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        err.kind() == std::io::ErrorKind::PermissionDenied
            || matches!(err.raw_os_error(), Some(32 | 33))
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

/// Run `op`, retrying transient Windows sharing/lock violations with exponential backoff up to `budget`.
pub fn retry_windows_sharing<T, E>(
    budget: Duration,
    mut op: impl FnMut() -> std::result::Result<T, E>,
    is_sharing: impl Fn(&E) -> bool,
) -> std::result::Result<T, E> {
    #[cfg(windows)]
    {
        let mut delay = Duration::from_millis(5);
        let mut waited = Duration::ZERO;
        loop {
            match op() {
                Err(e) if is_sharing(&e) && waited < budget => {
                    let pause = delay.min(budget - waited);
                    std::thread::sleep(pause);
                    waited += pause;
                    delay = (delay * 2).min(Duration::from_millis(100));
                }
                result => return result,
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = budget;
        let _ = is_sharing;
        op()
    }
}

/// Rename a state temp file into place, retrying Windows sharing violations for a bounded time.
pub fn rename_retrying(from: &Path, to: &Path, budget: Duration) -> std::io::Result<()> {
    retry_windows_sharing(
        budget,
        || std::fs::rename(from, to),
        is_windows_sharing_or_lock_error,
    )
}
