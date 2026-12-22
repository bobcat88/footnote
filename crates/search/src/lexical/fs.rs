use anyhow::{Context, Result};
use std::{fs, path::Path};

use super::{ANALYZER, META, SCHEMA_VERSION};

/// State of the derived Tantivy directory on disk.
#[derive(Clone, Copy)]
pub(super) enum MetaState {
    /// Derived directory does not exist yet (first run): safe to build from SQLite.
    Absent,
    /// Derived directory exists without `footnote.json` (interrupted initial build).
    Incomplete,
    /// Derived directory and `footnote.json` are present and valid up to `built_seq`.
    Ready(i64),
    /// Built by another analyzer (before sub-word tokens, #678) or from another database (#286): its terms or chunk ids no
    /// longer match, so it is rebuilt.
    Stale,
}

pub(super) fn leaf_no_link(path: &Path) -> Result<()> {
    anyhow::ensure!(
        !footnote_core::is_link(path),
        "symlinks/reparse points are not allowed"
    );
    Ok(())
}

/// Format a fail-closed diagnostic naming the derived index directory to remove.
pub(super) fn corrupt_index_msg(
    label: &str,
    location: &Path,
    dir: &Path,
    detail: Option<&str>,
) -> String {
    let sep = if label.is_empty() { "" } else { " " };
    let reason = detail.map_or(String::new(), |d| format!(": {d}"));
    format!(
        "corrupt derived lexical index{sep}{label} at {}{reason} (remove {} and re-index)",
        location.display(),
        dir.display()
    )
}

#[cfg(windows)]
fn retryable_meta_error(e: &std::io::Error) -> bool {
    footnote_core::state::is_windows_sharing_or_lock_error(e)
}

#[cfg(all(test, windows))]
mod retry_tests {
    #[test]
    fn sharing_and_lock_violations_are_retried() {
        for code in [32, 33] {
            let mut attempts = 0;
            let result = super::retry_windows_delete_pending(
                1,
                (),
                |()| {
                    attempts += 1;
                    if attempts == 1 {
                        Err(((), std::io::Error::from_raw_os_error(code)))
                    } else {
                        Ok(())
                    }
                },
                super::retryable_meta_error,
            );
            assert!(result.is_ok(), "error {code}: {result:?}");
            assert_eq!(attempts, 2);
        }
    }
}

/// On Windows, `MoveFileExW` replacing an existing file can briefly fail with `STATUS_DELETE_PENDING`
/// (`PermissionDenied`) or `NotFound` before the replacement entry settles; retry with yield then 1 ms sleep.
#[cfg(windows)]
fn retry_windows_delete_pending<S, T, E>(
    max_retries: u8,
    mut state: S,
    mut op: impl FnMut(S) -> std::result::Result<T, (S, E)>,
    mut is_retryable: impl FnMut(&E) -> bool,
) -> std::result::Result<T, E> {
    let mut attempt = 0_u8;
    loop {
        match op(state) {
            Ok(val) => return Ok(val),
            Err((next_state, err)) if attempt < max_retries && is_retryable(&err) => {
                attempt += 1;
                state = next_state;
                if attempt <= 5 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            Err((_, err)) => return Err(err),
        }
    }
}

fn read_meta_bytes(meta: &Path) -> std::io::Result<Vec<u8>> {
    #[cfg(windows)]
    {
        retry_windows_delete_pending(
            14,
            (),
            |()| fs::read(meta).map_err(|e| ((), e)),
            |e| matches!(e.kind(), std::io::ErrorKind::NotFound) || retryable_meta_error(e),
        )
    }
    #[cfg(not(windows))]
    {
        fs::read(meta)
    }
}

pub(super) fn read_built(dir: &Path, id: Option<i64>) -> Result<MetaState> {
    read_built_with(dir, footnote_core::no_links, id)
}

/// `read_built` with the caller's check that `footnote.json` is no link. An index built from another database than the one
/// with identity `id` is `Stale` (#286).
pub(super) fn read_built_with(
    dir: &Path,
    no_link: impl Fn(&Path) -> Result<()>,
    id: Option<i64>,
) -> Result<MetaState> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(MetaState::Absent),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("inspect derived lexical index {}", dir.display()));
        }
        Ok(m) if !m.is_dir() => {
            anyhow::bail!(
                "{}",
                corrupt_index_msg("", dir, dir, Some("expected directory"))
            );
        }
        Ok(_) => {}
    }
    let meta = dir.join(META);
    no_link(&meta)?;
    let bytes = match read_meta_bytes(&meta) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(MetaState::Incomplete),
        Err(e) => {
            return Err(e).with_context(|| corrupt_index_msg("metadata", &meta, dir, None));
        }
    };
    let v: serde_json::Value = serde_json::from_slice(&bytes)
        .with_context(|| corrupt_index_msg("metadata JSON", &meta, dir, None))?;
    let seq = v["built_seq"].as_i64().with_context(|| {
        corrupt_index_msg("metadata", &meta, dir, Some("missing integer built_seq"))
    })?;
    if v["analyzer"] != ANALYZER
        || v["schema"].as_u64() != Some(SCHEMA_VERSION)
        || v["db_id"].as_i64() != id
    {
        return Ok(MetaState::Stale);
    }
    Ok(MetaState::Ready(seq))
}

