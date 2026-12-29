use super::{
    Context, Ordering, Path, PathBuf, Result, Value, bail, ensure, find, json, with_queue,
};

use footnote_core::is_valid_npm_part as npm_site_part;

fn scoped_npm_site(raw: &str) -> Option<String> {
    let tail = raw.strip_prefix('@')?;
    if let Some((scope, package)) = tail.split_once('/') {
        if raw.len() > 214 || !npm_site_part(scope) || !npm_site_part(package) {
            return None;
        }
        // Keep the scope boundary in the filename. Mixed-case legacy npm names need a case-sensitive
        // identity on Windows too, and the digest stays within the filesystem's component length limit.
        return Some(if raw.bytes().any(|b| b.is_ascii_uppercase()) {
            format!("@+{}-npm", footnote_core::hash(raw.as_bytes()))
        } else {
            format!("@{scope}+{package}-npm")
        });
    }

    let (scope, package) = tail.strip_suffix("-npm")?.split_once('+')?;
    let digest =
        scope.is_empty() && package.len() == 64 && package.bytes().all(|b| b.is_ascii_hexdigit());
    (digest || (npm_site_part(scope) && npm_site_part(package))).then(|| raw.to_ascii_lowercase())
}

/// A safe path component. Scoped npm sites reserve `@` and `+`; other components use `[a-z0-9._-]`.
pub(crate) fn safe(what: &str, raw: &str) -> Result<String> {
    if matches!(what, "site" | "library")
        && let Some(site) = scoped_npm_site(raw.trim())
    {
        return Ok(site);
    }
    let s: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_start_matches('.').to_string();
    ensure!(!s.is_empty(), "{what} {raw:?} has no usable characters");
    Ok(s)
}

/// Path of the licence record kept beside a cached database.
pub(crate) fn licence_sidecar(db: &Path) -> PathBuf {
    db.with_extension("licence.json")
}

/// Numeric parts sort before text parts, each by value.
pub(crate) fn parts(v: &str) -> Vec<(bool, u64, String)> {
    v.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .map(|p| match p.parse::<u64>() {
            Ok(n) => (false, n, String::new()),
            Err(_) => (true, 0, p.to_string()),
        })
        .collect()
}

struct ParsedSemver<'a> {
    core: Vec<&'a str>,
    pre: Vec<&'a str>,
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

fn parse_idents(raw: &str) -> Option<Vec<&str>> {
    let idents: Vec<&str> = raw.split('.').collect();
    if idents
        .iter()
        .all(|s| !s.is_empty() && s.bytes().all(is_ident_byte))
    {
        Some(idents)
    } else {
        None
    }
}

fn parse_semver(raw: &str) -> Option<ParsedSemver<'_>> {
    let s = raw
        .strip_prefix(['v', 'V'])
        .filter(|rest| rest.as_bytes().first().is_some_and(u8::is_ascii_digit))
        .unwrap_or(raw);
    let (without_build, build) = match s.split_once('+') {
        Some((head, meta)) => (head, Some(meta)),
        None => (s, None),
    };
    if let Some(meta) = build {
        parse_idents(meta)?;
    }
    let (core_raw, pre_raw) = match without_build.split_once('-') {
        Some((head, tail)) => (head, Some(tail)),
        None => (without_build, None),
    };
    let core: Vec<&str> = core_raw.split('.').collect();
    if core.is_empty()
        || !core
            .iter()
            .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let pre = match pre_raw {
        Some(p) => parse_idents(p)?,
        None => Vec::new(),
    };
    Some(ParsedSemver { core, pre })
}

fn cmp_numeric(a: &str, b: &str) -> Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn cmp_prerelease_ident(a: &str, b: &str) -> Ordering {
    let a_num = a.bytes().all(|b| b.is_ascii_digit());
    let b_num = b.bytes().all(|b| b.is_ascii_digit());
    match (a_num, b_num) {
        (true, true) => cmp_numeric(a, b),
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => a.cmp(b),
    }
}

