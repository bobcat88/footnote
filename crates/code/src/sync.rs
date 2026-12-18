//! Keeping a project's code graph current without a full re-index (#416), and saying so when it is not (#415).
//!
//! A full build keeps, beside the graph, what the parser read from each file on its own (`FileFacts`, keyed by path and
//! content hash) and, for a compiler graph, each file's compiler document. A sync reads every candidate file again, takes the
//! facts of unchanged files from that store, extracts the changed ones, and runs the resolution across all files: in a parser
//! graph the result is the same graph a fresh parser build would write. In a compiler graph, files that changed (and files
//! whose links the change may move) take the parser's links, graded `resolved`, until the next precise build; every other
//! file keeps its compiler document. Both are written to a temporary file and renamed into place.
//!
//! The graph also records, for every file it read, its size, modification time and hash, and the modification time of every
//! folder that holds one. A query compares those with the disk (`check`): folder listings give each file's size and time, a
//! file whose stamp moved is hashed, and a folder whose time moved is listed for new files. Answers say what is out of date.
use crate::ts::{self, FactsCache, FileFacts, Seen};
use crate::{normalize_rel_path, scip};
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Shape of the sync tables and the facts store. A graph or store with another version is rebuilt, never read.
pub(crate) const SYNC_VERSION: &str = "1";
/// Facts depend on the extraction code, so a new Footnote build reads every file again once.
const FACTS_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "/1");
/// Shape of the stored compiler documents (`scip::Document` as JSON). Separate from `FACTS_VERSION`: a new release re-reads
/// parser facts but keeps the precise pass's documents, so its first sync does not re-parse every compiler file.
const COMPILER_VERSION: &str = "1";
/// In a compiler graph, a sync that would re-parse more than this share of the files (and at least `LARGE_MIN`) runs the full
/// build instead: the graph would be mostly parser links, and a branch switch is cheaper to rebuild than to patch.
const LARGE_SHARE: f64 = 0.25;
const LARGE_MIN: usize = 50;
/// How long a freshness check is reused inside one process (the MCP server answers many queries in a row).
const CHECK_TTL: Duration = Duration::from_millis(1500);
/// How long a clean check is reused across processes (`<graph>.fresh`): a full check costs about 9 ms on a 2,400-file
/// project, more than a CLI query itself. Agent edits drop it at once (the edit hook); an edit made outside an agent is
/// noticed at most this late.
const CLEAN_TTL_MS: i64 = 5000;
/// Paths listed per kind in an answer's `out_of_date`.
const LIST_PATHS: usize = 5;
/// Files without stored parser facts that a sync inside a query may still parse (about 10 ms each); with more, the sync goes
/// to the background (#420).
const INLINE_PARSE_MAX: usize = 32;
/// How long a sync waits for another connection holding the facts store: in the background, and inside a query.
const STORE_BUSY: Duration = Duration::from_secs(5);
const INLINE_BUSY: Duration = Duration::from_millis(200);
/// Cross-worktree/cross-clone content-addressed parser facts cache beside `<graph>.db`.
const GLOBAL_CACHE_FILE: &str = "shared.facts-cache";
const GLOBAL_CACHE_BUSY: Duration = Duration::from_millis(200);
const GLOBAL_CACHE_WRITE_BUSY: Duration = Duration::from_millis(500);
const GLOBAL_CACHE_MAX_ROWS: usize = 25_000;
const GLOBAL_CACHE_PRUNE_AT: usize = 27_500;
const GLOBAL_CACHE_MAX_MACROS: usize = 5_000;
const GLOBAL_CACHE_MACROS_PRUNE_AT: usize = 5_500;

