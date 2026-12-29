//! `footnote docs compact`: shrink cached docs databases (schema v5 -> v6, then `VACUUM`) and, opt-in on Windows,
//! mark the crawled `.pages` folders NTFS-compressed (#1089). Without `--apply` nothing is written.
use super::{Context, Path, PathBuf, Result, Value, bail, ensure, entries, json, lock_entry};
use footnote_search::store::SCHEMA;
use rusqlite::{Connection, OpenFlags};

const BLOCKED_ADVICE: &str = "Another process holds this database open (a Footnote daemon or MCP server). Stop or unload \
it, then run `footnote docs compact --apply` again.";

/// Report, and with `apply` carry out, the compaction of every cached docs database. `ntfs_compress` also marks each
/// `.pages` folder compressed. One row per database and folder: one that fails does not stop the others.
pub fn compact(state: &Path, apply: bool, ntfs_compress: bool) -> Result<Value> {
    let mut databases = Vec::new();
    let mut pages = Vec::new();
    let (mut reclaimable, mut reclaimed) = (0, 0);
    for (site, version, db) in entries(state) {
        let row = match refuse_linked_db(&db) {
            Err(e) => json!({"status": "refused", "error": format!("{e:#}")}),
            Ok(()) => {
                let done = if apply {
                    apply_db(&db)
                } else {
                    inspect(&db).map(|info| info.row())
                };
                done.unwrap_or_else(|e| json!({"status": "error", "error": format!("{e:#}")}))
            }
        };
        reclaimable += row["reclaimable_bytes"].as_u64().unwrap_or(0);
        reclaimed += row["reclaimed_bytes"].as_u64().unwrap_or(0);
        databases.push(tagged(row, &site, &version, &db));

        let dir = db.with_extension("pages");
        if std::fs::symlink_metadata(&dir).is_ok() {
            let row = pages_row(&db, &dir, apply && ntfs_compress)
                .unwrap_or_else(|e| json!({"status": "error", "error": format!("{e:#}")}));
            pages.push(tagged(row, &site, &version, &dir));
        }
    }
    let mut out = json!({
        "dry_run": !apply,
        "databases": databases,
        "pages": pages,
        "estimated_reclaimable_bytes": reclaimable,
        "reclaimed_bytes": reclaimed,
    });
    if ntfs_compress && !cfg!(windows) {
        out["ntfs_compress"] = json!("skipped: NTFS compression is Windows only");
    }
    Ok(out)
}

fn tagged(mut row: Value, site: &str, version: &str, path: &Path) -> Value {
    row["site"] = json!(site);
    row["version"] = json!(version);
    row["path"] = json!(path);
    row
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut path = db.as_os_str().to_os_string();
    path.push(suffix);
    path.into()
}

fn refuse_linked_db(db: &Path) -> Result<()> {
    for path in [
        db.to_path_buf(),
        sidecar(db, "-wal"),
        sidecar(db, "-shm"),
        sidecar(db, "-journal"),
        db.with_extension("lock"),
    ] {
        footnote_core::no_links(&path).with_context(|| path.display().to_string())?;
    }
    Ok(())
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

struct Info {
    schema: i64,
    file_bytes: u64,
    wal_bytes: u64,
    reclaimable: u64,
}

impl Info {
    fn status(&self) -> &'static str {
        match self.schema {
            v if !(1..=SCHEMA).contains(&v) => "unsupported_schema",
            v if v < SCHEMA => "needs_migration",
            // At least a tenth of the file is free: an earlier run could not truncate it, or a migration left it so.
            _ if self.reclaimable > 0 && self.reclaimable.saturating_mul(10) >= self.file_bytes => {
                "needs_vacuum"
            }
            _ => "up_to_date",
        }
    }

    fn row(&self) -> Value {
        let status = self.status();
        let reclaimable = if status.starts_with("needs_") {
            self.reclaimable
        } else {
            0
        };
        json!({
            "status": status,
            "schema": self.schema,
            "file_bytes": self.file_bytes,
            "wal_bytes": self.wal_bytes,
            "reclaimable_bytes": reclaimable,
        })
    }
}