fn cmp_semver(a: &ParsedSemver<'_>, b: &ParsedSemver<'_>) -> Ordering {
    let core_len = a.core.len().max(b.core.len());
    for i in 0..core_len {
        let pa = a.core.get(i).copied().unwrap_or("0");
        let pb = b.core.get(i).copied().unwrap_or("0");
        match cmp_numeric(pa, pb) {
            Ordering::Equal => continue,
            ord => return ord,
        }
    }
    match (a.pre.is_empty(), b.pre.is_empty()) {
        (true, true) => Ordering::Equal,
        (false, true) => Ordering::Less,
        (true, false) => Ordering::Greater,
        (false, false) => {
            for (pa, pb) in a.pre.iter().zip(&b.pre) {
                match cmp_prerelease_ident(pa, pb) {
                    Ordering::Equal => continue,
                    ord => return ord,
                }
            }
            a.pre.len().cmp(&b.pre.len())
        }
    }
}

/// Compare version strings by SemVer 2.0.0 precedence; non-semver tags sort after semver versions.
pub(crate) fn compare(a: &str, b: &str) -> Ordering {
    match (parse_semver(a), parse_semver(b)) {
        (Some(sa), Some(sb)) => cmp_semver(&sa, &sb),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => parts(a).cmp(&parts(b)),
    }
}

pub(crate) fn root(state: &Path) -> PathBuf {
    state.join("docs")
}

/// Every `(site, version, db)` in the cache, oldest version first within a site.
pub(crate) fn entries(state: &Path) -> Vec<(String, String, PathBuf)> {
    let dir = root(state);
    footnote_core::stamped::get_or_load(&dir, |watch| {
        watch.path(&dir);
        footnote_core::no_links(&dir)?;
        Ok(scan_entries(&dir, watch))
    })
    .map(|found| (*found).clone())
    .unwrap_or_default()
}

/// [`entries`] read from disk. A listing that failed part way is returned as it is and not cached.
fn scan_entries(
    dir: &Path,
    watch: &mut footnote_core::stamped::Watch,
) -> Vec<(String, String, PathBuf)> {
    let mut out: Vec<(String, String, PathBuf)> = Vec::new();
    let sites = match std::fs::read_dir(dir) {
        Ok(sites) => Some(sites),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                watch.uncacheable();
            }
            None
        }
    };
    for site in sites.into_iter().flatten() {
        let Ok(site) = site else {
            watch.uncacheable();
            continue;
        };
        // Site names Footnote writes are ASCII (`safe`). A lossy copy of any other name could make two folders one site,
        // and `prune` would delete the database of one of them (#910).
        let Ok(name) = site.file_name().into_string() else {
            continue;
        };
        let site_path = site.path();
        // Only plain site directories hold versions; skip files, symlinks, and junctions.
        let Ok(ft) = site.file_type() else {
            watch.uncacheable();
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() || footnote_core::no_links(&site_path).is_err() {
            continue;
        }
        watch.path(&site_path);
        let Ok(files) = std::fs::read_dir(&site_path) else {
            watch.uncacheable();
            continue;
        };
        for f in files {
            let Ok(f) = f else {
                watch.uncacheable();
                continue;
            };
            let p = f.path();
            if let Some(v) = p
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".db"))
            {
                let Ok(ft) = f.file_type() else {
                    watch.uncacheable();
                    continue;
                };
                if ft.is_symlink() || !ft.is_file() {
                    continue;
                }
                out.push((name.clone(), v.to_string(), p));
            }
        }
    }
    out.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| compare(&a.1, &b.1))
            .then_with(|| a.1.cmp(&b.1))
    });
    out
}

/// The cache entry for a library (site) and an optional version, else its newest.
pub fn find_entry(
    state: &Path,
    library: &str,
    version: Option<&str>,
) -> Result<(String, String, PathBuf)> {
    let site = safe("library", library)?;
    let version = version.map(|v| safe("version", v)).transpose()?;
    entries(state)
        .into_iter()
        .rfind(|e| e.0 == site && version.as_ref().is_none_or(|v| &e.1 == v))
        .with_context(|| format!("{library} is not in the docs cache (see `footnote docs list`)"))
}

