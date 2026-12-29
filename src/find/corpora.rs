use super::presence::Presence;
use anyhow::{Context, Result, ensure};
use footnote_core::state::FileUnlockGuard;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(super) const LIST: &str = "corpora.json";
pub(super) const SEARCHED: &str = "corpora-searched.json";
/// Held while `corpora.json` is read, changed and written back.
pub(super) const LOCK: &str = ".corpora.json.lock";
const SEARCHED_LOCK: &str = ".corpora-searched.json.lock";

pub(crate) fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

fn read_searched_strict(state: &Path) -> Result<std::collections::BTreeMap<String, u64>> {
    footnote_core::no_links(&state.join(SEARCHED))?;
    read_strict(state, SEARCHED)
}

pub(super) fn searched_map(state: &Path) -> std::collections::BTreeMap<String, u64> {
    footnote_core::bounded_read(&state.join(SEARCHED))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn normalize_lexical(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut parts: Vec<Component<'_>> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => parts.push(c),
            },
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        PathBuf::from(".")
    } else {
        parts.into_iter().collect()
    }
}

pub(super) fn searched_key(p: &Path) -> String {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    #[cfg(windows)]
    {
        let s = abs.to_string_lossy();
        let stripped = footnote_core::path_map::strip_windows_verbatim_str(&s);
        normalize_lexical(Path::new(stripped.as_ref()))
            .to_string_lossy()
            .to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        normalize_lexical(&abs).to_string_lossy().into_owned()
    }
}

#[cfg(feature = "library")]
pub(super) fn record_searched(state: &Path, dbs: &[&PathBuf]) {
    if dbs.is_empty() {
        return;
    }
    // Best effort: a search never fails over its bookkeeping. Under a lock, so concurrent searches keep each other's hits (#623).
    let Ok(_lock) = lock_file(&state.join(SEARCHED_LOCK)) else {
        return;
    };
    let Ok(mut map) = read_searched_strict(state) else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for db in dbs {
        map.insert(searched_key(db), now);
    }
    let _ = crate::atomic::write_bytes_atomic(
        &state.join(SEARCHED),
        &serde_json::to_vec_pretty(&map).unwrap_or_default(),
    );
}

/// Corpora in `corpora.json` that have never returned a search hit (`footnote corpora unused`).
pub fn corpora_unused(state: &Path) -> Result<Value> {
    let searched = searched_map(state);
    let mut probe = Presence::default();
    let unused: Vec<Value> = corpora(state)
        .into_iter()
        .filter(|p| !searched.contains_key(&searched_key(p)))
        .map(|p| json!({"path": p, "exists": probe.of(&p)}))
        .collect();
    Ok(json!({"unused": unused, "count": unused.len()}))
}

/// Whether corpus databases are on disk: `Some(true)`, `Some(false)` when known to be gone, `None` when that cannot be
/// told. Known to be gone means the file is absent while its drive or share answers: an unplugged drive, an offline share
/// or an unreachable WSL distro reports "not found" for every path on it, which says nothing about the file. On Unix the
/// same holds under a removable mount folder (`/mnt/e`, `/media/<user>/<label>`, `/Volumes/<label>`) that is no longer
/// mounted. A relative path depends on the caller's folder and is never judged. Each drive or share is probed once per
/// A JSON state file as written, or an error when it exists but cannot be read or parsed. A command that rewrites or
/// prunes from it must not mistake a broken file for an empty one (`corpora` reads a broken list as empty, for search).
pub(super) fn read_strict<T: serde::de::DeserializeOwned + Default>(
    state: &Path,
    name: &str,
) -> Result<T> {
    let path = state.join(name);
    match footnote_core::bounded_read(&path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| {
            anyhow::anyhow!(
                "{} cannot be read as Footnote wrote it: {e}",
                path.display()
            )
        }),
        Err(e) if is_not_found(&e) => Ok(T::default()),
        Err(e) => Err(anyhow::anyhow!("cannot read {}: {e}", path.display())),
    }
}

/// Whether two corpus paths name the same file: absolute, and without case on Windows.
pub(super) fn same_path(a: &Path, b: &Path) -> bool {
    a == b || searched_key(a) == searched_key(b)
}

/// An exclusive lock on `path`, held until the returned guard drops.
pub(super) fn lock_file(path: &Path) -> Result<FileUnlockGuard> {
    let lock = footnote_core::state::open_lock_file(path)?;
    lock.lock()?;
    Ok(FileUnlockGuard(lock))
}

/// Read-modify-write `.roots.json` (folder to database file name) under its own lock, so two `corpora index` runs never
/// drop each other's entry (#623). The map is re-read under the lock; a missing file reads as empty, a broken one is an error.
#[cfg(feature = "library")]
pub(super) fn update_roots<T>(
    dir: &Path,
    f: impl FnOnce(&mut std::collections::BTreeMap<String, String>) -> T,
) -> Result<T> {
    let path = dir.join(".roots.json");
    footnote_core::no_links(&path)?;
    let _lock = lock_file(&dir.join(".roots.json.lock"))?;
    // A missing file is an empty map; an unreadable or unparsable one is an error and is left as it is.
    let mut roots: std::collections::BTreeMap<String, String> =
        match footnote_core::bounded_read(&path) {
            Ok(b) => serde_json::from_slice(&b).with_context(|| {
                format!("{} is not valid JSON; fix or remove it", path.display())
            })?,
            Err(e) if is_not_found(&e) => Default::default(),
            Err(e) => return Err(e),
        };
    let out = f(&mut roots);
    crate::atomic::write_bytes_atomic(&path, &serde_json::to_vec_pretty(&roots)?)?;
    Ok(out)
}

/// Read-modify-write `corpora.json` under a lock file, so two writers (an `index`, a `docs add`, a launcher click) never
/// lose each other's change. The list is read strictly: a broken file is an error and is left as it is. `f` returns
/// whether it changed the list and a value to hand back; the file is rewritten only when it changed.
pub(super) fn update_list<T>(
    state: &Path,
    f: impl FnOnce(&mut Vec<PathBuf>) -> (bool, T),
) -> Result<T> {
    crate::state::ensure_private_dir(state)?;
    let _lock = lock_file(&state.join(LOCK))?; // released when `_lock` drops
    let mut list: Vec<PathBuf> = read_strict(state, LIST)?;
    let (changed, out) = f(&mut list);
    if changed {
        write(state, &list)?;
    }
    Ok(out)
}