/// Read a database without writing anything: `immutable=1` takes no lock and creates no `-wal` or `-shm`. It reads the
/// main file only, so changes still in a write-ahead log are not counted.
fn inspect(db: &Path) -> Result<Info> {
    refuse_linked_db(db)?;
    let absolute = std::path::absolute(db)?;
    let Ok(mut uri) = url::Url::from_file_path(&absolute) else {
        bail!("no file URI for {}", absolute.display());
    };
    uri.set_query(Some("immutable=1"));
    let c = Connection::open_with_flags(
        uri.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    let number = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0).map(i64::unsigned_abs));
    let schema: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let live = number("PRAGMA page_count")?.saturating_sub(number("PRAGMA freelist_count")?);
    let file_bytes = file_len(db);
    let mut reclaimable =
        file_bytes.saturating_sub(live.saturating_mul(number("PRAGMA page_size")?));
    if schema < SCHEMA {
        // Before v6, FTS5 kept its own copy of the indexed text in a shadow table.
        for (table, bytes) in [
            (
                "search_fts_content",
                "length(CAST(c0 AS BLOB))+length(CAST(c1 AS BLOB))",
            ),
            ("records_fts_content", "length(CAST(c0 AS BLOB))"),
        ] {
            let kept: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [table],
                |r| r.get(0),
            )?;
            if kept {
                reclaimable += number(&format!("SELECT COALESCE(SUM({bytes}),0) FROM {table}"))?;
            }
        }
    }
    Ok(Info {
        schema,
        file_bytes,
        wal_bytes: file_len(&sidecar(db, "-wal")),
        reclaimable,
    })
}

/// Migrate and `VACUUM` one database under its entry lock, then check on disk that the file really shrank.
fn apply_db(db: &Path) -> Result<Value> {
    ensure!(db.is_file(), "the database was removed");
    let _lock = lock_entry(db)?;
    refuse_linked_db(db)?;
    ensure!(db.is_file(), "the database was removed");
    let info = inspect(db)?;
    let mut row = info.row();
    // A write-ahead log may hold a schema the main file does not show yet, so only a settled database is skipped.
    if matches!(info.status(), "unsupported_schema" | "up_to_date") && info.wal_bytes == 0 {
        row["reclaimed_bytes"] = json!(0);
        return Ok(row);
    }
    let before = info.file_bytes + info.wal_bytes;
    let c = crate::app::open(db, true)?;
    // `VACUUM` builds its copy in the temp store: a file, not memory, for a large corpus. No mapping of our own.
    c.execute_batch("PRAGMA temp_store=FILE; PRAGMA mmap_size=0; VACUUM;")?;
    let busy: i64 = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    let number = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0).map(i64::unsigned_abs));
    let expected = number("PRAGMA page_count")?.saturating_mul(number("PRAGMA page_size")?);
    drop(c);
    let (main, wal) = (file_len(db), file_len(&sidecar(db, "-wal")));
    // `VACUUM` succeeding says nothing about the file: a reader's snapshot stops the checkpoint, and on Windows a
    // reader's memory map stops the truncation with no error from SQLite.
    let status = if busy != 0 {
        "blocked_by_reader"
    } else if main > expected {
        "not_truncated"
    } else {
        "compacted"
    };
    row["status"] = json!(status);
    row["file_bytes_after"] = json!(main);
    row["wal_bytes_after"] = json!(wal);
    if status == "compacted" {
        row["reclaimed_bytes"] = json!(before.saturating_sub(main + wal));
    } else {
        row["reclaimed_bytes"] = json!(0);
        row["advice"] = json!(BLOCKED_ADVICE);
    }
    Ok(row)
}