/// Cache path for a site and version that the caller has already validated.
pub(crate) fn cache_db_path(state: &Path, site: &str, version: &str) -> PathBuf {
    root(state).join(site).join(format!("{version}.db"))
}

fn ignore_missing(result: std::io::Result<()>, path: &Path) -> Result<()> {
    match result {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("delete {}", path.display()))
        }
        _ => Ok(()),
    }
}

pub(crate) fn remove_sqlite_files(db: &Path) -> Result<()> {
    for ext in ["", "-wal", "-shm", "-journal"] {
        let mut path = db.as_os_str().to_os_string();
        path.push(ext);
        let path = PathBuf::from(path);
        ignore_missing(std::fs::remove_file(&path), &path)?;
    }
    Ok(())
}

/// Fold the write-ahead log into `c`'s database file and leave WAL mode, so the database is one file (no `-wal`, no
/// `-shm`) that can be renamed or hashed once `c` is dropped.
pub(crate) fn checkpoint_to_single_file(c: &rusqlite::Connection) -> Result<()> {
    let (busy, log, checkpointed): (i64, i64, i64) =
        c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    ensure!(
        busy == 0 && log == checkpointed,
        "WAL checkpoint incomplete: busy={busy}, log={log}, checkpointed={checkpointed}"
    );
    let mode: String = c.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
    ensure!(
        mode.eq_ignore_ascii_case("delete"),
        "journal mode is {mode}, expected delete"
    );
    Ok(())
}

/// Undo a `--force` crawl that was killed between moving the old pages aside and swapping the new database in (#622).
/// The live database still describes `pages_old`, which is then the only copy of its pages: put it back. Once the swap
/// completed, `part` is gone and `pages_old` is leftover. The crawl creates `part` before it touches `pages`.
pub(crate) fn recover_interrupted_swap(part: &Path, pages: &Path, pages_old: &Path) -> Result<()> {
    if !pages_old.exists() {
        return Ok(());
    }
    if part.exists() || !pages.exists() {
        remove_dir_if_present(pages)?;
        footnote_core::state::rename_retrying(
            pages_old,
            pages,
            std::time::Duration::from_millis(250),
        )?;
    }
    Ok(())
}

fn remove_dir_if_present(dir: &Path) -> Result<()> {
    ignore_missing(std::fs::remove_dir_all(dir), dir)
}

pub(crate) fn rollback_part_and_pages(
    part: &Path,
    pages: &Path,
    pages_old: &Path,
    clean_pages: bool,
    had_pages: bool,
) -> Result<()> {
    // The part file marks the swap as unfinished: it goes only once the old pages are back.
    if clean_pages {
        remove_dir_if_present(pages)?;
        if had_pages {
            footnote_core::state::rename_retrying(
                pages_old,
                pages,
                std::time::Duration::from_millis(250),
            )?;
        }
    }
    remove_sqlite_files(part)?;
    let _ = crate::lexical::remove_orphan(part);
    Ok(())
}

fn remove_db_files(db: &Path) -> Result<()> {
    remove_sqlite_files(db)?;
    crate::lexical::remove_orphan(db)?;
    for path in [licence_sidecar(db), db.with_extension("install.lock")] {
        ignore_missing(std::fs::remove_file(&path), &path)?;
    }
    remove_dir_if_present(&db.with_extension("pages"))
}

fn remove_entry(state: &Path, db: &PathBuf) -> Result<()> {
    // Same lock order as add: entry first, then the corpus list. Release the entry only after unregistering.
    let _lock = lock_entry(db)?;
    remove_db_files(db)?;
    let _ = with_queue(state, |q| q.retain(|e| e.1 != *db));
    find::unregister(state, std::slice::from_ref(db))
}