/// Most removed paths a prune names in its answer; the count is always exact.
pub(super) const SHOWN: usize = 200;

/// Prune `corpora.json` without touching any database file. `decide` says whether a corpus goes (`Some(true)`), stays
/// (`Some(false)`) or cannot be judged now (`None`: it stays and is counted as `unchecked`). Judging can be slow (an
/// unreachable share), so the removal is applied under the lock to the list as it is then; `came_back` keeps a removed
/// path that reappeared meanwhile. A list that cannot be read is an error, never "nothing to prune".
pub(super) fn prune_where<T>(
    state: &Path,
    dry_run: bool,
    mut decide: impl FnMut(&Path) -> Option<bool>,
    prepare: impl FnOnce() -> Result<T>,
    came_back: impl Fn(&Path, &T) -> bool,
) -> Result<Value> {
    let list: Vec<PathBuf> = read_strict(state, LIST)?;
    let mut removed = Vec::new();
    let mut unchecked = 0usize;
    for p in &list {
        match decide(p) {
            Some(true) => removed.push(p.clone()),
            Some(false) => {}
            None => unchecked += 1,
        }
    }
    if !dry_run && !removed.is_empty() {
        crate::state::ensure_private_dir(state)?;
        let _list_lock = lock_file(&state.join(LOCK))?;
        let mut now: Vec<PathBuf> = read_strict(state, LIST)?;
        // Any additional lock is acquired after the list lock and held through the write.
        let fresh = prepare()?;
        removed.retain(|p| !came_back(p, &fresh));
        let before = now.len();
        now.retain(|p| !removed.iter().any(|g| same_path(g, p)));
        if now.len() != before {
            write(state, &now)?;
        }
    }
    let count = removed.len();
    removed.truncate(SHOWN);
    let mut v = json!({"count": count, "unchecked": unchecked});
    v[if dry_run { "would_remove" } else { "removed" }] = json!(removed);
    if dry_run {
        v["dry_run"] = json!(true);
    }
    if count > SHOWN {
        v["truncated"] = json!(true);
    }
    Ok(v)
}

/// Remove never-searched corpora from `corpora.json` without deleting database files on disk. A search log that cannot be
/// read would make every corpus look never searched, so it is an error.
pub fn corpora_prune(state: &Path, dry_run: bool) -> Result<Value> {
    let searched = read_searched_strict(state)?;
    prune_where(
        state,
        dry_run,
        |p| Some(!searched.contains_key(&searched_key(p))),
        || {
            let lock = lock_file(&state.join(SEARCHED_LOCK))?;
            let fresh = read_searched_strict(state)?;
            Ok((lock, fresh))
        },
        |p, (_, fresh)| fresh.contains_key(&searched_key(p)),
    )
}

/// Remove corpora whose database file is known to be gone ([`Presence`]) from `corpora.json` without touching files on
/// disk. One that cannot be checked (no permission, its drive or share not answering) stays and is counted as
/// `unchecked`.
pub fn corpora_prune_missing(state: &Path, dry_run: bool) -> Result<Value> {
    let mut probe = Presence::default();
    prune_where(
        state,
        dry_run,
        |p| probe.of(p).map(|on_disk| !on_disk),
        || Ok(()),
        |p, ()| matches!(p.try_exists(), Ok(true)),
    )
}