/// Another process holds the database: wait for it, never delete it.
fn is_busy(e: &anyhow::Error) -> bool {
    e.downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
        .is_some_and(|c| {
            matches!(
                c,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
        })
}

fn read_blob(c: &Connection, sql: &str, p: &[&str]) -> Option<Vec<u8>> {
    count_queried(1);
    let mut stmt = c.prepare_cached(sql).ok()?;
    let out: Option<Vec<u8>> = stmt
        .query_row(rusqlite::params_from_iter(p), |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    if let Some(ref b) = out {
        count_bytes_read(b.len() as u64);
    }
    out
}

fn remove_sqlite_files(base: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut p = base.as_os_str().to_os_string();
        p.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

/// The parser facts store beside a graph: `<graph>.facts`, an SQLite file (not `.db`, so graph listings skip it).
#[must_use]
pub fn facts_path(db: &Path) -> PathBuf {
    db.with_extension("facts")
}

/// Shared cross-worktree/cross-clone parser facts cache beside `<graph>.db`, or `None` when disabled/unusable.
#[must_use]
pub fn global_facts_path(db: &Path) -> Option<PathBuf> {
    if std::env::var_os("FOOTNOTE_CODE_NO_GLOBAL_CACHE").is_some_and(|v| v == "1") {
        return None;
    }
    let parent = db.parent().filter(|p| !p.as_os_str().is_empty())?;
    Some(parent.join(GLOBAL_CACHE_FILE))
}

/// The lock that serialises builds and syncs of one graph: `<graph>.lock`.
#[must_use]
pub fn lock_path(db: &Path) -> PathBuf {
    db.with_extension("lock")
}

/// The non-blocking lock that serialises background `--precise-upgrade` runs for `<graph>`.
#[must_use]
pub fn precise_lock_path(db: &Path) -> PathBuf {
    db.with_extension("precise.lock")
}

fn open_lock_at(path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    Ok(std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

/// A held graph lock. Dropping it unlocks the file explicitly, then closes it: on Unix the lock belongs to the open file
/// description, so a closed handle alone leaves it held for as long as any process that inherited a copy of the descriptor
/// (a `git` another thread is spawning, between fork and exec) still has one; an explicit unlock ends it at once.
pub(crate) struct GraphLock(std::fs::File);

impl Drop for GraphLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Wait for the graph's lock: held for the whole of a build or sync, released when the guard is dropped (or the process ends).
pub(crate) fn lock(db: &Path) -> Result<GraphLock> {
    let f = open_lock_at(&lock_path(db))?;
    f.lock()?;
    Ok(GraphLock(f))
}

/// The graph's lock when nobody holds it, `None` while a build or sync runs.
pub(crate) fn try_lock(db: &Path) -> Result<Option<GraphLock>> {
    try_lock_at(&lock_path(db))
}

/// `try_lock`, asked again a few times a few milliseconds apart: `updating` takes the lock for an instant just to test it, so a
/// single refusal can come from a probe and not from a build or sync (#627). A real one outlasts these retries.
fn try_lock_settled(db: &Path) -> Result<Option<GraphLock>> {
    for _ in 0..3 {
        if let Some(lock) = try_lock(db)? {
            return Ok(Some(lock));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    try_lock(db)
}

/// Non-blocking lock for background precise upgrades (`precise.lock`); `None` when another upgrade is running.
pub(crate) fn try_lock_precise(db: &Path) -> Result<Option<GraphLock>> {
    try_lock_at(&precise_lock_path(db))
}

fn try_lock_at(path: &Path) -> Result<Option<GraphLock>> {
    let f = open_lock_at(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(GraphLock(f))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Whether a build or sync of this graph is running now.
#[must_use]
pub fn updating(db: &Path) -> bool {
    if !lock_path(db).is_file() {
        return false;
    }
    matches!(try_lock(db), Ok(None))
}

/// `2026-11-28T10:04:05Z` for seconds since 1970 (UTC, proleptic Gregorian calendar).
#[must_use]
pub fn iso_utc(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Files other than sources whose content changes how calls resolve: Rust crate manifests, TypeScript and JavaScript
/// configs, and the ignore files that decide which files are read.
pub(crate) fn is_input(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name == "Cargo.toml"
        || name == ts::IGNORE_FILE
        || name == ".gitignore"
        || ((name.starts_with("tsconfig") || name.starts_with("jsconfig"))
            && name.ends_with(".json"))
}

fn is_ignore_path(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name == ts::IGNORE_FILE || name == ".gitignore"
}

/// A file the graph tracks: a source the parser reads, or an input.
fn is_tracked_name(rel: &str) -> bool {
    match ts::lang_name(rel) {
        Some("cpp") => ts::cpp_plugin::language().is_some(),
        Some(_) => true,
        None => is_input(rel),
    }
}

/// The folders that hold `paths`, with every folder above them up to the root (`""`).
fn folders<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: HashSet<String> = HashSet::from([String::new()]);
    for p in paths {
        let mut cur = p;
        while let Some((dir, _)) = cur.rsplit_once('/') {
            if !out.insert(dir.to_string()) {
                break;
            }
            cur = dir;
        }
    }
    let mut v: Vec<String> = out.into_iter().collect();
    v.sort();
    v
}

/// Subfolders of `dirs` that hold nothing yet, so no listed file reaches them: git does not list an empty folder, and the
/// parent's time does not move when a file lands inside it. Dot and skipped folders stay out, as in every listing.
fn empty_folders(root: &Path, dirs: &[String]) -> Vec<String> {
    let known: HashSet<&str> = dirs.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(abs(root, d)) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if d.is_empty() {
                name.clone()
            } else {
                format!("{d}/{name}")
            };
            if e.file_type().is_ok_and(|t| t.is_dir())
                && !name.starts_with('.')
                && !ts::is_skipped_dir(&name)
                && !known.contains(rel.as_str())
                && std::fs::read_dir(root.join(&rel)).is_ok_and(|mut r| r.next().is_none())
            {
                out.push(rel);
            }
        }
    }
    out.sort();
    out
}

fn abs(root: &Path, rel: &str) -> PathBuf {
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    }
}

/// What a build saw before reading any source: the candidate files, the inputs with their stamps, and the folders.
pub(crate) struct Snapshot {
    pub all: Vec<String>,
    pub inputs: Vec<Seen>,
    pub dirs: Vec<(String, i64)>,
    /// When the stamps were taken (nanoseconds since 1970): a stamp this recent may hide a change made in the same clock tick.
    pub at: i64,
}

/// A file or folder whose stamp is within this of the moment it was taken is "racy" (git's term): a change in the same clock
/// tick would leave its time and size alone, so a check verifies it every time. Three seconds covers FAT's two-second clock.
const RACY_NS: i64 = 3_000_000_000;

impl Snapshot {
    /// List the project's files (git, else the ignore-aware walker), then stamp its folders and inputs.
    /// shortcut: a file added between the listing and the folder stamps is missed until its folder changes again; the window
    /// is the few milliseconds between the two, upgrade by listing twice if it ever matters.
    pub fn take(root: &Path) -> Snapshot {
        let at = footnote_core::now_ns();
        let all = ts::candidates(root);
        // Every folder that holds a listed file, tracked or not: a folder of docs gets its first source file later, and only
        // its own time moves then. Folders with nothing in them yet are stamped too (see `empty_folders`).
        let mut names = folders(all.iter().map(String::as_str));
        let empty = empty_folders(root, &names);
        names.extend(empty);
        let dirs = names
            .into_iter()
            .filter_map(|d| {
                let meta = std::fs::metadata(abs(root, &d)).ok()?;
                Some((d, ts::mtime_ns(&meta)))
            })
            .collect();
        let mut inputs: Vec<Seen> = all
            .iter()
            .filter(|p| is_input(p))
            .filter_map(|p| stamp_file(root, p))
            .collect();
        // The root's ignore files count even when git does not list them.
        for name in [ts::IGNORE_FILE, ".gitignore"] {
            if !inputs.iter().any(|s| s.path == name)
                && let Some(s) = stamp_file(root, name)
            {
                inputs.push(s);
            }
        }
        Snapshot {
            all,
            inputs,
            dirs,
            at,
        }
    }
}

/// Fast path when `check_now` proved no files were added/removed and no folder mtimes moved: reuse `stamps` and
/// `stamp_dirs` from the previous graph instead of spawning `git ls-files` and walking empty folders.
fn snapshot_from_stamps(root: &Path, old: &Old, before: &Freshness) -> Option<Snapshot> {
    if !before.tracked
        || !before.added.is_empty()
        || !before.missing.is_empty()
        || before.touched != 0
        || before.truncated.is_some()
        || before.edited.iter().any(|p| is_ignore_path(p))
    {
        return None;
    }
    let graph = old.graph.borrow();
    let c = graph.as_ref()?;
    if !stamps_usable(c) || meta(c, "parser_truncated").is_some() {
        return None;
    }
    let edited: HashSet<&str> = before.edited.iter().map(String::as_str).collect();
    let mut all = Vec::new();
    let mut inputs = Vec::new();
    {
        let mut q = c
            .prepare("SELECT path, size, mtime, sha256 FROM stamps ORDER BY path")
            .ok()?;
        let rows = q
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .ok()?;
        for row in rows {
            let (path, size, mtime, sha) = row.ok()?;
            if path.ends_with(".h") {
                return None;
            }
            if is_input(&path) || path == ts::IGNORE_FILE || path == ".gitignore" {
                if edited.contains(path.as_str()) {
                    if let Some(s) = stamp_file(root, &path) {
                        inputs.push(s);
                    }
                } else {
                    inputs.push(Seen {
                        path: path.clone(),
                        size: u64::try_from(size).unwrap_or(0),
                        mtime,
                        sha,
                    });
                }
            }
            all.push(path);
        }
    }
    let dirs: Vec<(String, i64)> = {
        let mut q = c
            .prepare("SELECT path, mtime FROM stamp_dirs ORDER BY path")
            .ok()?;
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok()?
            .collect::<rusqlite::Result<_>>()
            .ok()?
    };
    Some(Snapshot {
        all,
        inputs,
        dirs,
        at: footnote_core::now_ns(),
    })
}

/// A file's stamp: metadata first, then the content's hash (a change in between shows as a newer stamp later).
fn stamp_file(root: &Path, rel: &str) -> Option<Seen> {
    let path = root.join(rel);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    let bytes = read_regular(root, rel)?;
    Some(Seen {
        path: rel.to_string(),
        size: meta.len(),
        mtime: ts::mtime_ns(&meta),
        sha: footnote_core::hash(&bytes),
    })
}

pub(crate) fn hash_file(root: &Path, rel: &str) -> Option<String> {
    read_regular(root, rel).map(|b| footnote_core::hash(&b))
}

/// Larger files are never read by a sync (the parser itself stops at 1 MiB).
pub(crate) const MAX_READ: u64 = 16 << 20;

/// The bytes of `root/rel` when it is a regular file of at most `MAX_READ` reached through no link: a link to `/dev/zero`,
/// a FIFO or a folder swapped for a link outside the project reads as deleted, so a sync never blocks or fills memory.
fn read_regular(root: &Path, rel: &str) -> Option<Vec<u8>> {
    let mut path = root.to_path_buf();
    for part in rel.split('/') {
        path.push(part);
        if footnote_core::is_link(&path) {
            return None;
        }
    }
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_READ {
        return None;
    }
    use std::io::Read;
    let mut out = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    std::fs::File::open(&path)
        .ok()?
        .take(MAX_READ + 1)
        .read_to_end(&mut out)
        .ok()?;
    if out.len() as u64 <= MAX_READ {
        count_bytes_read(out.len() as u64);
        Some(out)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The facts store.

/// Best-effort content-addressed L2 cache (`shared.facts-cache`) shared across worktrees and clones.
struct GlobalCache {
    c: Connection,
}

impl GlobalCache {
    fn open(db: &Path) -> Option<Self> {
        let path = global_facts_path(db)?;
        if footnote_core::no_links(&path).is_err() {
            return None;
        }
        match Self::open_once(&path) {
            Ok(g) => Some(g),
            Err(e) if is_busy(&e) => None,
            Err(_) => {
                remove_sqlite_files(&path);
                if footnote_core::no_links(&path).is_err() {
                    return None;
                }
                Self::open_once(&path).ok()
            }
        }
    }

    fn open_once(path: &Path) -> Result<Self> {
        let c = Connection::open(path)?;
        c.busy_timeout(GLOBAL_CACHE_BUSY)?;
        c.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        let facts_ok = c
            .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .as_deref()
            == Some(FACTS_VERSION);
        if !facts_ok {
            c.execute_batch("DROP TABLE IF EXISTS facts; DROP TABLE IF EXISTS macros;")?;
        }
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS facts(
               lang TEXT NOT NULL, sha TEXT NOT NULL, fp TEXT NOT NULL,
               body BLOB NOT NULL, last_used INTEGER NOT NULL,
               PRIMARY KEY(lang, sha, fp)
             );
             CREATE INDEX IF NOT EXISTS facts_last_used ON facts(last_used);
             CREATE TABLE IF NOT EXISTS macros(
               sha TEXT NOT NULL PRIMARY KEY, body BLOB NOT NULL, last_used INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS macros_last_used ON macros(last_used);",
        )?;
        for probe in [
            "SELECT lang, sha, fp, body, last_used FROM facts LIMIT 0",
            "SELECT sha, body, last_used FROM macros LIMIT 0",
        ] {
            c.prepare(probe)?;
        }
        if !facts_ok {
            c.execute(
                "INSERT OR REPLACE INTO meta VALUES('version', ?1)",
                [FACTS_VERSION],
            )?;
        }
        Ok(Self { c })
    }

    fn facts(&self, lang: &str, sha: &str, fp: &str) -> Option<Vec<u8>> {
        read_blob(
            &self.c,
            "SELECT body FROM facts WHERE lang = ?1 AND sha = ?2 AND fp = ?3",
            &[lang, sha, fp],
        )
    }

    fn macros(&self, sha: &str) -> Option<Vec<u8>> {
        read_blob(&self.c, "SELECT body FROM macros WHERE sha = ?1", &[sha])
    }

    #[allow(dead_code)] // batched L2 lookup helper for callers that know multiple keys up front
    fn facts_batch<'a>(
        &self,
        keys: &[(&'a str, &'a str, &'a str)],
    ) -> HashMap<(&'a str, &'a str, &'a str), Vec<u8>> {
        let mut out = HashMap::new();
        if keys.is_empty() {
            return out;
        }
        let mut lookup: HashMap<String, Vec<(&'a str, &'a str, &'a str)>> = HashMap::new();
        for &(lang, sha, fp) in keys {
            lookup
                .entry(sha.to_string())
                .or_default()
                .push((lang, sha, fp));
        }
        let shas: Vec<&str> = lookup.keys().map(String::as_str).collect();
        for chunk in shas.chunks(500) {
            let Ok(json) = serde_json::to_string(chunk) else {
                continue;
            };
            let Ok(mut stmt) = self.c.prepare(
                "SELECT lang, sha, fp, body FROM facts WHERE sha IN (SELECT value FROM json_each(?1))",
            ) else {
                continue;
            };
            let Ok(rows) = stmt.query_map([json], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            }) else {
                continue;
            };
            for row in rows.flatten() {
                let (lang, sha, fp, body) = row;
                if let Some(cands) = lookup.get(&sha) {
                    for &k in cands {
                        if k.0 == lang && k.2 == fp {
                            out.insert(k, body.clone());
                        }
                    }
                }
            }
        }
        out
    }

    #[allow(dead_code)] // batched L2 lookup helper for callers that know multiple keys up front
    fn macros_batch<'a>(&self, shas: &[&'a str]) -> HashMap<&'a str, Vec<u8>> {
        let mut out = HashMap::new();
        if shas.is_empty() {
            return out;
        }
        let lookup: HashSet<&'a str> = shas.iter().copied().collect();
        for chunk in shas.chunks(500) {
            let Ok(json) = serde_json::to_string(chunk) else {
                continue;
            };
            let Ok(mut stmt) = self.c.prepare(
                "SELECT sha, body FROM macros WHERE sha IN (SELECT value FROM json_each(?1))",
            ) else {
                continue;
            };
            let Ok(rows) = stmt.query_map([json], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            }) else {
                continue;
            };
            for row in rows.flatten() {
                let (sha, body) = row;
                if let Some(&k) = lookup.get(sha.as_str()) {
                    out.insert(k, body);
                }
            }
        }
        out
    }

    fn prune_table(
        tx: &rusqlite::Transaction<'_>,
        table: &str,
        max_rows: usize,
        prune_at: usize,
    ) -> rusqlite::Result<()> {
        let count: i64 =
            tx.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
        let excess = usize::try_from(count).unwrap_or(0);
        if excess > prune_at {
            let drop_n = i64::try_from(excess - max_rows).unwrap_or(i64::MAX);
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE rowid IN (SELECT rowid FROM {table} ORDER BY last_used ASC LIMIT ?1)"
                ),
                [drop_n],
            )?;
        }
        Ok(())
    }

    fn commit(
        &mut self,
        facts: Vec<(&'static str, String, String, Vec<u8>)>,
        macros: Vec<(String, Vec<u8>)>,
        touched_facts: Vec<(&'static str, String, String)>,
        touched_macros: Vec<String>,
    ) -> Result<()> {
        if facts.is_empty()
            && macros.is_empty()
            && touched_facts.is_empty()
            && touched_macros.is_empty()
        {
            return Ok(());
        }
        self.c.busy_timeout(GLOBAL_CACHE_WRITE_BUSY)?;
        let now = footnote_core::now_secs_i64();
        let tx = self.c.transaction()?;
        if !facts.is_empty() {
            let mut add = tx.prepare(
                "INSERT OR REPLACE INTO facts(lang, sha, fp, body, last_used) VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for (lang, sha, fp, body) in facts {
                add.execute(params![lang, sha, fp, body, now])?;
            }
        }
        if !macros.is_empty() {
            let mut add = tx.prepare(
                "INSERT OR REPLACE INTO macros(sha, body, last_used) VALUES(?1, ?2, ?3)",
            )?;
            for (sha, body) in macros {
                add.execute(params![sha, body, now])?;
            }
        }
        if !touched_facts.is_empty() {
            let mut bump = tx.prepare(
                "UPDATE facts SET last_used = ?1 WHERE lang = ?2 AND sha = ?3 AND fp = ?4",
            )?;
            for (lang, sha, fp) in touched_facts {
                bump.execute(params![now, lang, sha, fp])?;
            }
        }
        if !touched_macros.is_empty() {
            let mut bump = tx.prepare("UPDATE macros SET last_used = ?1 WHERE sha = ?2")?;
            for sha in touched_macros {
                bump.execute(params![now, sha])?;
            }
        }
        Self::prune_table(&tx, "facts", GLOBAL_CACHE_MAX_ROWS, GLOBAL_CACHE_PRUNE_AT)?;
        Self::prune_table(
            &tx,
            "macros",
            GLOBAL_CACHE_MAX_MACROS,
            GLOBAL_CACHE_MACROS_PRUNE_AT,
        )?;
        tx.commit()?;
        Ok(())
    }
}

type MacroEntry = Vec<(String, Option<bool>)>;
type FactEntry = ((String, String, String), FileFacts);

/// Per-file parser facts and compiler documents, in `<graph>.facts`. A cache: a missing or bad row means "read the file".
pub(crate) struct Store {
    c: Connection,
    db: PathBuf,
    /// A full build ignores what is stored (it reads every file) but still writes it.
    fresh: bool,
    pending_facts: Vec<(String, String, String, Vec<u8>)>,
    pending_macros: Vec<(String, String, Vec<u8>)>,
    global: Option<GlobalCache>,
    global_probed: bool,
    known_facts: std::cell::OnceCell<HashSet<(String, String)>>,
    preloaded_loaded: bool,
    preloaded_facts: HashMap<(String, String, String), FileFacts>,
    preloaded_macros: HashMap<(String, String), MacroEntry>,
    pending_global_facts: Vec<(&'static str, String, String, Vec<u8>)>,
    pending_global_macros: Vec<(String, Vec<u8>)>,
    touched_global_facts: Vec<(&'static str, String, String)>,
    touched_global_macros: Vec<String>,
    global_hits: usize,
}

impl Store {
    /// Open (or create) the facts store of `db`. It is a cache: one that cannot be opened or read as this build expects
    /// (corrupt, foreign, an older shape) is deleted and made again, so it never stops a build.
    pub fn open(db: &Path, fresh: bool) -> Result<Store> {
        Self::open_with(db, fresh, STORE_BUSY)
    }

    /// `open`, waiting at most `busy` for another connection that holds the store.
    pub fn open_with(db: &Path, fresh: bool, busy: Duration) -> Result<Store> {
        match Self::open_once(db, fresh, busy) {
            Ok(s) => Ok(s),
            Err(e) if is_busy(&e) => Err(e),
            Err(_) => {
                remove_sqlite_files(&facts_path(db));
                Self::open_once(db, fresh, busy)
            }
        }
    }

    fn open_once(db: &Path, fresh: bool, busy: Duration) -> Result<Store> {
        let c = Connection::open(facts_path(db))?;
        c.busy_timeout(busy)?;
        c.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        let version = |key: &str| -> rusqlite::Result<Option<String>> {
            c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
                .optional()
        };
        let facts_ok = version("version")?.as_deref() == Some(FACTS_VERSION);
        let compiler_ok = version("compiler_version")?.as_deref() == Some(COMPILER_VERSION);
        if !facts_ok {
            c.execute_batch("DROP TABLE IF EXISTS facts; DROP TABLE IF EXISTS macros;")?;
        }
        if !compiler_ok {
            c.execute_batch("DROP TABLE IF EXISTS compiler;")?;
        }
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS facts(path TEXT NOT NULL, sha TEXT NOT NULL, fp TEXT NOT NULL, body BLOB NOT NULL,
               PRIMARY KEY(path, sha, fp));
             CREATE TABLE IF NOT EXISTS macros(path TEXT NOT NULL, sha TEXT NOT NULL, body BLOB NOT NULL, PRIMARY KEY(path, sha));
             CREATE TABLE IF NOT EXISTS compiler(path TEXT NOT NULL, sha TEXT NOT NULL, body BLOB NOT NULL,
               PRIMARY KEY(path, sha));",
        )?;
        // Tables made by another shape fail here, and the store is made again.
        for probe in [
            "SELECT path, sha, fp, body FROM facts LIMIT 0",
            "SELECT path, sha, body FROM macros LIMIT 0",
            "SELECT path, sha, body FROM compiler LIMIT 0",
        ] {
            c.prepare(probe)?;
        }
        if !facts_ok {
            c.execute(
                "INSERT OR REPLACE INTO meta VALUES('version', ?1)",
                [FACTS_VERSION],
            )?;
        }
        if !compiler_ok {
            c.execute(
                "INSERT OR REPLACE INTO meta VALUES('compiler_version', ?1)",
                [COMPILER_VERSION],
            )?;
        }
        Ok(Store {
            c,
            db: db.to_path_buf(),
            fresh,
            pending_facts: Vec::new(),
            pending_macros: Vec::new(),
            global: None,
            global_probed: false,
            known_facts: std::cell::OnceCell::new(),
            preloaded_loaded: false,
            preloaded_facts: HashMap::new(),
            preloaded_macros: HashMap::new(),
            pending_global_facts: Vec::new(),
            pending_global_macros: Vec::new(),
            touched_global_facts: Vec::new(),
            touched_global_macros: Vec::new(),
            global_hits: 0,
        })
    }

    fn global_cache(&mut self) -> Option<&mut GlobalCache> {
        if !self.global_probed {
            self.global_probed = true;
            self.global = GlobalCache::open(&self.db);
        }
        self.global.as_mut()
    }

    fn ensure_preloaded(&mut self) {
        if self.fresh || self.preloaded_loaded {
            return;
        }
        self.preloaded_loaded = true;
        let mut fact_rows: Vec<(String, String, String, Vec<u8>)> = Vec::new();
        let mut total_bytes: u64 = 0;
        count_queried(1);
        if let Ok(mut q) = self.c.prepare("SELECT path, sha, fp, body FROM facts")
            && let Ok(rows) = q.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })
        {
            for row in rows.flatten() {
                total_bytes += row.3.len() as u64;
                fact_rows.push(row);
            }
        }
        count_queried(1);
        if let Ok(mut q) = self.c.prepare("SELECT path, sha, body FROM macros")
            && let Ok(rows) = q.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })
        {
            for (p, s, b) in rows.flatten() {
                total_bytes += b.len() as u64;
                if let Ok(m) = serde_json::from_slice(&b) {
                    self.preloaded_macros.insert((p, s), m);
                }
            }
        }
        count_bytes_read(total_bytes);
        if fact_rows.is_empty() {
            return;
        }
        count_deserialized(fact_rows.len());
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 8));
        if fact_rows.len() >= 64 && workers > 1 {
            let total = fact_rows.len();
            let chunk = total.div_ceil(workers);
            let parts: Vec<Vec<FactEntry>> = std::thread::scope(|s| {
                let handles: Vec<_> = fact_rows
                    .chunks_mut(chunk)
                    .map(|part| {
                        s.spawn(move || {
                            part.iter_mut()
                                .filter_map(|(p, sha, fp, b)| {
                                    let bytes = std::mem::take(b);
                                    let decoded = serde_json::from_slice::<FileFacts>(&bytes).ok();
                                    drop(bytes);
                                    decoded.map(|f| {
                                        (
                                            (
                                                std::mem::take(p),
                                                std::mem::take(sha),
                                                std::mem::take(fp),
                                            ),
                                            f,
                                        )
                                    })
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_default())
                    .collect()
            });
            drop(fact_rows);
            self.preloaded_facts.reserve(total);
            for part in parts {
                self.preloaded_facts.extend(part);
            }
        } else {
            self.preloaded_facts.reserve(fact_rows.len());
            for (p, sha, fp, b) in fact_rows {
                let decoded = serde_json::from_slice::<FileFacts>(&b).ok();
                drop(b);
                if let Some(f) = decoded {
                    self.preloaded_facts.insert((p, sha, fp), f);
                }
            }
        }
    }

    /// Parser `FileFacts` / macro entries satisfied from the cross-worktree L2 cache (`shared.facts-cache`).
    pub fn global_hits(&self) -> usize {
        self.global_hits
    }

    /// Whether the store of `db` holds parser facts of this release, read without changing it.
    pub fn facts_current(db: &Path) -> bool {
        let read = || -> rusqlite::Result<bool> {
            let c = Connection::open_with_flags(facts_path(db), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            c.busy_timeout(INLINE_BUSY)?;
            let v: Option<String> = c
                .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| {
                    r.get(0)
                })
                .optional()?;
            Ok(v.as_deref() == Some(FACTS_VERSION))
        };
        read().unwrap_or(false)
    }

    /// Whether parser facts of `path` with content `sha` are stored (under any macro set).
    pub fn has_facts(&self, path: &str, sha: &str) -> bool {
        if self.fresh {
            return false;
        }
        let set = self.known_facts.get_or_init(|| {
            count_queried(1);
            let mut out = HashSet::new();
            if let Ok(mut q) = self.c.prepare("SELECT path, sha FROM facts")
                && let Ok(rows) =
                    q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for (p, s) in rows.flatten() {
                    out.insert((p, s));
                }
            }
            out
        });
        set.contains(&(path.to_string(), sha.to_string()))
    }

    fn blob(&self, sql: &str, p: &[&str]) -> Option<Vec<u8>> {
        read_blob(&self.c, sql, p)
    }

    /// The parser facts of `path` with content `sha`, under any macro set: its definitions before a change.
    pub fn any_facts(&self, path: &str, sha: &str) -> Option<FileFacts> {
        let b = self.blob(
            "SELECT body FROM facts WHERE path = ?1 AND sha = ?2 LIMIT 1",
            &[path, sha],
        )?;
        serde_json::from_slice(&b).ok()
    }

    /// A compiler document stored by the last precise build for `path` with content `sha`.
    pub fn compiler(&self, path: &str, sha: &str) -> Option<scip::Document> {
        let b = self.blob(
            "SELECT body FROM compiler WHERE path = ?1 AND sha = ?2",
            &[path, sha],
        )?;
        serde_json::from_slice(&b).ok()
    }

    /// Replace every stored compiler document with `docs` (path, content hash, document).
    pub fn put_compiler(&mut self, docs: &[(String, String, &scip::Document)]) -> Result<()> {
        let tx = self.c.transaction()?;
        tx.execute("DELETE FROM compiler", [])?;
        {
            let mut add = tx.prepare("INSERT OR REPLACE INTO compiler VALUES(?1, ?2, ?3)")?;
            for (path, sha, d) in docs {
                add.execute(params![path, sha, serde_json::to_vec(d)?])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The compiler document the last precise build stored for `path`, whatever the file holds now, and its content hash.
    pub fn compiler_base(&self, path: &str) -> Option<(String, scip::Document)> {
        let (sha, b): (String, Vec<u8>) = self
            .c
            .query_row(
                "SELECT sha, body FROM compiler WHERE path = ?1 LIMIT 1",
                [path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten()?;
        Some((sha, serde_json::from_slice(&b).ok()?))
    }

    /// Keep only the compiler documents of `keep` (path, content hash), and those of `paths` whatever their hash: files
    /// re-parsed since the precise build, whose later syncs still carry over what the compiler defined in them.
    pub fn retain_compiler(
        &mut self,
        keep: &HashSet<(String, String)>,
        paths: &HashSet<String>,
    ) -> Result<()> {
        let rows: Vec<(String, String)> = {
            let mut q = self.c.prepare("SELECT path, sha FROM compiler")?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let tx = self.c.transaction()?;
        {
            let mut del = tx.prepare("DELETE FROM compiler WHERE path = ?1 AND sha = ?2")?;
            for (p, s) in rows {
                if !paths.contains(&p) && !keep.contains(&(p.clone(), s.clone())) {
                    del.execute(params![p, s])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Write what the build extracted, and drop facts of files and versions the build did not see.
    pub fn commit(&mut self, seen: &[Seen]) -> Result<()> {
        let current: HashMap<&str, &str> = seen
            .iter()
            .map(|s| (s.path.as_str(), s.sha.as_str()))
            .collect();
        let tx = self.c.transaction()?;
        {
            let mut add = tx.prepare("INSERT OR REPLACE INTO facts VALUES(?1, ?2, ?3, ?4)")?;
            for (p, s, fp, b) in self.pending_facts.drain(..) {
                add.execute(params![p, s, fp, b])?;
            }
            let mut add = tx.prepare("INSERT OR REPLACE INTO macros VALUES(?1, ?2, ?3)")?;
            for (p, s, b) in self.pending_macros.drain(..) {
                add.execute(params![p, s, b])?;
            }
        }
        for table in ["facts", "macros"] {
            let rows: Vec<(String, String)> = {
                let mut q = tx.prepare(&format!("SELECT DISTINCT path, sha FROM {table}"))?;
                q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?
            };
            let mut has_compiler =
                tx.prepare("SELECT 1 FROM compiler WHERE path = ?1 AND sha = ?2")?;
            let mut del =
                tx.prepare(&format!("DELETE FROM {table} WHERE path = ?1 AND sha = ?2"))?;
            for (p, s) in rows {
                if current.get(p.as_str()) != Some(&s.as_str()) {
                    // The version a stored compiler document was built from stays: a later sync compares with it.
                    let base: bool = has_compiler
                        .query_row(params![&p, &s], |_| Ok(()))
                        .optional()?
                        .is_some();
                    if !base {
                        del.execute(params![p, s])?;
                    }
                }
            }
        }
        tx.commit()?;
        let facts = std::mem::take(&mut self.pending_global_facts);
        let macros = std::mem::take(&mut self.pending_global_macros);
        let touched_facts = std::mem::take(&mut self.touched_global_facts);
        let touched_macros = std::mem::take(&mut self.touched_global_macros);
        if (!facts.is_empty()
            || !macros.is_empty()
            || !touched_facts.is_empty()
            || !touched_macros.is_empty())
            && let Some(g) = self.global_cache()
        {
            // L2 is purely an opportunistic cache; lock contention or quota errors never fail the build.
            let _ = g.commit(facts, macros, touched_facts, touched_macros);
        }
        Ok(())
    }
}

impl FactsCache for Store {
    fn facts(&mut self, path: &str, sha: &str, fp: &str) -> Option<FileFacts> {
        if !self.fresh {
            self.ensure_preloaded();
            if let Some(f) =
                self.preloaded_facts
                    .remove(&(path.to_string(), sha.to_string(), fp.to_string()))
            {
                return Some(f);
            }
        }
        let lang = ts::lang_cache_key(path)?;
        let b = self.global_cache()?.facts(lang, sha, fp)?;
        count_deserialized(1);
        let parsed: FileFacts = serde_json::from_slice(&b).ok()?;
        // Promote into L1 on commit without rewriting the L2 blob.
        self.pending_facts
            .push((path.into(), sha.into(), fp.into(), b));
        self.touched_global_facts
            .push((lang, sha.into(), fp.into()));
        self.global_hits += 1;
        Some(parsed)
    }
    fn put_facts(&mut self, path: &str, sha: &str, fp: &str, facts: &FileFacts) {
        count_parsed(1);
        if let Ok(b) = serde_json::to_vec(facts) {
            if global_facts_path(&self.db).is_some()
                && let Some(lang) = ts::lang_cache_key(path)
            {
                self.pending_global_facts
                    .push((lang, sha.into(), fp.into(), b.clone()));
            }
            self.pending_facts
                .push((path.into(), sha.into(), fp.into(), b));
        }
    }
    fn macros(&mut self, path: &str, sha: &str) -> Option<Vec<(String, Option<bool>)>> {
        if !self.fresh {
            self.ensure_preloaded();
            if let Some(m) = self
                .preloaded_macros
                .remove(&(path.to_string(), sha.to_string()))
            {
                return Some(m);
            }
        }
        let _ = ts::lang_cache_key(path)?;
        let b = self.global_cache()?.macros(sha)?;
        let parsed: Vec<(String, Option<bool>)> = serde_json::from_slice(&b).ok()?;
        self.pending_macros.push((path.into(), sha.into(), b));
        self.touched_global_macros.push(sha.into());
        self.global_hits += 1;
        Some(parsed)
    }
    fn put_macros(&mut self, path: &str, sha: &str, macros: &[(String, Option<bool>)]) {
        if let Ok(b) = serde_json::to_vec(macros) {
            if global_facts_path(&self.db).is_some() && ts::lang_cache_key(path).is_some() {
                self.pending_global_macros.push((sha.into(), b.clone()));
            }
            self.pending_macros.push((path.into(), sha.into(), b));
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// What a build records in the graph.

/// Where a file's rows came from: the compiler's index, the parser in a file the precise pass does not cover, or the parser
/// in a file the precise pass covers (re-parsed after a change, graded `resolved` until the next precise build).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DocKind {
    Compiler,
    Parser,
    Reparsed,
}

impl DocKind {
    fn as_str(self) -> &'static str {
        match self {
            DocKind::Compiler => "compiler",
            DocKind::Parser => "parser",
            DocKind::Reparsed => "reparsed",
        }
    }
    fn parse(s: &str) -> DocKind {
        match s {
            "compiler" => DocKind::Compiler,
            "reparsed" => DocKind::Reparsed,
            _ => DocKind::Parser,
        }
    }
}

/// One document of a build, as the next sync needs it.
pub(crate) struct DocRow {
    pub path: String,
    pub kind: DocKind,
    pub sha: String,
    pub digest: String,
}

/// The sync tables and metadata a build adds to the graph it writes (`building`, before the rename).
pub(crate) struct Record<'a> {
    pub snapshot: &'a Snapshot,
    pub seen: &'a [Seen],
    pub docs: Vec<DocRow>,
    pub precise_at: Option<i64>,
    /// Why the parser stopped before the end of the file list (`Parsed::truncated`), kept for the `graph` block (#585).
    pub truncated: Option<&'static str>,
}

pub(crate) fn record(building: &Path, r: &Record) -> Result<()> {
    let mut c = Connection::open(building)?;
    c.execute_batch(
        "PRAGMA synchronous = OFF; PRAGMA journal_mode = OFF; PRAGMA temp_store = MEMORY;",
    )?;
    let tx = c.transaction()?;
    tx.execute_batch(
        "CREATE TABLE stamps(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL, sha256 TEXT NOT NULL);
         CREATE TABLE stamp_dirs(path TEXT PRIMARY KEY, mtime INTEGER NOT NULL);
         CREATE TABLE docs(path TEXT PRIMARY KEY, ord INTEGER NOT NULL, kind TEXT NOT NULL, sha256 TEXT NOT NULL,
           digest TEXT NOT NULL);",
    )?;
    write_stamps(&tx, r.snapshot, r.seen)?;
    {
        let mut add = tx.prepare("INSERT OR IGNORE INTO docs VALUES(?1, ?2, ?3, ?4, ?5)")?;
        for (i, d) in r.docs.iter().enumerate() {
            add.execute(params![d.path, i as i64, d.kind.as_str(), d.sha, d.digest])?;
        }
    }
    let reparsed: Vec<&str> = r
        .docs
        .iter()
        .filter(|d| d.kind == DocKind::Reparsed)
        .map(|d| d.path.as_str())
        .collect();
    let mut meta = vec![
        ("sync_version", SYNC_VERSION.to_string()),
        ("indexed_at", footnote_core::now_secs_i64().to_string()),
        ("reparsed", serde_json::to_string(&reparsed)?),
    ];
    if let Some(p) = r.precise_at {
        meta.push(("precise_at", p.to_string()));
    }
    if let Some(why) = r.truncated {
        meta.push(("parser_truncated", why.to_string()));
    }
    for (k, v) in meta {
        tx.execute("INSERT OR REPLACE INTO meta VALUES(?1, ?2)", params![k, v])?;
    }
    tx.commit()?;
    Ok(())
}

/// A grammar install or removal changes the graph even if every source stamp still matches.
fn cpp_state(snap: &Snapshot) -> Option<bool> {
    cpp_state_paths(&snap.all)
}

fn cpp_state_paths(paths: &[String]) -> Option<bool> {
    paths
        .iter()
        .any(|p| {
            p.rsplit_once('.')
                .is_some_and(|(_, ext)| ts::cpp_plugin::is_cpp_extension(ext))
        })
        .then(|| ts::cpp_plugin::language().is_some())
}

fn write_stamps(tx: &rusqlite::Transaction, snap: &Snapshot, seen: &[Seen]) -> Result<()> {
    if let Some(enabled) = cpp_state(snap) {
        tx.execute(
            "INSERT OR REPLACE INTO meta VALUES('lang_cpp', ?1)",
            [enabled.to_string()],
        )?;
    }
    tx.execute("DELETE FROM stamps", [])?;
    tx.execute("DELETE FROM stamp_dirs", [])?;
    let mut add = tx.prepare("INSERT OR REPLACE INTO stamps VALUES(?1, ?2, ?3, ?4)")?;
    for s in seen.iter().chain(&snap.inputs) {
        add.execute(params![
            s.path,
            i64::try_from(s.size).unwrap_or(i64::MAX),
            s.mtime,
            s.sha
        ])?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO meta VALUES('stamped_at', ?1)",
        [snap.at.to_string()],
    )?;
    let mut add = tx.prepare("INSERT OR REPLACE INTO stamp_dirs VALUES(?1, ?2)")?;
    for (d, m) in &snap.dirs {
        add.execute(params![d, m])?;
    }
    Ok(())
}

/// A parser document's fingerprint for change detection in a compiler graph: its occurrences and unresolved calls, with each
/// parser symbol named by (file, name, kind, rank among same-named definitions of its file) instead of its line, so that a
/// file's fingerprint moves only when its own text or the definitions its calls reach change, not when lines shift elsewhere.
pub(crate) fn digests(docs: &[scip::Document]) -> HashMap<String, String> {
    let mut names: HashMap<&str, String> = HashMap::new();
    for d in docs {
        let mut defs: Vec<&scip::Occurrence> = d
            .occurrences
            .iter()
            .filter(|o| o.roles & scip::DEFINITION != 0)
            .collect();
        defs.sort_by_key(|o| o.range);
        let mut rank: HashMap<(String, &str), usize> = HashMap::new();
        for o in defs {
            let Some((path, _, name)) = crate::treesitter_target(&o.symbol) else {
                continue;
            };
            let kind = crate::kind(&o.symbol);
            let n = rank.entry((name.clone(), kind)).or_default();
            names.insert(&o.symbol, format!("{path}\u{1}{name}\u{1}{kind}\u{1}{n}"));
            *n += 1;
        }
    }
    use std::fmt::Write as _;
    let mut out = HashMap::with_capacity(docs.len());
    let mut text = String::new();
    for d in docs {
        text.clear();
        for o in &d.occurrences {
            let sym = names
                .get(o.symbol.as_str())
                .map_or(o.symbol.as_str(), String::as_str);
            // lint-ignore: let-underscore-write - fmt::Write for String is infallible
            let _ = writeln!(
                text,
                "{:?} {} {} {} {:?}",
                o.range, o.roles, sym, o.rule, o.enclosing
            );
        }
        for u in &d.unresolved {
            // lint-ignore: let-underscore-write - fmt::Write for String is infallible
            let _ = writeln!(text, "u {} {}", u.line, u.name);
        }
        let path = normalize_rel_path(&d.path).unwrap_or_else(|_| d.path.clone());
        out.insert(path, footnote_core::hash(text.as_bytes()));
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------------
// Freshness: is the graph out of date, and how.

/// What changed on disk since the graph was built, and when that was.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Freshness {
    /// The graph records stamps (built by this version or later); without them nothing can be compared.
    pub tracked: bool,
    pub edited: Vec<String>,
    pub added: Vec<String>,
    pub missing: Vec<String>,
    /// Files whose size or time moved with the same content, or folders whose time moved with no new file: a sync only
    /// refreshes their stamps.
    pub touched: usize,
    pub indexed_at: Option<i64>,
    pub precise_at: Option<i64>,
    pub origin: String,
    pub reparsed: Vec<String>,
    pub updating: bool,
    /// An untracked compiler graph whose build's parser pass failed: when (seconds), and why.
    #[serde(default)]
    pub parser_failed: Option<(i64, String)>,
    /// Why the parser build stopped before the end of the file list: later files in path order have no facts (#585).
    #[serde(default)]
    pub truncated: Option<String>,
}

impl Freshness {
    /// Files whose change the graph does not show yet.
    #[must_use]
    pub fn changed(&self) -> usize {
        self.edited.len() + self.added.len() + self.missing.len()
    }

    /// Nothing to do, not even stamps to refresh.
    #[must_use]
    pub fn clean(&self) -> bool {
        self.tracked && self.changed() == 0 && self.touched == 0
    }

    /// The `graph` block of an answer: when the graph was built, how, and what it does not show yet.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut g = json!({"origin": self.origin});
        if let Some(at) = self.indexed_at {
            g["indexed_at"] = json!(iso_utc(at));
        }
        if self.origin == "compiler" {
            if let Some(p) = self.precise_at {
                g["precise_at"] = json!(iso_utc(p));
            }
            if !self.reparsed.is_empty() {
                g["reparsed"] = json!(self.reparsed.len());
                g["reparsed_files"] = json!(&self.reparsed[..self.reparsed.len().min(LIST_PATHS)]);
                g["reparsed_note"] = json!(
                    "these files were re-parsed after edits: their links are graded `resolved` until `footnote code-index` runs the precise pass again"
                );
            }
        }
        if !self.tracked
            && let Some((_, why)) = &self.parser_failed
        {
            g["out_of_date"] = json!({
                "unknown": true,
                "note": format!("this graph cannot follow edits: the parser pass of its last build failed ({why}); read the files you change directly, and run `footnote code-index` once it is fixed"),
                "updating": self.updating,
            });
        } else if !self.tracked {
            g["out_of_date"] = json!({
                "unknown": true,
                "note": "this graph was built before Footnote tracked changes, so it may be out of date; Footnote rebuilds it in the background, or run `footnote code-index`",
                "updating": self.updating,
            });
        } else if self.changed() > 0 || self.updating {
            let list = |v: &[String]| json!(&v[..v.len().min(LIST_PATHS)]);
            g["out_of_date"] = json!({
                "edited": self.edited.len(),
                "added": self.added.len(),
                "missing": self.missing.len(),
                "files": {"edited": list(&self.edited), "added": list(&self.added), "missing": list(&self.missing)},
                "updating": self.updating,
                "note": if self.updating {
                    "the graph is updating: answers may miss or show old names and links in these files until it finishes; ask again shortly"
                } else {
                    "the graph does not show these changes yet: an empty or old answer may be wrong; run `footnote code-sync` (or `footnote code-index`), or read the files directly"
                },
            });
        }
        if let Some(why) = &self.truncated {
            g["truncated"] = json!(truncated_note(why));
        }
        g
    }
}

/// The sentence a build, a sync and the `graph` block use for a parser that stopped at one of its caps (#585).
pub(crate) fn truncated_note(why: &str) -> String {
    format!("the parser stopped at its {why}: later files in path order have no documents")
}

/// Which graph a check read. Both parts are taken before the rows they vouch for, so a writer landing in between
/// leaves an id that no longer matches: the error is always "check again", never "trust an old check".
#[derive(Clone, Debug, PartialEq, Eq)]
struct GraphId {
    mtime: Option<std::time::SystemTime>,
    stamped_at: Option<String>,
}

impl GraphId {
    /// An id without a generation (untracked graph, shared clean check) vouches for nothing.
    fn still(&self, now: &GraphId) -> bool {
        self.stamped_at.is_some() && self == now
    }
}

#[derive(Clone, Debug)]
struct Checked {
    freshness: Freshness,
    graph: GraphId,
}

#[cfg(test)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct PhaseCounters {
    pub files_queried: usize,
    pub facts_deserialized: usize,
    pub files_parsed: usize,
    pub bytes_read: u64,
}

#[cfg(test)]
thread_local! {
    static PHASES: std::cell::RefCell<Vec<(&'static str, Duration)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static COUNTERS: std::cell::Cell<PhaseCounters> =
        const { std::cell::Cell::new(PhaseCounters {
            files_queried: 0,
            facts_deserialized: 0,
            files_parsed: 0,
            bytes_read: 0,
        }) };
}

#[inline]
fn count_queried(n: usize) {
    #[cfg(test)]
    COUNTERS.with(|c| {
        let mut v = c.get();
        v.files_queried += n;
        c.set(v);
    });
    #[cfg(not(test))]
    let _ = n;
}

#[inline]
fn count_deserialized(n: usize) {
    #[cfg(test)]
    COUNTERS.with(|c| {
        let mut v = c.get();
        v.facts_deserialized += n;
        c.set(v);
    });
    #[cfg(not(test))]
    let _ = n;
}

#[inline]
fn count_parsed(n: usize) {
    #[cfg(test)]
    COUNTERS.with(|c| {
        let mut v = c.get();
        v.files_parsed += n;
        c.set(v);
    });
    #[cfg(not(test))]
    let _ = n;
}

#[inline]
fn count_bytes_read(n: u64) {
    #[cfg(test)]
    COUNTERS.with(|c| {
        let mut v = c.get();
        v.bytes_read += n;
        c.set(v);
    });
    #[cfg(not(test))]
    let _ = n;
}

#[inline]
fn phase<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    #[cfg(test)]
    {
        let t = Instant::now();
        let out = f();
        PHASES.with(|p| p.borrow_mut().push((name, t.elapsed())));
        out
    }
    #[cfg(not(test))]
    {
        let _ = name;
        f()
    }
}

/// Per graph: when checked, the shared clean check's time, and the checked result (including the graph file's time).
type CheckCache = HashMap<PathBuf, (Instant, Option<std::time::SystemTime>, Checked)>;

fn check_cache() -> &'static Mutex<CheckCache> {
    static C: OnceLock<Mutex<CheckCache>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn db_mtime(db: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(db).and_then(|m| m.modified()).ok()
}

fn checked(db: &Path) -> Result<Checked> {
    let stamp = db_mtime(db);
    // The shared clean check's time is part of the key: the edit hook deletes that file, which ends this process's cached
    // answer too (an MCP server would otherwise call a just-edited graph fresh for up to `CHECK_TTL`).
    let shared = clean_stamp(db);
    if let Ok(cache) = check_cache().lock()
        && let Some((at, sh, c)) = cache.get(db)
        && at.elapsed() < CHECK_TTL
        && c.graph.mtime == stamp
        && *sh == shared
    {
        let mut c = c.clone();
        c.freshness.updating = updating(db);
        return Ok(c);
    }
    let c = match read_clean(db, stamp) {
        Some(mut f) => {
            f.updating = updating(db);
            Checked {
                freshness: f,
                graph: GraphId {
                    mtime: stamp,
                    stamped_at: None,
                },
            }
        }
        None => {
            let c = check_now(db, stamp)?;
            if c.freshness.clean() {
                write_clean(db, stamp, &c.freshness);
            }
            c
        }
    };
    if let Ok(mut cache) = check_cache().lock() {
        cache.insert(
            db.to_path_buf(),
            (Instant::now(), clean_stamp(db), c.clone()),
        );
    }
    Ok(c)
}

/// Compare the graph with the disk (cheap: folder listings, hashing only files whose stamp moved). Reused for a moment
/// inside one process; a graph rewritten since is checked again.
pub fn check(db: &Path) -> Result<Freshness> {
    checked(db).map(|c| c.freshness)
}

fn clean_stamp(db: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(clean_path(db))
        .and_then(|m| m.modified())
        .ok()
}

fn clean_path(db: &Path) -> PathBuf {
    db.with_extension("fresh")
}

fn system_ns(t: Option<std::time::SystemTime>) -> i64 {
    t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// A clean check another process made less than `CLEAN_TTL_MS` ago, of this very graph file.
fn read_clean(db: &Path, stamp: Option<std::time::SystemTime>) -> Option<Freshness> {
    let v: Value = serde_json::from_slice(&std::fs::read(clean_path(db)).ok()?).ok()?;
    let age = footnote_core::now_ns() / 1_000_000 - v["at_ms"].as_i64()?;
    if !(0..CLEAN_TTL_MS).contains(&age) || v["graph_ns"].as_i64()? != system_ns(stamp) {
        return None;
    }
    serde_json::from_value(v["check"].clone())
        .ok()
        .filter(Freshness::clean)
}

/// Best effort: written beside the graph, then renamed, so a reader never sees half of it.
fn write_clean(db: &Path, stamp: Option<std::time::SystemTime>, f: &Freshness) {
    let v = json!({"at_ms": footnote_core::now_ns() / 1_000_000, "graph_ns": system_ns(stamp), "check": f});
    let Ok(tmp) = crate::unique_temp_path(db, "fresh") else {
        return;
    };
    if std::fs::write(&tmp, v.to_string()).is_ok() && std::fs::rename(&tmp, clean_path(db)).is_err()
    {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Drop the cached checks of `db` (this process's and the shared clean one): the next answer compares with the disk again.
/// The edit hook calls it before it starts a sync, so no answer trusts a check made before the edit.
pub fn forget_check(db: &Path) {
    if let Ok(mut cache) = check_cache().lock() {
        cache.remove(db);
    }
    let _ = std::fs::remove_file(clean_path(db));
}

fn has_table(c: &Connection, name: &str) -> bool {
    c.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn meta(c: &Connection, key: &str) -> Option<String> {
    c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()
        .ok()
        .flatten()
}

/// Whether the graph's `stamps` can be trusted (written by this sync version), as [`check`] decides it.
fn stamps_usable(c: &Connection) -> bool {
    meta(c, "sync_version").as_deref() == Some(SYNC_VERSION)
        && has_table(c, "stamps")
        && meta(c, "lang_cpp").is_none_or(|v| (v == "true") == ts::cpp_plugin::language().is_some())
}

fn racy_from_stamp(stamped_at: Option<&str>) -> i64 {
    stamped_at
        .and_then(|v| v.parse::<i64>().ok())
        .map_or(i64::MIN, |at| at.saturating_sub(RACY_NS))
}

/// The start of the racy window: a stamp whose time is at or after it may hide a same-tick change.
fn racy_from(c: &Connection) -> i64 {
    racy_from_stamp(meta(c, "stamped_at").as_deref())
}

fn is_racy(mtime: i64, racy_from: i64) -> bool {
    mtime >= racy_from
}

/// The racy window's start when the graph's `stamps` can vouch for files, `None` when every file must be hashed.
pub(crate) fn stamps_racy_from(c: &Connection) -> Option<i64> {
    stamps_usable(c).then(|| racy_from(c))
}

/// Whether a file's stamp still vouches for its stored hash: the same size and time on disk, taken outside the racy window.
pub(crate) fn stamp_holds(meta: &std::fs::Metadata, size: u64, mtime: i64, racy_from: i64) -> bool {
    meta.len() == size && ts::mtime_ns(meta) == mtime && !is_racy(mtime, racy_from)
}

fn check_now(db: &Path, mtime: Option<std::time::SystemTime>) -> Result<Checked> {
    phase("check", || {
        let c = crate::open_reader(db)?;
        let stamped_at = meta(&c, "stamped_at");
        let root = PathBuf::from(meta(&c, "root").context("graph has no root")?);
        let mut f = Freshness {
            origin: crate::origin(&c)?,
            indexed_at: meta(&c, "indexed_at").and_then(|v| v.parse().ok()),
            precise_at: meta(&c, "precise_at").and_then(|v| v.parse().ok()),
            reparsed: meta(&c, "reparsed")
                .and_then(|v| serde_json::from_str(&v).ok())
                .unwrap_or_default(),
            updating: updating(db),
            parser_failed: meta(&c, "parser_failed_at")
                .and_then(|at| at.parse().ok())
                .zip(meta(&c, "parser_failed")),
            truncated: meta(&c, "parser_truncated"),
            ..Freshness::default()
        };
        if f.indexed_at.is_none() {
            // Graphs from before #415 carry no build time: the file's own time is the closest.
            f.indexed_at = std::fs::metadata(db)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_secs()).ok());
        }
        if !stamps_usable(&c) {
            return Ok(Checked {
                freshness: f,
                graph: GraphId {
                    mtime,
                    stamped_at: None,
                },
            });
        }
        f.tracked = true;
        let mut stamps: HashMap<String, (u64, i64, String)> = HashMap::new();
        {
            let mut q = c.prepare("SELECT path, size, mtime, sha256 FROM stamps")?;
            for row in q.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })? {
                let (p, size, mtime, sha) = row?;
                stamps.insert(p, (u64::try_from(size).unwrap_or(0), mtime, sha));
            }
        }
        let dirs: HashMap<String, i64> = {
            let mut q = c.prepare("SELECT path, mtime FROM stamp_dirs")?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let racy_from = racy_from_stamp(stamped_at.as_deref());
        drop(c);
        let mut by_dir: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
        for p in stamps.keys() {
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", p.as_str()));
            by_dir.entry(dir).or_default().push((name, p.as_str()));
        }
        // Folders are read in parallel: on Windows each costs a handle open and a listing, about 30 microseconds.
        let dir_list: Vec<(&String, &i64)> = dirs.iter().collect();
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(1, 8));
        let chunk = dir_list.len().div_ceil(workers).max(64);
        let scans: Vec<(&str, DirScan)> = std::thread::scope(|s| {
            let handles: Vec<_> = dir_list
                .chunks(chunk)
                .map(|part| {
                    let (root, by_dir) = (&root, &by_dir);
                    s.spawn(move || {
                        part.iter()
                            .filter_map(|(dir, stored)| {
                                let has_files = by_dir.contains_key(dir.as_str());
                                scan_dir(root, dir, **stored, racy_from, has_files)
                                    .map(|scan| (dir.as_str(), scan))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap_or_default())
                .collect()
        });
        let mut ignore: Option<ignore::gitignore::Gitignore> = None;
        for (dir, scan) in scans {
            let DirScan {
                moved,
                racy,
                listed,
            } = scan;
            for (name, rel) in by_dir.get(dir).into_iter().flatten() {
                match listed.get(*name) {
                    Some((size, mtime, false)) => {
                        let (s0, m0, sha0) = &stamps[*rel];
                        // A folder listing can lag behind the file on Windows: a real stat settles a difference.
                        let stat_moved = (size != s0 || mtime != m0)
                            && std::fs::metadata(root.join(rel))
                                .map_or(true, |m| m.len() != *s0 || ts::mtime_ns(&m) != *m0);
                        if stat_moved || is_racy(*m0, racy_from) {
                            if hash_file(&root, rel).as_deref() != Some(sha0.as_str()) {
                                f.edited.push((*rel).to_string());
                            } else if stat_moved {
                                f.touched += 1;
                            }
                        }
                    }
                    _ => f.missing.push((*rel).to_string()),
                }
            }
            if !moved && !racy {
                continue;
            }
            let ig = ignore.get_or_insert_with(|| ts::load_footnote_ignore(&root));
            let before = f.added.len();
            for (name, (_, _, is_dir)) in &listed {
                let rel = if dir.is_empty() {
                    name.clone()
                } else {
                    format!("{dir}/{name}")
                };
                if *is_dir {
                    if !dirs.contains_key(&rel)
                        && !name.starts_with('.')
                        && !ts::is_skipped_dir(name)
                    {
                        f.added.extend(new_files(&root, &rel, ig));
                    }
                } else if !stamps.contains_key(&rel)
                    && is_tracked_name(&rel)
                    && !ts::is_ignored_rel(ig, &rel)
                {
                    f.added.push(rel);
                }
            }
            if f.added.len() == before && moved {
                f.touched += 1;
            }
        }
        for v in [&mut f.edited, &mut f.added, &mut f.missing] {
            v.sort();
            v.dedup();
        }
        // A new file counts only when a build would list it: generated files that `.gitignore` or `.git/info/exclude` keeps
        // out (`_version.py`, compiler output) are not out of date, and do not start syncs.
        f.added = ts::keep_listed(&root, std::mem::take(&mut f.added));
        Ok(Checked {
            freshness: f,
            graph: GraphId { mtime, stamped_at },
        })
    })
}

/// One stamped folder on disk: whether its time moved (or is too recent to trust), and its entries when they are needed
/// (name -> size, time, is a folder).
struct DirScan {
    moved: bool,
    racy: bool,
    listed: HashMap<String, (u64, i64, bool)>,
}

/// `None` when nothing in the folder needs a look: its time is the stamped one and it holds no tracked file.
fn scan_dir(
    root: &Path,
    dir: &str,
    stored: i64,
    racy_from: i64,
    has_files: bool,
) -> Option<DirScan> {
    let path = abs(root, dir);
    let now = std::fs::metadata(&path).ok().map(|m| ts::mtime_ns(&m));
    let moved = now != Some(stored);
    let racy = stored >= racy_from;
    if !moved && !racy && !has_files {
        return None;
    }
    let mut listed = HashMap::new();
    if let Ok(rd) = std::fs::read_dir(&path) {
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            if ft.is_dir() {
                listed.insert(name, (0, 0, true));
            } else if ft.is_file() {
                let Ok(m) = e.metadata() else { continue };
                listed.insert(name, (m.len(), ts::mtime_ns(&m), false));
            }
        }
    }
    Some(DirScan {
        moved,
        racy,
        listed,
    })
}

/// Tracked files under a folder the graph has never seen, honouring `.gitignore` and `.footnoteignore`; bounded.
fn new_files(root: &Path, rel: &str, ig: &ignore::gitignore::Gitignore) -> Vec<String> {
    const MAX: usize = 500;
    let mut out = Vec::new();
    let mut walk = ignore::WalkBuilder::new(root.join(rel));
    walk.hidden(false)
        .follow_links(false)
        .require_git(false)
        .git_global(false)
        .filter_entry(|e| {
            e.depth() == 0
                || !e.file_type().is_some_and(|t| t.is_dir())
                || !(e.file_name().to_string_lossy().starts_with('.')
                    || ts::is_skipped_dir(&e.file_name().to_string_lossy()))
        });
    for e in walk.build().flatten() {
        if out.len() >= MAX {
            break;
        }
        if !e.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Ok(sub) = e.path().strip_prefix(root) else {
            continue;
        };
        let p = sub.to_string_lossy().replace('\\', "/");
        if is_tracked_name(&p) && !ts::is_ignored_rel(ig, &p) {
            out.push(p);
        }
    }
    out
}

/// Add the graph's `graph` block (build time, origin, what is out of date) to an answer. Best effort: an answer is never
/// lost over it.
pub fn annotate(db: &Path, v: &mut Value) {
    if let (Ok(f), Some(obj)) = (check(db), v.as_object_mut()) {
        obj.insert("graph".into(), f.to_json());
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Sync.

thread_local! {
    /// Read-only opens of a graph by `open_graph` on this thread, for tests (#420).
    static GRAPH_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn open_graph(db: &Path) -> rusqlite::Result<Connection> {
    GRAPH_OPENS.with(|n| n.set(n.get() + 1));
    Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

/// The previous graph's sync tables, and the connection that read them.
struct Old {
    origin: String,
    precise_at: Option<i64>,
    docs: Vec<(String, DocKind, String, String)>,
    /// Kept for `symbols_in`, so a sync opens the graph once however many files lost their compiler document (#420).
    /// Closed before the new graph replaces it: Windows renames no file a reader holds.
    graph: std::cell::RefCell<Option<Connection>>,
}

impl Old {
    fn stamped_at(&self) -> Option<String> {
        self.graph
            .borrow()
            .as_ref()
            .and_then(|c| meta(c, "stamped_at"))
    }

    /// Every symbol the old graph defines in `path`: what goes when no stored compiler document says more.
    fn symbols_in(&self, path: &str) -> Vec<String> {
        let graph = self.graph.borrow();
        let Some(c) = graph.as_ref() else {
            return Vec::new();
        };
        let read = || -> rusqlite::Result<Vec<String>> {
            let mut q = c.prepare_cached(
                "SELECT s.scip FROM symbols s JOIN files f ON f.id = s.file_id WHERE f.path = ?1",
            )?;
            q.query_map([path], |r| r.get(0))?.collect()
        };
        read().unwrap_or_default()
    }

    /// Let go of the old graph before it is replaced.
    fn close(&self) {
        self.graph.borrow_mut().take();
    }
}

fn read_old(db: &Path) -> Result<Option<Old>> {
    if !db.is_file() {
        return Ok(None);
    }
    let c = open_graph(db)?;
    if !stamps_usable(&c) || !has_table(&c, "docs") {
        return Ok(None);
    }
    let docs = {
        let mut q = c.prepare("SELECT path, kind, sha256, digest FROM docs ORDER BY ord")?;
        q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                DocKind::parse(&r.get::<_, String>(1)?),
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    Ok(Some(Old {
        origin: crate::origin(&c)?,
        precise_at: meta(&c, "precise_at").and_then(|v| v.parse().ok()),
        docs,
        graph: std::cell::RefCell::new(Some(c)),
    }))
}

/// The one path every sync wrapper takes: the graph must exist, `acquire` yields its lock (`None` means skip), then
/// `sync_locked` runs and the cached freshness answer is dropped, so no wrapper can forget `forget_check`.
fn with_lock(
    root: &Path,
    db: &Path,
    inline: bool,
    checked: Option<Checked>,
    acquire: impl FnOnce() -> Result<Option<GraphLock>>,
) -> Result<Option<Value>> {
    ensure_graph(db)?;
    let Some(_lock) = acquire()? else {
        return Ok(None);
    };
    let out = sync_locked(root, db, inline, checked);
    forget_check(db);
    out.map(Some)
}

/// Bring the graph of `root` up to date with the files on disk: waits for any running build or sync of it first. A graph
/// without sync tables (built before #416), or a compiler graph with a large change set, is rebuilt in full (`index`).
pub fn sync(root: &Path, db: &Path) -> Result<Value> {
    with_lock(root, db, false, None, || lock(db).map(Some)).map(Option::unwrap_or_default)
}

/// `sync` when this graph's lock is free, else `None` at once (another build or sync is running). Made for queries: it never
/// runs a full build, which can take minutes with a compiler indexer; when one is needed the answer's `sync` is
/// `NEEDS_FULL` and the graph is left as it was.
pub fn try_sync(root: &Path, db: &Path) -> Result<Option<Value>> {
    try_sync_with_freshness(root, db, None)
}

fn try_sync_with_freshness(
    root: &Path,
    db: &Path,
    checked: Option<Checked>,
) -> Result<Option<Value>> {
    with_lock(root, db, true, checked, || try_lock_settled(db))
}

/// What hooks run after an edit: `sync`, with at most one process waiting behind a running sync. `None` when another one
/// already waits: it takes the lock after the running sync and sees this change too.
pub fn sync_queued(root: &Path, db: &Path) -> Result<Option<Value>> {
    with_lock(root, db, false, None, || {
        let queue = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(db.with_extension("queue"))?;
        match queue.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let held = lock(db)?;
        // Holding the graph's lock now: a newer change may queue the next waiter.
        drop(queue);
        Ok(Some(held))
    })
}

pub(crate) struct WarmSummary {
    pub origin: String,
    pub tracked: bool,
    pub reparsed: usize,
    pub files: usize,
    pub symbols: usize,
    pub references: usize,
    /// The cap the parser stopped at when it last read the tree (`parser_truncated`), so every run reports it (#585).
    pub truncated: Option<String>,
}

/// Lock-free read-only map of tracked document hashes (`path -> sha256`) for `upgrade_precise` staleness checks.
pub(crate) fn read_doc_shas(db: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(c) = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return out;
    };
    if !has_table(&c, "docs") {
        return out;
    }
    let Ok(mut q) = c.prepare("SELECT path, sha256 FROM docs") else {
        return out;
    };
    let Ok(rows) = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else {
        return out;
    };
    for (p, sha) in rows.flatten() {
        out.insert(p, sha);
    }
    out
}

/// Read tracked paths (`stamps`, covering both source files and manifest inputs) from an existing graph without
/// walking the repository on disk.
pub(crate) fn warm_paths(db: &Path) -> Option<Vec<String>> {
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    if !stamps_usable(&c) {
        return None;
    }
    let mut q = c.prepare("SELECT path FROM stamps").ok()?;
    let rows = q.query_map([], |r| r.get::<_, String>(0)).ok()?;
    Some(rows.flatten().collect())
}

/// Read existing graph grade, tracking status, and counts without modifying the database.
pub(crate) fn warm_summary_paths(db: &Path, paths: &[String]) -> Option<WarmSummary> {
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let origin = crate::origin(&c).ok()?;
    // An older graph may predate C++ support and have no module stamp at all.
    let tracked =
        stamps_usable(&c) && (meta(&c, "lang_cpp").is_some() || cpp_state_paths(paths).is_none());
    let reparsed = meta(&c, "reparsed")
        .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
        .map_or(0, |v| v.len());
    let count = |table: &str| -> Option<usize> {
        let sql = format!("SELECT count(*) FROM {table}");
        c.query_row(&sql, [], |r| r.get::<_, i64>(0))
            .ok()
            .and_then(|n| usize::try_from(n).ok())
    };
    Some(WarmSummary {
        origin,
        tracked,
        reparsed,
        files: count("files")?,
        symbols: count("symbols")?,
        references: count("refs")?,
        truncated: meta(&c, "parser_truncated"),
    })
}

/// Syncs start from a graph; `code-index` builds the first one.
/// Run an incremental patch sync while `<graph>.lock` is already held (`NEEDS_FULL` when a full rebuild is required).
pub(crate) fn sync_patch_locked(root: &Path, db: &Path) -> Result<Value> {
    let out = sync_locked(root, db, true, None);
    forget_check(db);
    out
}

fn ensure_graph(db: &Path) -> Result<()> {
    anyhow::ensure!(db.is_file(), "{}", crate::missing_graph_message(db));
    Ok(())
}

/// Whether hooks and queries keep graphs current on their own (`FOOTNOTE_CODE_AUTOSYNC=0` turns it off).
#[must_use]
pub fn autosync_enabled() -> bool {
    std::env::var_os("FOOTNOTE_CODE_AUTOSYNC").is_none_or(|v| v != "0")
}

/// Whether a change to `path` can change a code graph: a source file the parser reads, or an input (manifest, config,
/// ignore file).
#[must_use]
pub fn is_tracked_path(path: &str) -> bool {
    is_tracked_name(&path.replace('\\', "/"))
}

/// After a build whose parser pass failed (an untracked compiler graph), how long syncs wait before trying a full build again.
pub(crate) const PARSER_RETRY_SECS: i64 = 3600;

fn parser_failed_at(db: &Path) -> Option<i64> {
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    meta(&c, "parser_failed_at")?.parse().ok()
}

/// `try_sync`'s answer when only a full build would bring the graph up to date.
pub const NEEDS_FULL: &str = "needs a full build";

/// How many of the graph's `docs` the parser still has to read: those of a language it knows and within its size cap, with
/// no stored facts. A file it never reads (over 1 MiB, a language only the compiler indexed, or past its `max_files` or
/// `max_bytes` cut in path order) never gets facts, and must not send every edit to the background (#286, #315, #585).
/// `verified`: sizes a check has just confirmed on disk (see `verified_sizes`); other files are read with a stat.
fn unparsed(
    root: &Path,
    docs: &[(String, DocKind, String, String)],
    verified: &HashMap<String, u64>,
    max_files: usize,
    max_bytes: u64,
    has_facts: impl Fn(&str, &str) -> bool,
) -> usize {
    let size_of = |p: &str| {
        verified
            .get(p)
            .copied()
            .or_else(|| std::fs::metadata(root.join(p)).ok().map(|m| m.len()))
            .filter(|n| *n <= ts::MAX_FILE)
    };
    let known: Vec<&(String, DocKind, String, String)> = docs
        .iter()
        .filter(|(p, ..)| ts::lang_name(p).is_some())
        .collect();
    // Under both caps every readable file is read (even at the size cap each, the byte budget cannot bind), so only the
    // files without facts need a size check: this runs inline in queries, and a stat per graph file would cost more than
    // the sync itself on a large repository.
    if known.len() <= max_files && (known.len() as u64).saturating_mul(ts::MAX_FILE) <= max_bytes {
        return known
            .into_iter()
            .filter(|(p, _, sha, _)| !has_facts(p, sha) && size_of(p).is_some())
            .count();
    }
    // The parser walks the files in path order and stops after `max_files` it can read, or at the first one that would pass
    // `max_bytes`; later ones never get facts.
    let mut readable = known;
    readable.sort_by(|a, b| a.0.cmp(&b.0));
    let mut held: u64 = 0;
    let mut waiting = 0;
    let mut taken = 0;
    for (p, _, sha, _) in readable {
        let Some(len) = size_of(p) else { continue };
        if taken >= max_files || held.saturating_add(len) > max_bytes {
            break;
        }
        held += len;
        taken += 1;
        if !has_facts(p, sha) {
            waiting += 1;
        }
    }
    waiting
}

/// Stamped sizes of the files `fresh` found unchanged. Its check compared every stamped file with a fresh folder listing
/// and reports the ones that moved (edited, added, missing), so the rest still have their stamped size: `unparsed` then
/// stats only the moved ones on a large repository, where a stat per file would cost more than the sync itself (#585).
fn verified_sizes(old: &Old, fresh: &Freshness) -> HashMap<String, u64> {
    let graph = old.graph.borrow();
    let Some(c) = graph.as_ref() else {
        return HashMap::new();
    };
    let moved: HashSet<&str> = fresh
        .edited
        .iter()
        .chain(&fresh.added)
        .chain(&fresh.missing)
        .map(String::as_str)
        .collect();
    let read = || -> rusqlite::Result<HashMap<String, u64>> {
        let mut q = c.prepare("SELECT path, size FROM stamps")?;
        let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = HashMap::new();
        for row in rows {
            let (p, size) = row?;
            if let Ok(size) = u64::try_from(size)
                && !moved.contains(p.as_str())
            {
                out.insert(p, size);
            }
        }
        Ok(out)
    };
    read().unwrap_or_default()
}

/// `inline`: inside a query, so a full build is not run (`NEEDS_FULL`). Otherwise it is, of the kind the graph has: a parser
/// graph stays one, and a compiler graph runs the precise pass again (in the background, so its time costs no answer).
fn sync_locked(root: &Path, db: &Path, inline: bool, checked: Option<Checked>) -> Result<Value> {
    let started = Instant::now();
    let needs_full = |why: &str| -> Value {
        json!({"root": root, "db": db, "sync": NEEDS_FULL, "reason": why, "total_ms": started.elapsed().as_millis()})
    };
    crate::sweep_temps(db);
    let Some(old) = read_old(db)? else {
        if inline {
            return Ok(needs_full("the graph has no change tracking"));
        }
        if let Some(at) = parser_failed_at(db)
            && footnote_core::now_secs_i64() - at < PARSER_RETRY_SECS
        {
            return Ok(json!({
                "root": root, "db": db,
                "sync": "skipped: the last build's parser pass failed; run `footnote code-index` once it is fixed",
                "total_ms": started.elapsed().as_millis(),
            }));
        }
        // The same kind of build the graph had: a parser graph stays a parser graph (no indexer run in the background).
        let parser = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()
            .and_then(|c| crate::origin(&c).ok())
            .is_some_and(|o| o == "resolved");
        let build = if parser {
            crate::Build::Parser
        } else {
            crate::Build::Auto
        };
        let mut v = crate::build_locked(root, db, build)?;
        v["sync"] = json!("full: the graph had no change tracking");
        return Ok(v);
    };
    // #510: reuse the caller's check only while the graph is the one it read; every writer holds this lock.
    let now = GraphId {
        mtime: db_mtime(db),
        stamped_at: old.stamped_at(),
    };
    let before = match checked {
        Some(c) if !c.freshness.clean() && c.graph.still(&now) => c.freshness,
        _ => check_now(db, now.mtime)?.freshness,
    };
    if before.clean() {
        return Ok(
            json!({"root": root, "db": db, "sync": "nothing changed", "total_ms": started.elapsed().as_millis()}),
        );
    }
    if before.changed() == 0 && refresh_stamps(root, db)? {
        return Ok(
            json!({"root": root, "db": db, "sync": "stamps refreshed", "total_ms": started.elapsed().as_millis()}),
        );
    }
    // After a release (new parser facts) or a lost store, every file would be parsed again: seconds, not a query's
    // milliseconds. The background does that (#420), and resets the store: a query writes nothing to it first.
    if inline && !Store::facts_current(db) {
        return Ok(needs_full("the parser facts are from another release"));
    }
    // Inside a query the store must answer at once: a sync that waits for it is the background's job.
    let mut store = Store::open_with(db, false, if inline { INLINE_BUSY } else { STORE_BUSY })?;
    if inline {
        let unstored = unparsed(
            root,
            &old.docs,
            &verified_sizes(&old, &before),
            ts::MAX_FILES,
            ts::MAX_TOTAL_BYTES,
            |p, sha| store.has_facts(p, sha),
        );
        if unstored > INLINE_PARSE_MAX {
            return Ok(needs_full(
                "the parser facts of most files are not stored yet",
            ));
        }
    }
    let snap = phase("snapshot", || {
        snapshot_from_stamps(root, &old, &before).unwrap_or_else(|| Snapshot::take(root))
    });
    let project = crate::project_name(root);
    let parsed = phase("facts", || {
        ts::index_with(root, &project, snap.all.clone(), &mut store)
    })?;
    let ig = ts::load_footnote_ignore(root);
    let mut pdocs = parsed.docs;
    pdocs.retain(|d| normalize_rel_path(&d.path).is_ok_and(|p| !ts::is_ignored_rel(&ig, &p)));
    let sha_of: HashMap<&str, &str> = parsed
        .seen
        .iter()
        .map(|s| (s.path.as_str(), s.sha.as_str()))
        .collect();
    let old_sha: HashMap<&str, &str> = old
        .docs
        .iter()
        .map(|(p, _, s, _)| (p.as_str(), s.as_str()))
        .collect();
    let snap_set: HashSet<&str> = snap.all.iter().map(String::as_str).collect();
    let changed: Vec<&str> = parsed
        .seen
        .iter()
        .filter(|s| old_sha.get(s.path.as_str()) != Some(&s.sha.as_str()))
        .map(|s| s.path.as_str())
        .chain(
            old.docs
                .iter()
                .filter(|(p, ..)| {
                    !sha_of.contains_key(p.as_str())
                        && (!root.join(p).is_file() || !snap_set.contains(p.as_str()))
                })
                .map(|(p, ..)| p.as_str()),
        )
        .collect();
    let inputs_moved = {
        let graph = old.graph.borrow();
        let c = graph
            .as_ref()
            .context("old graph connection unexpectedly closed")?;
        let mut q = c.prepare_cached("SELECT sha256 FROM stamps WHERE path = ?1")?;
        let mut moved = false;
        for s in &snap.inputs {
            let was: Option<String> = q.query_row([&s.path], |r| r.get(0)).optional()?;
            moved |= was.as_deref() != Some(s.sha.as_str());
        }
        let stored: i64 = c.query_row(
            "SELECT count(*) FROM stamps WHERE path IN (SELECT path FROM stamps EXCEPT SELECT path FROM docs)",
            [],
            |r| r.get(0),
        )?;
        moved || usize::try_from(stored).unwrap_or(0) != snap.inputs.len()
    };
    if changed.is_empty() && !inputs_moved {
        // The content the graph shows is still on disk: only the stamps move.
        restamp(db, &snap, &parsed.seen)?;
        store.commit(&parsed.seen)?;
        return Ok(
            json!({"root": root, "db": db, "sync": "stamps refreshed", "total_ms": started.elapsed().as_millis()}),
        );
    }
    let (docs, flags, rows) = if old.origin == "compiler" {
        let digests = digests(&pdocs);
        match compose_compiler(root, &old, pdocs, &sha_of, &digests, &store)? {
            Some(c) => c,
            None if inline => {
                return Ok(needs_full(
                    "too many files changed to patch a compiler graph",
                ));
            }
            None => {
                drop(store);
                old.close();
                let mut v = crate::build_locked(root, db, crate::Build::Auto)?;
                v["sync"] = json!("full: too many files changed to patch a compiler graph");
                return Ok(v);
            }
        }
    } else {
        let rows = pdocs
            .iter()
            .map(|d| DocRow {
                path: d.path.clone(),
                kind: DocKind::Parser,
                sha: sha_of
                    .get(d.path.as_str())
                    .map_or_else(String::new, |s| (*s).to_string()),
                digest: String::new(),
            })
            .collect();
        let flags = vec![false; pdocs.len()];
        (pdocs, flags, rows)
    };
    old.close();
    let reparsed = rows.iter().filter(|r| r.kind == DocKind::Reparsed).count();
    let building = crate::unique_temp_path(db, "building")?;
    let mut guard = crate::TempFileGuard::new(building.clone());
    let known: HashMap<String, String> = parsed
        .seen
        .iter()
        .map(|s| (s.path.clone(), s.sha.clone()))
        .collect();
    let counts = phase("write", || {
        crate::write_known(&building, root, &docs, &old.origin, &flags, &known)
    })?;
    let keep: HashSet<(String, String)> = rows
        .iter()
        .filter(|r| r.kind == DocKind::Compiler)
        .map(|r| (r.path.clone(), r.sha.clone()))
        .collect();
    let reparsed_paths: HashSet<String> = rows
        .iter()
        .filter(|r| r.kind == DocKind::Reparsed)
        .map(|r| r.path.clone())
        .collect();
    phase("write", || {
        record(
            &building,
            &Record {
                snapshot: &snap,
                seen: &parsed.seen,
                docs: rows,
                precise_at: old.precise_at,
                truncated: parsed.truncated,
            },
        )
    })?;
    phase("replace", || crate::replace_db(&building, db))?;
    guard.disarm();
    store.commit(&parsed.seen)?;
    if old.origin == "compiler" {
        store.retain_compiler(&keep, &reparsed_paths)?;
    }

    let mut changed_list: Vec<&str> = changed;
    changed_list.sort_unstable();
    changed_list.dedup();
    let mut out = json!({
        "root": root, "db": db, "sync": "incremental", "origin": old.origin,
        "changed": changed_list.len(),
        "changed_files": &changed_list[..changed_list.len().min(20)],
        "reparsed": reparsed,
        "files": counts.0, "symbols": counts.1, "references": counts.2,
        "total_ms": started.elapsed().as_millis(),
    });
    if let Some(why) = parsed.truncated {
        out["truncated"] = json!(truncated_note(why));
    }
    if store.global_hits() > 0 {
        out["facts_cache_hits"] = json!(store.global_hits());
    }
    Ok(out)
}

/// Write new stamps into the graph in place, its content unchanged.
fn restamp(db: &Path, snap: &Snapshot, seen: &[Seen]) -> Result<()> {
    let mut c = Connection::open(db)?;
    c.busy_timeout(Duration::from_secs(2))?;
    let tx = c.transaction()?;
    write_stamps(&tx, snap, seen)?;
    tx.commit()?;
    Ok(())
}

/// After a check found only touched files or folders (stamps moved, content the same): stamp them again in place. `false`
/// when a file's content did change meanwhile, so the caller syncs.
fn refresh_stamps(root: &Path, db: &Path) -> Result<bool> {
    let mut c = Connection::open(db)?;
    c.busy_timeout(Duration::from_secs(2))?;
    let stamps: Vec<(String, i64, i64, String)> = {
        let mut q = c.prepare("SELECT path, size, mtime, sha256 FROM stamps")?;
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let dirs: Vec<(String, i64)> = {
        let mut q = c.prepare("SELECT path, mtime FROM stamp_dirs")?;
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let files: Vec<String> = stamps.iter().map(|s| s.0.clone()).collect();
    let tx = c.transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO meta VALUES('stamped_at', ?1)",
        [footnote_core::now_ns().to_string()],
    )?;
    type StampUpdate<'a> = (&'a str, i64, i64);
    let stamp_updates: Option<Vec<StampUpdate<'_>>> = if stamps.len() >= 16 {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8);
        let chunk_size = stamps.len().div_ceil(workers);
        let parts: Vec<Option<Vec<StampUpdate<'_>>>> = std::thread::scope(|s| {
            let handles: Vec<_> = stamps
                .chunks(chunk_size)
                .map(|chunk| {
                    s.spawn(move || {
                        let mut updates = Vec::new();
                        for (p, size, mtime, sha) in chunk {
                            let Ok(m) = std::fs::metadata(root.join(p)) else {
                                return None;
                            };
                            let now =
                                (i64::try_from(m.len()).unwrap_or(i64::MAX), ts::mtime_ns(&m));
                            if now != (*size, *mtime) {
                                if hash_file(root, p).as_deref() != Some(sha.as_str()) {
                                    return None;
                                }
                                updates.push((p.as_str(), now.0, now.1));
                            }
                        }
                        Some(updates)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().ok().flatten())
                .collect()
        });
        let mut all = Vec::new();
        let mut ok = true;
        for part in parts {
            match part {
                Some(u) => all.extend(u),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        ok.then_some(all)
    } else {
        let mut updates = Vec::new();
        let mut ok = true;
        for (p, size, mtime, sha) in &stamps {
            let Ok(m) = std::fs::metadata(root.join(p)) else {
                ok = false;
                break;
            };
            let now = (i64::try_from(m.len()).unwrap_or(i64::MAX), ts::mtime_ns(&m));
            if now != (*size, *mtime) {
                if hash_file(root, p).as_deref() != Some(sha.as_str()) {
                    ok = false;
                    break;
                }
                updates.push((p.as_str(), now.0, now.1));
            }
        }
        ok.then_some(updates)
    };
    let Some(stamp_updates) = stamp_updates else {
        return Ok(false);
    };
    for (p, size, mtime) in stamp_updates {
        tx.execute(
            "UPDATE stamps SET size = ?2, mtime = ?3 WHERE path = ?1",
            params![p, size, mtime],
        )?;
    }
    let stamped: HashSet<&str> = files.iter().map(String::as_str).collect();
    let known_dirs: HashSet<&str> = dirs.iter().map(|(d, _)| d.as_str()).collect();
    let ig = ts::load_footnote_ignore(root);
    let mut new_files: Vec<String> = Vec::new();
    for (d, was) in &dirs {
        let path = abs(root, d);
        // The time is read before the listing: a file added after the listing moves it again, and the next check sees it.
        let Ok(m) = std::fs::metadata(&path) else {
            return Ok(false);
        };
        let now = ts::mtime_ns(&m);
        if now == *was {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&path) else {
            return Ok(false);
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if d.is_empty() {
                name.clone()
            } else {
                format!("{d}/{name}")
            };
            if ft.is_dir() {
                if !known_dirs.contains(rel.as_str())
                    && !name.starts_with('.')
                    && !ts::is_skipped_dir(&name)
                    && !ts::is_ignored_rel(&ig, &format!("{rel}/x"))
                {
                    return Ok(false); // a new folder: the caller syncs
                }
            } else if !stamped.contains(rel.as_str())
                && is_tracked_name(&rel)
                && !ts::is_ignored_rel(&ig, &rel)
            {
                new_files.push(rel);
            }
        }
        tx.execute(
            "UPDATE stamp_dirs SET mtime = ?2 WHERE path = ?1",
            params![d, now],
        )?;
    }
    if !ts::keep_listed(root, new_files).is_empty() {
        return Ok(false);
    }
    tx.commit()?;
    Ok(true)
}

/// A compiler definition's name as the graph stores it (display name, else the symbol's last name).
pub(crate) fn def_names(d: &scip::Document) -> Vec<(String, &'static str, i32, String)> {
    let names: HashMap<&str, &str> = d
        .symbols
        .iter()
        .map(|s| (s.symbol.as_str(), s.display_name.as_str()))
        .collect();
    let members = crate::members(d);
    let mut v: Vec<(String, &'static str, i32, String, [i32; 4])> = d
        .occurrences
        .iter()
        .filter(|o| o.roles & scip::DEFINITION != 0 && !o.symbol.starts_with("local "))
        .map(|o| {
            let name = names
                .get(o.symbol.as_str())
                .filter(|n| !n.is_empty())
                .map_or_else(
                    || crate::short_name(&o.symbol, &members),
                    |n| (*n).to_string(),
                );
            (
                name,
                crate::kind(&o.symbol),
                o.range[0],
                o.symbol.clone(),
                o.range,
            )
        })
        .collect();
    v.sort_by_key(|x| x.4);
    v.into_iter().map(|(n, k, l, s, _)| (n, k, l, s)).collect()
}

/// Parser definition -> compiler definition of the same file. `exact`: the file is unchanged, so a definition keeps its line
/// (`(line, name, kind)`); otherwise the n-th definition of a name and kind maps to the n-th, when both sides have as many.
pub(crate) fn map_defs(
    parser: &scip::Document,
    compiler: &scip::Document,
    exact: bool,
) -> HashMap<String, String> {
    let p = def_names(parser);
    let k = def_names(compiler);
    let mut out = HashMap::new();
    if exact {
        let at: HashMap<(i32, &str, &str), &str> = k
            .iter()
            .map(|(n, kind, l, s)| ((*l, n.as_str(), *kind), s.as_str()))
            .collect();
        for (n, kind, l, s) in &p {
            if let Some(c) = at.get(&(*l, n.as_str(), *kind)) {
                out.insert(s.clone(), (*c).to_string());
            }
        }
        return out;
    }
    let group = |v: &[(String, &'static str, i32, String)]| {
        let mut g: HashMap<(String, &'static str), Vec<String>> = HashMap::new();
        for (n, kind, _, s) in v {
            g.entry((n.clone(), *kind)).or_default().push(s.clone());
        }
        g
    };
    let (gp, gk) = (group(&p), group(&k));
    for (key, ps) in gp {
        if let Some(ks) = gk.get(&key).filter(|ks| ks.len() == ps.len()) {
            out.extend(ps.into_iter().zip(ks.iter().cloned()));
        }
    }
    out
}

fn clone_occurrence(o: &scip::Occurrence) -> scip::Occurrence {
    scip::Occurrence {
        range: o.range,
        symbol: o.symbol.clone(),
        roles: o.roles,
        enclosing: o.enclosing,
        rule: o.rule,
    }
}

/// The definitions `keep` (symbol -> name) of an old compiler document, each moved by as many lines as the nearest
/// definition above it (else below it) that both the compiler and the parser know (`mapped`, parser symbol -> compiler
/// symbol) moved. One
/// whose name is not on its moved line of `text` (the file now) was edited away: it comes back in the third list, gone.
fn carry(
    k: &scip::Document,
    mapped: &HashMap<String, String>,
    keep: &HashMap<String, String>,
    parsed: Option<&scip::Document>,
    text: &str,
) -> (Vec<scip::Occurrence>, Vec<scip::Symbol>, Vec<String>) {
    let new_line: HashMap<&str, i32> = parsed
        .map(|p| {
            p.occurrences
                .iter()
                .filter(|o| o.roles & scip::DEFINITION != 0)
                .filter_map(|o| Some((mapped.get(&o.symbol)?.as_str(), o.range[0])))
                .collect()
        })
        .unwrap_or_default();
    let mut anchors: Vec<(i32, i32)> = k
        .occurrences
        .iter()
        .filter(|o| o.roles & scip::DEFINITION != 0)
        .filter_map(|o| {
            Some((
                o.range[0],
                new_line.get(o.symbol.as_str())?.saturating_sub(o.range[0]),
            ))
        })
        .collect();
    anchors.sort_unstable();
    let shift = |line: i32| -> i32 {
        // Above every anchor, the first one below.
        let i = anchors.partition_point(|a| a.0 <= line);
        anchors.get(i.saturating_sub(1)).map_or(0, |a| a.1)
    };
    let moved = |r: [i32; 4], d: i32| [r[0].saturating_add(d), r[1], r[2].saturating_add(d), r[3]];
    let lines: Vec<&str> = text.lines().collect();
    let names_word = |line: i32, name: &str| -> bool {
        let Some(l) = usize::try_from(line).ok().and_then(|i| lines.get(i)) else {
            return false;
        };
        l.match_indices(name).any(|(i, _)| {
            let word = |c: char| c.is_alphanumeric() || c == '_';
            !l[..i].chars().next_back().is_some_and(word)
                && !l[i + name.len()..].chars().next().is_some_and(word)
        })
    };
    let mut occ = Vec::new();
    let mut lost: HashSet<String> = HashSet::new();
    for o in k
        .occurrences
        .iter()
        .filter(|o| o.roles & scip::DEFINITION != 0)
    {
        let Some(name) = keep.get(&o.symbol) else {
            continue;
        };
        let d = shift(o.range[0]);
        // A module's definition can be the whole file (its own `read/`), with no name to look for.
        if crate::kind(&o.symbol) != "module" && !names_word(o.range[0].saturating_add(d), name) {
            lost.insert(o.symbol.clone());
            continue;
        }
        occ.push(scip::Occurrence {
            range: moved(o.range, d),
            enclosing: o.enclosing.map(|e| moved(e, d)),
            ..clone_occurrence(o)
        });
    }
    let syms = k
        .symbols
        .iter()
        .filter(|s| keep.contains_key(&s.symbol) && !lost.contains(&s.symbol))
        .map(|s| scip::Symbol {
            symbol: s.symbol.clone(),
            display_name: s.display_name.clone(),
            signature: s.signature.clone(),
        })
        .collect();
    (occ, syms, lost.into_iter().collect())
}

pub(crate) fn translate_in_place(d: &mut scip::Document, t: &HashMap<String, String>) {
    if t.is_empty() {
        return;
    }
    for o in &mut d.occurrences {
        if let Some(mapped) = t.get(&o.symbol) {
            o.symbol.clone_from(mapped);
        }
    }
    for s in &mut d.symbols {
        if let Some(mapped) = t.get(&s.symbol) {
            s.symbol.clone_from(mapped);
        }
    }
}

fn ext(p: &str) -> &str {
    p.rsplit_once('.').map_or("", |(_, e)| e)
}

type Composed = (Vec<scip::Document>, Vec<bool>, Vec<DocRow>);

/// A compiler graph after a change: each unchanged file keeps its compiler document unless the change may have moved its
/// links (it refers to a compiler symbol that no longer exists, or the parser now links its calls differently); every
/// other covered file takes its parser document, its symbols renamed to the compiler's where the definition is the same, so
/// compiler links into it stay. `None` when the change is too large to patch.
fn compose_compiler(
    root: &Path,
    old: &Old,
    pdocs: Vec<scip::Document>,
    sha_of: &HashMap<&str, &str>,
    digests: &HashMap<String, String>,
    store: &Store,
) -> Result<Option<Composed>> {
    let parsed: HashMap<&str, &scip::Document> =
        pdocs.iter().map(|d| (d.path.as_str(), d)).collect();
    let current_sha = |p: &str| -> Option<String> {
        sha_of
            .get(p)
            .map(|s| (*s).to_string())
            .or_else(|| hash_file(root, p))
    };
    let covered_ext: HashSet<&str> = old
        .docs
        .iter()
        .filter(|(_, k, ..)| *k != DocKind::Parser)
        .map(|(p, ..)| ext(p))
        .collect();
    // Old compiler documents, and the compiler symbols that the change removed.
    let mut keep: HashMap<&str, scip::Document> = HashMap::new();
    let mut kept_sha: HashMap<&str, String> = HashMap::new();
    let mut translate_map: HashMap<String, String> = HashMap::new();
    let mut gone: HashSet<String> = HashSet::new();
    let mut moved: HashSet<&str> = HashSet::new();
    // Per changed file: the compiler's definitions the parser does not make (enum variants, fields, constants), moved with
    // the nearest definition both sides know, so links from compiler files into them stay.
    let mut carried: HashMap<&str, (Vec<scip::Occurrence>, Vec<scip::Symbol>)> = HashMap::new();
    for (path, kind, sha, _) in &old.docs {
        // A file re-parsed by an earlier sync is compared with the precise build's document again, so what only the
        // compiler defined in it is still carried over.
        let (sha, k, base) = match kind {
            DocKind::Parser => continue,
            DocKind::Compiler => (sha.clone(), store.compiler(path, sha), false),
            DocKind::Reparsed => match store.compiler_base(path) {
                Some((s, k)) => (s, Some(k), true),
                None => {
                    // What an earlier sync carried over from a compiler document that is no longer stored goes now.
                    gone.extend(old.symbols_in(path));
                    continue;
                }
            },
        };
        let sha = &sha;
        let now = current_sha(path);
        match (now, k) {
            (Some(now), Some(k)) if now == *sha && !base => {
                kept_sha.insert(path, now);
                keep.insert(path, k);
            }
            (now, k) => {
                moved.insert(path);
                if k.is_none() {
                    // No compiler document for this file (lost store): its old compiler symbols are all gone, so the
                    // files that link to them are re-parsed rather than left pointing at nothing.
                    gone.extend(old.symbols_in(path));
                }
                let mapped = match (&k, now.is_some(), parsed.get(path.as_str())) {
                    (Some(k), true, Some(p)) => map_defs(p, k, false),
                    _ => HashMap::new(),
                };
                let still: HashSet<&String> = mapped.values().collect();
                // In a file still there, a definition is gone when the parser sees fewer definitions of its name than
                // before the change; a name the parser never defined (an enum variant, a field) is carried over. Without
                // the parser's earlier view, every unmapped function and type counts as gone.
                let removed = store
                    .any_facts(path, sha)
                    .zip(parsed.get(path.as_str()))
                    .map(|(old_facts, p)| {
                        let mut n: HashMap<String, i64> = HashMap::new();
                        for name in old_facts.def_names() {
                            *n.entry(name).or_default() += 1;
                        }
                        for (name, ..) in def_names(p) {
                            if let Some(c) = n.get_mut(&name) {
                                *c -= 1;
                            }
                        }
                        n
                    });
                let exists = now.is_some();
                // A name the parser defines now but could not pair with the compiler's (a function under two `cfg`s)
                // is the parser's: the compiler's definition goes, and links into it with it.
                let parser_now: HashSet<(String, &str)> = parsed
                    .get(path.as_str())
                    .map(|p| def_names(p).into_iter().map(|x| (x.0, x.1)).collect())
                    .unwrap_or_default();
                let mut keep_defs: HashMap<String, String> = HashMap::new();
                if let Some(k) = &k {
                    for (name, kind, _, sym) in def_names(k) {
                        if still.contains(&sym) {
                            continue;
                        }
                        let is_gone = !exists
                            || parser_now.contains(&(name.clone(), kind))
                            || match &removed {
                                Some(r) => r.get(&name).is_some_and(|&c| c > 0),
                                None => matches!(kind, "function" | "type"),
                            };
                        if is_gone {
                            gone.insert(sym);
                        } else {
                            keep_defs.insert(sym, name);
                        }
                    }
                }
                if let (Some(k), true) = (&k, exists && !keep_defs.is_empty()) {
                    let text = read_regular(root, path)
                        .map(|b| String::from_utf8_lossy(&b).into_owned())
                        .unwrap_or_default();
                    let (occ, syms, lost) = carry(
                        k,
                        &mapped,
                        &keep_defs,
                        parsed.get(path.as_str()).copied(),
                        &text,
                    );
                    gone.extend(lost);
                    carried.insert(path, (occ, syms));
                }
                translate_map.extend(mapped);
            }
        }
    }
    // Unchanged compiler files that the change reaches go back to the parser.
    let old_digest: HashMap<&str, &str> = old
        .docs
        .iter()
        .map(|(p, _, _, d)| (p.as_str(), d.as_str()))
        .collect();
    let mut downgrade: HashSet<&str> = HashSet::new();
    for (path, k) in &keep {
        let refers_gone = k
            .occurrences
            .iter()
            .any(|o| o.roles & scip::DEFINITION == 0 && gone.contains(&o.symbol));
        let relinked = parsed.contains_key(path)
            && old_digest.get(path).copied().filter(|d| !d.is_empty())
                != digests.get(*path).map(String::as_str);
        if refers_gone || relinked {
            downgrade.insert(path);
        }
    }
    let total = old.docs.len().max(pdocs.len());
    let new_files = pdocs
        .iter()
        .filter(|d| !old_digest.contains_key(d.path.as_str()))
        .count();
    let reparsing = moved.len() + downgrade.len() + new_files;
    if reparsing > LARGE_MIN.max((total as f64 * LARGE_SHARE) as usize) {
        return Ok(None);
    }
    // Every file with a compiler document: its parser definitions renamed to the compiler's (same line, name and kind).
    for (path, k) in &keep {
        if let Some(p) = parsed.get(path) {
            translate_map.extend(map_defs(p, k, true));
        }
    }
    drop(parsed);
    let old_kind: HashMap<&str, DocKind> =
        old.docs.iter().map(|(q, k, ..)| (q.as_str(), *k)).collect();
    let mut parsed_owned: HashMap<String, scip::Document> = HashMap::with_capacity(pdocs.len());
    let mut ppaths: Vec<String> = Vec::with_capacity(pdocs.len());
    for d in pdocs {
        ppaths.push(d.path.clone());
        parsed_owned.insert(d.path.clone(), d);
    }
    let mut docs = Vec::with_capacity(old.docs.len().max(ppaths.len()));
    let mut flags = Vec::with_capacity(old.docs.len().max(ppaths.len()));
    let mut rows = Vec::with_capacity(old.docs.len().max(ppaths.len()));
    let mut placed: HashSet<&str> = HashSet::new();
    let mut place = |path: &str,
                     docs: &mut Vec<scip::Document>,
                     flags: &mut Vec<bool>,
                     rows: &mut Vec<DocRow>| {
        let digest = digests.get(path).cloned().unwrap_or_default();
        if !downgrade.contains(path)
            && let Some(k) = keep.remove(path)
        {
            docs.push(k);
            flags.push(true);
            rows.push(DocRow {
                path: path.to_string(),
                kind: DocKind::Compiler,
                sha: kept_sha.get(path).cloned().unwrap_or_default(),
                digest,
            });
            return;
        }
        let Some(mut p) = parsed_owned.remove(path) else {
            return; // deleted, or a compiler file the parser cannot read: its rows go
        };
        let was = old_kind.get(path).copied();
        let covered = match was {
            Some(DocKind::Parser) => false,
            Some(_) => true,
            None => covered_ext.contains(ext(path)),
        };
        // Uncovered files are written as a fresh compiler build writes them: parser symbols, no renaming.
        if covered {
            translate_in_place(&mut p, &translate_map);
            if let Some((occ, syms)) = carried.remove(path) {
                p.occurrences.extend(occ);
                p.symbols.extend(syms);
            }
        }
        docs.push(p);
        flags.push(false);
        rows.push(DocRow {
            path: path.to_string(),
            kind: if covered {
                DocKind::Reparsed
            } else {
                DocKind::Parser
            },
            sha: sha_of
                .get(path)
                .map_or_else(String::new, |s| (*s).to_string()),
            digest,
        });
    };
    for (path, ..) in &old.docs {
        if placed.insert(path.as_str()) {
            place(path, &mut docs, &mut flags, &mut rows);
        }
    }
    for path in &ppaths {
        if placed.insert(path.as_str()) {
            place(path, &mut docs, &mut flags, &mut rows);
        }
    }
    Ok(Some((docs, flags, rows)))
}

// ---------------------------------------------------------------------------------------------------------------------
// Query time.

/// What `reconcile` did before a query.
#[derive(Debug)]
#[non_exhaustive]
pub enum Reconciled {
    /// The graph matches the disk (stamps refreshed if only they had moved).
    Fresh,
    /// The graph was out of date and is current now.
    Synced(Value),
    /// Another build or sync of the graph was still running after `wait`: the answer says the graph is updating.
    Updating,
    /// The graph cannot follow edits for now (its last build's parser pass failed, within `PARSER_RETRY_SECS`): nothing is
    /// started, and the answer says why.
    Skipped,
    /// Too many files changed to sync inside a query, or the graph predates change tracking: run `sync` in the
    /// background. The answer says the graph is out of date.
    Background,
}

/// Before answering from the graph of `root`: compare it with the disk and, when at most `inline_limit` files changed,
/// sync it now. A build or sync already running is waited for up to `wait`.
pub fn reconcile(
    root: &Path,
    db: &Path,
    inline_limit: usize,
    wait: Duration,
) -> Result<Reconciled> {
    if !db.is_file() {
        return Ok(Reconciled::Fresh);
    }
    let started = Instant::now();
    loop {
        let c = checked(db)?;
        let f = &c.freshness;
        if f.clean() {
            return Ok(Reconciled::Fresh);
        }
        // A graph whose parser pass failed is not rebuilt after every query: the background sync would skip it anyway.
        if !f.tracked
            && f.parser_failed
                .as_ref()
                .is_some_and(|(at, _)| footnote_core::now_secs_i64() - at < PARSER_RETRY_SECS)
        {
            return Ok(Reconciled::Skipped);
        }
        if !f.updating && (!f.tracked || f.changed() > inline_limit) {
            return Ok(Reconciled::Background);
        }
        // Only a full build updates a graph without change tracking, and it takes far longer than `wait` (#421).
        if f.updating && !f.tracked {
            return Ok(Reconciled::Updating);
        }
        let changed = f.changed();
        if !f.updating
            && let Some(v) = try_sync_with_freshness(root, db, Some(c))?
        {
            if v["sync"] == NEEDS_FULL {
                return Ok(Reconciled::Background);
            }
            return Ok(if changed == 0 {
                Reconciled::Fresh
            } else {
                Reconciled::Synced(v)
            });
        }
        // Wait on the graph lock itself instead of re-running a full-repo `check_now` every 40 ms.
        loop {
            let elapsed = started.elapsed();
            if elapsed >= wait {
                return Ok(Reconciled::Updating);
            }
            let remaining = wait.saturating_sub(elapsed);
            std::thread::sleep(remaining.min(Duration::from_millis(40)));
            if !updating(db) {
                break;
            }
        }
        forget_check(db);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_utc_formats_known_instants() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso_utc(1_795_860_245), "2026-11-28T10:04:05Z");
    }

    /// #286: files the parser never reads do not count as "without facts", so they cannot push every edit to the background.
    #[test]
    fn files_the_parser_never_reads_are_not_waited_for() {
        let t = tempfile::tempdir().unwrap();
        let big = vec![b'#'; usize::try_from(ts::MAX_FILE).unwrap() + 1];
        let mut docs = Vec::new();
        let mut add = |name: String, bytes: &[u8]| {
            std::fs::write(t.path().join(&name), bytes).unwrap();
            docs.push((name, DocKind::Compiler, "sha".to_string(), String::new()));
        };
        for i in 0..3 {
            add(format!("big{i}.py"), &big);
            add(format!("other{i}.kt"), b"fun a() {}");
        }
        add(
            "small.py".into(),
            b"x = 1
",
        );
        assert_eq!(
            unparsed(
                t.path(),
                &docs,
                &HashMap::new(),
                ts::MAX_FILES,
                ts::MAX_TOTAL_BYTES,
                |_, _| false
            ),
            1
        );
        assert_eq!(
            unparsed(
                t.path(),
                &docs,
                &HashMap::new(),
                ts::MAX_FILES,
                ts::MAX_TOTAL_BYTES,
                |p, _| p == "small.py"
            ),
            0
        );
    }

    /// #315: the parser reads only the first `MAX_FILES` files in path order; the ones past the cap never get facts.
    #[test]
    fn files_past_the_parser_cap_are_not_waited_for() {
        let t = tempfile::tempdir().unwrap();
        let mut docs = Vec::new();
        for name in ["d.py", "a.py", "c.py", "b.py", "e.py"] {
            std::fs::write(
                t.path().join(name),
                "x = 1
",
            )
            .unwrap();
            docs.push((
                name.to_string(),
                DocKind::Compiler,
                "sha".to_string(),
                String::new(),
            ));
        }
        std::fs::write(t.path().join("a.kt"), "fun a() {}").unwrap();
        docs.push((
            "a.kt".into(),
            DocKind::Compiler,
            "sha".into(),
            String::new(),
        ));
        // Cap 3 keeps a.py, b.py, c.py.
        assert_eq!(
            unparsed(
                t.path(),
                &docs,
                &HashMap::new(),
                3,
                ts::MAX_TOTAL_BYTES,
                |_, _| false
            ),
            3
        );
        assert_eq!(
            unparsed(
                t.path(),
                &docs,
                &HashMap::new(),
                3,
                ts::MAX_TOTAL_BYTES,
                |p, _| p == "a.py"
            ),
            2
        );
        // d.py and e.py are past the cap: their missing facts do not count.
        assert_eq!(
            unparsed(
                t.path(),
                &docs,
                &HashMap::new(),
                3,
                ts::MAX_TOTAL_BYTES,
                |p, _| p < "d"
            ),
            0
        );
        assert_eq!(
            unparsed(
                t.path(),
                &docs,
                &HashMap::new(),
                5,
                ts::MAX_TOTAL_BYTES,
                |p, _| p < "d"
            ),
            2
        );
    }

    /// #585: files past the parser's byte budget cut never get facts, so they do not count as waiting.
    #[test]
    fn files_past_the_byte_budget_are_not_waited_for() {
        let t = tempfile::tempdir().unwrap();
        let mut docs = Vec::new();
        for name in ["d.py", "a.py", "c.py", "b.py"] {
            std::fs::write(t.path().join(name), "x = 1\n").unwrap();
            docs.push((
                name.to_string(),
                DocKind::Compiler,
                "sha".to_string(),
                String::new(),
            ));
        }
        let each = 6; // "x = 1\n"
        // Room for two files: a.py and b.py are read, c.py and d.py are past the cut.
        assert_eq!(
            unparsed(t.path(), &docs, &HashMap::new(), 10, each * 2, |_, _| false),
            2
        );
        assert_eq!(
            unparsed(t.path(), &docs, &HashMap::new(), 10, each * 2, |p, _| p
                < "c"),
            0
        );
        // Room for every file: all four wait.
        assert_eq!(
            unparsed(t.path(), &docs, &HashMap::new(), 10, each * 4, |_, _| false),
            4
        );
    }

    /// #585 review: a size a check has just confirmed is used without a stat, so a large repository keeps its fast path,
    /// and a file the check found grown is read from disk.
    #[test]
    fn verified_sizes_stand_in_for_a_stat() {
        let t = tempfile::tempdir().unwrap();
        let mut docs = Vec::new();
        for name in ["a.py", "b.py"] {
            std::fs::write(t.path().join(name), "x = 1\n").unwrap();
            docs.push((
                name.to_string(),
                DocKind::Compiler,
                "sha".to_string(),
                String::new(),
            ));
        }
        // The stamped size of a.py fills the budget: b.py is past the cut without reading a.py's size from disk.
        let verified = HashMap::from([("a.py".to_string(), 100)]);
        assert_eq!(
            unparsed(t.path(), &docs, &verified, 10, 100, |_, _| false),
            1
        );
        // Not verified (the check found it moved): its size on disk leaves room for both.
        assert_eq!(
            unparsed(t.path(), &docs, &HashMap::new(), 10, 100, |_, _| false),
            2
        );
    }

    /// #585: the `graph` block of an answer (the MCP status) says when the parser stopped at a cap, with the build's wording.
    #[test]
    fn the_graph_block_shows_a_truncated_build() {
        let mut f = Freshness {
            tracked: true,
            origin: "resolved".into(),
            ..Freshness::default()
        };
        assert!(f.to_json().get("truncated").is_none());
        f.truncated = Some("source byte budget".into());
        assert_eq!(
            f.to_json()["truncated"],
            "the parser stopped at its source byte budget: later files in path order have no documents"
        );
    }

    #[test]
    fn folders_include_every_parent() {
        assert_eq!(
            folders(["a/b/c.rs", "a/d.rs", "e.py"].into_iter()),
            vec!["", "a", "a/b"]
        );
    }

    #[test]
    fn inputs_are_manifests_configs_and_ignore_files() {
        assert!(is_input("crates/x/Cargo.toml"));
        assert!(is_input("tsconfig.base.json"));
        assert!(is_input(".footnoteignore"));
        assert!(is_input("src/.gitignore"));
        assert!(!is_input("package.json"));
    }

    /// Review of #419, finding 2: a new release re-reads parser facts but keeps the precise pass's documents; a new shape of
    /// those documents drops them.
    #[test]
    fn a_new_facts_version_keeps_compiler_documents() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("g.db");
        let doc = scip::Document {
            path: "src/a.rs".into(),
            ..scip::Document::default()
        };
        {
            let mut st = Store::open(&db, false).unwrap();
            st.put_compiler(&[("src/a.rs".into(), "abc".into(), &doc)])
                .unwrap();
            st.c.execute("UPDATE meta SET value = 'older' WHERE key = 'version'", [])
                .unwrap();
        }
        let st = Store::open(&db, false).unwrap();
        assert!(
            st.compiler("src/a.rs", "abc").is_some(),
            "kept across a facts version"
        );
        st.c.execute(
            "UPDATE meta SET value = 'older' WHERE key = 'compiler_version'",
            [],
        )
        .unwrap();
        drop(st);
        let st = Store::open(&db, false).unwrap();
        assert!(
            st.compiler("src/a.rs", "abc").is_none(),
            "dropped on a new shape"
        );
    }

    #[test]
    fn lang_cache_key_separates_ts_tsx_and_skips_cobol() {
        assert_eq!(ts::lang_cache_key("src/a.ts"), Some("ts"));
        assert_eq!(ts::lang_cache_key("src/a.tsx"), Some("tsx"));
        assert_eq!(ts::lang_cache_key("src/a.rs"), Some("rs"));
        assert_eq!(ts::lang_cache_key("src/a.cbl"), None);
        assert_eq!(ts::lang_cache_key("src/a.cob"), None);
        assert_eq!(ts::lang_cache_key("README.md"), None);
        assert!(global_facts_path(Path::new("rel.db")).is_none());
    }

    #[test]
    fn shared_facts_cache_reuses_across_dbs_and_promotes_to_l1() {
        let dir = tempfile::tempdir().unwrap();
        let root1 = dir.path().join("wt1");
        let root2 = dir.path().join("wt2");
        let macro_src =
            "macro_rules! call_it {\n    ($f:ident, |$x:ident| $b:expr) => { $f(|$x| $b) };\n}\n";
        let lib_src = "pub fn alpha() -> i32 { 1 }\n";
        for root in [&root1, &root2] {
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
            std::fs::write(root.join("src/macros.rs"), macro_src).unwrap();
            std::fs::write(root.join("src/lib.rs"), lib_src).unwrap();
        }
        let files = vec!["src/macros.rs".to_string(), "src/lib.rs".to_string()];
        let db1 = dir.path().join("wt1.db");
        let db2 = dir.path().join("wt2.db");
        let global = global_facts_path(&db1).unwrap();

        let lib_sha = {
            let mut s1 = Store::open(&db1, true).unwrap();
            let p1 = ts::index_with(&root1, "demo", files.clone(), &mut s1).unwrap();
            assert_eq!(s1.global_hits(), 0);
            let lib_sha = p1
                .seen
                .iter()
                .find(|s| s.path == "src/lib.rs")
                .unwrap()
                .sha
                .clone();
            s1.commit(&p1.seen).unwrap();
            lib_sha
        };
        assert!(global.is_file(), "shared.facts-cache should be populated");

        // Fresh build of a second graph (`db2`, as in a new worktree) hits L2 (macros + 2 files) and promotes into `wt2.facts`.
        {
            let mut s2 = Store::open(&db2, true).unwrap();
            let p2 = ts::index_with(&root2, "demo", files.clone(), &mut s2).unwrap();
            assert_eq!(s2.global_hits(), 3);
            s2.commit(&p2.seen).unwrap();
        }

        // Remove L2 completely: `db2` now serves both macros and FileFacts purely from L1 (`wt2.facts`).
        remove_sqlite_files(&global);
        let mut s2_inc = Store::open(&db2, false).unwrap();
        assert!(s2_inc.has_facts("src/lib.rs", &lib_sha));
        assert_eq!(
            s2_inc
                .any_facts("src/lib.rs", &lib_sha)
                .unwrap()
                .def_names()
                .collect::<Vec<_>>(),
            vec!["alpha".to_string()]
        );
        let _ = ts::index_with(&root2, "demo", files, &mut s2_inc).unwrap();
        assert_eq!(s2_inc.global_hits(), 0);
    }

    #[test]
    fn shared_facts_cache_resets_on_older_version_or_corruption_and_prunes_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "def a():\n    return 1\n").unwrap();
        let files = vec!["src/a.py".to_string()];
        let db1 = dir.path().join("g1.db");
        let db2 = dir.path().join("g2.db");
        let global = global_facts_path(&db1).unwrap();
        {
            let mut s1 = Store::open(&db1, true).unwrap();
            let p1 = ts::index_with(&root, "demo", files.clone(), &mut s1).unwrap();
            s1.commit(&p1.seen).unwrap();
        }

        // Older meta version drops stale L2 rows instead of reusing them.
        {
            let c = Connection::open(&global).unwrap();
            c.execute("UPDATE meta SET value = 'older' WHERE key = 'version'", [])
                .unwrap();
        }
        {
            let mut s2 = Store::open(&db2, true).unwrap();
            let p2 = ts::index_with(&root, "demo", files.clone(), &mut s2).unwrap();
            assert_eq!(s2.global_hits(), 0);
            s2.commit(&p2.seen).unwrap();
        }

        // Corrupt bytes in shared.facts-cache recover cleanly on open.
        drop(std::fs::write(&global, b"not a sqlite db"));
        let mut s3 = Store::open(&db2, true).unwrap();
        let p3 = ts::index_with(&root, "demo", files, &mut s3).unwrap();
        assert_eq!(s3.global_hits(), 0);
        s3.commit(&p3.seen).unwrap();
        assert!(s3.global.is_some());

        // Pruning drops the oldest `last_used` rows down to `max_rows`.
        let c = &mut s3.global.as_mut().unwrap().c;
        {
            let tx = c.transaction().unwrap();
            tx.execute("DELETE FROM facts", []).unwrap();
            for i in 0..5 {
                tx.execute(
                    "INSERT INTO facts(lang, sha, fp, body, last_used) VALUES('py', ?1, 'fp0', X'7B7D', ?2)",
                    params![format!("s{i}"), i + 1],
                )
                .unwrap();
            }
            GlobalCache::prune_table(&tx, "facts", 3, 4).unwrap();
            tx.commit().unwrap();
        }
        let shas: Vec<String> = {
            let mut q = c
                .prepare("SELECT sha FROM facts ORDER BY last_used ASC")
                .unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(shas, vec!["s2", "s3", "s4"]);
    }

    #[test]
    fn cpp_grammar_change_invalidates_unchanged_sources() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.cpp"), "void hello() {}").unwrap();
        let db = dir.path().join("g.db");
        crate::index_parser(&root, &db).unwrap();
        let c = Connection::open(&db).unwrap();
        let enabled = ts::cpp_plugin::language().is_some();
        c.execute(
            "INSERT OR REPLACE INTO meta VALUES('lang_cpp', ?1)",
            [(!enabled).to_string()],
        )
        .unwrap();
        drop(c);
        assert!(read_old(&db).unwrap().is_none());
        let (summary, _) = crate::index_fast(&root, &db).unwrap();
        assert_eq!(summary["files"], usize::from(enabled));
        let c = Connection::open(&db).unwrap();
        assert_eq!(meta(&c, "lang_cpp"), Some(enabled.to_string()));
    }

    /// #420 item 3: a sync opens the old graph once, however many files ask for their old symbols.
    #[test]
    fn the_old_graph_is_opened_once_per_sync() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        for f in ["a.py", "b.py", "c.py"] {
            std::fs::write(
                root.join(f),
                format!("def f_{}():\n    return 1\n", &f[..1]),
            )
            .unwrap();
        }
        let db = dir.path().join("g.db");
        crate::index_parser(&root, &db).unwrap();
        let before = GRAPH_OPENS.with(std::cell::Cell::get);
        let old = read_old(&db).unwrap().unwrap();
        for f in ["a.py", "b.py", "c.py", "a.py"] {
            assert!(!old.symbols_in(f).is_empty(), "{f}");
        }
        assert_eq!(GRAPH_OPENS.with(std::cell::Cell::get) - before, 1);
        old.close();
        assert!(
            old.symbols_in("a.py").is_empty(),
            "closed before the graph is replaced"
        );
    }

    fn small_py_graph() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("a.py"), "def alpha():\n    return 1\n").unwrap();
        std::fs::write(
            root.join("b.py"),
            "from a import alpha\n\ndef beta():\n    return alpha()\n",
        )
        .unwrap();
        let db = dir.path().join("g.db");
        crate::index_parser(&root, &db).unwrap();
        (dir, root, db)
    }

    fn phases_since(mark: usize) -> Vec<(&'static str, Duration)> {
        PHASES.with(|p| p.borrow()[mark..].to_vec())
    }

    fn phase_mark() -> usize {
        PHASES.with(|p| p.borrow().len())
    }

    /// #510: a dirty query checks the disk once across `reconcile` and `try_sync`.
    #[test]
    fn a_dirty_query_checks_the_disk_once() {
        let (_dir, root, db) = small_py_graph();
        std::fs::write(root.join("a.py"), "def alpha():\n    return 2\n").unwrap();
        forget_check(&db);
        let mark = phase_mark();
        let r = reconcile(&root, &db, 32, Duration::from_secs(2)).unwrap();
        assert!(matches!(r, Reconciled::Synced(_)), "{r:?}");
        let ps = phases_since(mark);
        let checks = ps.iter().filter(|(n, _)| *n == "check").count();
        let facts = ps.iter().filter(|(n, _)| *n == "facts").count();
        assert_eq!(checks, 1, "expected 1 check, got phases: {ps:?}");
        assert_eq!(facts, 1, "expected 1 facts phase, got phases: {ps:?}");
    }

    /// #510: if another writer replaces the graph before `GraphLock` is acquired, the pre-lock check is discarded.
    #[test]
    fn a_graph_replaced_after_the_check_is_checked_again() {
        let (_dir, root, db) = small_py_graph();
        std::fs::write(root.join("a.py"), "def alpha():\n    return 2\n").unwrap();
        forget_check(&db);
        let pre = checked(&db).unwrap();
        assert_eq!(pre.freshness.changed(), 1);
        sync(&root, &db).unwrap();
        let mark = phase_mark();
        let v = try_sync_with_freshness(&root, &db, Some(pre))
            .unwrap()
            .unwrap();
        assert_eq!(v["sync"], "nothing changed", "{v}");
        let names: Vec<&str> = phases_since(mark).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["check"]);
    }

    #[derive(Debug, PartialEq, Eq)]
    struct GraphSnapshot {
        files: Vec<(String, String)>,
        symbols: Vec<(String, String, i64)>,
        docs: Vec<(String, String, String, String)>,
    }

    fn graph_snapshot(db: &Path) -> GraphSnapshot {
        let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let files = {
            let mut q = c
                .prepare("SELECT path, sha256 FROM files ORDER BY path")
                .unwrap();
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let symbols = {
            let mut q = c
                .prepare(
                    "SELECT f.path, s.scip, s.line FROM symbols s JOIN files f ON f.id = s.file_id ORDER BY f.path, s.scip, s.line",
                )
                .unwrap();
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let docs = {
            let mut q = c
                .prepare("SELECT path, kind, sha256, digest FROM docs ORDER BY path")
                .unwrap();
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        GraphSnapshot {
            files,
            symbols,
            docs,
        }
    }

    #[test]
    fn incremental_sync_matches_clean_rebuild_across_edits_renames_and_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("demo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("a.py"), "def alpha():\n    return 1\n").unwrap();
        std::fs::write(
            root.join("b.py"),
            "from a import alpha\n\ndef beta():\n    return alpha()\n",
        )
        .unwrap();
        std::fs::write(root.join("c.py"), "def gamma():\n    return 3\n").unwrap();
        let db_inc = dir.path().join("inc.db");
        crate::index_parser(&root, &db_inc).unwrap();

        // Edit a.py, rename b.py -> b_moved.py, delete c.py, add d.py.
        std::fs::write(root.join("a.py"), "def alpha():\n    return 42\n").unwrap();
        std::fs::rename(root.join("b.py"), root.join("b_moved.py")).unwrap();
        std::fs::remove_file(root.join("c.py")).unwrap();
        std::fs::write(
            root.join("d.py"),
            "from b_moved import beta\n\ndef delta():\n    return beta()\n",
        )
        .unwrap();

        let v = sync(&root, &db_inc).unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");

        let db_clean = dir.path().join("clean.db");
        crate::index_parser(&root, &db_clean).unwrap();
        assert_eq!(graph_snapshot(&db_inc), graph_snapshot(&db_clean));
    }

    #[test]
    fn incremental_sync_recovers_from_corrupt_facts_caches() {
        let (_dir, root, db) = small_py_graph();
        std::fs::write(facts_path(&db), b"corrupt sqlite bytes").unwrap();
        if let Some(g) = global_facts_path(&db) {
            std::fs::write(g, b"corrupt global bytes").unwrap();
        }
        std::fs::write(root.join("a.py"), "def alpha():\n    return 99\n").unwrap();
        let v = sync(&root, &db).unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");
        let db_clean = root.parent().unwrap().join("clean.db");
        crate::index_parser(&root, &db_clean).unwrap();
        assert_eq!(graph_snapshot(&db), graph_snapshot(&db_clean));
    }

    #[test]
    fn try_sync_respects_lock_contention_and_resumes_after_unlock() {
        let (_dir, root, db) = small_py_graph();
        std::fs::write(root.join("a.py"), "def alpha():\n    return 7\n").unwrap();
        forget_check(&db);
        let held = lock(&db).unwrap();
        assert!(
            try_sync(&root, &db).unwrap().is_none(),
            "try_sync must skip while GraphLock is held"
        );
        drop(held);
        let v = try_sync(&root, &db).unwrap().unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");
    }

    #[test]
    fn schema_version_invalidation_forces_full_then_rebuilds_cleanly() {
        let (_dir, root, db) = small_py_graph();
        {
            let c = Connection::open(facts_path(&db)).unwrap();
            c.execute(
                "UPDATE meta SET value = 'stale-v0' WHERE key = 'version'",
                [],
            )
            .unwrap();
        }
        std::fs::write(root.join("a.py"), "def alpha():\n    return 11\n").unwrap();
        forget_check(&db);
        assert!(!Store::facts_current(&db));
        let inline = try_sync(&root, &db).unwrap().unwrap();
        assert_eq!(inline["sync"], NEEDS_FULL, "{inline}");

        let bg = sync(&root, &db).unwrap();
        assert_eq!(bg["sync"], "incremental", "{bg}");
        assert!(Store::facts_current(&db));
        let db_clean = root.parent().unwrap().join("clean.db");
        crate::index_parser(&root, &db_clean).unwrap();
        assert_eq!(graph_snapshot(&db), graph_snapshot(&db_clean));
    }

    /// #510: an in-place restamp in the same filesystem clock tick still invalidates the carried check via `stamped_at`.
    #[test]
    fn a_graph_restamped_in_the_same_tick_is_checked_again() {
        let (_dir, root, db) = small_py_graph();
        std::fs::write(root.join("a.py"), "def alpha():\n    return 2\n").unwrap();
        forget_check(&db);
        let pre = checked(&db).unwrap();
        let prev_mtime = pre.graph.mtime.unwrap();
        let prev_stamped = pre.graph.stamped_at.as_deref().unwrap().to_string();
        let next_stamped = prev_stamped
            .parse::<i64>()
            .unwrap()
            .saturating_add(1)
            .to_string();
        {
            let c = Connection::open(&db).unwrap();
            c.execute(
                "UPDATE meta SET value = ?1 WHERE key = 'stamped_at'",
                [&next_stamped],
            )
            .unwrap();
        }
        std::fs::OpenOptions::new()
            .write(true)
            .open(&db)
            .unwrap()
            .set_modified(prev_mtime)
            .unwrap();
        assert_eq!(db_mtime(&db), pre.graph.mtime);
        let mark = phase_mark();
        let v = try_sync_with_freshness(&root, &db, Some(pre))
            .unwrap()
            .unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");
        let checks = phases_since(mark)
            .iter()
            .filter(|(n, _)| *n == "check")
            .count();
        assert_eq!(checks, 1);
    }

    /// #510: a carried clean check is never trusted under the lock.
    #[test]
    fn a_carried_clean_check_is_never_trusted() {
        let (_dir, root, db) = small_py_graph();
        forget_check(&db);
        let pre = checked(&db).unwrap();
        assert!(pre.freshness.clean());
        std::fs::write(root.join("a.py"), "def alpha():\n    return 3\n").unwrap();
        let mark = phase_mark();
        let v = try_sync_with_freshness(&root, &db, Some(pre))
            .unwrap()
            .unwrap();
        assert_eq!(v["sync"], "incremental", "{v}");
        let checks = phases_since(mark)
            .iter()
            .filter(|(n, _)| *n == "check")
            .count();
        assert_eq!(checks, 1);
    }

    #[test]
    #[ignore = "benchmark: set FOOTNOTE_RUN_BENCHES=1 to run"]
    fn bench_dirty_query_510() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none_or(|v| v != "1") {
            return;
        }
        if cfg!(debug_assertions) {
            eprintln!("bench_dirty_query_510: skipped in debug build; run with --release");
            return;
        }
        let n_files: usize = std::env::var("FOOTNOTE_SYNC_BENCH_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2400)
            .max(2);
        let dir = match std::env::var_os("FOOTNOTE_BENCH_WORK_DIR") {
            Some(base) => tempfile::tempdir_in(base).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"bench\"\n").unwrap();
        let per_dir = 50usize;
        for i in 0..n_files {
            let d = root.join(format!("m{}", i / per_dir));
            if i % per_dir == 0 {
                std::fs::create_dir_all(&d).unwrap();
            }
            let next = (i + 1) % n_files;
            let body = format!(
                "from m{}.f{next} import fn_{next}\n\ndef fn_{i}(x):\n    return fn_{next}(x + 1)\n",
                next / per_dir
            );
            std::fs::write(d.join(format!("f{i}.py")), body).unwrap();
        }
        let git_ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .output()
            .is_ok_and(|o| o.status.success());
        let listing = if git_ok {
            let _ = std::process::Command::new("git")
                .args(["add", "."])
                .current_dir(&root)
                .output();
            "git"
        } else {
            "walker"
        };
        // Avoid racy timestamps on the 2,399 unchanged files so `check` does not re-hash the entire tree.
        std::thread::sleep(Duration::from_nanos(
            u64::try_from(RACY_NS).unwrap_or(3_000_000_000) + 100_000_000,
        ));
        let db = dir.path().join("graph.db");
        crate::index_parser(&root, &db).unwrap();

        #[derive(Default)]
        struct Sample {
            check: f64,
            snapshot: f64,
            facts: f64,
            write: f64,
            replace: f64,
            other: f64,
            total: f64,
        }

        let edit_target = root.join("m0/f0.py");
        let mut iter_seq = 1usize;
        let mut run_arm = |after: bool| -> Sample {
            iter_seq += 1;
            let body = format!(
                "from m0.f1 import fn_1\n\ndef fn_0(x):\n    return fn_1(x + {iter_seq})\n"
            );
            std::fs::write(&edit_target, body).unwrap();
            forget_check(&db);
            PHASES.with(|p| p.borrow_mut().clear());
            let t0 = Instant::now();
            if after {
                let r = reconcile(&root, &db, 32, Duration::from_secs(2)).unwrap();
                match r {
                    Reconciled::Synced(v) => {
                        assert_eq!(v["sync"], "incremental", "{v}");
                        assert_eq!(v["changed"], 1, "{v}");
                    }
                    other => panic!("expected Synced, got {other:?}"),
                }
            } else {
                let c = checked(&db).unwrap();
                assert_eq!(c.freshness.changed(), 1);
                let v = try_sync_with_freshness(&root, &db, None).unwrap().unwrap();
                assert_eq!(v["sync"], "incremental", "{v}");
                assert_eq!(v["changed"], 1, "{v}");
            }
            let total = t0.elapsed().as_secs_f64() * 1000.0;
            let ps = PHASES.with(|p| p.borrow().clone());
            let checks = ps.iter().filter(|(n, _)| *n == "check").count();
            assert_eq!(checks, if after { 1 } else { 2 }, "phases={ps:?}");
            let sum = |name: &str| -> f64 {
                ps.iter()
                    .filter(|(n, _)| *n == name)
                    .map(|(_, d)| d.as_secs_f64() * 1000.0)
                    .sum()
            };
            let check = sum("check");
            let snapshot = sum("snapshot");
            let facts = sum("facts");
            let write = sum("write");
            let replace = sum("replace");
            let other = (total - (check + snapshot + facts + write + replace)).max(0.0);
            Sample {
                check,
                snapshot,
                facts,
                write,
                replace,
                other,
                total,
            }
        };

        let warmups = 2usize;
        let pairs = 15usize;
        for w in 0..warmups {
            if w % 2 == 0 {
                let _ = run_arm(false);
                let _ = run_arm(true);
            } else {
                let _ = run_arm(true);
                let _ = run_arm(false);
            }
        }
        let mut before_samples = Vec::with_capacity(pairs);
        let mut after_samples = Vec::with_capacity(pairs);
        let mut deltas = Vec::with_capacity(pairs);
        for p in 0..pairs {
            let (b, a) = if p % 2 == 0 {
                let b = run_arm(false);
                let a = run_arm(true);
                (b, a)
            } else {
                let a = run_arm(true);
                let b = run_arm(false);
                (b, a)
            };
            deltas.push(a.total - b.total);
            before_samples.push(b);
            after_samples.push(a);
        }

        let stats = |mut v: Vec<f64>| -> (f64, f64, f64) {
            v.sort_by(f64::total_cmp);
            let mid = v.len() / 2;
            let med = if v.len() % 2 == 1 {
                v[mid]
            } else {
                (v[mid - 1] + v[mid]) / 2.0
            };
            (med, v[0], v[v.len() - 1])
        };
        let fmt_phase = |samples: &[Sample], f: fn(&Sample) -> f64| -> String {
            let (med, lo, hi) = stats(samples.iter().map(f).collect());
            format!("{med:.2} ({lo:.2}..{hi:.2})")
        };
        let (b_med, _, _) = stats(before_samples.iter().map(|s| s.total).collect());
        let (a_med, _, _) = stats(after_samples.iter().map(|s| s.total).collect());
        let (d_med, _, _) = stats(deltas);
        let pct = if b_med > 0.0 {
            d_med / b_med * 100.0
        } else {
            0.0
        };
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        eprintln!(
            "bench_dirty_query_510 files={n_files} changed=1 pairs={pairs} listing={listing} fs={} cpus={cpus}",
            dir.path().display()
        );
        eprintln!(
            "phase_ms after:  check={} snapshot={} facts={} write={} replace={} other={} total={}",
            fmt_phase(&after_samples, |s| s.check),
            fmt_phase(&after_samples, |s| s.snapshot),
            fmt_phase(&after_samples, |s| s.facts),
            fmt_phase(&after_samples, |s| s.write),
            fmt_phase(&after_samples, |s| s.replace),
            fmt_phase(&after_samples, |s| s.other),
            fmt_phase(&after_samples, |s| s.total),
        );
        eprintln!(
            "phase_ms before: check={}(x2) snapshot={} facts={} write={} replace={} other={} total={}",
            fmt_phase(&before_samples, |s| s.check),
            fmt_phase(&before_samples, |s| s.snapshot),
            fmt_phase(&before_samples, |s| s.facts),
            fmt_phase(&before_samples, |s| s.write),
            fmt_phase(&before_samples, |s| s.replace),
            fmt_phase(&before_samples, |s| s.other),
            fmt_phase(&before_samples, |s| s.total),
        );
        eprintln!(
            "reconcile+try_sync ms: before={b_med:.2} after={a_med:.2} paired_delta_median={d_med:+.2} ({pct:+.1}%)"
        );
    }
}

#[cfg(test)]
#[path = "sync/phase_bench.rs"]
mod phase_bench;

#[cfg(test)]
mod carry_overflow_tests {
    use super::*;

    #[test]
    fn carry_saturates_extreme_i32_ranges() {
        let known = scip::Document {
            path: "a.rs".into(),
            occurrences: vec![scip::Occurrence {
                range: [i32::MIN, 0, i32::MIN, 1],
                symbol: "demo 0.1.0 f().".into(),
                roles: scip::DEFINITION,
                enclosing: None,
                ..Default::default()
            }],
            symbols: vec![scip::Symbol {
                symbol: "demo 0.1.0 f().".into(),
                display_name: "f".into(),
                signature: "fn f()".into(),
            }],
            ..Default::default()
        };
        let parsed = scip::Document {
            path: "a.rs".into(),
            occurrences: vec![scip::Occurrence {
                range: [i32::MAX, 0, i32::MAX, 1],
                symbol: "local 0".into(),
                roles: scip::DEFINITION,
                enclosing: None,
                ..Default::default()
            }],
            symbols: vec![],
            ..Default::default()
        };
        let mut mapped = HashMap::new();
        mapped.insert("local 0".into(), "demo 0.1.0 f().".into());
        let mut keep = HashMap::new();
        keep.insert("demo 0.1.0 f().".into(), "f".into());
        let _ = carry(&known, &mapped, &keep, Some(&parsed), "fn f() {}");
    }

    #[test]
    fn is_input_recognizes_nested_gitignore() {
        assert!(is_input(".gitignore"));
        assert!(is_input("sub/.gitignore"));
        assert!(is_input("a/b/.footnoteignore"));
    }

    #[test]
    fn sync_removes_newly_ignored_files_after_ignore_edit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "pub fn b() {}\n").unwrap();
        std::fs::write(dir.path().join(".footnoteignore"), "").unwrap();
        let db = dir.path().join(".footnote.db");
        crate::index_fast(dir.path(), &db).unwrap();

        std::fs::write(dir.path().join(".footnoteignore"), "src/b.rs\n").unwrap();
        sync(dir.path(), &db).unwrap();

        let c = rusqlite::Connection::open(&db).unwrap();
        let files: Vec<String> = c
            .prepare("SELECT path FROM files ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(files, vec!["src/a.rs"]);
        let docs: Vec<String> = c
            .prepare("SELECT path FROM docs ORDER BY path")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(docs, vec!["src/a.rs"]);
    }
}