/// Exclusive per-`(site, version)` lock guarding `add`, `refresh`, `remove`, `reindex`, and `miss::rescue`.
pub(crate) fn lock_entry(db: &Path) -> Result<std::fs::File> {
    let lock_path = db.with_extension("lock");
    footnote_core::no_links(&lock_path)?;
    if let Some(parent) = lock_path.parent() {
        footnote_core::state::ensure_private_dir(parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    lock.lock()?;
    Ok(lock)
}

/// Delete every version older than the newest of its site, and drop it from the corpora list.
pub fn prune(state: &Path) -> Result<Value> {
    let all = entries(state);
    let mut removed = Vec::new();
    for (i, (site, version, db)) in all.iter().enumerate() {
        if all.get(i + 1).is_some_and(|n| &n.0 == site) {
            remove_entry(state, db)?;
            removed.push(json!({"site": site, "version": version}));
        }
    }
    Ok(json!({"removed": removed}))
}

/// Delete one cached doc site (all versions, or only `--version`) and unregister it from `corpora`.
pub fn remove(state: &Path, site: &str, version: Option<&str>) -> Result<Value> {
    let site_safe = safe("site", site)?;
    let ver_safe = version.map(|v| safe("version", v)).transpose()?;
    let all = entries(state);
    let mut removed = Vec::new();
    for (s, v, db) in all {
        if s == site_safe && ver_safe.as_ref().is_none_or(|want| v == *want) {
            remove_entry(state, &db)?;
            removed.push(json!({"site": s, "version": v}));
        }
    }
    if removed.is_empty() {
        match ver_safe {
            Some(v) => bail!("{site_safe}@{v} is not in the docs cache (see `footnote docs list`)"),
            None => bail!("{site_safe} is not in the docs cache (see `footnote docs list`)"),
        }
    }
    let _ = std::fs::remove_dir(root(state).join(&site_safe));
    Ok(json!({"removed": removed, "count": removed.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_npm_sites_keep_the_scope_boundary_and_round_trip() {
        let t = tempfile::tempdir().unwrap();
        let names = [
            "@foo/bar-baz",
            "@foo-bar/baz",
            "@foo/bar-baz-npm",
            "@Foo/bar-baz",
            "@foo/bar~baz",
        ];
        let mut sites = std::collections::BTreeSet::new();
        for (i, name) in names.into_iter().enumerate() {
            let site = safe("site", name).unwrap();
            assert!(sites.insert(site.clone()), "{name} collided at {site}");
            assert_eq!(safe("site", &site).unwrap(), site);
            let db = cache_db_path(t.path(), &site, "latest");
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            std::fs::write(&db, i.to_string()).unwrap();
            assert_eq!(find_entry(t.path(), name, None).unwrap().2, db);
        }
    }

    /// #910: a lossy site name would make two folders one site, and `prune` would delete the database of one of them.
    #[cfg(windows)]
    #[test]
    fn prune_keeps_databases_under_site_folders_that_are_not_unicode() {
        use std::{ffi::OsString, os::windows::ffi::OsStringExt};
        let dir = tempfile::tempdir().unwrap();
        let dbs: Vec<PathBuf> = [(0xD800_u16, "1.db"), (0xD801, "2.db")]
            .into_iter()
            .map(|(unit, name)| {
                let site = root(dir.path()).join(OsString::from_wide(&[u16::from(b'a'), unit]));
                std::fs::create_dir_all(&site).unwrap();
                let db = site.join(name);
                std::fs::write(&db, b"db").unwrap();
                db
            })
            .collect();
        prune(dir.path()).unwrap();
        assert!(dbs.iter().all(|db| db.is_file()));
    }

    #[test]
    fn unsuccessful_delete_keeps_the_corpus_registered() {
        for prune_old in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let state = t.path();
            let db = cache_db_path(state, "demo", "1");
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            std::fs::write(&db, b"corpus").unwrap();
            // Deleting a directory with remove_file fails on every supported OS.
            let mut wal = db.as_os_str().to_os_string();
            wal.push("-wal");
            let wal = PathBuf::from(wal);
            std::fs::create_dir_all(&wal).unwrap();
            find::register(state, &db).unwrap();
            std::fs::write(cache_db_path(state, "demo", "2"), b"newer").unwrap();

            let err = if prune_old {
                prune(state)
            } else {
                remove(state, "demo", Some("1"))
            };
            assert!(err.is_err(), "prune_old={prune_old}");
            assert!(wal.is_dir());
            assert_eq!(find::corpora(state), [db]);
        }
    }

    #[test]
    fn unsuccessful_pages_delete_keeps_the_corpus_registered() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db = cache_db_path(state, "demo", "1");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::write(&db, b"corpus").unwrap();
        let pages = db.with_extension("pages");
        std::fs::write(&pages, b"a file where a directory is expected").unwrap();
        find::register(state, &db).unwrap();

        assert!(remove(state, "demo", None).is_err());
        assert!(pages.is_file());
        assert_eq!(find::corpora(state), [db]);
    }

    #[test]
    fn remove_and_prune_hold_the_entry_lock_through_unregister() {
        use std::{
            fs, thread,
            time::{Duration, Instant},
        };

        for prune_old in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let state = t.path().join("state");
            let pages = t.path().join("pages");
            fs::create_dir(&pages).unwrap();
            fs::write(
                pages.join("guide.md"),
                "# Guide\n\nRebuilt documentation.\n",
            )
            .unwrap();
            let db = cache_db_path(&state, "demo", "1");
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            fs::write(&db, b"old corpus").unwrap();
            fs::write(cache_db_path(&state, "demo", "2"), b"newer").unwrap();
            find::register(&state, &db).unwrap();

            // Stop the removal between file deletion and the corpus list update.
            let corpora_lock = fs::OpenOptions::new()
                .write(true)
                .open(state.join(".corpora.json.lock"))
                .unwrap();
            corpora_lock.lock().unwrap();
            let remove_state = state.clone();
            let remover = thread::spawn(move || {
                if prune_old {
                    prune(&remove_state)
                } else {
                    remove(&remove_state, "demo", Some("1"))
                }
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while db.exists() {
                assert!(Instant::now() < deadline, "timed out waiting for deletion");
                thread::sleep(Duration::from_millis(5));
            }

            let add_state = state.clone();
            let (started, adding) = std::sync::mpsc::channel();
            let adder = thread::spawn(move || {
                let entry_lock = fs::OpenOptions::new()
                    .write(true)
                    .open(cache_db_path(&add_state, "demo", "1").with_extension("lock"))
                    .unwrap();
                let result = entry_lock.try_lock();
                drop(entry_lock);
                started.send(result).unwrap();
                super::super::add_keyword(
                    &add_state,
                    &super::super::Add {
                        url: None,
                        from: Some(&pages),
                        site: Some("demo"),
                        version: Some("1"),
                        max_pages: 10,
                        models: &[],
                        no_embed: true,
                        force: false,
                    },
                )
            });
            let lock_result = adding.recv_timeout(Duration::from_secs(10)).unwrap();
            drop(corpora_lock);

            assert!(matches!(lock_result, Err(fs::TryLockError::WouldBlock)));
            assert_eq!(
                remover.join().unwrap().unwrap()["removed"][0]["version"],
                "1"
            );
            assert_eq!(adder.join().unwrap().unwrap()["reused"], false);
            assert!(db.is_file());
            assert_eq!(find::corpora(&state), [db]);
        }
    }

    #[test]
    fn checkpoint_rejects_an_open_read_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docs.db");
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE pages (id INTEGER); INSERT INTO pages VALUES (1);").unwrap();
        writer.busy_timeout(std::time::Duration::ZERO).unwrap();
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN; SELECT * FROM pages;").unwrap();
        writer
            .execute_batch("INSERT INTO pages VALUES (2);")
            .unwrap();

        let error = checkpoint_to_single_file(&writer).unwrap_err();
        assert!(error.to_string().contains("checkpoint"), "{error}");
        drop(reader);
        checkpoint_to_single_file(&writer).unwrap();
    }

    #[test]
    fn rollback_keeps_the_part_marker_when_the_old_pages_cannot_be_restored() {
        let t = tempfile::tempdir().unwrap();
        let part = t.path().join("site.db.part");
        let pages = t.path().join("site.pages");
        let pages_old = t.path().join("site.pages.old"); // missing: the rename fails
        std::fs::write(&part, b"part").unwrap();
        std::fs::create_dir_all(&pages).unwrap();
        assert!(rollback_part_and_pages(&part, &pages, &pages_old, true, true).is_err());
        assert!(part.exists(), "the swap must stay marked unfinished");
    }

    #[test]
    fn remove_db_files_cleans_install_lock() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("1.0.db");
        std::fs::write(&db, b"db").unwrap();
        let lock = db.with_extension("install.lock");
        std::fs::write(&lock, b"").unwrap();
        remove_db_files(&db).unwrap();
        assert!(
            !lock.exists(),
            ".install.lock must be removed by remove_db_files"
        );
    }

    #[test]
    fn compare_follows_semver_prerelease_precedence() {
        let ordered = [
            "1.0.0-1",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0-rc.2",
            "1.0.0",
            "1.0.1-alpha.1",
            "1.0.1",
            "1.2",
            "1.10.0",
            "9.2",
            "10.0",
            "latest",
            "main",
        ];
        for (i, a) in ordered.iter().enumerate() {
            assert_eq!(compare(a, a), Ordering::Equal, "{a} == {a}");
            for b in &ordered[i + 1..] {
                assert_eq!(compare(a, b), Ordering::Less, "{a} < {b}");
                assert_eq!(compare(b, a), Ordering::Greater, "{b} > {a}");
            }
        }

        assert_eq!(compare("v1.0.0-rc.1", "v1.0.0"), Ordering::Less);
        assert_eq!(compare("v1.0.0-rc.1", "1.0.0"), Ordering::Less);
        assert_eq!(compare("1.0.0-rc.1", "v1.0.0"), Ordering::Less);
        assert_eq!(compare("v1.0.0", "1.0.0"), Ordering::Equal);

        assert_eq!(compare("1.0.0+build.1", "1.0.0+build.2"), Ordering::Equal);
        assert_eq!(compare("1.0.0+build.1", "1.0.0"), Ordering::Equal);
        assert_eq!(
            compare("1.0.0-alpha+001", "1.0.0+20130313144700"),
            Ordering::Less
        );
        assert_eq!(
            compare("1.0.0-beta+exp.sha.5114f85", "1.0.0-rc.1+b1"),
            Ordering::Less
        );

        assert_eq!(compare("10.0", "-v1"), Ordering::Less);
        assert_eq!(compare("1.0.0-rc_1", "1.0.0"), Ordering::Less);
        assert_eq!(compare("1.0.0", "1.0.0-"), Ordering::Less);
        assert_eq!(compare("1.0.0", "1.0.0-a..b"), Ordering::Less);
    }

    #[test]
    fn compare_numeric_segments_handle_short_and_large_numbers() {
        assert_eq!(compare("1.2.0-rc.1", "1.2"), Ordering::Less);
        assert_eq!(compare("1.2", "1.2.0"), Ordering::Equal);
        assert_eq!(compare("2.0.0-alpha", "2"), Ordering::Less);
        assert_eq!(
            compare(
                "1.0.0-999999999999999999999",
                "1.0.0-1000000000000000000000"
            ),
            Ordering::Less
        );
    }

    #[test]
    fn find_entry_and_prune_keep_stable_over_prereleases() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let dir = root(state).join("acme");
        std::fs::create_dir_all(&dir).unwrap();
        for v in ["1.0.0", "1.0.0-rc.1", "1.0.0-alpha.1"] {
            std::fs::write(dir.join(format!("{v}.db")), b"db").unwrap();
        }

        let versions: Vec<String> = entries(state).into_iter().map(|e| e.1).collect();
        assert_eq!(versions, ["1.0.0-alpha.1", "1.0.0-rc.1", "1.0.0"]);

        let found = find_entry(state, "acme", None).unwrap();
        assert_eq!(found.1, "1.0.0");

        let pruned = prune(state).unwrap();
        let removed: Vec<&str> = pruned["removed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["version"].as_str().unwrap())
            .collect();
        assert_eq!(removed, ["1.0.0-alpha.1", "1.0.0-rc.1"]);
        assert!(dir.join("1.0.0.db").is_file());
        assert!(!dir.join("1.0.0-rc.1.db").exists());
        assert!(!dir.join("1.0.0-alpha.1.db").exists());
    }

    #[test]
    fn entries_tiebreaks_build_metadata_deterministically() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let dir = root(state).join("acme");
        std::fs::create_dir_all(&dir).unwrap();
        for v in ["1.0.0+build.2", "1.0.0+build.1", "1.0.0-rc.1+b9"] {
            std::fs::write(dir.join(format!("{v}.db")), b"db").unwrap();
        }

        let versions: Vec<String> = entries(state).into_iter().map(|e| e.1).collect();
        assert_eq!(
            versions,
            ["1.0.0-rc.1+b9", "1.0.0+build.1", "1.0.0+build.2"]
        );
    }

    #[test]
    fn remove_sqlite_files_removes_journal_alongside_wal_and_shm() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("1.0.db");
        let sidecars: Vec<PathBuf> = ["", "-wal", "-shm", "-journal"]
            .into_iter()
            .map(|ext| {
                let mut p = db.as_os_str().to_os_string();
                p.push(ext);
                let p = PathBuf::from(p);
                std::fs::write(&p, b"data").unwrap();
                p
            })
            .collect();
        remove_sqlite_files(&db).unwrap();
        for p in sidecars {
            assert!(!p.exists(), "{} must be removed", p.display());
        }
    }

    #[test]
    fn scan_entries_skips_symlinked_and_dir_db_entries() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let site = root(&state).join("real");
        std::fs::create_dir_all(&site).unwrap();
        std::fs::write(site.join("1.0.db"), b"db").unwrap();
        std::fs::create_dir_all(site.join("dir.db")).unwrap();

        let outside = t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_db = outside.join("outside.db");
        std::fs::write(&outside_db, b"secret").unwrap();
        let sym_db = site.join("sym.db");
        #[cfg(windows)]
        let sym_created = std::os::windows::fs::symlink_file(&outside_db, &sym_db).is_ok();
        #[cfg(unix)]
        let sym_created = std::os::unix::fs::symlink(&outside_db, &sym_db).is_ok();

        let found: Vec<(String, String)> = entries(&state)
            .into_iter()
            .map(|(s, v, _)| (s, v))
            .collect();
        assert_eq!(found, vec![("real".to_string(), "1.0".to_string())]);
        if sym_created {
            let _ = std::fs::remove_file(&sym_db);
        }
    }

    #[test]
    fn scan_entries_skips_symlinked_and_junctioned_site_dirs() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let real_site = root(&state).join("real");
        std::fs::create_dir_all(&real_site).unwrap();
        std::fs::write(real_site.join("1.0.db"), b"db").unwrap();

        let outside = t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("2.0.db"), b"db").unwrap();

        let linked_site = root(&state).join("linked");
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&linked_site)
            .arg(&outside)
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &linked_site).is_ok();
        assert!(linked, "failed to create linked site directory");

        #[cfg(windows)]
        let sym_site = root(&state).join("symlinked");
        #[cfg(windows)]
        let sym_created = std::os::windows::fs::symlink_dir(&outside, &sym_site).is_ok();

        let found: Vec<(String, String)> = entries(&state)
            .into_iter()
            .map(|(s, v, _)| (s, v))
            .collect();
        assert_eq!(found, vec![("real".to_string(), "1.0".to_string())]);

        #[cfg(windows)]
        {
            let _ = std::fs::remove_dir(&linked_site);
            if sym_created {
                let _ = std::fs::remove_dir(&sym_site);
            }
        }
        #[cfg(unix)]
        let _ = std::fs::remove_file(&linked_site);
    }
}