fn pages_row(db: &Path, dir: &Path, apply: bool) -> Result<Value> {
    if !cfg!(windows) {
        return Ok(json!({"status": "unsupported"}));
    }
    if let Err(e) = refuse_linked_tree(dir) {
        return Ok(json!({"status": "refused", "error": format!("{e:#}")}));
    }
    // A marked folder can still hold unmarked files, so `--apply` runs over it again.
    let marked = is_compressed(dir);
    if apply {
        ensure!(db.is_file(), "the database was removed");
        let _lock = lock_entry(db)?;
        ensure!(db.is_file(), "the database was removed");
        // Again under the lock: a crawl may have swapped the folder.
        refuse_linked_tree(dir)?;
        compress_tree(dir)?;
    }
    let status = match (marked, apply) {
        (true, _) => "already_compressed",
        (false, true) => "compressed",
        (false, false) => "eligible",
    };
    Ok(json!({"status": status}))
}

/// Refuse a folder that is, or holds, a symlink or reparse point: `compact.exe` would follow it out of the cache.
fn refuse_linked_tree(dir: &Path) -> Result<()> {
    footnote_core::no_links(dir).with_context(|| dir.display().to_string())?;
    ensure!(dir.is_dir(), "{} is not a folder", dir.display());
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = std::fs::symlink_metadata(&path)?;
        ensure!(
            !footnote_core::is_link_meta(&meta),
            "{}: symlinks/reparse points are not allowed",
            path.display()
        );
        if meta.is_dir() {
            refuse_linked_tree(&path)?;
        }
    }
    Ok(())
}