/// How long a keyword-index folder at a `.part` name must have been left alone before the sweep takes it: a build that still
/// runs keeps its `.part` file and its lock, this covers the moments around one.
pub(super) const ORPHAN_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Remove the keyword-index folders interrupted builds left at a `.part` name (`<db>.part.tantivy` with no `<db>.part`,
/// #285, #286) in the corpora folder, the docs cache and each of its sites. `{"count", "bytes_freed"}`; on a dry run
/// `bytes_to_free`. Best effort: a folder that cannot go stays for the next sweep.
pub fn sweep_orphan_indexes(state: &Path, dry_run: bool) -> Value {
    sweep_orphans_older_than(state, ORPHAN_AGE, dry_run)
}

pub(super) fn sweep_orphans_older_than(
    state: &Path,
    min_age: std::time::Duration,
    dry_run: bool,
) -> Value {
    let docs = state.join("docs");
    let mut dirs: Vec<PathBuf> = resolve_corpora_dir_readonly(state)
        .map(|c| c.dir)
        .into_iter()
        .collect();
    dirs.extend(
        std::fs::read_dir(&docs)
            .into_iter()
            .flatten()
            .flatten()
            .map(|site| site.path()),
    );
    dirs.push(docs);
    let (count, bytes) = dirs.iter().fold((0, 0), |(n, b), d| {
        let (dn, db) = footnote_search::lexical::sweep_orphans(d, min_age, dry_run);
        (n + dn, b + db)
    });
    json!({"count": count, if dry_run { "bytes_to_free" } else { "bytes_freed" }: bytes})
}

pub(super) fn is_transient_corpus_path(path: &Path) -> bool {
    if path.starts_with(std::env::temp_dir()) {
        return true;
    }
    let parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    if parts.windows(2).any(|w| w == ["bench", "work"]) {
        return true;
    }
    if let Some(wt_idx) = parts
        .windows(2)
        .position(|w| w == [".t3", "worktrees"] || w == [".claude", "worktrees"])
    {
        return parts[wt_idx + 2..]
            .iter()
            .any(|seg| matches!(seg.as_str(), "bench" | "target" | "scratch"));
    }
    false
}

/// The Library corpora this machine knows: every database `footnote index` built or `footnote install` registered.
pub fn corpora(state: &Path) -> Vec<PathBuf> {
    let path = state.join(LIST);
    if footnote_core::no_links(&path).is_err() {
        return Vec::new();
    }
    footnote_core::stamped::get_or_load(&path, |watch| {
        watch.path(&path);
        match footnote_core::bounded_read(&path) {
            Ok(bytes) => Ok(serde_json::from_slice::<Vec<PathBuf>>(&bytes)?),
            Err(e) if is_not_found(&e) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    })
    .map(|list| (*list).clone())
    .unwrap_or_default()
}

pub(super) fn should_skip_auto_corpus(db: &Path, state: &Path) -> bool {
    db.starts_with(std::env::temp_dir())
        || (is_transient_corpus_path(db) && !is_transient_corpus_path(state))
}

/// Add a corpus database to the list (absolute path, once). A failure here never fails the index or install that called it.
pub fn record_corpus(db: &Path) {
    let Ok(state) = crate::state::state_dir() else {
        return;
    };
    let db = std::path::absolute(db).unwrap_or_else(|_| db.to_path_buf());
    // shortcut: skip temp folders, bench/work artifacts, and worktree scratch directories so transient test/benchmark runs
    // do not pollute `corpora.json`; explicit `footnote corpora add` still registers any valid corpus.
    if should_skip_auto_corpus(&db, &state) {
        return;
    }
    // A list that cannot be read is left as it is (the error is not this command's to report).
    let _ = update_list(&state, |list| {
        if list.iter().any(|p| same_path(p, &db)) {
            (false, ())
        } else {
            list.push(db);
            (true, ())
        }
    });
}

/// Register a database wherever it lives (`record_corpus` skips the temp folder; the docs cache is explicit).
#[cfg(feature = "library")]
pub fn register(state: &Path, db: &Path) -> Result<()> {
    let db = std::path::absolute(db)?;
    update_list(state, |list| {
        if list.iter().any(|p| same_path(p, &db)) {
            (false, ())
        } else {
            list.push(db);
            (true, ())
        }
    })
}

/// Drop databases from the Search list (their files are the caller's business). Writes only when one was listed.
#[cfg(feature = "library")]
pub fn unregister(state: &Path, dbs: &[PathBuf]) -> Result<()> {
    if dbs.is_empty() {
        return Ok(());
    }
    update_list(state, |list| {
        let before = list.len();
        list.retain(|p| !dbs.iter().any(|d| same_path(p, d)));
        (list.len() != before, ())
    })
}

/// Replace `corpora.json` atomically. Callers hold the lock ([`update_list`]).
pub(super) fn write(state: &Path, list: &[PathBuf]) -> Result<()> {
    crate::atomic::write_bytes_atomic(&state.join(LIST), &serde_json::to_vec_pretty(list)?)
}

pub(super) const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

pub(super) fn open_folder_corpus(state: &Path, db: &Path) -> Option<rusqlite::Connection> {
    if doc_site(state, db).is_some() || crate::app::personal_dir(db).is_some() {
        return None;
    }
    footnote_search::store::open_probe(db, PROBE_TIMEOUT).ok()
}

#[cfg(feature = "library")]
pub(super) fn corpus_partial_scans(
    running: &RunningIndexes,
    db: &Path,
    c: &rusqlite::Connection,
) -> Option<Vec<Value>> {
    let scans = footnote_library::partial_scans(c).ok()?;
    if !scans.is_empty() && running.owns(db) {
        return Some(Vec::new());
    }
    Some(scans)
}

/// `f` over every item, on a few scoped threads, results in item order. Probing a corpus can wait out a slow disk or
/// share (`PROBE_TIMEOUT`), so a long list is not probed one after the other (#955).
pub(super) fn map_parallel<T: Send>(items: &[&Path], f: impl Fn(&Path) -> T + Sync) -> Vec<T> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const MAX_WORKERS: usize = 8;
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_WORKERS)
        .min(items.len());
    if workers <= 1 {
        return items.iter().map(|p| f(p)).collect();
    }
    let next = AtomicUsize::new(0);
    let mut slots: Vec<Option<T>> = items.iter().map(|_| None).collect();
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            handles.push(scope.spawn(|| {
                let mut done = Vec::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(p) = items.get(i) else { break };
                    done.push((i, f(p)));
                }
                done
            }));
        }
        for handle in handles {
            match handle.join() {
                Ok(done) => {
                    for (i, value) in done {
                        slots[i] = Some(value);
                    }
                }
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    });
    slots.into_iter().flatten().collect()
}

/// The folder slugs `corpora index` is writing right now, read from the job records once per listing, and only if a
/// corpus has unfinished scans to compare (#955): the records are not re-read for every corpus.
pub(super) struct RunningIndexes<'a> {
    state: &'a Path,
    labels: std::sync::OnceLock<Vec<String>>,
}

impl<'a> RunningIndexes<'a> {
    pub(super) fn new(state: &'a Path) -> Self {
        Self {
            state,
            labels: std::sync::OnceLock::new(),
        }
    }

    /// Whether `corpora index` is writing the folder corpus `db`: its job is labelled with the folder slug.
    pub(super) fn owns(&self, db: &Path) -> bool {
        let stem = db
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        self.labels
            .get_or_init(|| {
                footnote_core::jobs::list(self.state)
                    .ok()
                    .and_then(|v| v["jobs"].as_array().cloned())
                    .unwrap_or_default()
                    .iter()
                    .filter(|j| j["kind"] == "library.index" && j["state"] == "running")
                    .filter_map(|j| j["label"].as_str().map(str::to_lowercase))
                    .collect()
            })
            .iter()
            .any(|label| slug_owns(&stem, label))
    }
}

/// The corpus list as `footnote status` shows it: `exists` plus `partial_scans` on folder corpora (#586).
#[must_use]
pub fn status_corpora(state: &Path, list: &[PathBuf]) -> Vec<Value> {
    #[cfg(not(feature = "library"))]
    {
        let _ = state;
        listing(list)
    }
    #[cfg(feature = "library")]
    {
        let mut rows = listing(list);
        let live: Vec<usize> = (0..rows.len())
            .filter(|&i| rows[i]["exists"] == true)
            .collect();
        let dbs: Vec<&Path> = live.iter().map(|&i| list[i].as_path()).collect();
        let running = RunningIndexes::new(state);
        let probed = map_parallel(&dbs, |db| {
            open_folder_corpus(state, db).and_then(|c| corpus_partial_scans(&running, db, &c))
        });
        for (i, partial) in live.into_iter().zip(probed) {
            rows[i]["partial_scans"] = json!(partial);
        }
        rows
    }
}

