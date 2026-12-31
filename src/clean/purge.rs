//! `footnote memory-clean --purge <id>` / `--compact` (#1272): erase memories from every file that keeps them, not only
//! from search. Fails closed: nothing is deleted unless this process alone holds the store and the embedding cache.
use anyhow::{Context, Result, bail};
use footnote_memory::PurgePlan;
use footnote_search::lexical;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const BUSY: Duration = Duration::from_secs(2);
/// Shorter texts and tokens match unrelated bytes by chance, so verification does not search for them.
const MIN_TEXT: usize = 8;
const MIN_TOKEN: usize = 12;

/// Erase memories `ids` (none: compact only), then compact and, for a purge, verify their text is gone.
pub(super) fn run(state: &Path, db: &Path, ids: &[i64]) -> Result<Value> {
    anyhow::ensure!(
        crate::app::personal_dir(db).is_none() && !crate::session_context::encrypted_store(db),
        "hard erase does not support encrypted stores yet; nothing was changed"
    );
    // Held until the end, so no daemon starts while the files are rewritten.
    let _daemon = crate::daemon::lock_single_instance(state, &crate::daemon::endpoint_name(db))?
        .context("a Footnote daemon holds this memory store; close your agent sessions and run `footnote gpu restart` to stop it, then retry (nothing was changed)")?;
    let cache_path = footnote_search::embed_cache::path_in_state(state);
    let before = store_bytes(db, &cache_path);

    let mut c = crate::app::open(db, true)?;
    anyhow::ensure!(
        footnote_search::store::is_memory_db(&c)?,
        "{} is not a memory database",
        db.display()
    );
    take_exclusive(&c, db)?;
    let cache = match cache_path.exists() {
        true => {
            footnote_core::no_links(&cache_path)?;
            let cache =
                Connection::open_with_flags(&cache_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            take_exclusive(&cache, &cache_path)?;
            Some(cache)
        }
        false => None,
    };

    let plan = if ids.is_empty() {
        PurgePlan::default()
    } else {
        footnote_memory::plan_purge(&c, ids)?
    };
    let mut cache_removed = 0;
    if let Some(cache) = &cache {
        cache_removed = purge_cache(cache, &plan.cache_keys)?;
    }
    if !ids.is_empty() {
        footnote_memory::purge_rows(&mut c, &plan)?;
    }
    let finish = "the rows are deleted but the files are not clean yet: close other Footnote processes and run `footnote memory-clean --compact`";
    compact(&c, db, cache.as_ref()).context(finish)?;
    let needles = needles(&c, &plan.texts)?;
    let holders = holders(&c, &plan.texts)?;
    drop(c);
    drop(cache);

    let mut out = json!({
        "compacted": true,
        "bytes_before": before,
        "bytes_after": store_bytes(db, &cache_path),
    });
    if ids.is_empty() {
        return Ok(out);
    }
    // The pending merge proposal and the last run's report quote memory text.
    super::schedule::scrub_sealed_state(state)?;
    let files = store_files(state, db);
    let found = files_holding(&files, &needles)?;
    if !found.is_empty() {
        bail!(
            "memories {ids:?} were erased, but their text is still in: {}.{} Verification failed.",
            found
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            if holders.is_empty() {
                String::new()
            } else {
                format!(" Memories {holders:?} quote the same text; purge them too.")
            }
        );
    }
    out["purged"] = json!(ids);
    out["embed_cache_entries_removed"] = json!(cache_removed);
    out["verified_absent"] = if needles.is_empty() {
        Value::Null
    } else {
        json!(true)
    };
    out["files_checked"] = json!(files.len());
    if !plan.related.is_empty() {
        out["related_memories"] = json!(plan.related);
        out["related_note"] =
            json!("linked to a purged memory or quoting it: check them for the same secret");
    }
    out["not_covered"] = json!(
        "backups, filesystem snapshots, SSD wear-levelled blocks, agent transcripts and saved command output"
    );
    Ok(out)
}

/// Hold `c`'s file alone until it closes. In WAL mode every other connection that has read the file keeps a shared lock
/// on it, so the exclusive lock is refused while any process (daemon, MCP server, hook) has it open.
fn take_exclusive(c: &Connection, path: &Path) -> Result<()> {
    c.busy_timeout(BUSY)?;
    c.execute_batch(
        "PRAGMA temp_store=MEMORY; PRAGMA secure_delete=ON; PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;",
    )
    .with_context(|| {
        format!(
            "another process holds {} open; close your agent sessions and run `footnote gpu restart` to stop daemons, then retry (nothing was changed)",
            path.display()
        )
    })
}

fn purge_cache(cache: &Connection, keys: &[String]) -> Result<usize> {
    if !footnote_search::store::table_exists(cache, "embed_cache")? {
        return Ok(0);
    }
    let tx = cache.unchecked_transaction()?;
    // One pass: the primary key leads with the model, so a lookup per key would scan the table each time.
    let removed = tx.execute(
        "DELETE FROM embed_cache WHERE content_key IN (SELECT value FROM json_each(?1))",
        [json!(keys).to_string()],
    )?;
    // Missing totals are recounted from the table on the next use.
    if removed > 0 && footnote_search::store::table_exists(&tx, "cache_meta")? {
        tx.execute(
            "DELETE FROM cache_meta WHERE key IN ('entry_count','total_bytes')",
            [],
        )?;
    }
    tx.commit()?;
    Ok(removed)
}

fn compact(c: &Connection, db: &Path, cache: Option<&Connection>) -> Result<()> {
    c.execute_batch("INSERT INTO search_fts(search_fts) VALUES('rebuild')")?;
    // Tantivy keeps deleted documents' terms in its segments: drop the whole folder and build it again from SQLite.
    lexical::invalidate(db)?;
    for dir in tantivy_dirs(db) {
        fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    if let Some(left) = tantivy_dirs(db).first() {
        bail!("could not remove {}", left.display());
    }
    lexical::sync(c)?;
    vacuum(c)?;
    if let Some(cache) = cache {
        vacuum(cache)?;
    }
    Ok(())
}

fn vacuum(c: &Connection) -> Result<()> {
    c.execute_batch("VACUUM")?;
    let (busy, log, moved): (i64, i64, i64) =
        c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    anyhow::ensure!(
        busy == 0 && log == moved,
        "WAL checkpoint incomplete (busy {busy}, {moved} of {log} frames)"
    );
    Ok(())
}

/// Entries beside `db` whose name starts with the database's: WAL, journal, the lexical index and its build folders.
fn siblings(db: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (db.parent(), db.file_name().and_then(|n| n.to_str())) else {
        return vec![db.to_path_buf()];
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with(name)))
        .map(|e| e.path())
        .collect()
}

/// The lexical index folder and leftover build folders of `db`, not its lock file.
fn tantivy_dirs(db: &Path) -> Vec<PathBuf> {
    let Some(name) = db.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{name}.tantivy");
    siblings(db)
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix))
                && fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
        })
        .collect()
}

