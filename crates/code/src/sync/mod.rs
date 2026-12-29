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

mod compose;
mod freshness;
mod lock;
#[cfg(test)]
mod phase_bench;
mod store;
#[cfg(test)]
mod tests;

#[cfg(test)]
use compose::carry;
use compose::compose_compiler;
pub(crate) use compose::{def_names, map_defs, translate_in_place};
#[cfg(test)]
pub(crate) use freshness::PhaseCounters;
#[cfg(test)]
use freshness::{COUNTERS, PHASES};
use freshness::{
    Checked, GraphId, check_now, checked, count_bytes_read, db_mtime, has_table, meta, phase,
    stamps_usable,
};
pub use freshness::{Freshness, annotate, check, forget_check};
pub(crate) use freshness::{stamp_holds, stamps_racy_from, truncated_note};
#[cfg(test)]
use lock::remove_sqlite_files;
use lock::try_lock_settled;
pub(crate) use lock::{GraphLock, lock, try_lock_precise};
pub use lock::{lock_path, precise_lock_path, updating};
#[cfg(test)]
use store::GlobalCache;
pub(crate) use store::{PrefetchFactsGuard, PrefetchMacrosGuard, Store};

#[cfg(not(test))]
const MAX_REPLAY_CACHE: usize = 4;
#[cfg(test)]
const MAX_REPLAY_CACHE: usize = 64;
const DEFAULT_MAX_REPLAY_CACHE_BYTES: usize = 64 * 1024 * 1024;

type ReplayCacheEntry = (PathBuf, GraphId, usize, ts::RustReplay);

fn replay_cache() -> &'static std::sync::Mutex<Vec<ReplayCacheEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<ReplayCacheEntry>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

fn store_replay_with_limits(
    cache: &std::sync::Mutex<Vec<ReplayCacheEntry>>,
    db: &Path,
    id: GraphId,
    replay: ts::RustReplay,
    max_entries: usize,
    max_bytes: usize,
) {
    let bytes = replay.estimated_bytes();
    if max_entries == 0 || bytes > max_bytes {
        let evicted = cache.lock().ok().and_then(|mut entries| {
            let pos = entries.iter().position(|(p, ..)| p == db)?;
            Some(entries.remove(pos))
        });
        drop(evicted);
        drop(replay);
        return;
    }
    let mut evicted = Vec::new();
    let mut rejected = Some(replay);
    if let Ok(mut entries) = cache.lock() {
        let mut i = 0;
        while i < entries.len() {
            if entries[i].0 == db {
                evicted.push(entries.remove(i));
            } else {
                i += 1;
            }
        }
        let mut total = entries
            .iter()
            .fold(0usize, |acc, e| acc.saturating_add(e.2));
        while !entries.is_empty()
            && (entries.len() >= max_entries || total.saturating_add(bytes) > max_bytes)
        {
            let old = entries.remove(0);
            total = total.saturating_sub(old.2);
            evicted.push(old);
        }
        if let Some(r) = rejected.take() {
            entries.push((db.to_path_buf(), id, bytes, r));
        }
    }
    // Deallocate evicted entries (and `rejected` if the mutex was poisoned) outside the lock.
    drop(evicted);
    drop(rejected);
}

fn clear_replay_cache_in(cache: &std::sync::Mutex<Vec<ReplayCacheEntry>>) {
    let drained = cache
        .lock()
        .ok()
        .map(|mut entries| std::mem::take(&mut *entries));
    drop(drained);
}

/// Clear the cached incremental Rust replay state so idle daemons return memory to the OS (#1110).
pub fn clear_rust_replay_cache() {
    clear_replay_cache_in(replay_cache());
}

struct ActiveReplay {
    prior: Option<ts::RustReplay>,
    outcome: Option<ts::RustReplayOutcome>,
}

