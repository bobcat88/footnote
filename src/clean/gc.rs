//! `footnote gc` (#1088): give back disk space from Footnote's own state folder. A dry run unless `--apply`.
//!
//! Only files matched by name are touched: `memory-hook/proc-*`, `memory-hook/<uuid>` session files, code graphs whose
//! project folder is gone, facts stores of an earlier release, and free SQLite pages of the two caches. Anything else in
//! the state folder (models, logs, keys, memory databases) is never listed. Links and reparse points are refused, and a
//! file another process holds is skipped and reported.

use crate::session_context::{
    PROCESS_FILE_TTL, remove_stale_pair, try_lock_existing, valid_session,
};
use anyhow::Result;
use footnote_core::state::FileUnlockGuard;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Age after which the files of a hook session go.
const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// `codex_hooks_untrusted` reads a missing `<session>.json` of the last 14 days as "the hooks did not run".
const SESSION_FLOOR: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const _: () = assert!(SESSION_TTL.as_secs() >= SESSION_FLOOR.as_secs());
/// How long a graph without a project folder must have been left alone.
const ORPHAN_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// `shared.facts-cache` is vacuumed only with more than this free, and more than a quarter of the file.
const SHARED_MIN_FREE: u64 = 16 * 1024 * 1024;
const BUSY: Duration = Duration::from_millis(500);
/// Skipped paths listed per category; the count is always complete.
const MAX_LISTED: usize = 20;

#[derive(Default)]
struct Category {
    name: &'static str,
    count: usize,
    bytes: u64,
    keep: BTreeMap<&'static str, usize>,
    skipped: usize,
    skipped_paths: Vec<Value>,
}

impl Category {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            ..Self::default()
        }
    }

    fn take(&mut self, count: usize, bytes: u64) {
        self.count += count;
        self.bytes += bytes;
    }

    fn keep(&mut self, reason: &'static str) {
        *self.keep.entry(reason).or_default() += 1;
    }

    fn skip(&mut self, path: &Path, reason: impl std::fmt::Display) {
        self.skipped += 1;
        if self.skipped_paths.len() < MAX_LISTED {
            self.skipped_paths
                .push(json!({"path": path.display().to_string(), "reason": reason.to_string()}));
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "count": self.count,
            "bytes": self.bytes,
            "keep": self.keep,
            "skipped": self.skipped,
            "skipped_paths": self.skipped_paths,
        })
    }
}

/// `footnote gc`: the report as JSON, or printed as text (and `Null` returned).
pub(crate) fn run(apply: bool, json_output: bool) -> Result<Value> {
    let state = crate::state::state_dir()?;
    let report = sweep(&state, apply, SystemTime::now())?;
    if json_output {
        return Ok(report);
    }
    print!("{}", render(&report));
    Ok(Value::Null)
}

fn sweep(state: &Path, apply: bool, now: SystemTime) -> Result<Value> {
    footnote_core::no_links(state)?;
    let hook = state.join("memory-hook");
    let code = state.join("code");
    let mut categories = vec![
        process_files(&hook, apply, now),
        session_files(&hook, apply, now),
    ];
    let (orphans, orphan_stems) = orphan_graphs(&code, apply, now);
    categories.push(orphans);
    categories.push(stale_facts(&code, &orphan_stems, apply));
    categories.push(vacuum(
        "shared_facts_cache",
        &code.join("shared.facts-cache"),
        apply,
        |free, total| free > SHARED_MIN_FREE && free > total / 4,
    ));
    categories.push(vacuum(
        "embed_cache",
        &footnote_search::embed_cache::path_in_state(state),
        apply,
        |free, _| free > 0,
    ));
    Ok(json!({
        "dry_run": !apply,
        "state": state.display().to_string(),
        "bytes": categories.iter().map(|c| c.bytes).sum::<u64>(),
        "categories": categories.iter().map(Category::to_json).collect::<Vec<_>>(),
    }))
}