/// The corpus list as the launcher and `status` show it: `exists` is `true`, `false` (known to be gone) or `null` (cannot
/// be checked), the same reading `prune --missing` acts on.
pub fn listing(list: &[PathBuf]) -> Vec<Value> {
    let mut probe = Presence::default();
    list.iter()
        .map(|p| json!({"path": p, "exists": probe.of(p)}))
        .collect()
}

pub(super) fn has_columns(
    c: &rusqlite::Connection,
    table: &str,
    required: &[&str],
) -> Result<bool> {
    let mut stmt = c.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(required.iter().all(|req| cols.iter().any(|col| col == req)))
}

pub(super) fn validate_corpus_file(state: &Path, db: &Path) -> Result<()> {
    footnote_core::no_links(db)?;
    let mut file = match footnote_core::state::open_regular_read(db) {
        Ok(f) => f,
        Err(e) if is_not_found(&e) => anyhow::bail!("{} does not exist", db.display()),
        Err(e) => return Err(e),
    };
    #[cfg(feature = "memory")]
    ensure!(
        !same_path(db, &crate::status::memory_db(state)?),
        "that is the agent memory database, not a corpus"
    );
    #[cfg(not(feature = "memory"))]
    let _ = state;

    let mut header = [0u8; 16];
    let mut n = 0usize;
    while n < header.len() {
        let k = std::io::Read::read(&mut file, &mut header[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    drop(file);
    if header[..n].starts_with(b"FNBUNDLE1\n") {
        anyhow::bail!(
            "{} is a Footnote docs bundle (.fnbundle), not a .db corpus; import it with `footnote docs install`",
            db.display()
        );
    }
    ensure!(
        n == 16 && &header == b"SQLite format 3\0",
        "{} is not a Footnote corpus database (only Footnote-indexed .db files are supported; use `footnote corpora index <folder>` to index local documents)",
        db.display()
    );

    // Inspect schema strictly read-only so arbitrary third-party SQLite databases are never mutated or migrated (#135).
    let raw = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    raw.busy_timeout(std::time::Duration::from_secs(5))?;
    let ok = has_columns(&raw, "sources", &["path", "status"])?
        && has_columns(&raw, "chunks", &["source_id", "text"])?;
    ensure!(
        ok,
        "{} is not a Footnote corpus database (only Footnote-indexed .db files are supported; use `footnote corpora index <folder>` to index local documents, or `footnote docs install` for `.fnbundle` bundles)",
        db.display()
    );
    // The versions search can read: anything else would register here and fail at every query (#910).
    let version: i64 = raw.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let (min, max) = (
        footnote_search::store::MIN_READ_SCHEMA,
        footnote_search::store::SCHEMA,
    );
    ensure!(
        version <= max,
        "{} has schema version {version}, newer than the {max} this build reads; update Footnote",
        db.display()
    );
    ensure!(
        version >= min,
        "{} has schema version {version}, older than the {min} this build reads; run `footnote corpora index <folder>` to build it again",
        db.display()
    );
    let has_memory: bool = raw.query_row(
        "SELECT EXISTS(SELECT 1 FROM sources WHERE path LIKE 'memory:%')",
        [],
        |r| r.get(0),
    )?;
    let files: i64 = raw.query_row(
        "SELECT count(*) FROM sources WHERE path NOT LIKE 'memory:%'",
        [],
        |r| r.get(0),
    )?;
    ensure!(
        !has_memory || files > 0,
        "that is an agent memory database, not a corpus"
    );
    ensure!(
        files > 0,
        "{} holds no indexed files; index a folder into it first",
        db.display()
    );
    Ok(())
}

#[cfg(feature = "library")]
pub(super) fn clean_folder_path(folder: &Path) -> Result<PathBuf> {
    let p = std::fs::canonicalize(folder)?;
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{rest}")));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(rest));
        }
    }
    Ok(p)
}

#[cfg(feature = "library")]
pub(super) fn folder_slug(folder: &Path) -> String {
    let raw = folder
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("local-corpus")
        .trim()
        .to_ascii_lowercase();
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('.').trim_matches('-');
    if s.is_empty() {
        "local-corpus".to_string()
    } else {
        s.chars().take(48).collect()
    }
}

/// Resolved storage directory for locally indexed folder corpora and its company policy state (#123).
pub struct CorporaDir {
    pub dir: PathBuf,
    pub locked: bool,
    pub policy_reason: Option<String>,
}

/// Resolve the configured/policy `library.corpora_dir` (falling back to `<state>/corpora/`) without creating folders.
pub fn resolve_corpora_dir_readonly(state: &Path) -> Result<CorporaDir> {
    let policy = footnote_core::config::policy()?;
    let locked = policy.get("library.corpora_dir");
    let policy_reason = locked
        .and_then(|f| f["reason"].as_str())
        .map(ToString::to_string);
    let settings = footnote_core::config::product_settings_arc(state, "library")?;
    let raw = match settings.get("corpora_dir") {
        None | Some(Value::Null) => "",
        Some(Value::String(s)) => s.trim(),
        Some(_) => anyhow::bail!("`library.corpora_dir` must be a directory path string"),
    };
    let dir = if raw.is_empty() {
        state.join("corpora")
    } else {
        PathBuf::from(footnote_core::config::validate_dir_option(
            "library.corpora_dir",
            raw,
        )?)
    };
    Ok(CorporaDir {
        dir,
        locked: locked.is_some(),
        policy_reason,
    })
}

#[cfg(feature = "library")]
pub(super) fn clean_existing_path(p: &Path) -> Result<PathBuf> {
    let p = std::path::absolute(p)?;
    footnote_core::no_links(&p)?;
    if p.exists() {
        return clean_folder_path(&p);
    }
    let mut missing = Vec::new();
    let mut cur = p.as_path();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            return Ok(p);
        };
        missing.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return Ok(p);
        };
        cur = parent;
    }
    let mut resolved = clean_folder_path(cur)?;
    for seg in missing.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

