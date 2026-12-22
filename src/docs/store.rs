use super::{
    Context, Ordering, Path, PathBuf, Result, Value, bail, ensure, find, json, with_queue,
};

/// A path component made of `[a-z0-9._-]` only and never starting with a dot, so it cannot climb out of the docs folder.
pub(crate) fn safe(what: &str, raw: &str) -> Result<String> {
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
    let mut out: Vec<(String, String, PathBuf)> = Vec::new();
    for site in std::fs::read_dir(root(state))
        .into_iter()
        .flatten()
        .flatten()
    {
        for f in std::fs::read_dir(site.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let p = f.path();
            if let Some(v) = p
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".db"))
            {
                out.push((site.file_name().to_string_lossy().into(), v.to_string(), p));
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

pub(crate) fn remove_sqlite_files(db: &Path) {
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", db.display()));
    }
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
        std::fs::rename(pages_old, pages)?;
    }
    Ok(())
}

fn remove_dir_if_present(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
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
            std::fs::rename(pages_old, pages)?;
        }
    }
    remove_sqlite_files(part);
    let _ = crate::lexical::remove_orphan(part);
    Ok(())
}

pub(crate) fn remove_db_files(db: &Path) {
    remove_sqlite_files(db);
    let _ = crate::lexical::remove_orphan(db);
    let _ = std::fs::remove_file(licence_sidecar(db));
    let _ = std::fs::remove_file(db.with_extension("install.lock"));
    let _ = std::fs::remove_dir_all(db.with_extension("pages"));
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
    let mut dropped = Vec::new();
    for (i, (site, version, db)) in all.iter().enumerate() {
        if all.get(i + 1).is_some_and(|n| &n.0 == site) {
            {
                let _lock = lock_entry(db)?;
                remove_db_files(db);
            }
            dropped.push(db.clone());
            removed.push(json!({"site": site, "version": version}));
        }
    }
    if !dropped.is_empty() {
        let _ = with_queue(state, |q| q.retain(|e| !dropped.contains(&e.1)));
    }
    // Under the corpora lock, and only when a version left: a broken list is reported, never replaced by `[]`.
    find::unregister(state, &dropped)?;
    Ok(json!({"removed": removed}))
}

/// Delete one cached doc site (all versions, or only `--version`) and unregister it from `corpora`.
pub fn remove(state: &Path, site: &str, version: Option<&str>) -> Result<Value> {
    let site_safe = safe("site", site)?;
    let ver_safe = version.map(|v| safe("version", v)).transpose()?;
    let all = entries(state);
    let mut removed = Vec::new();
    let mut dropped = Vec::new();
    for (s, v, db) in all {
        if s == site_safe && ver_safe.as_ref().is_none_or(|want| v == *want) {
            dropped.push(db);
            removed.push(json!({"site": s, "version": v}));
        }
    }
    if dropped.is_empty() {
        match ver_safe {
            Some(v) => bail!("{site_safe}@{v} is not in the docs cache (see `footnote docs list`)"),
            None => bail!("{site_safe} is not in the docs cache (see `footnote docs list`)"),
        }
    }
    let _ = with_queue(state, |q| q.retain(|e| !dropped.contains(&e.1)));
    for db in &dropped {
        {
            let _lock = lock_entry(db)?;
            remove_db_files(db);
        }
    }
    let _ = std::fs::remove_dir(root(state).join(&site_safe));
    find::unregister(state, &dropped)?;
    Ok(json!({"removed": removed, "count": removed.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        remove_db_files(&db);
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
}