fn render(report: &Value) -> String {
    use std::fmt::Write as _;
    let dry = report["dry_run"].as_bool().unwrap_or(true);
    let mut out = String::from(if dry {
        "footnote gc (dry run: nothing changed; pass --apply to reclaim)\n"
    } else {
        "footnote gc\n"
    });
    let size = |v: &Value| {
        let bytes = v.as_u64().unwrap_or(0);
        #[allow(clippy::cast_precision_loss)]
        let mib = bytes as f64 / (1024.0 * 1024.0);
        format!("{mib:.1} MiB")
    };
    for c in report["categories"].as_array().into_iter().flatten() {
        // lint-ignore: let-underscore-write - fmt::Write for String is infallible
        let _ = writeln!(
            out,
            "{:<20} {} item(s), {}",
            c["name"].as_str().unwrap_or_default(),
            c["count"],
            size(&c["bytes"])
        );
        for (reason, n) in c["keep"].as_object().into_iter().flatten() {
            // lint-ignore: let-underscore-write - fmt::Write for String is infallible
            let _ = writeln!(out, "  kept {n}: {reason}");
        }
        for s in c["skipped_paths"].as_array().into_iter().flatten() {
            // lint-ignore: let-underscore-write - fmt::Write for String is infallible
            let _ = writeln!(
                out,
                "  skipped {}: {}",
                s["path"].as_str().unwrap_or_default(),
                s["reason"].as_str().unwrap_or_default()
            );
        }
        let listed = c["skipped_paths"].as_array().map_or(0, Vec::len) as u64;
        let more = c["skipped"].as_u64().unwrap_or(0).saturating_sub(listed);
        if more > 0 {
            // lint-ignore: let-underscore-write - fmt::Write for String is infallible
            let _ = writeln!(out, "  and {more} more skipped");
        }
    }
    let verb = if dry { "reclaimable" } else { "reclaimed" };
    // lint-ignore: let-underscore-write - fmt::Write for String is infallible
    let _ = writeln!(out, "total {verb}: {}", size(&report["bytes"]));
    out
}

/// Metadata of a regular file that is not a link or reparse point.
fn plain_file(path: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_file() && !footnote_core::is_link_meta(m))
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn older(meta: &fs::Metadata, ttl: Duration, now: SystemTime) -> bool {
    meta.modified()
        .ok()
        .and_then(|at| now.duration_since(at).ok())
        .is_some_and(|age| age > ttl)
}