thread_local! {
    /// Pre-verified unchanged stamps for the active `sync_locked` call on this thread, scoped by `VerifiedStampsGuard`.
    static VERIFIED_STAMPS: std::cell::RefCell<Option<(PathBuf, HashMap<String, Seen>)>> =
        const { std::cell::RefCell::new(None) };
    /// Incremental Rust reference-linking state (#1110) for the active parser build/sync on this thread.
    static REPLAY_SLOT: std::cell::RefCell<Option<ActiveReplay>> =
        const { std::cell::RefCell::new(None) };
    #[cfg(test)]
    static LAST_REPLAY_REUSED: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

pub(crate) fn take_replay_prior() -> Option<ts::RustReplay> {
    REPLAY_SLOT.with(|slot| slot.borrow_mut().as_mut()?.prior.take())
}

pub(crate) fn wants_replay_capture() -> bool {
    REPLAY_SLOT.with(|slot| slot.borrow().is_some())
}

pub(crate) fn set_replay_outcome(outcome: ts::RustReplayOutcome) {
    #[cfg(test)]
    LAST_REPLAY_REUSED.with(|c| c.set(Some(outcome.reused)));
    REPLAY_SLOT.with(|slot| {
        if let Some(active) = slot.borrow_mut().as_mut() {
            active.outcome = Some(outcome);
        }
    });
}

#[cfg(test)]
pub(crate) fn take_last_replay_reused() -> Option<bool> {
    LAST_REPLAY_REUSED.with(std::cell::Cell::take)
}

pub(crate) struct ReplayGuard;

impl ReplayGuard {
    fn install(db: &Path, expected: Option<&GraphId>) -> Self {
        let cached = expected.and_then(|id| {
            let entry = {
                let mut cache = replay_cache().lock().ok()?;
                let pos = cache.iter().position(|(p, ..)| p == db)?;
                cache.remove(pos)
            };
            Some((entry, id))
        });
        // Check staleness and drop mismatched replay entries outside the global mutex.
        let prior = cached
            .and_then(|((_, cached_id, _, replay), id)| cached_id.still(id).then_some(replay));
        #[cfg(test)]
        LAST_REPLAY_REUSED.with(|c| c.set(None));
        REPLAY_SLOT.with(|slot| {
            *slot.borrow_mut() = Some(ActiveReplay {
                prior,
                outcome: None,
            });
        });
        Self
    }

    pub(crate) fn install_capture() -> Self {
        Self::install(Path::new(""), None)
    }

    pub(crate) fn commit(self, db: &Path, stamped_at: i64, docs: Vec<scip::Document>) {
        commit_pending_replay(db, stamped_at, docs);
    }
}

pub(crate) fn commit_pending_replay(db: &Path, stamped_at: i64, docs: Vec<scip::Document>) {
    let outcome = REPLAY_SLOT.with(|slot| slot.borrow_mut().take().and_then(|a| a.outcome));
    let Some(outcome) = outcome else {
        return;
    };
    let Some(mtime) = db_mtime(db) else {
        return;
    };
    let id = GraphId {
        mtime: Some(mtime),
        stamped_at: Some(stamped_at.to_string()),
    };
    let replay = outcome.pending.into_replay(docs);
    store_replay_with_limits(
        replay_cache(),
        db,
        id,
        replay,
        MAX_REPLAY_CACHE,
        DEFAULT_MAX_REPLAY_CACHE_BYTES,
    );
}

impl Drop for ReplayGuard {
    fn drop(&mut self) {
        REPLAY_SLOT.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

struct VerifiedStampsGuard;

impl VerifiedStampsGuard {
    fn install(root: &Path, stamps: HashMap<String, Seen>) -> Self {
        VERIFIED_STAMPS.with(|slot| {
            *slot.borrow_mut() = (!stamps.is_empty()).then(|| (root.to_path_buf(), stamps));
        });
        Self
    }
}

impl Drop for VerifiedStampsGuard {
    fn drop(&mut self) {
        VERIFIED_STAMPS.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

/// Take the pre-verified unchanged stamp map installed by `sync_locked` for `root`, if any.
pub(crate) fn take_verified_stamps(root: &Path) -> Option<HashMap<String, Seen>> {
    VERIFIED_STAMPS.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.as_ref().is_some_and(|(r, _)| r == root) {
            guard.take().map(|(_, map)| map)
        } else {
            None
        }
    })
}

/// Stamps that `check_now` already proved unchanged outside the racy window, confirmed in `old.docs`
/// (including HLASM marker sniffs) and present in `store`'s facts cache.
fn verified_unchanged_stamps(
    old: &Old,
    before: &Freshness,
    store: &Store,
) -> HashMap<String, Seen> {
    let mut out = HashMap::new();
    if !before.tracked {
        return out;
    }
    let graph = old.graph.borrow();
    let Some(c) = graph.as_ref() else {
        return out;
    };
    let Some(racy_from) = stamps_racy_from(c) else {
        return out;
    };
    let moved: HashSet<&str> = before
        .edited
        .iter()
        .chain(&before.added)
        .chain(&before.missing)
        .map(String::as_str)
        .collect();
    let known_docs: HashSet<&str> = old.docs.iter().map(|(p, ..)| p.as_str()).collect();
    let Ok(mut q) = c.prepare("SELECT path, size, mtime, sha256 FROM stamps") else {
        return out;
    };
    let Ok(rows) = q.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
        ))
    }) else {
        return out;
    };
    for row in rows.flatten() {
        let (path, size, mtime, sha) = row;
        if mtime >= racy_from
            || moved.contains(path.as_str())
            || is_input(&path)
            || !known_docs.contains(path.as_str())
        {
            continue;
        }
        let Ok(size) = u64::try_from(size) else {
            continue;
        };
        if !store.has_facts(&path, &sha) {
            continue;
        }
        out.insert(
            path.clone(),
            Seen {
                path,
                size,
                mtime,
                sha,
            },
        );
    }
    out
}

