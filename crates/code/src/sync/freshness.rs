//! Graph freshness checking, racy-mtime detection, and directory stamp scanning.

use super::lock::updating;
use super::{
    CHECK_TTL, CLEAN_TTL_MS, LIST_PATHS, RACY_NS, SYNC_VERSION, abs, hash_file, is_tracked_name,
    iso_utc,
};
use crate::ts;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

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
pub(super) struct GraphId {
    pub(super) mtime: Option<std::time::SystemTime>,
    pub(super) stamped_at: Option<String>,
}

impl GraphId {
    /// An id without a generation (untracked graph, shared clean check) vouches for nothing.
    pub(super) fn still(&self, now: &GraphId) -> bool {
        self.stamped_at.is_some() && self == now
    }
}

#[derive(Clone, Debug)]
pub(super) struct Checked {
    pub(super) freshness: Freshness,
    pub(super) graph: GraphId,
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
    pub(super) static PHASES: std::cell::RefCell<Vec<(&'static str, std::time::Duration)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    pub(super) static COUNTERS: std::cell::Cell<PhaseCounters> =
        const { std::cell::Cell::new(PhaseCounters {
            files_queried: 0,
            facts_deserialized: 0,
            files_parsed: 0,
            bytes_read: 0,
        }) };
}

#[inline]
pub(super) fn count_queried(n: usize) {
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
pub(super) fn count_deserialized(n: usize) {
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
pub(super) fn count_parsed(n: usize) {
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
pub(super) fn count_bytes_read(n: u64) {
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
pub(super) fn phase<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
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

/// Graphs whose check one process remembers: a long-lived daemon sees many projects.
const MAX_CHECK_CACHE: usize = 64;

/// Insert within [`MAX_CHECK_CACHE`]: expired checks go first, then the oldest.
fn remember_check(
    cache: &mut CheckCache,
    db: PathBuf,
    entry: (Instant, Option<std::time::SystemTime>, Checked),
) {
    if !cache.contains_key(&db) && cache.len() >= MAX_CHECK_CACHE {
        cache.retain(|_, (at, ..)| at.elapsed() < CHECK_TTL);
        if cache.len() >= MAX_CHECK_CACHE
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (at, ..))| *at)
                .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest);
        }
    }
    cache.insert(db, entry);
}

impl Freshness {
    /// Drop every check this process remembers (the daemon's idle unload). Each graph's shared clean file stays.
    pub fn clear_check_cache() {
        if let Ok(mut cache) = check_cache().lock() {
            *cache = HashMap::new();
        }
    }
}

pub(super) fn check_cache() -> &'static Mutex<CheckCache> {
    static C: OnceLock<Mutex<CheckCache>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn db_mtime(db: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(db).and_then(|m| m.modified()).ok()
}

pub(super) fn checked(db: &Path) -> Result<Checked> {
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
        remember_check(
            &mut cache,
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

pub(super) fn clean_stamp(db: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(clean_path(db))
        .and_then(|m| m.modified())
        .ok()
}

fn clean_path(db: &Path) -> PathBuf {
    db.with_extension("fresh")
}

pub(super) fn system_ns(t: Option<std::time::SystemTime>) -> i64 {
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
pub(super) fn write_clean(db: &Path, stamp: Option<std::time::SystemTime>, f: &Freshness) {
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

pub(super) fn has_table(c: &Connection, name: &str) -> bool {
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

pub(super) fn meta(c: &Connection, key: &str) -> Option<String> {
    c.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()
        .ok()
        .flatten()
}

/// Whether the graph's `stamps` can be trusted (written by this sync version), as [`check`] decides it.
pub(super) fn stamps_usable(c: &Connection) -> bool {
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
pub(super) fn racy_from(c: &Connection) -> i64 {
    racy_from_stamp(meta(c, "stamped_at").as_deref())
}

pub(super) fn is_racy(mtime: i64, racy_from: i64) -> bool {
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

pub(super) fn check_now(db: &Path, mtime: Option<std::time::SystemTime>) -> Result<Checked> {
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
        let mut skipped: HashMap<String, (u64, i64)> = HashMap::new();
        if has_table(&c, "skipped_files") {
            let mut q = c.prepare("SELECT path, size, mtime FROM skipped_files")?;
            for row in q.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })? {
                let (p, size, mtime) = row?;
                skipped.insert(p, (u64::try_from(size).unwrap_or(0), mtime));
            }
        }
        let dirs: HashMap<String, i64> = {
            let mut q = c.prepare("SELECT path, mtime FROM stamp_dirs")?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let racy_from = racy_from_stamp(stamped_at.as_deref());
        drop(c);
        let canon_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let mut by_dir: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
        for p in stamps.keys() {
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", p.as_str()));
            by_dir.entry(dir).or_default().push((name, p.as_str()));
        }
        let mut skipped_by_dir: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
        for p in skipped.keys() {
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", p.as_str()));
            skipped_by_dir
                .entry(dir)
                .or_default()
                .push((name, p.as_str()));
        }
        // Folders are read in parallel: on Windows each costs a handle open and a listing, about 30 microseconds.
        let dir_list: Vec<(&String, &i64)> = dirs.iter().collect();
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(1, 8));
        let chunk = dir_list.len().div_ceil(workers).max(64);
        let scans: Vec<(&str, DirScan)> = std::thread::scope(|s| {
            let handles: Vec<_> = dir_list
                .chunks(chunk)
                .map(|part| {
                    let (root, by_dir, skipped_by_dir) = (&root, &by_dir, &skipped_by_dir);
                    s.spawn(move || {
                        part.iter()
                            .filter_map(|(dir, stored)| {
                                let has_files = by_dir.contains_key(dir.as_str())
                                    || skipped_by_dir.contains_key(dir.as_str());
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
            for (name, rel) in skipped_by_dir.get(dir).into_iter().flatten() {
                match listed.get(*name) {
                    Some((size, mtime, false)) => {
                        let (s0, m0) = skipped[*rel];
                        let stat_moved = (*size != s0 || *mtime != m0)
                            && std::fs::metadata(root.join(rel))
                                .map_or(true, |m| m.len() != s0 || ts::mtime_ns(&m) != m0);
                        if stat_moved {
                            f.touched += 1;
                        }
                    }
                    _ => f.touched += 1,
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
                        && !ts::is_sibling_linked_worktree(&root.join(&rel), &canon_root)
                    {
                        f.added.extend(new_files(&root, &canon_root, &rel, ig));
                    }
                } else if !stamps.contains_key(&rel)
                    && !skipped.contains_key(&rel)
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
                let Ok(m) = e.metadata() else { continue };
                if footnote_core::is_link_meta(&m) {
                    continue;
                }
                listed.insert(name, (0, 0, true));
            } else if ft.is_file() {
                let Ok(m) = e.metadata() else { continue };
                if footnote_core::is_link_meta(&m) {
                    continue;
                }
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
fn new_files(
    root: &Path,
    canon_root: &Path,
    rel: &str,
    ig: &ignore::gitignore::Gitignore,
) -> Vec<String> {
    const MAX: usize = 500;
    let start = root.join(rel);
    if footnote_core::is_link(&start) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let canon_root = canon_root.to_path_buf();
    let mut walk = ignore::WalkBuilder::new(start);
    walk.hidden(false)
        .follow_links(false)
        .parents(false)
        .require_git(false)
        .git_global(false)
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            if footnote_core::is_link(e.path()) {
                return false;
            }
            !e.file_type().is_some_and(|t| t.is_dir())
                || !(e.file_name().to_string_lossy().starts_with('.')
                    || ts::is_skipped_dir(&e.file_name().to_string_lossy())
                    || ts::is_sibling_linked_worktree(e.path(), &canon_root))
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

#[cfg(test)]
mod cache_tests {
    use super::*;

    fn entry(at: Instant) -> (Instant, Option<std::time::SystemTime>, Checked) {
        let checked = Checked {
            freshness: Freshness::default(),
            graph: GraphId {
                mtime: None,
                stamped_at: None,
            },
        };
        (at, None, checked)
    }

    #[test]
    fn check_cache_stays_bounded_and_drops_the_oldest() {
        let mut cache = CheckCache::new();
        let start = Instant::now();
        for i in 0..MAX_CHECK_CACHE + 3 {
            let at = start + std::time::Duration::from_micros(i as u64);
            remember_check(&mut cache, PathBuf::from(format!("g{i}")), entry(at));
        }
        assert_eq!(cache.len(), MAX_CHECK_CACHE);
        assert!(!cache.contains_key(Path::new("g0")));
        assert!(cache.contains_key(Path::new(&format!("g{}", MAX_CHECK_CACHE + 2))));

        // Refreshing a remembered graph evicts nothing.
        remember_check(&mut cache, PathBuf::from("g5"), entry(Instant::now()));
        assert_eq!(cache.len(), MAX_CHECK_CACHE);
        assert!(cache.contains_key(Path::new("g3")));
    }

    #[test]
    fn new_files_ignores_parent_gitignore_outside_root() {
        let t = tempfile::tempdir().unwrap();
        let outer = t.path();
        std::fs::write(outer.join(".gitignore"), "ignored_by_parent.rs\n").unwrap();
        let root = outer.join("repo");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/ignored_by_parent.rs"), "pub fn a() {}\n").unwrap();
        let canon = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let ig = ts::load_footnote_ignore(&root);
        let found = new_files(&root, &canon, "sub", &ig);
        assert_eq!(found, vec!["sub/ignored_by_parent.rs"]);
    }
}