/// File names in `dir`; none when it is missing, a link, or unreadable.
fn names(dir: &Path) -> Vec<String> {
    if footnote_core::no_links(dir).is_err() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

fn process_files(dir: &Path, apply: bool, now: SystemTime) -> Category {
    let mut out = Category::new("hook_process_files");
    let stems: BTreeSet<String> = names(dir)
        .into_iter()
        .filter(|n| n.starts_with("proc-"))
        .filter_map(|n| {
            n.strip_suffix(".json")
                .or_else(|| n.strip_suffix(".lock"))
                .map(str::to_string)
        })
        .collect();
    for stem in stems {
        let json = dir.join(format!("{stem}.json"));
        let lock = dir.join(format!("{stem}.lock"));
        let present: Vec<&PathBuf> = [&json, &lock].into_iter().filter(|p| exists(p)).collect();
        let metas: Vec<fs::Metadata> = present.iter().filter_map(|p| plain_file(p)).collect();
        if metas.len() != present.len() || metas.is_empty() {
            out.keep("link or not a regular file");
            continue;
        }
        // The record decides: its lock keeps the time it was created, however busy the session is.
        let has_json = present.contains(&&json);
        if !older(&metas[0], PROCESS_FILE_TTL, now) {
            out.keep("record newer than 24 h");
            continue;
        }
        let bytes = metas.iter().map(fs::Metadata::len).sum();
        if exists(&lock) && try_lock_existing(&lock).is_none() {
            out.skip(present[0], "locked by a running process");
            continue;
        }
        if apply {
            remove_stale_pair(&json, &lock, has_json, now);
            if present.iter().any(|p| exists(p)) {
                out.skip(present[0], "busy or changed");
                continue;
            }
        }
        out.take(metas.len(), bytes);
    }
    out
}

fn session_files(dir: &Path, apply: bool, now: SystemTime) -> Category {
    let mut out = Category::new("hook_session_files");
    let mut sessions: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for name in names(dir) {
        // `.stop.lock` before `.lock`, which is also its suffix.
        let stem = [".stop.lock", ".lock", ".json"]
            .iter()
            .find_map(|suffix| name.strip_suffix(suffix));
        if let Some(stem) = stem.filter(|s| valid_session(s)) {
            sessions
                .entry(stem.to_string())
                .or_default()
                .push(dir.join(&name));
        }
    }
    let old = |p: &Path| plain_file(p).is_some_and(|m| older(&m, SESSION_TTL, now));
    for files in sessions.into_values() {
        if files.iter().any(|p| plain_file(p).is_none()) {
            out.keep("link or not a regular file");
            continue;
        }
        if !files.iter().all(|p| old(p)) {
            out.keep("used within 30 days");
            continue;
        }
        let (locks, records): (Vec<&PathBuf>, Vec<&PathBuf>) = files
            .iter()
            .partition(|p| p.extension().is_some_and(|x| x == "lock"));
        let guards: Vec<_> = locks.iter().filter_map(|p| try_lock_existing(p)).collect();
        if guards.len() != locks.len() {
            out.skip(&files[0], "locked by a running process");
            continue;
        }
        let bytes = files
            .iter()
            .filter_map(|p| plain_file(p))
            .map(|m| m.len())
            .sum();
        if apply {
            // Asked again now that the locks are held.
            if !files.iter().all(|p| old(p)) {
                out.keep("used within 30 days");
                continue;
            }
            if records.iter().any(|p| fs::remove_file(p).is_err()) {
                out.skip(&files[0], "busy");
                continue;
            }
            for lock in locks {
                if let Err(e) = fs::remove_file(lock) {
                    out.skip(lock, e);
                }
            }
            drop(guards);
        }
        out.take(1, bytes);
    }
    out
}

fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    c.busy_timeout(BUSY)?;
    Ok(c)
}

/// Why the graph of `root` is kept, or `None` when the project folder is known to be gone. A missing folder counts only
/// while its parent is there, so an unplugged or unreachable drive keeps its graphs.
fn root_present(root: &Path) -> Option<&'static str> {
    if !root.is_absolute() {
        return Some("project folder unknown");
    }
    match fs::symlink_metadata(root) {
        Ok(_) => return Some("project folder exists"),
        Err(e) if e.kind() != ErrorKind::NotFound => return Some("project folder unreachable"),
        Err(_) => {}
    }
    let reachable = root.parent().is_some_and(|parent| {
        // Outside Windows an unmounted drive can leave its empty mount folder behind.
        parent.is_dir()
            && (cfg!(windows) || fs::read_dir(parent).is_ok_and(|mut d| d.next().is_some()))
    });
    (!reachable).then_some("drive or parent folder not reachable")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// The graph's build lock and precise-upgrade lock, `None` while one is held. A dry run creates no lock file.
fn graph_locks(db: &Path, apply: bool) -> Option<Vec<FileUnlockGuard>> {
    let mut guards = Vec::new();
    for path in [db.with_extension("lock"), db.with_extension("precise.lock")] {
        if !apply && !exists(&path) {
            continue;
        }
        let file = crate::atomic::open_lock_file_retrying(&path).ok()?;
        file.try_lock().ok()?;
        let guard = FileUnlockGuard(file);
        if !crate::atomic::matches_lock_path(&guard.0, &path).ok()? {
            return None;
        }
        guards.push(guard);
    }
    Some(guards)
}

/// The graph and every file that belongs to it, the graph first and the lock files last.
fn graph_files(db: &Path) -> Vec<PathBuf> {
    const SQLITE: [&str; 4] = ["", "-wal", "-shm", "-journal"];
    let facts = db.with_extension("facts");
    let mut files: Vec<PathBuf> = SQLITE.iter().map(|s| with_suffix(db, s)).collect();
    files.extend(SQLITE.iter().map(|s| with_suffix(&facts, s)));
    files.push(db.with_extension("fresh"));
    files.push(db.with_extension("queue"));
    if let (Some(dir), Some(name)) = (db.parent(), db.file_name().and_then(|n| n.to_str())) {
        // Temporary files a killed build left: `.<graph>.<pid>.<seq>.<ext>`.
        let prefix = format!(".{name}.");
        files.extend(
            names(dir)
                .into_iter()
                .filter(|n| n.starts_with(&prefix))
                .map(|n| dir.join(n)),
        );
    }
    files.push(db.with_extension("lock"));
    files.push(db.with_extension("precise.lock"));
    files.retain(|p| exists(p));
    files
}