use crate::ts::{self, Seen, SkippedFile};
use crate::{normalize_rel_path, scip};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Shape of the sync tables and the facts store. A graph or store with another version is rebuilt, never read.
pub(crate) const SYNC_VERSION: &str = "1";
/// Facts depend on the extraction code, so a new Footnote build reads every file again once.
const FACTS_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "/3");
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
pub(crate) const INLINE_BUSY: Duration = Duration::from_millis(200);
/// Cross-worktree/cross-clone content-addressed parser facts cache beside `<graph>.db`.
const GLOBAL_CACHE_FILE: &str = "shared.facts-cache";
const GLOBAL_CACHE_BUSY: Duration = Duration::from_millis(200);
const GLOBAL_CACHE_WRITE_BUSY: Duration = Duration::from_millis(500);
const GLOBAL_CACHE_MAX_ROWS: usize = 25_000;
const GLOBAL_CACHE_PRUNE_AT: usize = 27_500;
const GLOBAL_CACHE_MAX_MACROS: usize = 5_000;
const GLOBAL_CACHE_MACROS_PRUNE_AT: usize = 5_500;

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
    if has_table(c, "skipped_files") {
        let mut q = c.prepare("SELECT path FROM skipped_files").ok()?;
        let rows = q.query_map([], |r| r.get::<_, String>(0)).ok()?;
        for row in rows {
            all.push(row.ok()?);
        }
        all.sort();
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

/// Owned copy of `Record` so `sync_locked` can hand sync metadata into `crate::write_known`
/// without changing its signature or reopening `<building>`.
pub(crate) struct OwnedRecord {
    pub snapshot: Snapshot,
    pub seen: Vec<Seen>,
    pub skipped: Vec<SkippedFile>,
    pub docs: Vec<DocRow>,
    pub precise_at: Option<i64>,
    pub truncated: Option<&'static str>,
}

thread_local! {
    static PENDING_RECORD: std::cell::RefCell<Option<(PathBuf, OwnedRecord, Result<()>)>> =
        const { std::cell::RefCell::new(None) };
}

struct PendingRecordGuard;

impl PendingRecordGuard {
    fn install(building: &Path, rec: OwnedRecord) -> Self {
        PENDING_RECORD.with(|slot| {
            *slot.borrow_mut() = Some((building.to_path_buf(), rec, Ok(())));
        });
        Self
    }

    fn finish(self) -> Result<OwnedRecord> {
        let taken = PENDING_RECORD.with(|slot| slot.borrow_mut().take());
        let (_, rec, res) = taken.context("pending sync record unexpectedly missing")?;
        res?;
        Ok(rec)
    }
}

impl Drop for PendingRecordGuard {
    fn drop(&mut self) {
        PENDING_RECORD.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

/// If `sync_locked` installed a pending sync record for `building`, run `record_on_conn` on the open connection.
pub(crate) fn record_pending_on_conn(building: &Path, c: &mut Connection) -> Result<()> {
    let taken = PENDING_RECORD.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.as_ref().is_some_and(|(p, _, _)| p == building) {
            guard.take()
        } else {
            None
        }
    });
    if let Some((path, rec, _)) = taken {
        let res = record_on_conn(
            c,
            &Record {
                snapshot: &rec.snapshot,
                seen: &rec.seen,
                skipped: &rec.skipped,
                docs: &rec.docs,
                precise_at: rec.precise_at,
                truncated: rec.truncated,
            },
        );
        PENDING_RECORD.with(|slot| {
            *slot.borrow_mut() = Some((path, rec, res));
        });
    }
    Ok(())
}

/// The sync tables and metadata a build adds to the graph it writes (`building`, before the rename).
pub(crate) struct Record<'a> {
    pub snapshot: &'a Snapshot,
    pub seen: &'a [Seen],
    pub skipped: &'a [SkippedFile],
    pub docs: &'a [DocRow],
    pub precise_at: Option<i64>,
    /// Why the parser stopped before the end of the file list (`Parsed::truncated`), kept for the `graph` block (#585).
    pub truncated: Option<&'static str>,
}

