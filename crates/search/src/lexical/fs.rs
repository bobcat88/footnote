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

fn read_meta_bytes(meta: &Path) -> std::io::Result<Vec<u8>> {
    // On Windows, `MoveFileExW` replacing an existing file can briefly yield `NotFound` or `PermissionDenied`
    // (`STATUS_DELETE_PENDING`) to a concurrent lockless reader before the replacement entry becomes visible.
    #[cfg(windows)]
    for attempt in 0..15 {
        match fs::read(meta) {
            Ok(bytes) => return Ok(bytes),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) && attempt < 14 =>
            {
                if attempt < 5 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            Err(e) => return Err(e),
        }
    }
    fs::read(meta)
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
                "corrupt derived lexical index at {}: expected directory (remove {} and re-index)",
                dir.display(),
                dir.display()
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
            return Err(e).with_context(|| {
                format!(
                    "corrupt derived lexical index metadata at {} (remove {} and re-index)",
                    meta.display(),
                    dir.display()
                )
            });
        }
    };
    let v: serde_json::Value = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "corrupt derived lexical index metadata JSON at {} (remove {} and re-index)",
            meta.display(),
            dir.display()
        )
    })?;
    let seq = v["built_seq"].as_i64().with_context(|| {
        format!(
            "corrupt derived lexical index metadata at {}: missing integer built_seq (remove {} and re-index)",
            meta.display(),
            dir.display()
        )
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

fn write_meta_payload(dir: &Path, payload: &str) -> Result<()> {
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
    {
        let mut temp_path = tmp.into_temp_path();
        let mut attempt = 0_u8;
        loop {
            match temp_path.persist(&target) {
                Ok(()) => break,
                Err(e)
                    if e.error.kind() == std::io::ErrorKind::PermissionDenied && attempt < 50 =>
                {
                    attempt += 1;
                    temp_path = e.path;
                    if attempt <= 5 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                Err(e) => {
                    return Err(e.error).with_context(|| format!("persist {}", target.display()));
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        tmp.into_temp_path()
            .persist(&target)
            .map_err(|e| e.error)
            .with_context(|| format!("persist {}", target.display()))?;
        if let Ok(d) = fs::File::open(dir) {
            // lint-ignore: let-underscore-write - best-effort parent directory sync after atomic persist
            let _ = d.sync_all();
        }
    }
    cleanup_stale_meta_temps(dir);
    Ok(())
}

pub(super) fn write_built(dir: &Path, seq: i64, id: Option<i64>) -> Result<()> {
    let payload = serde_json::json!({
        "built_seq": seq,
        "db_id": id,
        "analyzer": ANALYZER,
        "schema": SCHEMA_VERSION,
        "tantivy": "0.27"
    })
    .to_string();
    write_meta_payload(dir, &payload)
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
    write_meta_payload(dir, &payload)
}