/// Also returns the graphs counted here, so their facts stores are not counted twice.
fn orphan_graphs(dir: &Path, apply: bool, now: SystemTime) -> (Category, BTreeSet<PathBuf>) {
    let mut out = Category::new("orphan_code_graphs");
    let mut orphans = BTreeSet::new();
    for name in names(dir) {
        let db = dir.join(&name);
        if db.extension().is_none_or(|x| x != "db") {
            continue;
        }
        let Some(meta) = plain_file(&db) else {
            out.keep("link or not a regular file");
            continue;
        };
        if ["-wal", "-shm", "-journal"].iter().any(|suffix| {
            let p = with_suffix(&db, suffix);
            exists(&p) && plain_file(&p).is_none()
        }) {
            out.keep("link or not a regular file");
            continue;
        }
        // Read the times before opening: a reader can create an empty WAL.
        let wal = plain_file(&with_suffix(&db, "-wal")).filter(|m| m.len() > 0);
        let idle = older(&meta, ORPHAN_TTL, now) && wal.is_none_or(|m| older(&m, ORPHAN_TTL, now));
        let root = open_read_only(&db).and_then(|c| {
            c.query_row("SELECT value FROM meta WHERE key = 'root'", [], |r| {
                r.get::<_, String>(0)
            })
        });
        let root = match root {
            Ok(root) => root,
            Err(e) => {
                out.skip(&db, e);
                continue;
            }
        };
        if let Some(reason) = root_present(Path::new(&root)) {
            out.keep(reason);
            continue;
        }
        if !idle {
            out.keep("used within 14 days");
            continue;
        }
        let Some(guards) = graph_locks(&db, apply) else {
            out.skip(&db, "locked by a running process");
            continue;
        };
        let files = graph_files(&db);
        if files.iter().any(|p| plain_file(p).is_none()) {
            out.keep("link or not a regular file");
            continue;
        }
        orphans.insert(db.clone());
        let sizes: Vec<(PathBuf, u64)> = files
            .into_iter()
            .filter_map(|p| plain_file(&p).map(|m| (p, m.len())))
            .collect();
        if !apply {
            out.take(1, sizes.iter().map(|(_, len)| len).sum());
            continue;
        }
        // The graph first: when another process holds it open, nothing else goes.
        if let Err(e) = fs::remove_file(&db) {
            out.skip(&db, e);
            continue;
        }
        let mut bytes = meta.len();
        let (locks, rest): (Vec<_>, Vec<_>) = sizes
            .into_iter()
            .filter(|(p, _)| p != &db)
            .partition(|(p, _)| p.extension().is_some_and(|x| x == "lock"));
        for (path, len) in rest {
            match fs::remove_file(&path) {
                Ok(()) => bytes += len,
                Err(e) => out.skip(&path, e),
            }
        }
        for (path, _) in locks {
            if let Err(e) = fs::remove_file(&path) {
                out.skip(&path, e);
            }
        }
        drop(guards);
        out.take(1, bytes);
    }
    (out, orphans)
}