#[cfg(feature = "library")]
pub(super) fn is_within_dir(path: &Path, root: &Path) -> bool {
    let norm = |c: std::path::Component<'_>| -> String {
        let s = c.as_os_str().to_string_lossy();
        if cfg!(windows) {
            s.to_ascii_lowercase()
        } else {
            s.into_owned()
        }
    };
    let path_parts: Vec<String> = path.components().map(norm).collect();
    let root_parts: Vec<String> = root.components().map(norm).collect();
    path_parts.len() >= root_parts.len() && path_parts[..root_parts.len()] == root_parts[..]
}

/// Resolve, validate, create, and canonicalize the active corpora storage directory (#123).
#[cfg(feature = "library")]
pub fn resolve_corpora_dir(state: &Path) -> Result<CorporaDir> {
    let mut resolved = resolve_corpora_dir_readonly(state)?;
    if resolved.dir == state.join("corpora") {
        crate::state::ensure_private_dir(state)?;
    }
    footnote_core::no_links(&resolved.dir)?;
    std::fs::create_dir_all(&resolved.dir)?;
    footnote_core::no_links(&resolved.dir)?;
    let canonical = clean_folder_path(&resolved.dir)?;
    ensure!(
        canonical.is_dir(),
        "{} is not a directory",
        canonical.display()
    );
    resolved.dir = canonical;
    Ok(resolved)
}

/// When company policy locks `library.corpora_dir`, refuse explicit `--db` writes outside that directory (#123).
#[cfg(feature = "library")]
pub fn ensure_db_in_policy_corpora_dir(state: &Path, db: &Path) -> Result<()> {
    let policy = footnote_core::config::policy()?;
    if policy.get("library.corpora_dir").is_none() {
        return Ok(());
    }
    if db
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        anyhow::bail!("database path cannot contain `..` while `library.corpora_dir` is locked");
    }
    let abs_db = std::path::absolute(db)?;
    if abs_db
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        anyhow::bail!("database path cannot contain `..` while `library.corpora_dir` is locked");
    }
    footnote_core::no_links(&abs_db)?;
    let allowed = resolve_corpora_dir(state)?;
    let parent = abs_db.parent().unwrap_or(abs_db.as_path());
    let resolved_parent = clean_existing_path(parent)?;
    if !is_within_dir(&resolved_parent, &allowed.dir) {
        let why = allowed
            .policy_reason
            .as_deref()
            .unwrap_or("no reason given");
        anyhow::bail!(
            "`library.corpora_dir` is locked by company policy ({why}); index databases must stay inside {} (got {})",
            allowed.dir.display(),
            db.display()
        );
    }
    Ok(())
}

/// Index a local folder offline into the configured or default corpora dir (`library.corpora_dir`) and register it in
/// `corpora.json` (#123, #135).
#[cfg(feature = "library")]
pub fn corpora_index(state: &Path, folder: &Path, no_embed: bool) -> Result<Value> {
    corpora_index_with(state, folder, &[], 100_000, 2_048, false, no_embed)
}

#[cfg(feature = "library")]
pub fn corpora_index_with(
    state: &Path,
    folder: &Path,
    allow: &[PathBuf],
    max_files: usize,
    max_mib: u64,
    rehash: bool,
    no_embed: bool,
) -> Result<Value> {
    ensure!(folder.is_dir(), "{} is not a folder", folder.display());
    let canonical = clean_folder_path(folder)?;
    let resolved = resolve_corpora_dir(state)?;
    let dir = resolved.dir;

    let folder_key = searched_key(&canonical);
    let slug = folder_slug(&canonical);
    let plain_file =
        |f: &str| f.ends_with(".db") && !f.starts_with('.') && !f.contains(['/', '\\']);
    let filename = update_roots(&dir, |roots| {
        let chosen = match roots.get(&folder_key).filter(|f| plain_file(f)) {
            Some(existing) => existing.clone(),
            None => {
                let candidate = format!("{slug}.db");
                let taken =
                    roots.values().any(|v| v == &candidate) || dir.join(&candidate).exists();
                if !taken {
                    candidate
                } else {
                    let digest = footnote_core::hash(folder_key.as_bytes());
                    format!("{slug}-{}.db", &digest[..6])
                }
            }
        };
        roots.insert(folder_key.clone(), chosen.clone());
        chosen
    })?;
    let db = dir.join(&filename);
    footnote_core::no_links(&db)?;
    // Same lock as `docs` entries (`lock_entry`): an index never runs beside an embed or a remove of this database.
    let db_lock = lock_file(&db.with_extension("lock"))?;
    let mut job = footnote_core::jobs::Job::start(state, "library.index", &slug, "files")?;
    let existing_db = db.is_file();
    let target = if existing_db {
        db.clone()
    } else {
        let part = dir.join(format!(".{filename}.{}.part", std::process::id()));
        let _ = std::fs::remove_file(&part);
        part
    };
    footnote_core::no_links(&target)?;
    ensure!(
        db.parent() == Some(dir.as_path()) && target.parent() == Some(dir.as_path()),
        "resolved corpus target escaped configured corpora dir"
    );
    let effective_allow = if allow.is_empty() {
        vec![canonical.clone()]
    } else {
        allow.to_vec()
    };
    let scan = if rehash {
        footnote_library::Scan::Full
    } else {
        footnote_library::Scan::default()
    };
    let indexed = (|| -> Result<(Value, String)> {
        let mut c = crate::app::open(&target, true)?;
        if !existing_db {
            // Before its index exists, so a leftover index never reads as this database's (#286).
            crate::lexical::assign_identity(&c)?;
        }
        let report = footnote_library::index_with(
            &mut c,
            &canonical,
            &effective_allow,
            max_files,
            max_mib,
            scan,
            &mut |files, _| job.progress(files, None),
        )?;
        let total_docs =
            report["indexed"].as_u64().unwrap_or(0) + report["unchanged"].as_u64().unwrap_or(0);
        if total_docs == 0 {
            if let Some(warning) = report["warning"].as_str() {
                anyhow::bail!(
                    "no supported documents found in {} ({warning})",
                    canonical.display()
                );
            }
            anyhow::bail!("no supported documents found in {}", canonical.display());
        }
        let lexical_state = match crate::lexical::sync(&c) {
            Ok(Some(_)) => "ready".to_string(),
            Ok(None) => "not_applicable".to_string(),
            Err(e) => format!("unavailable: {e:#}"),
        };
        Ok((report, lexical_state))
    })();
    job.finish(&indexed);
    let (report, lexical_state) = match indexed {
        Ok(ok) => ok,
        Err(e) => {
            if !existing_db {
                let _ = std::fs::remove_file(&target);
                let _ = update_roots(&dir, |roots| {
                    if roots.get(&folder_key) == Some(&filename) && !db.exists() {
                        roots.remove(&folder_key);
                    }
                });
            }
            return Err(e);
        }
    };
    if !existing_db {
        // The keyword index was built beside the `.part` name and moves with it, or the corpus reads as unindexed (#425, #286).
        crate::lexical::swap_in(&target, &db)?;
    }

    register(state, &db)?;
    drop(db_lock); // the embed worker takes the same lock
    let embedding = if no_embed {
        json!("skipped")
    } else {
        crate::docs::embed_missing(
            state,
            std::slice::from_ref(&db),
            &crate::docs::Add {
                url: None,
                from: None,
                site: None,
                version: None,
                max_pages: 0,
                models: &[],
                no_embed: false,
                force: false,
            },
        )?
    };
    Ok(corpora_index_reply(
        &db,
        &dir,
        resolved.locked,
        &slug,
        &canonical,
        &report,
        &lexical_state,
        embedding,
    ))
}

