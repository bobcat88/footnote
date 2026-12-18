//! Whole-file writes of state files: a reader or another writer never sees half of one. In every build, so `usage` (any
//! product) and Memory's `clean` and `projects` share it.
use anyhow::Result;
use std::path::Path;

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

/// Atomically persist a temporary file onto `path`, retrying transient Windows sharing denials
/// (access denied, or sharing violation 32) with a doubling backoff: 5 ms up to 100 ms per sleep,
/// about 1 s in total.
#[cfg(windows)]
pub(crate) fn persist_temp(mut temp: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    use std::time::Duration;
    const BUDGET: Duration = Duration::from_secs(1);
    let mut delay = Duration::from_millis(5);
    let mut waited = Duration::ZERO;
    loop {
        match temp.persist(path) {
            Ok(_) => return Ok(()),
            Err(err)
                if (err.error.kind() == std::io::ErrorKind::PermissionDenied
                    || err.error.raw_os_error() == Some(32))
                    && waited < BUDGET =>
            {
                temp = err.file;
                let pause = delay.min(BUDGET - waited);
                std::thread::sleep(pause);
                waited += pause;
                delay = (delay * 2).min(Duration::from_millis(100));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Atomically persist a temporary file onto `path`.
#[cfg(not(windows))]
pub(crate) fn persist_temp(temp: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    temp.persist(path)?;
    Ok(())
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
}