/// Whether `path` carries the NTFS compression attribute (never outside Windows).
fn is_compressed(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        std::fs::symlink_metadata(path).is_ok_and(|m| m.file_attributes() & 0x800 != 0)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Set the NTFS `/c` (LZNT1) attribute on `dir` and everything in it. Contents, logical sizes and modification times
/// stay as they are, and files written there later are compressed too.
#[cfg(windows)]
fn compress_tree(dir: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let system = std::env::var_os("SystemRoot").context("SystemRoot is not set")?;
    let mut recurse = std::ffi::OsString::from("/s:");
    recurse.push(dir);
    let out = std::process::Command::new(PathBuf::from(system).join("System32\\compact.exe"))
        .args(["/c", "/q"])
        .arg(recurse)
        .stdin(std::process::Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()?;
    // The volume may not support compression (ReFS, FAT, clusters over 4 KiB): check what was set, not only the exit.
    ensure!(
        out.status.success() && is_compressed(dir),
        "NTFS compression failed for {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout).trim()
    );
    Ok(())
}

#[cfg(not(windows))]
fn compress_tree(_dir: &Path) -> Result<()> {
    bail!("NTFS compression is Windows only")
}

/// A crawl builds a sibling of `.pages` and renames it into place, so the new folder takes the old one's compression
/// before any page is written. Best effort: a crawl never fails for this.
pub(crate) fn keep_compression(pages: &Path, pages_part: &Path) {
    if !is_compressed(pages) {
        return;
    }
    let done = std::fs::create_dir_all(pages_part)
        .map_err(anyhow::Error::from)
        .and_then(|()| compress_tree(pages_part));
    if let Err(e) = done {
        eprintln!("footnote: pages are no longer compressed: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::super::{PathBuf, cache_db_path};
    use super::*;
    use std::collections::BTreeMap;

    /// A cached corpus downgraded to the schema v5 layout: FTS5 keeping its own copy of every chunk.
    fn v5_corpus(state: &Path, site: &str) -> PathBuf {
        let db = cache_db_path(state, site, "1.0");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let c = crate::app::open(&db, true).unwrap();
        c.execute_batch(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(1,'','a.md','h1',1,'indexed','md');
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<400)
             INSERT INTO chunks(source_id,heading,page,line,text)
             SELECT 1,'H'||i,NULL,i,'needle '||i||' '||hex(randomblob(1500)) FROM n;
             DROP TRIGGER chunks_ai; DROP TRIGGER chunks_ad; DROP TRIGGER chunks_au; DROP TRIGGER sources_status_au;
             DROP TABLE search_fts; DROP VIEW search_fts_content;
             CREATE VIRTUAL TABLE search_fts USING fts5(text,heading, tokenize='unicode61 remove_diacritics 2');
             INSERT INTO search_fts(rowid,text,heading) SELECT id,text,heading FROM chunks;
             ALTER TABLE chunks DROP COLUMN title;
             PRAGMA user_version=5;
             VACUUM;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
        db
    }

    fn counts(db: &Path) -> (i64, i64, i64) {
        let c = rusqlite::Connection::open(db).unwrap();
        let one = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        (
            one("PRAGMA user_version"),
            one("SELECT count(*) FROM chunks"),
            one("SELECT count(*) FROM search_fts WHERE search_fts MATCH 'needle'"),
        )
    }

    fn size(path: &Path) -> u64 {
        std::fs::metadata(path).map_or(0, |m| m.len())
    }

    /// Every file under `dir` with its bytes and modification time.
    fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)> {
        let mut out = BTreeMap::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(snapshot(&path));
            } else {
                let modified = path.metadata().unwrap().modified().unwrap();
                out.insert(path.clone(), (std::fs::read(&path).unwrap(), modified));
            }
        }
        out
    }

    fn pages(db: &Path) -> PathBuf {
        let dir = db.with_extension("pages");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.md"), "# A\n\nrepeated text. ".repeat(2000)).unwrap();
        dir
    }

    #[test]
    fn dry_run_reports_and_writes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let db = v5_corpus(&state, "demo");
        pages(&db);
        let before = snapshot(t.path());

        for ntfs in [false, true] {
            let out = compact(&state, false, ntfs).unwrap();
            assert_eq!(out["dry_run"], true, "{out}");
            let row = &out["databases"][0];
            assert_eq!(row["schema"], 5, "{out}");
            assert_eq!(row["status"], "needs_migration", "{out}");
            // The FTS copy of 400 chunks of 3 KB.
            assert!(
                row["reclaimable_bytes"].as_u64().unwrap() > 1_000_000,
                "{out}"
            );
            let expected = if cfg!(windows) {
                "eligible"
            } else {
                "unsupported"
            };
            assert_eq!(out["pages"][0]["status"], expected, "{out}");
        }
        assert_eq!(snapshot(t.path()), before);
    }

    #[test]
    fn apply_migrates_v5_and_shrinks_the_file_keeping_every_chunk() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db = v5_corpus(state, "demo");
        let size_before = size(&db);
        assert_eq!(counts(&db), (5, 400, 400));

        let out = compact(state, true, false).unwrap();
        let row = &out["databases"][0];
        assert_eq!(row["status"], "compacted", "{out}");
        assert!(size(&db) < size_before, "{size_before}: {out}");
        assert_eq!(row["file_bytes_after"], size(&db), "{out}");
        assert!(out["reclaimed_bytes"].as_u64().unwrap() > 0, "{out}");
        assert_eq!(counts(&db), (6, 400, 400));

        let again = compact(state, true, false).unwrap();
        assert_eq!(again["databases"][0]["status"], "up_to_date", "{again}");
    }

    #[test]
    fn a_reader_with_an_open_snapshot_is_reported_not_counted() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db = v5_corpus(state, "demo");
        let reader = rusqlite::Connection::open(&db).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM chunks;")
            .unwrap();

        let out = compact(state, true, false).unwrap();
        let row = &out["databases"][0];
        assert_eq!(row["status"], "blocked_by_reader", "{out}");
        assert_eq!(row["reclaimed_bytes"], 0, "{out}");
        assert_eq!(out["reclaimed_bytes"], 0, "{out}");
        assert!(row["advice"].as_str().unwrap().contains("daemon"), "{out}");
        let size_blocked = size(&db);
        drop(reader);

        // The reader's close lets the file shrink; a second run then has nothing left to block it.
        let retry = compact(state, true, false).unwrap();
        let status = &retry["databases"][0]["status"];
        assert!(status == "compacted" || status == "up_to_date", "{retry}");
        assert!(size(&db) < size_blocked, "{retry}");
        assert_eq!(counts(&db), (6, 400, 400));
    }

    /// Windows refuses to truncate a mapped file, and SQLite ignores that error: an idle reader with `mmap_size` set
    /// makes `VACUUM` succeed while the file keeps its size.
    #[cfg(windows)]
    #[test]
    fn an_idle_mmap_reader_is_reported_as_not_truncated() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db = v5_corpus(state, "demo");
        let reader = rusqlite::Connection::open(&db).unwrap();
        reader
            .execute_batch("PRAGMA mmap_size=67108864; SELECT sum(length(text)) FROM chunks;")
            .unwrap();
        let size_before = size(&db);

        let out = compact(state, true, false).unwrap();
        let row = &out["databases"][0];
        assert_eq!(row["status"], "not_truncated", "{out}");
        assert_eq!(row["reclaimed_bytes"], 0, "{out}");
        assert!(size(&db) >= size_before, "{out}");
    }

    #[test]
    fn ntfs_compression_keeps_content_size_and_time() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state with space");
        let db = v5_corpus(&state, "demo");
        let dir = pages(&db);
        let before = snapshot(&dir);

        let out = compact(&state, true, true).unwrap();
        assert_eq!(snapshot(&dir), before, "{out}");
        if cfg!(windows) {
            assert_eq!(out["pages"][0]["status"], "compressed", "{out}");
            assert!(
                is_compressed(&dir) && is_compressed(&dir.join("a.md")),
                "{out}"
            );
            // A crawl replaces the folder by a sibling: it takes the attribute along, and so do its files.
            let part = db.with_extension("pages.part");
            keep_compression(&dir, &part);
            std::fs::write(part.join("b.md"), "new").unwrap();
            assert!(is_compressed(&part) && is_compressed(&part.join("b.md")));
            let again = compact(&state, true, true).unwrap();
            assert_eq!(again["pages"][0]["status"], "already_compressed", "{again}");
        } else {
            assert_eq!(out["pages"][0]["status"], "unsupported", "{out}");
        }
    }

    #[test]
    fn linked_pages_and_databases_are_refused() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let db = v5_corpus(&state, "demo");
        let outside = t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("x.md"), "outside").unwrap();
        let link = |at: &Path| {
            #[cfg(windows)]
            let ok = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(at)
                .arg(&outside)
                .output()
                .is_ok_and(|o| o.status.success());
            #[cfg(unix)]
            let ok = std::os::unix::fs::symlink(&outside, at).is_ok();
            assert!(ok, "failed to link {}", at.display());
        };
        // A link below `.pages`, and a database path that is a link.
        let dir = pages(&db);
        link(&dir.join("sub"));
        let linked_db = cache_db_path(&state, "demo", "2.0");
        link(&linked_db);

        assert!(refuse_linked_db(&linked_db).is_err());
        let out = compact(&state, true, true).unwrap();
        assert_eq!(out["databases"].as_array().unwrap().len(), 1, "{out}");
        assert_eq!(out["databases"][0]["version"], "1.0", "{out}");
        if cfg!(windows) {
            assert_eq!(out["pages"][0]["status"], "refused", "{out}");
        }
        assert!(!is_compressed(&outside.join("x.md")), "{out}");
    }

    #[test]
    fn linked_journal_and_missing_db_are_refused_without_creating_lock() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let db = v5_corpus(&state, "demo");
        let outside = t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let journal = sidecar(&db, "-journal");
        #[cfg(windows)]
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&journal)
            .arg(&outside)
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let ok = std::os::unix::fs::symlink(&outside, &journal).is_ok();
        assert!(ok, "failed to link {}", journal.display());

        assert!(refuse_linked_db(&db).is_err());
        assert!(inspect(&db).is_err());
        let out = compact(&state, true, false).unwrap();
        assert_eq!(out["databases"][0]["status"], "refused", "{out}");

        let missing_dir = state.join("docs").join("gone");
        let missing_db = missing_dir.join("1.0.db");
        let err = apply_db(&missing_db).unwrap_err();
        assert!(
            err.to_string().contains("the database was removed"),
            "{err}"
        );
        assert!(
            !missing_dir.exists(),
            "apply_db must not create orphan dir or .lock for missing DB"
        );
        assert!(!missing_db.with_extension("lock").exists());
    }
}