#[cfg(feature = "library")]
#[allow(clippy::too_many_arguments)]
fn corpora_index_reply(
    db: &Path,
    corpora_dir: &Path,
    policy_locked: bool,
    slug: &str,
    folder: &Path,
    report: &Value,
    lexical_state: &str,
    embedding: Value,
) -> Value {
    let mut out = json!({
        "db": db,
        "corpora_dir": corpora_dir,
        "policy_locked": policy_locked,
        "name": slug,
        "folder": folder,
        "indexed": report["indexed"],
        "unchanged": report["unchanged"],
        "chunks": report["chunks"],
        "excluded_entries": report["excluded_entries"],
        "previous_scan_partial": report["previous_scan_partial"],
        "lexical_index": lexical_state,
        "embedding": embedding,
    });
    if let Some(warning) = report.get("warning").filter(|v| !v.is_null()) {
        out["warning"] = warning.clone();
    }
    out
}

/// Build one corpus's keyword index now (#425), after any build or search holding it.
pub(crate) fn build_index(db: &Path) -> Result<Value> {
    let c = crate::app::open(db, false)?;
    let started = std::time::Instant::now();
    let before = footnote_search::lexical::index_state(&c)?;
    ensure!(
        before.is_some(),
        "{} has no keyword index on disk (encrypted)",
        db.display()
    );
    // An explicit build waits for whoever holds the lock (a build, or a search opening the index for an instant), then
    // builds or extends what is still missing.
    let built_seq = footnote_search::lexical::sync(&c)?;
    // `sync` returned under the lock with the index current; probing again could meet the next holder (another build).
    let after = built_seq.map(|_| footnote_search::lexical::IndexState::Built.as_str());
    Ok(json!({
        "db": db,
        "index": after,
        "was": before.map(footnote_search::lexical::IndexState::as_str),
        "built_seq": built_seq,
        "ms": started.elapsed().as_millis() as u64,
    }))
}

pub(super) struct CorpusState {
    index: Option<&'static str>,
    #[cfg(feature = "library")]
    partial_scans: Option<Vec<Value>>,
}

/// The keyword index and unfinished scan state of a registered folder corpus (#425, #586), read without building it. Doc
/// sites are left out (`docs list` reports theirs, and probing every cached site here would slow this list down), and so
/// are encrypted personal stores.
pub(super) fn corpus_state(state: &Path, db: &Path, running: &RunningIndexes) -> CorpusState {
    let Some(c) = open_folder_corpus(state, db) else {
        return CorpusState {
            index: None,
            #[cfg(feature = "library")]
            partial_scans: None,
        };
    };
    let index = footnote_search::lexical::index_state(&c)
        .ok()
        .flatten()
        .map(footnote_search::lexical::IndexState::as_str);
    #[cfg(feature = "library")]
    let partial_scans = corpus_partial_scans(running, db, &c);
    #[cfg(not(feature = "library"))]
    let _ = running;
    CorpusState {
        index,
        #[cfg(feature = "library")]
        partial_scans,
    }
}