/// Every regular file under `path`, links not followed.
fn walk(path: &Path, out: &mut BTreeSet<PathBuf>) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_file() {
        out.insert(path.to_path_buf());
    } else if meta.is_dir() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            walk(&entry.path(), out);
        }
    }
}

/// The files that can hold memory text or anything derived from it (SECURITY.md, "Erasing a memory").
fn store_files(state: &Path, db: &Path) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    let cache = footnote_search::embed_cache::path_in_state(state);
    for path in siblings(db).into_iter().chain(siblings(&cache)) {
        walk(&path, &mut files);
    }
    for name in [
        "memory-clean.json",
        "memory-clean-merge.json",
        "memory-hook",
    ] {
        walk(&state.join(name), &mut files);
    }
    files
}

fn store_bytes(db: &Path, cache: &Path) -> Value {
    let size = |paths: Vec<PathBuf>| {
        let mut files = BTreeSet::new();
        for path in paths {
            walk(&path, &mut files);
        }
        files
            .iter()
            .filter_map(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum::<u64>()
    };
    let (index, database): (Vec<_>, Vec<_>) = siblings(db).into_iter().partition(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.contains(".tantivy"))
    });
    json!({"database": size(database), "tantivy": size(index), "embed_cache": size(siblings(cache))})
}

/// Lowercased byte strings that must not remain: each purged text, and each long token holding a digit (the shape of a
/// key) that no surviving memory uses. Indexes store lowercased tokens, not whole texts.
fn needles(c: &Connection, texts: &[String]) -> Result<Vec<Vec<u8>>> {
    let mut remaining = c.prepare(
        "SELECT EXISTS(SELECT 1 FROM chunks WHERE instr(lower(text), ?1) > 0 OR instr(lower(heading), ?1) > 0)",
    )?;
    let mut out = BTreeSet::new();
    for text in texts {
        let lower = text.to_ascii_lowercase();
        if lower.len() >= MIN_TEXT {
            out.insert(lower.clone().into_bytes());
        }
        for token in lower.split(|ch: char| !ch.is_alphanumeric()) {
            if token.len() >= MIN_TOKEN
                && token.bytes().any(|b| b.is_ascii_digit())
                && !remaining.query_row([token], |r| r.get::<_, bool>(0))?
            {
                out.insert(token.as_bytes().to_vec());
            }
        }
    }
    Ok(out.into_iter().collect())
}

/// Surviving memories that still quote a whole purged text.
fn holders(c: &Connection, texts: &[String]) -> Result<Vec<i64>> {
    let mut find = c.prepare("SELECT id FROM chunks WHERE instr(text, ?1) > 0")?;
    let mut out = BTreeSet::new();
    for text in texts {
        for id in find.query_map([text], |r| r.get::<_, i64>(0))? {
            out.insert(id?);
        }
    }
    Ok(out.into_iter().collect())
}

fn files_holding(files: &BTreeSet<PathBuf>, needles: &[Vec<u8>]) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for path in files {
        let mut bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("verify {}", path.display())),
        };
        bytes.make_ascii_lowercase();
        if needles.iter().any(|n| contains(&bytes, n)) {
            found.push(path.clone());
        }
    }
    Ok(found)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    let Some(&first) = needle.first() else {
        return false;
    };
    let mut rest = hay;
    while let Some(at) = rest.iter().position(|&b| b == first) {
        if rest[at..].starts_with(needle) {
            return true;
        }
        rest = &rest[at + 1..];
    }
    false
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_held_daemon_lock_refuses_before_anything_changes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("memory.db");
        fs::write(&db, b"untouched").unwrap();
        let _held =
            crate::daemon::lock_single_instance(dir.path(), &crate::daemon::endpoint_name(&db))
                .unwrap()
                .unwrap();
        let err = run(dir.path(), &db, &[1]).unwrap_err().to_string();
        assert!(err.contains("daemon holds"), "{err}");
        assert_eq!(fs::read(&db).unwrap(), b"untouched");
    }

    #[test]
    fn contains_finds_overlapping_prefixes() {
        assert!(contains(b"aaab", b"aab"));
        assert!(!contains(b"aaa", b"aab"));
        assert!(!contains(b"aaa", b""));
    }
}