#[cfg(feature = "code")]
fn stale_facts(dir: &Path, orphans: &BTreeSet<PathBuf>, apply: bool) -> Category {
    let mut out = Category::new("stale_code_facts");
    for name in names(dir) {
        let facts = dir.join(&name);
        if facts.extension().is_none_or(|x| x != "facts") {
            continue;
        }
        let db = facts.with_extension("db");
        if orphans.contains(&db) {
            continue;
        }
        let sidecars = ["-wal", "-shm"].map(|s| with_suffix(&facts, s));
        if plain_file(&facts).is_none()
            || sidecars
                .iter()
                .any(|p| exists(p) && plain_file(p).is_none())
        {
            out.keep("link or not a regular file");
            continue;
        }
        let Some(_guards) = graph_locks(&db, apply) else {
            out.skip(&facts, "locked by a running process");
            continue;
        };
        match footnote_code::Freshness::compact_stale_facts(&facts, apply) {
            Ok(Some(bytes)) => out.take(1, bytes),
            Ok(None) => out.keep("current release or nothing to reclaim"),
            Err(e) => out.skip(&facts, e),
        }
    }
    out
}

#[cfg(not(feature = "code"))]
fn stale_facts(_dir: &Path, _orphans: &BTreeSet<PathBuf>, _apply: bool) -> Category {
    Category::new("stale_code_facts")
}