/// `(site, version)` when `db` is a cached doc site, `<state>/docs/<site>/<version>.db`.
pub(super) fn doc_site(state: &Path, db: &Path) -> Option<(String, String)> {
    let site_dir = db.parent()?;
    same_path(site_dir.parent()?, &state.join("docs")).then(|| {
        let name = |p: Option<&std::ffi::OsStr>| {
            p.map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        (name(site_dir.file_name()), name(db.file_stem()))
    })
}

/// Whether the database file stem `stem` belongs to the folder slug `label`: `<slug>.db`, or `<slug>-<6 hex>.db` when
/// another folder took `<slug>.db` (`corpora index`). Never a longer slug that only starts the same (`foo` and `foo-bar`).
pub(super) fn slug_owns(stem: &str, label: &str) -> bool {
    !label.is_empty()
        && stem.strip_prefix(label).is_some_and(|rest| {
            rest.is_empty()
                || rest.strip_prefix('-').is_some_and(|h| {
                    h.len() == 6
                        && h.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
        })
}

/// Whether `corpora index` is writing the folder corpus `db`: its job is labelled with the folder slug.
pub(super) fn folder_indexing(state: &Path, db: &Path) -> bool {
    RunningIndexes::new(state).owns(db)
}

/// `footnote corpora reindex <db>`: build a registered folder corpus's keyword index now (#425). Refused while the folder
/// is being indexed or is a cached doc site; waits for any build or search holding its index.
pub fn corpora_reindex(state: &Path, db: &Path) -> Result<Value> {
    let wanted = std::path::absolute(db).unwrap_or_else(|_| db.to_path_buf());
    let list: Vec<PathBuf> = read_strict(state, LIST)?;
    let db = list
        .into_iter()
        .find(|p| same_path(p, &wanted))
        .with_context(|| {
            format!(
                "{} is not a registered corpus (see `footnote corpora`)",
                wanted.display()
            )
        })?;
    if let Some((site, version)) = doc_site(state, &db) {
        anyhow::bail!(
            "{} is a cached doc site: use `footnote docs reindex {site} --version {version}`",
            db.display()
        );
    }
    ensure!(db.is_file(), "{} does not exist", db.display());
    ensure!(
        crate::app::personal_dir(&db).is_none(),
        "{} is an encrypted personal store: it keeps no keyword index on disk",
        db.display()
    );
    ensure!(
        !folder_indexing(state, &db),
        "{} is being indexed; build its search index when indexing ends",
        db.display()
    );
    build_index(&db)
}

/// `footnote corpora [add|remove <db>]`: the corpus list Search uses. Adding checks the file is a Footnote corpus (not the
/// memory database or an arbitrary third-party SQLite file); removing only drops it from the list, the database stays. An
/// explicit add is kept even in a temp folder.
pub fn corpora_command(action: Option<(&str, &Path)>) -> Result<Value> {
    let state = crate::state::state_dir()?;
    // Read strictly: a broken list is shown as an error, not as an empty Library.
    let mut list: Vec<PathBuf> = read_strict(&state, LIST)?;
    if let Some((verb, db)) = action {
        let db = std::path::absolute(db).unwrap_or_else(|_| db.to_path_buf());
        let add = verb == "add";
        if add {
            validate_corpus_file(&state, &db)?;
        }
        list = update_list(&state, |now| {
            let before = now.len();
            if add {
                if !now.iter().any(|p| same_path(p, &db)) {
                    now.push(db);
                }
            } else {
                now.retain(|p| !same_path(p, &db));
            }
            (now.len() != before, now.clone())
        })?;
    }
    let dir = resolve_corpora_dir_readonly(&state)?;
    let mut rows = listing(&list);
    let live: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i]["exists"] == true)
        .collect();
    let dbs: Vec<&Path> = live.iter().map(|&i| list[i].as_path()).collect();
    let running = RunningIndexes::new(&state);
    let probed = map_parallel(&dbs, |db| corpus_state(&state, db, &running));
    for (i, cs) in live.into_iter().zip(probed) {
        let row = &mut rows[i];
        row["index"] = json!(cs.index);
        #[cfg(feature = "library")]
        {
            row["partial_scans"] = json!(cs.partial_scans);
        }
    }
    Ok(json!({
        "corpora": rows,
        "corpora_dir": dir.dir,
        "corpora_dir_locked": dir.locked,
        "corpora_dir_reason": dir.policy_reason,
    }))
}

#[cfg(all(test, windows))]
#[test]
fn write_retries_a_held_corpora_file() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LIST);
    std::fs::write(&path, b"[]").unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(40));
        drop(held);
    });
    let list = [PathBuf::from("test.db")];
    write(dir.path(), &list).unwrap();
    release.join().unwrap();
    assert_eq!(
        serde_json::from_slice::<Vec<PathBuf>>(&std::fs::read(path).unwrap()).unwrap(),
        list
    );
}

/// #910: a corpus whose schema this build cannot read is refused at registration, not at query time.
#[cfg(test)]
#[test]
fn a_corpus_of_an_unreadable_schema_version_is_refused() {
    use footnote_search::store::{MIN_READ_SCHEMA, SCHEMA};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("corpus.db");
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE sources(path TEXT, status TEXT);
         CREATE TABLE chunks(source_id INTEGER, text TEXT);
         INSERT INTO sources VALUES('a.md','indexed');",
    )
    .unwrap();
    let check = |version: i64| {
        c.pragma_update(None, "user_version", version).unwrap();
        validate_corpus_file(dir.path(), &db).map_err(|e| e.to_string())
    };
    for version in MIN_READ_SCHEMA..=SCHEMA {
        assert_eq!(check(version), Ok(()));
    }
    let old = check(MIN_READ_SCHEMA - 1).unwrap_err();
    assert!(old.contains("footnote corpora index"), "{old}");
    let new = check(SCHEMA + 1).unwrap_err();
    assert!(new.contains("update Footnote"), "{new}");
}