pub(crate) fn record_on_conn(c: &mut Connection, r: &Record) -> Result<()> {
    let tx = c.transaction()?;
    tx.execute_batch(
        "CREATE TABLE stamps(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL, sha256 TEXT NOT NULL);
         CREATE TABLE stamp_dirs(path TEXT PRIMARY KEY, mtime INTEGER NOT NULL);
         CREATE TABLE skipped_files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL);
         CREATE TABLE docs(path TEXT PRIMARY KEY, ord INTEGER NOT NULL, kind TEXT NOT NULL, sha256 TEXT NOT NULL,
           digest TEXT NOT NULL);",
    )?;
    write_stamps_fresh(&tx, r.snapshot, r.seen, r.skipped)?;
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

/// Bulk insert stamps into freshly created empty tables on `<building>`.
fn write_stamps_fresh(
    tx: &rusqlite::Transaction,
    snap: &Snapshot,
    seen: &[Seen],
    skipped: &[SkippedFile],
) -> Result<()> {
    if let Some(enabled) = cpp_state(snap) {
        tx.execute(
            "INSERT OR REPLACE INTO meta VALUES('lang_cpp', ?1)",
            [enabled.to_string()],
        )?;
    }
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
    let mut add = tx.prepare("INSERT OR REPLACE INTO skipped_files VALUES(?1, ?2, ?3)")?;
    for s in skipped {
        add.execute(params![
            s.path,
            i64::try_from(s.size).unwrap_or(i64::MAX),
            s.mtime,
        ])?;
    }
    Ok(())
}