/// Vacuum the SQLite file at `path` when `wanted(free bytes, file bytes)`.
fn vacuum(
    name: &'static str,
    path: &Path,
    apply: bool,
    wanted: impl Fn(u64, u64) -> bool,
) -> Category {
    let mut out = Category::new(name);
    if !exists(path) {
        return out;
    }
    let sidecars = ["-wal", "-shm"].map(|s| with_suffix(path, s));
    if footnote_core::no_links(path).is_err()
        || plain_file(path).is_none()
        || sidecars
            .iter()
            .any(|p| exists(p) && plain_file(p).is_none())
    {
        out.keep("link or not a regular file");
        return out;
    }
    let pages = open_read_only(path).and_then(|c| {
        let get = |pragma| c.pragma_query_value(None, pragma, |r| r.get::<_, i64>(0));
        Ok((
            get("freelist_count")?,
            get("page_count")?,
            get("page_size")?,
        ))
    });
    let (free, total) = match pages {
        Ok((free, count, size)) => {
            let bytes = |pages: i64| u64::try_from(pages * size).unwrap_or(0);
            (bytes(free), bytes(count))
        }
        Err(e) => {
            out.skip(path, e);
            return out;
        }
    };
    if !wanted(free, total) {
        out.keep("too little free space to vacuum");
        return out;
    }
    if apply {
        let done =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).and_then(|c| {
                c.busy_timeout(BUSY)?;
                c.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")
            });
        if let Err(e) = done {
            out.skip(path, e);
            return out;
        }
    }
    out.take(1, free);
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    const LIVE: &str = "11111111-2222-3333-4444-555555555555";
    const OLD: &str = "99999999-2222-3333-4444-555555555555";

    fn put(path: &Path, age_days: u32) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "{}").unwrap();
        age(path, age_days);
    }

    fn age(path: &Path, days: u32) {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - DAY * days - Duration::from_secs(60))
            .unwrap();
    }

    fn graph(path: &Path, root: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let c = Connection::open(path).unwrap();
        c.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            .unwrap();
        c.execute(
            "INSERT INTO meta VALUES('root', ?1)",
            [root.to_str().unwrap()],
        )
        .unwrap();
        drop(c);
        age(path, 20);
    }

    fn category<'a>(report: &'a Value, name: &str) -> &'a Value {
        report["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()
    }

    #[test]
    fn a_dry_run_changes_nothing_and_apply_removes_only_what_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let project = dir.path().join("work").join("alive");
        fs::create_dir_all(&project).unwrap();
        let hook = state.join("memory-hook");
        let code = state.join("code");

        let gone: Vec<PathBuf> = [
            ("proc-old.json", 2),
            ("proc-old.lock", 2),
            (&format!("{OLD}.json"), 40),
            (&format!("{OLD}.lock"), 40),
            (&format!("{OLD}.stop.lock"), 40),
        ]
        .into_iter()
        .map(|(name, days)| {
            let path = hook.join(name);
            put(&path, days);
            path
        })
        .collect();
        let mut kept: Vec<PathBuf> = [
            hook.join("proc-new.json"),
            hook.join(format!("{LIVE}.lock")),
        ]
        .into_iter()
        .inspect(|p| put(p, 0))
        .collect();
        // One recent member keeps the whole session; names gc does not know are never listed.
        for path in [
            hook.join(format!("{LIVE}.json")),
            hook.join("activity.jsonl"),
            hook.join("skill-outcomes.jsonl"),
            state.join("models").join("openai-privacy-filter").join("m"),
        ] {
            put(&path, 90);
            kept.push(path);
        }

        let orphan = code.join("orphan.db");
        graph(&orphan, &dir.path().join("work").join("deleted"));
        put(&code.join("orphan.facts"), 20);
        let alive = code.join("alive.db");
        graph(&alive, &project);
        let unplugged = code.join("unplugged.db");
        graph(&unplugged, &dir.path().join("no-drive").join("project"));
        kept.extend([alive, unplugged]);

        let report = sweep(&state, false, SystemTime::now()).unwrap();
        assert!(
            gone.iter()
                .chain(&kept)
                .chain([&orphan])
                .all(|p| p.exists())
        );
        assert!(!code.join("orphan.lock").exists());
        for (name, count) in [
            ("hook_process_files", 2),
            ("hook_session_files", 1),
            ("orphan_code_graphs", 1),
        ] {
            assert_eq!(category(&report, name)["count"], count, "{report}");
        }

        sweep(&state, true, SystemTime::now()).unwrap();
        assert!(gone.iter().all(|p| !p.exists()));
        assert!(!orphan.exists() && !code.join("orphan.facts").exists());
        assert!(kept.iter().all(|p| p.exists()));
    }

    #[test]
    fn locked_files_are_skipped_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let hook = state.join("memory-hook");
        let json = hook.join(format!("{OLD}.json"));
        let lock = hook.join(format!("{OLD}.lock"));
        put(&json, 40);
        put(&lock, 40);
        let orphan = state.join("code").join("orphan.db");
        graph(&orphan, &state.join("deleted"));
        let held = try_lock_existing(&lock).unwrap();
        let building =
            footnote_core::state::open_lock_file(&orphan.with_extension("lock")).unwrap();
        building.lock().unwrap();

        let report = sweep(state, true, SystemTime::now()).unwrap();
        assert!(json.exists() && orphan.exists());
        assert_eq!(category(&report, "hook_session_files")["skipped"], 1);
        assert_eq!(category(&report, "orphan_code_graphs")["skipped"], 1);
        drop(held);
    }

    #[test]
    fn apply_vacuums_the_embed_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = footnote_search::embed_cache::path_in_state(dir.path());
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE junk(b BLOB); INSERT INTO junk VALUES(zeroblob(1000000)); DROP TABLE junk;",
        )
        .unwrap();
        drop(c);
        let before = fs::metadata(&path).unwrap().len();
        let report = sweep(dir.path(), false, SystemTime::now()).unwrap();
        assert!(category(&report, "embed_cache")["bytes"].as_u64().unwrap() >= 900_000);
        assert_eq!(fs::metadata(&path).unwrap().len(), before);
        sweep(dir.path(), true, SystemTime::now()).unwrap();
        assert!(fs::metadata(&path).unwrap().len() < before - 900_000);
    }

    #[test]
    fn orphan_graph_with_linked_sidecar_is_kept_without_opening() {
        for suffix in ["-wal", "-shm", "-journal"] {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("state");
            let code = state.join("code");
            let orphan = code.join("orphan.db");
            graph(&orphan, &dir.path().join("deleted"));
            let target = dir.path().join("outside");
            fs::create_dir_all(&target).unwrap();
            let sidecar = with_suffix(&orphan, suffix);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &sidecar).unwrap();
            #[cfg(windows)]
            {
                let status = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&sidecar)
                    .arg(&target)
                    .status()
                    .unwrap();
                assert!(status.success(), "mklink /J failed for {suffix}");
            }

            let report = sweep(&state, true, SystemTime::now()).unwrap();
            let cat = category(&report, "orphan_code_graphs");
            assert_eq!(cat["count"], 0, "{suffix}: {report}");
            assert_eq!(
                cat["keep"]["link or not a regular file"], 1,
                "{suffix}: {report}"
            );
            assert!(orphan.exists(), "{suffix}: orphan.db must remain");
        }
    }
}