pub(super) fn cleanup_stale_meta_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let bytes = name.as_encoded_bytes();
        if bytes.starts_with(b".footnote.json.")
            && bytes.ends_with(b".tmp")
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn write_meta_payload(dir: &Path, payload: &str, cleanup_temps: bool) -> Result<()> {
    let mut tmp = tempfile::Builder::new()
        .prefix(".footnote.json.")
        .suffix(".tmp")
        .tempfile_in(dir)
        .with_context(|| format!("create temp metadata in {}", dir.display()))?;
    use std::io::Write as _;
    tmp.write_all(payload.as_bytes())?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    let target = dir.join(META);
    #[cfg(windows)]
    let persist_res = retry_windows_delete_pending(
        50,
        tmp.into_temp_path(),
        |temp_path| temp_path.persist(&target).map_err(|e| (e.path, e.error)),
        retryable_meta_error,
    )
    .with_context(|| format!("persist {}", target.display()));
    #[cfg(not(windows))]
    let persist_res = tmp
        .into_temp_path()
        .persist(&target)
        .map_err(|e| e.error)
        .with_context(|| format!("persist {}", target.display()));
    if let Err(err) = persist_res {
        cleanup_stale_meta_temps(dir);
        return Err(err);
    }
    #[cfg(not(windows))]
    if let Ok(d) = fs::File::open(dir) {
        // lint-ignore: let-underscore-write - best-effort parent directory sync after atomic persist
        let _ = d.sync_all();
    }
    if cleanup_temps {
        cleanup_stale_meta_temps(dir);
    }
    Ok(())
}

fn write_built_inner(dir: &Path, seq: i64, id: Option<i64>, cleanup_temps: bool) -> Result<()> {
    let payload = serde_json::json!({
        "built_seq": seq,
        "db_id": id,
        "analyzer": ANALYZER,
        "schema": SCHEMA_VERSION,
        "tantivy": "0.27"
    })
    .to_string();
    write_meta_payload(dir, &payload, cleanup_temps)
}

pub(super) fn write_built(dir: &Path, seq: i64, id: Option<i64>) -> Result<()> {
    write_built_inner(dir, seq, id, false)
}

pub(super) fn write_built_fresh(dir: &Path, seq: i64, id: Option<i64>) -> Result<()> {
    write_built_inner(dir, seq, id, true)
}

/// A Windows reader can pin a segment after earlier files have been removed. Keep the
/// marker until every other entry is gone so another reader can still recognize a stale index.
pub(super) fn remove_index(dir: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == META {
            continue;
        }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    match fs::remove_file(dir.join(META)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::remove_dir(dir)
}

/// Atomically overwrite `dir/footnote.json` with a stale marker so concurrent readers evict
/// open readers and fall back to FTS5 if cleanup hits a Windows sharing violation.
pub(super) fn mark_stale(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("inspect lexical dir {}", dir.display())),
    }
    leaf_no_link(&dir.join(META))?;
    let payload = serde_json::json!({
        "built_seq": 0,
        "db_id": serde_json::Value::Null,
        "analyzer": "",
        "schema": 0,
    })
    .to_string();
    write_meta_payload(dir, &payload, true)
}
