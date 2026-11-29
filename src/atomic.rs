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
    #[cfg(windows)]
    {
        for delay_ms in [5u64, 10, 20, 40, 80, 120, 150, 200] {
            match tmp.persist(path) {
                Ok(_) => return Ok(()),
                Err(err)
                    if err.error.kind() == std::io::ErrorKind::PermissionDenied
                        || err.error.raw_os_error() == Some(32) =>
                {
                    tmp = err.file;
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
    tmp.persist(path)?;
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