/// Incrementally update stamps on an existing graph, deleting only removed paths and rewriting only changed rows.
fn write_stamps(
    tx: &rusqlite::Transaction,
    snap: &Snapshot,
    seen: &[Seen],
    skipped: &[SkippedFile],
) -> Result<()> {
    if let Some(enabled) = cpp_state(snap) {
        tx.execute(
            "INSERT OR REPLACE INTO meta VALUES('lang_cpp', ?1)",
            [enabled.to_string()],
        )?;
    }
    let existing: HashMap<String, (i64, i64, String)> = {
        let mut q = tx.prepare("SELECT path, size, mtime, sha256 FROM stamps")?;
        q.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut keep: HashSet<&str> = HashSet::with_capacity(seen.len() + snap.inputs.len());
    {
        let mut add = tx.prepare("INSERT OR REPLACE INTO stamps VALUES(?1, ?2, ?3, ?4)")?;
        for s in seen.iter().chain(&snap.inputs) {
            keep.insert(s.path.as_str());
            let size = i64::try_from(s.size).unwrap_or(i64::MAX);
            if existing
                .get(s.path.as_str())
                .is_none_or(|&(os, om, ref osha)| os != size || om != s.mtime || osha != &s.sha)
            {
                add.execute(params![s.path, size, s.mtime, s.sha])?;
            }
        }
    }
    {
        let mut del = tx.prepare("DELETE FROM stamps WHERE path = ?1")?;
        for p in existing.keys() {
            if !keep.contains(p.as_str()) {
                del.execute([p.as_str()])?;
            }
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO meta VALUES('stamped_at', ?1)",
        [snap.at.to_string()],
    )?;
    let existing_dirs: HashMap<String, i64> = {
        let mut q = tx.prepare("SELECT path, mtime FROM stamp_dirs")?;
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut keep_dirs: HashSet<&str> = HashSet::with_capacity(snap.dirs.len());
    {
        let mut add = tx.prepare("INSERT OR REPLACE INTO stamp_dirs VALUES(?1, ?2)")?;
        for (d, m) in &snap.dirs {
            keep_dirs.insert(d.as_str());
            if existing_dirs.get(d.as_str()) != Some(m) {
                add.execute(params![d, m])?;
            }
        }
    }
    {
        let mut del = tx.prepare("DELETE FROM stamp_dirs WHERE path = ?1")?;
        for d in existing_dirs.keys() {
            if !keep_dirs.contains(d.as_str()) {
                del.execute([d.as_str()])?;
            }
        }
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS skipped_files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL);",
    )?;
    let existing_skipped: HashMap<String, (i64, i64)> = {
        let mut q = tx.prepare("SELECT path, size, mtime FROM skipped_files")?;
        q.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut keep_skipped: HashSet<&str> = HashSet::with_capacity(skipped.len());
    {
        let mut add = tx.prepare("INSERT OR REPLACE INTO skipped_files VALUES(?1, ?2, ?3)")?;
        for s in skipped {
            keep_skipped.insert(s.path.as_str());
            let size = i64::try_from(s.size).unwrap_or(i64::MAX);
            if existing_skipped.get(s.path.as_str()) != Some(&(size, s.mtime)) {
                add.execute(params![s.path, size, s.mtime])?;
            }
        }
    }
    {
        let mut del = tx.prepare("DELETE FROM skipped_files WHERE path = ?1")?;
        for p in existing_skipped.keys() {
            if !keep_skipped.contains(p.as_str()) {
                del.execute([p.as_str()])?;
            }
        }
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
// Sync.

thread_local! {
    /// Read-only opens of a graph by `open_graph` on this thread, for tests (#420).
    static GRAPH_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn open_graph(db: &Path) -> rusqlite::Result<Connection> {
    GRAPH_OPENS.with(|n| n.set(n.get() + 1));
    crate::query::open_read_only(db)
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
    let Ok(c) = crate::query::open_read_only(db) else {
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
    let c = crate::query::open_read_only(db).ok()?;
    if !stamps_usable(&c) {
        return None;
    }
    let mut q = c.prepare("SELECT path FROM stamps").ok()?;
    let rows = q.query_map([], |r| r.get::<_, String>(0)).ok()?;
    Some(rows.flatten().collect())
}

/// Read existing graph grade, tracking status, and counts without modifying the database.
pub(crate) fn warm_summary_paths(db: &Path, paths: &[String]) -> Option<WarmSummary> {
    let c = crate::query::open_read_only(db).ok()?;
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
    let c = crate::query::open_read_only(db).ok()?;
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
        let parser = crate::query::open_read_only(db)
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
    let verified = verified_unchanged_stamps(&old, &before, &store);
    let replay_guard = (old.origin == "resolved").then(|| ReplayGuard::install(db, Some(&now)));
    let parsed = phase("facts", || {
        let _verified = VerifiedStampsGuard::install(root, verified);
        ts::index_with(root, &project, snap.all.clone(), &mut store)
    })?;
    let ig = ts::load_footnote_ignore(root);
    let mut pdocs = parsed.docs;
    let orig_pdocs_len = pdocs.len();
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
    let edited: HashSet<&str> = before.edited.iter().map(String::as_str).collect();
    let changed: Vec<&str> = parsed
        .seen
        .iter()
        .filter(|s| old_sha.get(s.path.as_str()) != Some(&s.sha.as_str()))
        .map(|s| s.path.as_str())
        .chain(
            old.docs
                .iter()
                .filter(|(p, kind, ..)| {
                    // A parser/reparsed doc missing from `parsed.seen` (or an edited compiler doc
                    // no longer parser-eligible, e.g. past `MAX_FILE`) must be dropped rather than
                    // restamped with stale rows. Unedited compiler docs absent from `seen` (e.g.
                    // languages the parser skips or files already past `MAX_FILE`) stay.
                    !sha_of.contains_key(p.as_str())
                        && (*kind != DocKind::Compiler
                            || edited.contains(p.as_str())
                            || !root.join(p).is_file()
                            || !snap_set.contains(p.as_str()))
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
        restamp(db, &snap, &parsed.seen, &parsed.skipped)?;
        store.commit(&parsed.seen)?;
        return Ok(
            json!({"root": root, "db": db, "sync": "stamps refreshed", "total_ms": started.elapsed().as_millis()}),
        );
    }
    let (docs, flags, rows) = if old.origin == "compiler" {
        let digests = digests(&pdocs);
        match compose_compiler(root, &old, pdocs, &sha_of, &snap_set, &digests, &store)? {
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
    let reparsed = rows.iter().filter(|r| r.kind == DocKind::Reparsed).count();
    let building = crate::unique_temp_path(db, "building")?;
    let mut guard = crate::TempFileGuard::new(building.clone());
    let known: HashMap<String, String> = parsed
        .seen
        .iter()
        .map(|s| (s.path.clone(), s.sha.clone()))
        .collect();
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
    let mut changed_list: Vec<String> = changed.into_iter().map(str::to_string).collect();
    changed_list.sort_unstable();
    changed_list.dedup();
    let (counts, rec) = phase("write", || -> Result<_> {
        let previous = {
            let graph = old.graph.borrow();
            let connection = graph
                .as_ref()
                .context("old graph connection unexpectedly closed")?;
            crate::symbol_ids::SymbolIds::read(connection)?
        };
        old.close();
        let pending = PendingRecordGuard::install(
            &building,
            OwnedRecord {
                snapshot: snap,
                seen: parsed.seen,
                skipped: parsed.skipped,
                docs: rows,
                precise_at: old.precise_at,
                truncated: parsed.truncated,
            },
        );
        let counts = crate::write_known(
            &building,
            root,
            &docs,
            &old.origin,
            &flags,
            &known,
            previous,
        )?;
        let rec = pending.finish()?;
        Ok((counts, rec))
    })?;
    phase("replace", || crate::replace_db(&building, db))?;
    guard.disarm();
    if let Some(replay_guard) = replay_guard
        && docs.len() == orig_pdocs_len
    {
        replay_guard.commit(db, rec.snapshot.at, docs);
    }
    store.commit(&rec.seen)?;
    if old.origin == "compiler" {
        store.retain_compiler(&keep, &reparsed_paths)?;
    }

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
fn restamp(db: &Path, snap: &Snapshot, seen: &[Seen], skipped: &[SkippedFile]) -> Result<()> {
    let mut c = Connection::open(db)?;
    c.busy_timeout(Duration::from_secs(2))?;
    c.execute_batch("PRAGMA cache_size = -16000; PRAGMA temp_store = MEMORY;")?;
    let tx = c.transaction()?;
    write_stamps(&tx, snap, seen, skipped)?;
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
    let has_skipped = has_table(&c, "skipped_files");
    let skipped: HashMap<String, (i64, i64)> = if has_skipped {
        let mut q = c.prepare("SELECT path, size, mtime FROM skipped_files")?;
        q.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
            .collect::<rusqlite::Result<_>>()?
    } else {
        HashMap::new()
    };
    let dirs: Vec<(String, i64)> = {
        let mut q = c.prepare("SELECT path, mtime FROM stamp_dirs")?;
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut deleted_skipped: Vec<&str> = Vec::new();
    for (p, &(s0, m0)) in &skipped {
        match std::fs::metadata(root.join(p)) {
            Ok(m) => {
                let now = (i64::try_from(m.len()).unwrap_or(i64::MAX), ts::mtime_ns(&m));
                if now != (s0, m0) {
                    return Ok(false);
                }
            }
            Err(_) => deleted_skipped.push(p.as_str()),
        }
    }
    let files: Vec<String> = stamps.iter().map(|s| s.0.clone()).collect();
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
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
                    && !ts::is_sibling_linked_worktree(&root.join(&rel), &canon_root)
                    && !(ig.num_whitelists() == 0
                        && ig.matched_path_or_any_parents(&rel, true).is_ignore())
                {
                    return Ok(false); // a new folder: the caller syncs
                }
            } else if !stamped.contains(rel.as_str())
                && !skipped.contains_key(rel.as_str())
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
    if has_skipped && !deleted_skipped.is_empty() {
        let mut del = tx.prepare("DELETE FROM skipped_files WHERE path = ?1")?;
        for p in deleted_skipped {
            del.execute([p])?;
        }
    }
    tx.commit()?;
    Ok(true)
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
            return Ok(
                if changed == 0
                    && matches!(
                        v["sync"].as_str(),
                        Some("nothing changed" | "stamps refreshed")
                    )
                {
                    Reconciled::Fresh
                } else {
                    Reconciled::Synced(v)
                },
            );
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