#[cfg(test)]
#[test]
fn corpora_reads_and_validate_refuse_links_oversized_and_case_folded_memory_db() {
    let dir = tempfile::tempdir().unwrap();
    let real_state = dir.path().join("real_state");
    std::fs::create_dir_all(&real_state).unwrap();

    // Missing state files preserve NotFound -> empty default fallback.
    assert!(
        read_strict::<Vec<PathBuf>>(&real_state, LIST)
            .unwrap()
            .is_empty()
    );
    assert!(searched_map(&real_state).is_empty());

    // Valid corpus DB inside real_state.
    let corpus_db = real_state.join("corpus.db");
    let make_corpus = |path: &Path| {
        let c = rusqlite::Connection::open(path).unwrap();
        c.execute_batch(
            "CREATE TABLE sources(path TEXT, status TEXT);
             CREATE TABLE chunks(source_id INTEGER, text TEXT);
             INSERT INTO sources VALUES('a.md','indexed');",
        )
        .unwrap();
        c.pragma_update(None, "user_version", footnote_search::store::SCHEMA)
            .unwrap();
    };
    make_corpus(&corpus_db);
    assert!(validate_corpus_file(&real_state, &corpus_db).is_ok());

    std::fs::write(real_state.join(LIST), r#"["a.db"]"#).unwrap();
    std::fs::write(real_state.join(SEARCHED), r#"{"a.db":1}"#).unwrap();

    // Linked / junctioned state dir must be refused across read_strict, searched_map, update_roots, validate_corpus_file.
    let link_state = dir.path().join("linked_state");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_state, &link_state).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link_state)
            .arg(&real_state)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }

    let strict_err = read_strict::<Vec<PathBuf>>(&link_state, LIST)
        .unwrap_err()
        .to_string();
    assert!(
        strict_err.contains("link") || strict_err.contains("reparse"),
        "expected link/reparse error from read_strict, got: {strict_err}"
    );
    assert!(
        searched_map(&link_state).is_empty(),
        "searched_map must not read through a link"
    );
    #[cfg(feature = "library")]
    {
        let roots_err = update_roots(&link_state, |_| ()).unwrap_err().to_string();
        assert!(
            roots_err.contains("link") || roots_err.contains("reparse"),
            "expected link/reparse error from update_roots, got: {roots_err}"
        );
    }
    let val_err = validate_corpus_file(&real_state, &link_state.join("corpus.db"))
        .unwrap_err()
        .to_string();
    assert!(
        val_err.contains("link") || val_err.contains("reparse"),
        "expected link/reparse error from validate_corpus_file, got: {val_err}"
    );

    // Oversized JSON (> MAX_FILE) must be refused by bounded_read.
    let big_state = dir.path().join("big_state");
    std::fs::create_dir_all(&big_state).unwrap();
    let mut big_list = vec![b' '; (footnote_core::MAX_FILE as usize) + 16];
    big_list.extend_from_slice(b"[]");
    std::fs::write(big_state.join(LIST), &big_list).unwrap();
    assert!(read_strict::<Vec<PathBuf>>(&big_state, LIST).is_err());

    let mut big_searched = vec![b' '; (footnote_core::MAX_FILE as usize) + 16];
    big_searched.extend_from_slice(br#"{"a.db":1}"#);
    std::fs::write(big_state.join(SEARCHED), &big_searched).unwrap();
    assert!(searched_map(&big_state).is_empty());

    #[cfg(feature = "library")]
    {
        let mut big_roots = vec![b' '; (footnote_core::MAX_FILE as usize) + 16];
        big_roots.extend_from_slice(b"{}");
        std::fs::write(big_state.join(".roots.json"), &big_roots).unwrap();
        assert!(update_roots(&big_state, |_| ()).is_err());
    }

    // Memory DB refusal (exact on all OSes, case-folded MEMORY.DB on Windows).
    #[cfg(feature = "memory")]
    {
        let mem_db = crate::status::memory_db(&real_state).unwrap();
        make_corpus(&mem_db);
        let exact_err = validate_corpus_file(&real_state, &mem_db)
            .unwrap_err()
            .to_string();
        assert!(
            exact_err.contains("agent memory database"),
            "unexpected error: {exact_err}"
        );
        #[cfg(windows)]
        {
            let upper = mem_db.with_file_name("MEMORY.DB");
            let case_err = validate_corpus_file(&real_state, &upper)
                .unwrap_err()
                .to_string();
            assert!(
                case_err.contains("agent memory database"),
                "case-folded memory_db must be refused on Windows, got: {case_err}"
            );
        }
    }
}

#[cfg(all(test, feature = "library"))]
#[test]
fn corpora_index_preserves_excluded_entries_and_warning() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let folder = dir.path().join("docs_with_hidden");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(folder.join(".git")).unwrap();
    std::fs::create_dir_all(folder.join("secrets")).unwrap();
    std::fs::write(folder.join(".git/config.md"), "# Git\nignored\n").unwrap();
    std::fs::write(folder.join("secrets/tok.md"), "# Secret\nignored\n").unwrap();

    // All entries excluded -> error carries the warning diagnostic (without leaking names).
    let err = corpora_index_with(&state, &folder, &[], 1_000, 64, false, true)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no supported documents found"), "{err}");
    assert!(err.contains("2 entries excluded"), "{err}");
    assert!(!err.contains(".git"), "{err}");
    assert!(!err.contains("secrets"), "{err}");

    // With a visible doc, corpora_index_with preserves excluded_entries and omits warning.
    std::fs::write(folder.join("readme.md"), "# Guide\nsearchable content\n").unwrap();
    let ok = corpora_index_with(&state, &folder, &[], 1_000, 64, false, true).unwrap();
    assert_eq!(ok["indexed"], 1, "{ok}");
    assert_eq!(ok["excluded_entries"], 2, "{ok}");
    assert!(ok.get("warning").is_none(), "{ok}");

    // Reply builder preserves warning whenever the underlying report carries one.
    let synthetic = json!({
        "indexed": 0,
        "unchanged": 0,
        "chunks": 0,
        "excluded_entries": 3,
        "previous_scan_partial": false,
        "warning": "no files indexed; 3 entries excluded by name rules"
    });
    let reply = corpora_index_reply(
        Path::new("a.db"),
        Path::new("corpora"),
        false,
        "slug",
        Path::new("folder"),
        &synthetic,
        "ready",
        json!("skipped"),
    );
    assert_eq!(reply["excluded_entries"], 3, "{reply}");
    assert_eq!(
        reply["warning"], "no files indexed; 3 entries excluded by name rules",
        "{reply}"
    );
}

#[cfg(test)]
#[test]
fn searched_key_and_same_path_normalize_dot_segments_and_verbatim_prefixes() {
    assert_eq!(
        normalize_lexical(Path::new("/a/./b/../c/d.db")),
        Path::new("/a/c/d.db")
    );
    assert_eq!(
        normalize_lexical(Path::new("/../../a/b.db")),
        Path::new("/a/b.db")
    );
    assert_eq!(
        normalize_lexical(Path::new("../../a/b.db")),
        Path::new("../../a/b.db")
    );
    #[cfg(unix)]
    {
        assert!(same_path(
            Path::new("/nonexistent/alpha/./beta/../corpus.db"),
            Path::new("/nonexistent/alpha/corpus.db"),
        ));
        assert_eq!(
            searched_key(Path::new("/nonexistent/alpha/./beta/../corpus.db")),
            "/nonexistent/alpha/corpus.db"
        );
    }
    #[cfg(windows)]
    {
        let plain = Path::new(r"C:\Nonexistent\Alpha\corpus.db");
        let verbatim = Path::new(r"\\?\c:\nonexistent\alpha\.\beta\..\CORPUS.DB");
        assert!(same_path(plain, verbatim));
        assert_eq!(searched_key(verbatim), r"c:\nonexistent\alpha\corpus.db");
        assert!(same_path(
            Path::new(r"\\?\UNC\Srv\Share\docs\a.db"),
            Path::new(r"\\srv\share\docs\sub\..\A.DB"),
        ));
        assert_eq!(
            searched_key(Path::new(r"\\?\UNC\Srv\Share\docs\a.db")),
            r"\\srv\share\docs\a.db"
        );
    }
}
