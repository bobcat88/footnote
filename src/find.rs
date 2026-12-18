//! `footnote find <query>`: one search over every product that is in this build and switched on, for the launcher's search
//! screen (goal 13). Each product answers on its own, so one failing (a missing graph, an unreadable corpus) never hides the
//! others; a switched-off product says so instead of being searched.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const LIST: &str = "corpora.json";
const SEARCHED: &str = "corpora-searched.json";
/// Held while `corpora.json` is read, changed and written back.
const LOCK: &str = ".corpora.json.lock";

fn searched_map(state: &Path) -> std::collections::BTreeMap<String, u64> {
    std::fs::read(state.join(SEARCHED))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn searched_key(p: &Path) -> String {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy();
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

#[cfg(feature = "library")]
fn record_searched(state: &Path, dbs: &[&PathBuf]) {
    if dbs.is_empty() {
        return;
    }
    // Best effort: a search never fails over its bookkeeping. Under a lock, so concurrent searches keep each other's hits (#623).
    let Ok(_lock) = lock_file(&state.join(".corpora-searched.json.lock")) else {
        return;
    };
    let mut map = searched_map(state);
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
/// list, before its files, so an offline share costs one timeout rather than one per corpus. The listing, `status`,
/// `find` and `prune --missing` all read presence through it, so none counts as missing what another keeps.
#[derive(Default)]
struct Presence {
    roots: std::collections::HashMap<PathBuf, bool>,
    mounts: std::collections::HashMap<PathBuf, bool>,
}

impl Presence {
    fn of(&mut self, p: &Path) -> Option<bool> {
        if !p.is_absolute() {
            return None;
        }
        let root = volume_root(p)?;
        if !*self
            .roots
            .entry(root)
            .or_insert_with_key(|r| r.try_exists().unwrap_or(false))
        {
            return None;
        }
        match p.try_exists() {
            Ok(true) => Some(true),
            Ok(false) => {
                let away = mount_dir(p).is_some_and(|dir| {
                    *self.mounts.entry(dir).or_insert_with_key(|d| mount_away(d))
                });
                (!away).then_some(false)
            }
            Err(_) => None,
        }
    }
}

/// The drive or share a path lives on (`E:\`, `\\server\share\`, `/`), or `None` for a relative path.
fn volume_root(p: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let root: PathBuf = p
        .components()
        .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
        .collect();
    (!root.as_os_str().is_empty()).then_some(root)
}

/// The folder a removable or Windows drive is mounted on: `/mnt/<x>` (WSL's drives), `/media/<user>/<label>`,
/// `/run/media/<user>/<label>`, `/Volumes/<label>`; `None` elsewhere, or for that folder itself.
#[cfg(unix)]
fn mount_dir(p: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let parts: Vec<Component> = p.components().collect();
    let name = |i: usize| parts.get(i).and_then(|c| c.as_os_str().to_str());
    if parts.first() != Some(&Component::RootDir) {
        return None;
    }
    let depth = match (name(1), name(2)) {
        (Some("mnt" | "Volumes"), _) => 3,
        (Some("media"), _) => 4,
        (Some("run"), Some("media")) => 5,
        _ => return None,
    };
    (parts.len() > depth).then(|| parts[..depth].iter().collect())
}

#[cfg(not(unix))]
fn mount_dir(_: &Path) -> Option<PathBuf> {
    None
}

/// Whether a removable mount folder has no medium: gone, unreadable, or no longer a mount point (same device as its
/// parent).
#[cfg(unix)]
fn mount_away(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let parent = dir.parent().map(std::fs::metadata);
    match (std::fs::metadata(dir), parent) {
        (Ok(m), Some(Ok(up))) => m.dev() == up.dev(),
        _ => true,
    }
}

#[cfg(not(unix))]
fn mount_away(_: &Path) -> bool {
    false
}

/// A JSON state file as written, or an error when it exists but cannot be read or parsed. A command that rewrites or
/// prunes from it must not mistake a broken file for an empty one (`corpora` reads a broken list as empty, for search).
fn read_strict<T: serde::de::DeserializeOwned + Default>(state: &Path, name: &str) -> Result<T> {
    let path = state.join(name);
    match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| {
            anyhow::anyhow!(
                "{} cannot be read as Footnote wrote it: {e}",
                path.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(anyhow::anyhow!("cannot read {}: {e}", path.display())),
    }
}

/// Whether two corpus paths name the same file: absolute, and without case on Windows.
fn same_path(a: &Path, b: &Path) -> bool {
    a == b || searched_key(a) == searched_key(b)
}

/// An exclusive lock on `path`, held until the returned file drops.
fn lock_file(path: &Path) -> Result<std::fs::File> {
    footnote_core::no_links(path)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    lock.lock()?;
    Ok(lock)
}

/// Read-modify-write `.roots.json` (folder to database file name) under its own lock, so two `corpora index` runs never
/// drop each other's entry (#623). The map is re-read under the lock; a missing file reads as empty, a broken one is an error.
#[cfg(feature = "library")]
fn update_roots<T>(
    dir: &Path,
    f: impl FnOnce(&mut std::collections::BTreeMap<String, String>) -> T,
) -> Result<T> {
    let path = dir.join(".roots.json");
    footnote_core::no_links(&path)?;
    let _lock = lock_file(&dir.join(".roots.json.lock"))?;
    // A missing file is an empty map; an unreadable or unparsable one is an error and is left as it is.
    let mut roots: std::collections::BTreeMap<String, String> = match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b)
            .with_context(|| format!("{} is not valid JSON; fix or remove it", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(e) => return Err(e.into()),
    };
    let out = f(&mut roots);
    crate::atomic::write_bytes_atomic(&path, &serde_json::to_vec_pretty(&roots)?)?;
    Ok(out)
}

/// Read-modify-write `corpora.json` under a lock file, so two writers (an `index`, a `docs add`, a launcher click) never
/// lose each other's change. The list is read strictly: a broken file is an error and is left as it is. `f` returns
/// whether it changed the list and a value to hand back; the file is rewritten only when it changed.
fn update_list<T>(state: &Path, f: impl FnOnce(&mut Vec<PathBuf>) -> (bool, T)) -> Result<T> {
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
const SHOWN: usize = 200;

/// Prune `corpora.json` without touching any database file. `decide` says whether a corpus goes (`Some(true)`), stays
/// (`Some(false)`) or cannot be judged now (`None`: it stays and is counted as `unchecked`). Judging can be slow (an
/// unreachable share), so the removal is applied under the lock to the list as it is then; `came_back` keeps a removed
/// path that reappeared meanwhile. A list that cannot be read is an error, never "nothing to prune".
fn prune_where(
    state: &Path,
    dry_run: bool,
    mut decide: impl FnMut(&Path) -> Option<bool>,
    came_back: impl Fn(&Path) -> bool,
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
        removed = update_list(state, |now| {
            let gone: Vec<PathBuf> = removed.into_iter().filter(|p| !came_back(p)).collect();
            let before = now.len();
            now.retain(|p| !gone.iter().any(|g| same_path(g, p)));
            (now.len() != before, gone)
        })?;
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
    let searched: std::collections::BTreeMap<String, u64> = read_strict(state, SEARCHED)?;
    prune_where(
        state,
        dry_run,
        |p| Some(!searched.contains_key(&searched_key(p))),
        |_| false,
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
        |p| matches!(p.try_exists(), Ok(true)),
    )
}

/// How long a keyword-index folder at a `.part` name must have been left alone before the sweep takes it: a build that still
/// runs keeps its `.part` file and its lock, this covers the moments around one.
const ORPHAN_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Remove the keyword-index folders interrupted builds left at a `.part` name (`<db>.part.tantivy` with no `<db>.part`,
/// #285, #286) in the corpora folder, the docs cache and each of its sites. `{"count", "bytes_freed"}`; on a dry run
/// `bytes_to_free`. Best effort: a folder that cannot go stays for the next sweep.
pub fn sweep_orphan_indexes(state: &Path, dry_run: bool) -> Value {
    sweep_orphans_older_than(state, ORPHAN_AGE, dry_run)
}

fn sweep_orphans_older_than(state: &Path, min_age: std::time::Duration, dry_run: bool) -> Value {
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

fn is_transient_corpus_path(path: &Path) -> bool {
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
    std::fs::read(state.join(LIST))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<PathBuf>>(&b).ok())
        .unwrap_or_default()
}

fn should_skip_auto_corpus(db: &Path, state: &Path) -> bool {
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

/// Replace `corpora.json` through a temp file named per process and per call, removed again if the replace fails.
/// Callers hold the lock ([`update_list`]).
fn write(state: &Path, list: &[PathBuf]) -> Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = state.join(format!(".{LIST}.{}.{n}.tmp", std::process::id()));
    crate::state::ensure_private_dir(state)?;
    let done = std::fs::write(&tmp, serde_json::to_vec_pretty(list)?)
        .and_then(|()| std::fs::rename(&tmp, state.join(LIST)));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(done?)
}

const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

fn open_folder_corpus(state: &Path, db: &Path) -> Option<rusqlite::Connection> {
    if doc_site(state, db).is_some() || crate::app::personal_dir(db).is_some() {
        return None;
    }
    footnote_search::store::open_probe(db, PROBE_TIMEOUT).ok()
}

#[cfg(feature = "library")]
fn corpus_partial_scans(state: &Path, db: &Path, c: &rusqlite::Connection) -> Option<Vec<Value>> {
    let scans = footnote_library::partial_scans(c).ok()?;
    if !scans.is_empty() && folder_indexing(state, db) {
        return Some(Vec::new());
    }
    Some(scans)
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
        for (row, db) in rows.iter_mut().zip(list) {
            if row["exists"] == true {
                let partial =
                    open_folder_corpus(state, db).and_then(|c| corpus_partial_scans(state, db, &c));
                row["partial_scans"] = json!(partial);
            }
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

fn has_columns(c: &rusqlite::Connection, table: &str, required: &[&str]) -> Result<bool> {
    let mut stmt = c.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(required.iter().all(|req| cols.iter().any(|col| col == req)))
}

fn validate_corpus_file(state: &Path, db: &Path) -> Result<()> {
    ensure!(db.is_file(), "{} does not exist", db.display());
    #[cfg(feature = "memory")]
    ensure!(
        db != std::path::absolute(crate::status::memory_db(state)?)?,
        "that is the agent memory database, not a corpus"
    );
    #[cfg(not(feature = "memory"))]
    let _ = state;

    let mut header = [0u8; 16];
    let n = std::fs::File::open(db).and_then(|mut f| std::io::Read::read(&mut f, &mut header))?;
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
    let ok = has_columns(&raw, "sources", &["path", "status"])?
        && has_columns(&raw, "chunks", &["source_id", "text"])?;
    ensure!(
        ok,
        "{} is not a Footnote corpus database (only Footnote-indexed .db files are supported; use `footnote corpora index <folder>` to index local documents, or `footnote docs install` for `.fnbundle` bundles)",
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
fn clean_folder_path(folder: &Path) -> Result<PathBuf> {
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
fn folder_slug(folder: &Path) -> String {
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
fn clean_existing_path(p: &Path) -> Result<PathBuf> {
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
fn is_within_dir(path: &Path, root: &Path) -> bool {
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
        ensure!(
            total_docs > 0,
            "no supported documents found in {}",
            canonical.display()
        );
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
    Ok(json!({
        "db": db,
        "corpora_dir": dir,
        "policy_locked": resolved.locked,
        "name": slug,
        "folder": canonical,
        "indexed": report["indexed"],
        "unchanged": report["unchanged"],
        "chunks": report["chunks"],
        "previous_scan_partial": report["previous_scan_partial"],
        "lexical_index": lexical_state,
        "embedding": embedding,
    }))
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

struct CorpusState {
    index: Option<&'static str>,
    #[cfg(feature = "library")]
    partial_scans: Option<Vec<Value>>,
}

/// The keyword index and unfinished scan state of a registered folder corpus (#425, #586), read without building it. Doc
/// sites are left out (`docs list` reports theirs, and probing every cached site here would slow this list down), and so
/// are encrypted personal stores.
fn corpus_state(state: &Path, db: &Path) -> CorpusState {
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
    let partial_scans = corpus_partial_scans(state, db, &c);
    CorpusState {
        index,
        #[cfg(feature = "library")]
        partial_scans,
    }
}

/// `(site, version)` when `db` is a cached doc site, `<state>/docs/<site>/<version>.db`.
fn doc_site(state: &Path, db: &Path) -> Option<(String, String)> {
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
fn slug_owns(stem: &str, label: &str) -> bool {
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
fn folder_indexing(state: &Path, db: &Path) -> bool {
    let stem = db
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    footnote_core::jobs::list(state)
        .ok()
        .and_then(|v| v["jobs"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter(|j| j["kind"] == "library.index" && j["state"] == "running")
        .filter_map(|j| j["label"].as_str().map(str::to_lowercase))
        .any(|label| slug_owns(&stem, &label))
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
    for (row, db) in rows.iter_mut().zip(&list) {
        if row["exists"] == true {
            let cs = corpus_state(&state, db);
            row["index"] = json!(cs.index);
            #[cfg(feature = "library")]
            {
                row["partial_scans"] = json!(cs.partial_scans);
            }
        }
    }
    Ok(json!({
        "corpora": rows,
        "corpora_dir": dir.dir,
        "corpora_dir_locked": dir.locked,
        "corpora_dir_reason": dir.policy_reason,
    }))
}

fn on(state: &Path, product: &str) -> bool {
    footnote_core::config::product_settings_arc(state, product)
        .map_or(true, |v| v["enabled"].as_bool().unwrap_or(true))
}

fn text(v: &Value, max: usize) -> String {
    v.as_str().unwrap_or_default().chars().take(max).collect()
}

fn try_daemon_find(query: &str, limit: usize) -> Option<Value> {
    if std::env::var_os("FOOTNOTE_NO_LIVE_FETCH").is_some() {
        return None;
    }
    let state = crate::state::state_dir().ok()?;
    #[cfg(feature = "memory")]
    let db = crate::status::memory_db(&state).ok()?;
    #[cfg(not(feature = "memory"))]
    let db = state.join("memory.db");
    crate::daemon::call(
        &db,
        "footnote_find",
        &json!({"query": query, "limit": limit}),
    )
    .ok()
}

pub fn find(query: &str, limit: usize) -> Result<Value> {
    let trimmed = query.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.chars().count() <= 500,
        "the query must hold 1 to 500 characters"
    );
    if let Some(v) = try_daemon_find(trimmed, limit) {
        return Ok(v);
    }
    find_local(trimmed, limit)
}

/// Opt-in per-stage timing for `footnote find`, gated by `FOOTNOTE_FIND_TIMING=1` (#384).
/// Zero overhead when unset: `Instant::now()` is never called unless enabled.
struct FindTiming {
    enabled: bool,
    presence_scan_us: std::sync::atomic::AtomicU64,
    model_resolve_us: std::sync::atomic::AtomicU64,
    memory_search_us: std::sync::atomic::AtomicU64,
    library_open_and_models_us: std::sync::atomic::AtomicU64,
    library_search_us: std::sync::atomic::AtomicU64,
    code_search_us: std::sync::atomic::AtomicU64,
    record_searched_us: std::sync::atomic::AtomicU64,
    merge_and_render_us: std::sync::atomic::AtomicU64,
}

impl FindTiming {
    fn from_env() -> Self {
        let enabled = std::env::var_os("FOOTNOTE_FIND_TIMING").is_some_and(|v| v == "1");
        Self {
            enabled,
            presence_scan_us: std::sync::atomic::AtomicU64::new(0),
            model_resolve_us: std::sync::atomic::AtomicU64::new(0),
            memory_search_us: std::sync::atomic::AtomicU64::new(0),
            library_open_and_models_us: std::sync::atomic::AtomicU64::new(0),
            library_search_us: std::sync::atomic::AtomicU64::new(0),
            code_search_us: std::sync::atomic::AtomicU64::new(0),
            record_searched_us: std::sync::atomic::AtomicU64::new(0),
            merge_and_render_us: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn start(&self) -> Option<std::time::Instant> {
        self.enabled.then(std::time::Instant::now)
    }

    fn add(slot: &std::sync::atomic::AtomicU64, started: Option<std::time::Instant>) {
        if let Some(t) = started {
            slot.fetch_add(
                t.elapsed().as_micros() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    fn emit(&self, total: Option<std::time::Instant>) {
        let Some(total) = total else {
            return;
        };
        let ms = |slot: &std::sync::atomic::AtomicU64| {
            (slot.load(std::sync::atomic::Ordering::Relaxed) as f64) / 1000.0
        };
        let payload = json!({
            "event": "find_timing",
            "total_ms": (total.elapsed().as_micros() as f64) / 1000.0,
            "stages": {
                "presence_scan": ms(&self.presence_scan_us),
                "model_resolve": ms(&self.model_resolve_us),
                "memory_search": ms(&self.memory_search_us),
                "library_open_and_models": ms(&self.library_open_and_models_us),
                "library_search": ms(&self.library_search_us),
                "code_search": ms(&self.code_search_us),
                "record_searched": ms(&self.record_searched_us),
                "merge_and_render": ms(&self.merge_and_render_us),
            }
        });
        eprintln!("{payload}");
    }
}

pub(crate) fn find_local(query: &str, limit: usize) -> Result<Value> {
    let query = query.trim();
    ensure!(
        !query.is_empty() && query.chars().count() <= 500,
        "the query must hold 1 to 500 characters"
    );
    let timing = FindTiming::from_env();
    let total_start = timing.start();
    let state = crate::state::state_dir()?;
    #[cfg(any(feature = "memory", feature = "library"))]
    let models = {
        let t_mod = timing.start();
        let m = resolve_search_models(&state);
        FindTiming::add(&timing.model_resolve_us, t_mod);
        m
    };
    let (mem, lib, cd) = std::thread::scope(|s| {
        let state_ref = &state;
        let timing_ref = &timing;
        #[cfg(any(feature = "memory", feature = "library"))]
        let models_ref = &models;
        #[cfg(feature = "memory")]
        let h_mem = s.spawn(move || memory(state_ref, query, limit, models_ref, timing_ref));
        #[cfg(not(feature = "memory"))]
        let h_mem = s.spawn(move || memory(state_ref, query, limit, timing_ref));
        #[cfg(feature = "library")]
        let h_lib = s.spawn(move || library(state_ref, query, limit, models_ref, timing_ref));
        #[cfg(not(feature = "library"))]
        let h_lib = s.spawn(move || library(state_ref, query, limit, timing_ref));
        let cd = code(state_ref, query, limit, timing_ref);
        let mem = h_mem
            .join()
            .unwrap_or_else(|_| answer("memory", || anyhow::bail!("memory search panicked")));
        let lib = h_lib
            .join()
            .unwrap_or_else(|_| answer("library", || anyhow::bail!("library search panicked")));
        (mem, lib, cd)
    });
    let out = json!({"query": query, "products": [mem, lib, cd]});
    timing.emit(total_start);
    Ok(out)
}

/// Library-only variant of [`find_local`] for `joined_recall_response`, which replaces Memory and
/// Code with its own joined products and only needs to know whether those two are `off`/`not_built`.
pub(crate) fn find_local_library(query: &str, limit: usize) -> Result<Value> {
    let query = query.trim();
    ensure!(
        !query.is_empty() && query.chars().count() <= 500,
        "the query must hold 1 to 500 characters"
    );
    let timing = FindTiming::from_env();
    let total_start = timing.start();
    let state = crate::state::state_dir()?;
    #[cfg(feature = "library")]
    let models = {
        let t_mod = timing.start();
        let m = resolve_search_models(&state);
        FindTiming::add(&timing.model_resolve_us, t_mod);
        m
    };
    #[cfg(feature = "memory")]
    let mem = off(&state, "memory")
        .unwrap_or_else(|| json!({"product": "memory", "state": "ok", "results": []}));
    #[cfg(not(feature = "memory"))]
    let mem = not_built("memory");
    #[cfg(feature = "library")]
    let lib = library(&state, query, limit, &models, &timing);
    #[cfg(not(feature = "library"))]
    let lib = library(&state, query, limit, &timing);
    #[cfg(feature = "code")]
    let cd = off(&state, "code")
        .unwrap_or_else(|| json!({"product": "code", "state": "ok", "results": []}));
    #[cfg(not(feature = "code"))]
    let cd = not_built("code");
    let out = json!({"query": query, "products": [mem, lib, cd]});
    timing.emit(total_start);
    Ok(out)
}

/// What Memory and Library hold about a code symbol, added to `footnote code` answers (CODE-GRAPH-DESIGN.md section 12): past
/// fixes and decisions that name it, and documentation passages about it. Keyword search only: a symbol name is an exact word,
/// and a lookup must stay fast (no model load). A corpus whose derived lexical index is missing, behind or being built is
/// searched with FTS5: a code answer never builds an index nor waits for another process's build (#421).
#[cfg(feature = "code")]
pub fn related(name: &str, files: &[String], limit: usize) -> Value {
    footnote_search::lexical::ready_only(|| related_now(name, files, limit, true))
}

/// Only the `memory` half of [`related`]: no Library corpus is opened or searched.
#[cfg(feature = "code")]
pub fn related_memories(name: &str, files: &[String], limit: usize) -> Value {
    let mut v = footnote_search::lexical::ready_only(|| related_now(name, files, limit, false));
    v.get_mut("memory").map_or(Value::Null, Value::take)
}

#[cfg(feature = "code")]
fn related_now(name: &str, files: &[String], limit: usize, with_library: bool) -> Value {
    if limit == 0 {
        return json!({"memory": [], "library": []});
    }
    let Ok(state) = crate::state::state_dir() else {
        return json!(null);
    };
    let _ = (name, files, limit, with_library, &state); // used only when Memory or Library is in the build
    #[cfg(any(feature = "memory", feature = "library"))]
    let words_in = |c: &rusqlite::Connection| -> Result<Vec<Value>> {
        // The word search splits `search_db` into "search" and "db"; keep only passages that name the symbol itself.
        let hits = crate::app::search(
            c,
            name,
            limit.saturating_mul(10).clamp(1, 20),
            &crate::records::Filters::default(),
        )?;
        Ok(hits["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|h| {
                names(
                    h["text"].as_str().or(h["snippet"].as_str()).unwrap_or(""),
                    name,
                )
            })
            .take(limit)
            .cloned()
            .collect())
    };
    #[cfg(feature = "library")]
    let words = |db: &Path| -> Result<Vec<Value>> { words_in(&crate::app::open(db, false)?) };
    #[cfg(feature = "memory")]
    let memory = if on(&state, "memory") {
        let db = crate::status::memory_db(&state)
            .ok()
            .filter(|db| db.exists());
        // Memories anchored to the symbol or its files first (exact), then passages that name it as code.
        let mut anchors: Vec<String> = std::iter::once(name)
            .chain(files.iter().map(String::as_str))
            .filter_map(footnote_memory::anchor)
            .collect();
        anchors.dedup();
        // One connection for both searches, and no word search once the anchored memories fill `limit`.
        let c = db
            .as_deref()
            .and_then(|db| crate::app::open(db, false).ok());
        let mut hits: Vec<Value> = c
            .as_ref()
            .and_then(|c| footnote_memory::anchored(c, &anchors, limit).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|h| json!({"id": h["id"], "text": text(&h["text"], 300), "match": "anchor"}))
            .collect();
        if hits.len() < limit {
            for h in c
                .as_ref()
                .and_then(|c| words_in(c).ok())
                .unwrap_or_default()
            {
                if hits.len() < limit && !hits.iter().any(|x| x["id"] == h["id"]) {
                    hits.push(
                        json!({"id": h["id"], "text": text(&h["text"], 300), "match": "text"}),
                    );
                }
            }
        }
        hits
    } else {
        Vec::new()
    };
    #[cfg(not(feature = "memory"))]
    let memory: Vec<Value> = Vec::new();
    #[cfg(feature = "library")]
    let library: Vec<Value> = if with_library && on(&state, "library") {
        corpora(&state)
            .iter()
            .filter(|db| db.exists())
            .filter_map(|db| words(db).ok())
            .flatten()
            .take(limit)
            .map(|h| json!({"path": h["path"], "line": h["line"], "heading": h["heading"],
                            "text": text(if h["text"].is_string() { &h["text"] } else { &h["snippet"] }, 300)}))
            .collect()
    } else {
        Vec::new()
    };
    #[cfg(not(feature = "library"))]
    let library: Vec<Value> = Vec::new();
    json!({"memory": memory, "library": library})
}

/// Adds `memories: {count, recent}` to each block of an architecture map: memories anchored to files under that block
/// (the map's memory pills), limited to global memories plus those of the project at `root` (#473). Without Memory in the
/// build, switched off, unreadable or without a project, blocks are left as they are.
#[cfg(feature = "code")]
pub fn add_block_memories(map: &mut Value, root: &Path) {
    #[cfg(feature = "memory")]
    {
        let Ok(state) = crate::state::state_dir() else {
            return;
        };
        if !on(&state, "memory") {
            return;
        }
        let project =
            footnote_memory::normalize_scope(&crate::hook::project_of(&root.to_string_lossy()));
        if project.is_empty() || project == "personal" {
            return;
        }
        let Some(c) = crate::status::memory_db(&state)
            .ok()
            .filter(|db| db.exists())
            .and_then(|db| crate::app::open(&db, false).ok())
        else {
            return;
        };
        for b in map["blocks"].as_array_mut().into_iter().flatten() {
            let name = b["name"].as_str().unwrap_or("").to_string();
            if let Ok((count, recent)) =
                footnote_memory::anchored_under(&c, &name, Some(&project), 3)
            {
                let recent: Vec<Value> = recent
                    .into_iter()
                    .map(|m| json!({"id": m["id"], "kind": m["kind"], "observed_at": m["observed_at"], "text": text(&m["text"], 300)}))
                    .collect();
                b["memories"] = json!({"count": count, "recent": recent});
            }
        }
    }
    #[cfg(not(feature = "memory"))]
    let _ = (map, root);
}

/// Whether `text` names the symbol: written as code (`` `name` `` or `name(`), or as a whole word when the name cannot be an
/// ordinary word (an underscore, an inner capital or a digit), so `usage` does not match prose about usage.
#[cfg(all(feature = "code", any(feature = "memory", feature = "library")))]
fn names(text: &str, name: &str) -> bool {
    if text.contains(&format!("`{name}`")) || text.contains(&format!("{name}(")) {
        return true;
    }
    let identifier = name.contains('_')
        || name.chars().skip(1).any(char::is_uppercase)
        || name.chars().any(|c| c.is_ascii_digit());
    let word = |c: char| c.is_alphanumeric() || c == '_';
    identifier
        && text.match_indices(name).any(|(i, _)| {
            !text[..i].chars().next_back().is_some_and(word)
                && !text[i + name.len()..].chars().next().is_some_and(word)
        })
}

/// One product's answer: its results, or why there are none (off, not in this build, nothing to search, an error).
fn answer(product: &str, run: impl FnOnce() -> Result<Value>) -> Value {
    match run() {
        Ok(v) => {
            let mut v = v;
            v["product"] = json!(product);
            v
        }
        Err(e) => {
            json!({"product": product, "state": "error", "error": format!("{e:#}"), "results": []})
        }
    }
}

#[cfg_attr(
    all(feature = "memory", feature = "library", feature = "code"),
    allow(dead_code)
)]
fn not_built(product: &str) -> Value {
    json!({"product": product, "state": "not_built", "results": []})
}

/// Pre-resolved configured and installed models for a single `find` request (#217, #384).
/// Resolving both sets once avoids scanning `<state>/models`, reading `manifest.json`, and
/// hashing model files on every corpus when a corpus has no vectors from the configured models.
#[cfg(any(feature = "memory", feature = "library"))]
struct SearchModels {
    configured: Vec<crate::semantic::ResolvedModel>,
    installed_dirs: Vec<PathBuf>,
    installed: std::sync::OnceLock<Vec<crate::semantic::ResolvedModel>>,
}

#[cfg(any(feature = "memory", feature = "library"))]
impl SearchModels {
    fn installed(&self) -> &[crate::semantic::ResolvedModel] {
        self.installed.get_or_init(|| {
            self.installed_dirs
                .iter()
                .filter_map(|p| {
                    // Reuse already-resolved configured model when paths match to avoid re-reading manifest.json.
                    if let Some(existing) = self.configured.iter().find(|(cp, _, _)| cp == p) {
                        Some(existing.clone())
                    } else {
                        crate::semantic::resolve(p).ok()
                    }
                })
                .collect()
        })
    }
}

/// Fast-path check: does this database have at least one stored embedding vector?
/// Unembedded corpora return `false` in one indexed lookup, skipping all model matching.
#[cfg(any(feature = "memory", feature = "library"))]
fn has_any_embeddings(c: &rusqlite::Connection) -> bool {
    c.query_row("SELECT EXISTS(SELECT 1 FROM embeddings LIMIT 1)", [], |r| {
        r.get::<_, bool>(0)
    })
    .unwrap_or(false)
}

/// Models a corpus is searched with: the ones Memory is configured with that the corpus holds vectors from, as the memory
/// database does, and only when it has none of those (and is not the memory DB), every installed model it has vectors from.
/// Loading each historical model of each corpus put several 200 MB encoders in the resident process at once (#670).
#[cfg(any(feature = "memory", feature = "library"))]
fn models_for(
    c: &rusqlite::Connection,
    models: &SearchModels,
    is_memory: bool,
) -> Vec<crate::semantic::ResolvedModel> {
    if !has_any_embeddings(c) {
        return Vec::new();
    }
    let preferred = crate::semantic::embedded_among(c, &models.configured);
    if !preferred.is_empty() || is_memory {
        return preferred;
    }
    crate::semantic::embedded_among(c, models.installed())
}

/// Resolve Memory's configured models and list installed model directories once per `find` request (#217, #384),
/// deferring manifest hashing of non-configured installed models until a corpus actually falls back to them.
#[cfg(any(feature = "memory", feature = "library"))]
fn resolve_search_models(state: &Path) -> SearchModels {
    let configured: Vec<crate::semantic::ResolvedModel> = crate::models::in_use(state)
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.join("manifest.json").is_file())
        .filter_map(|p| crate::semantic::resolve(&p).ok())
        .collect();
    let mut installed_dirs: Vec<PathBuf> = std::fs::read_dir(crate::models::models_dir(state))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.join("manifest.json").is_file())
        .collect();
    installed_dirs.sort();
    SearchModels {
        configured,
        installed_dirs,
        installed: std::sync::OnceLock::new(),
    }
}

/// Search one Footnote database by words and, when the database has vectors from installed models, by meaning too (what
/// `footnote search` does by default).
#[cfg(any(feature = "memory", feature = "library"))]
fn search_db(
    db: &Path,
    query: &str,
    limit: usize,
    models: &SearchModels,
    is_memory: bool,
    timing: Option<&FindTiming>,
) -> Result<Vec<Value>> {
    let t_open = timing.and_then(FindTiming::start);
    let c = crate::app::open(db, false)?;
    let filters = crate::records::Filters::default();
    let active = models_for(&c, models, is_memory);
    if let Some(t) = timing {
        FindTiming::add(&t.library_open_and_models_us, t_open);
    }
    let t_search = timing.and_then(FindTiming::start);
    let hits = if active.is_empty() {
        crate::app::search(&c, query, limit, &filters)?
    } else {
        crate::semantic::search_resolved(&c, query, limit, &filters, &active)?
    };
    if let Some(t) = timing {
        FindTiming::add(&t.library_search_us, t_search);
    }
    Ok(hits["results"].as_array().cloned().unwrap_or_default())
}

fn off(state: &Path, product: &str) -> Option<Value> {
    (!on(state, product)).then(|| json!({"product": product, "state": "off", "results": []}))
}

#[cfg(feature = "memory")]
fn memory(
    state: &Path,
    query: &str,
    limit: usize,
    models: &SearchModels,
    timing: &FindTiming,
) -> Value {
    if let Some(v) = off(state, "memory") {
        return v;
    }
    answer("memory", || {
        let t_mem = timing.start();
        let db = crate::status::memory_db(state)?;
        if !db.exists() {
            FindTiming::add(&timing.memory_search_us, t_mem);
            return Ok(json!({"state": "empty", "results": []}));
        }
        // The whole memory database, every project's scope, as the MCP recall tool searches it: someone searching from the
        // launcher wants all their memories, not only the global ones the hook adds to a project's prompt.
        let results: Vec<Value> = search_db(&db, query, limit, models, true, None)?.into_iter().map(|h| json!({
            "id": h["id"], "title": text(&h["text"], 300), "detail": text(&h["heading"], 120),
        })).collect();
        FindTiming::add(&timing.memory_search_us, t_mem);
        Ok(
            json!({"state": if results.is_empty() { "nothing_found" } else { "ok" }, "results": results}),
        )
    })
}

#[cfg(not(feature = "memory"))]
fn memory(_: &Path, _: &str, _: usize, _: &FindTiming) -> Value {
    not_built("memory")
}

/// With more corpora than this a live fetch needs the query to name the corpus and the library to have come up short.
#[cfg(feature = "library")]
const RESCUE_ALL: usize = 2;
/// Most corpora a live fetch visits for one query.
#[cfg(feature = "library")]
const MAX_RESCUED: usize = 2;

/// Whether a weak answer may go and fetch pages live: always for a library of one or two corpora (as before), and for more only
/// when the whole library found fewer hits than were asked for.
#[cfg(feature = "library")]
fn may_rescue(corpora: usize, hits: usize, limit: usize) -> bool {
    corpora <= RESCUE_ALL || hits < limit
}

/// One corpus's hit on its way to the library's single ranking.
#[cfg(feature = "library")]
struct Ranked {
    /// The hit's fusion score when its corpus was searched by meaning.
    score: Option<f64>,
    /// Its place in its corpus's own ranking.
    pos: usize,
    corpus: usize,
    hit: Value,
}

/// The `limit` best hits of every corpus together, best first. Hybrid hits compare by fusion score; when any hit of the lot
/// has none (a corpus searched by words only) every hit is placed by reciprocal rank in its own corpus instead, since the two
/// scales differ. A tie goes to the earlier corpus and rank.
#[cfg(feature = "library")]
fn best_ranked(mut hits: Vec<Ranked>, limit: usize) -> Vec<Ranked> {
    let by_score = hits.iter().all(|h| h.score.is_some());
    let key = |h: &Ranked| {
        if by_score {
            h.score.unwrap_or(f64::MIN)
        } else {
            1.0 / (60.0 + h.pos as f64 + 1.0)
        }
    };
    hits.sort_by(|a, b| {
        key(b)
            .total_cmp(&key(a))
            .then(a.corpus.cmp(&b.corpus))
            .then(a.pos.cmp(&b.pos))
    });
    hits.truncate(limit);
    hits
}

#[cfg(all(test, feature = "library"))]
fn best(hits: Vec<Ranked>, limit: usize) -> Vec<Value> {
    best_ranked(hits, limit)
        .into_iter()
        .map(|h| h.hit)
        .collect()
}

#[cfg(feature = "library")]
fn library(
    state: &Path,
    query: &str,
    limit: usize,
    models: &SearchModels,
    timing: &FindTiming,
) -> Value {
    if let Some(v) = off(state, "library") {
        return v;
    }
    answer("library", || {
        // A corpus deleted since it was indexed is skipped and counted, not reported as an error.
        // Gone or out of reach now (drive or share away): skipped and counted as `missing`, with the same reading as the
        // listing and `prune --missing`.
        let t_pres = timing.start();
        let mut probe = Presence::default();
        let (list, missing): (Vec<PathBuf>, Vec<PathBuf>) = corpora(state)
            .into_iter()
            .partition(|p| probe.of(p) == Some(true));
        FindTiming::add(&timing.presence_scan_us, t_pres);
        if list.is_empty() {
            return Ok(json!({"state": "empty", "results": [], "missing": missing.len()}));
        }
        let mut found: Vec<(&PathBuf, Result<Vec<Value>>)> = if list.len() <= 1 {
            list.iter()
                .map(|db| (db, search_db(db, query, limit, models, false, Some(timing))))
                .collect()
        } else {
            let workers = std::thread::available_parallelism()
                .map_or(4, |n| n.get().clamp(2, 16))
                .min(list.len());
            let next = std::sync::atomic::AtomicUsize::new(0);
            let slots: Vec<std::sync::Mutex<Option<Result<Vec<Value>>>>> = (0..list.len())
                .map(|_| std::sync::Mutex::new(None))
                .collect();
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| {
                        loop {
                            let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if idx >= list.len() {
                                break;
                            }
                            let res =
                                search_db(&list[idx], query, limit, models, false, Some(timing));
                            if let Ok(mut slot) = slots[idx].lock() {
                                *slot = Some(res);
                            }
                        }
                    });
                }
            });
            list.iter()
                .zip(slots)
                .map(|(db, slot)| {
                    let res = slot
                        .into_inner()
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| Err(anyhow::anyhow!("corpus search panicked")));
                    (db, res)
                })
                .collect()
        };
        // Fetch on miss: no corpus has a strong passage, so the missing pages of the cached docs sites are fetched live and the
        // query is searched once more (see miss.rs). With many corpora a live fetch walks the sites one after the other, so it
        // is kept for a library that came up short and goes to the (at most two) corpora the query names (#670).
        let mut live = Vec::new();
        let hits: usize = found
            .iter()
            .filter_map(|(_, r)| r.as_ref().ok())
            .map(Vec::len)
            .sum();
        // FOOTNOTE_NO_LIVE_FETCH=1 or `library.crawler_enabled = false` keeps search strictly offline.
        if std::env::var_os("FOOTNOTE_NO_LIVE_FETCH").is_none()
            && crate::docs::crawler_enabled(state)
            && may_rescue(list.len(), hits, limit)
            && found
                .iter()
                .all(|(_, r)| r.as_ref().is_ok_and(|h| crate::miss::weak(query, h)))
        {
            let mut tried = 0;
            for (db, r) in &mut found {
                let room = crate::miss::CAP - live.len();
                if room == 0 || tried == MAX_RESCUED {
                    break;
                }
                if list.len() > RESCUE_ALL && !crate::miss::names(db, query) {
                    continue;
                }
                tried += 1;
                let urls = crate::miss::rescue(db, query, room);
                if !urls.is_empty() {
                    *r = search_db(db, query, limit, models, false, Some(timing));
                    live.extend(urls);
                }
            }
        }
        let t_merge = timing.start();
        let (mut ranked, mut problems, mut hit_dbs) = (Vec::new(), Vec::new(), Vec::new());
        for (corpus, (db, found)) in found.into_iter().enumerate() {
            match found {
                Ok(hits) => {
                    if !hits.is_empty() {
                        hit_dbs.push(db);
                    }
                    ranked.extend(hits.into_iter().enumerate().map(|(pos, hit)| Ranked {
                        score: hit["fusion_score"].as_f64(),
                        pos,
                        corpus,
                        hit,
                    }));
                }
                Err(e) => problems.push(json!({"source": db, "error": format!("{e:#}")})),
            }
        }
        let t_rec = timing.start();
        record_searched(state, &hit_dbs);
        FindTiming::add(&timing.record_searched_us, t_rec);
        let results: Vec<Value> = best_ranked(ranked, limit)
            .into_iter()
            .map(|r| {
                let db = list[r.corpus].as_path();
                let h = r.hit;
                json!({
                    "id": h["id"],
                    "title": text(if h["heading"].is_string() { &h["heading"] } else { &h["path"] }, 200),
                    "detail": format!("{}:{}", text(&h["path"], 400), h["line"].as_i64().unwrap_or(0)),
                    "snippet": text(if h["text"].is_string() { &h["text"] } else { &h["snippet"] }, 300),
                    "source": db,
                })
            })
            .collect();
        let state = if !results.is_empty() {
            "ok"
        } else if problems.len() == list.len() {
            "error"
        } else {
            "nothing_found"
        };
        let mut v = json!({"state": state, "results": results, "corpora": list.len(), "missing": missing.len(), "problems": problems});
        if !live.is_empty() {
            v["live_fetch"] = json!({
                "note": format!("Live fetch: the cached docs had no strong match for this query, so Footnote fetched {} page(s) from the docs site and searched again.", live.len()),
                "pages": live,
            });
        }
        FindTiming::add(&timing.merge_and_render_us, t_merge);
        Ok(v)
    })
}

#[cfg(not(feature = "library"))]
fn library(_: &Path, _: &str, _: usize, _: &FindTiming) -> Value {
    not_built("library")
}

#[cfg(feature = "code")]
fn code(state: &Path, query: &str, limit: usize, timing: &FindTiming) -> Value {
    if let Some(v) = off(state, "code") {
        return v;
    }
    answer("code", || {
        let t_code = timing.start();
        // Code looks symbols up by exact or qualified name (`Foo::bar`, `Session.mount`), so a prose phrase cannot match one (#345).
        let segments: Vec<&str> = query.split("::").flat_map(|s| s.split('.')).collect();
        let valid_ident =
            |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
        if segments.is_empty() || !segments.iter().all(|s| valid_ident(s)) {
            FindTiming::add(&timing.code_search_us, t_code);
            return Ok(json!({"state": "not_a_symbol", "results": []}));
        }
        let symbol = *segments.last().unwrap_or(&query);
        let qualifier = (segments.len() > 1).then(|| segments[..segments.len() - 1].join("::"));
        let graphs: Vec<PathBuf> = std::fs::read_dir(state.join("code"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "db"))
            .collect();
        if graphs.is_empty() {
            FindTiming::add(&timing.code_search_us, t_code);
            return Ok(json!({"state": "empty", "results": []}));
        }
        let mut results = Vec::new();
        for g in &graphs {
            // A graph that cannot be read is skipped: one stale project must not hide the others.
            let Ok(v) = footnote_code::lookup_summary(g, symbol, limit) else {
                continue;
            };
            for s in v["symbols"].as_array().into_iter().flatten() {
                if let Some(ref q) = qualifier {
                    let ql = q.to_ascii_lowercase();
                    let hay = format!(
                        "{} {} {}",
                        text(&s["path"], 400),
                        text(&s["signature"], 300),
                        text(&s["name"], 200)
                    )
                    .to_ascii_lowercase();
                    if !hay.contains(&ql) && !ql.split("::").any(|part| hay.contains(part)) {
                        continue;
                    }
                }
                results.push(json!({
                    "title": format!("{} {}", text(&s["kind"], 20), text(&s["name"], 200)),
                    "detail": format!("{}:{}", text(&s["path"], 400), s["lines"][0].as_i64().unwrap_or(0)),
                    "snippet": text(&s["signature"], 300), "source": v["root"],
                    "references": s["references"],
                }));
            }
        }
        FindTiming::add(&timing.code_search_us, t_code);
        Ok(
            json!({"state": if results.is_empty() { "nothing_found" } else { "ok" }, "results": results}),
        )
    })
}

#[cfg(not(feature = "code"))]
fn code(_: &Path, _: &str, _: usize, _: &FindTiming) -> Value {
    not_built("code")
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "library")]
    #[test]
    fn update_roots_refuses_a_broken_map_and_leaves_it_alone() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join(".roots.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert!(super::update_roots(t.path(), |r| r.insert("a".into(), "a.db".into())).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
        std::fs::remove_file(&path).unwrap();
        assert!(super::update_roots(t.path(), |r| r.insert("a".into(), "a.db".into())).is_ok());
    }

    /// #601: transient DBs are skipped for persistent state, but registered when `state_dir` is also transient/isolated.
    #[test]
    fn transient_db_is_skipped_only_for_non_transient_state() {
        use std::path::PathBuf;

        let temp_db = std::env::temp_dir().join("footnote-test-601").join("k.db");
        let temp_state = std::env::temp_dir().join("footnote-state-601");
        let wt_db = PathBuf::from(r"C:\repo\.t3\worktrees\Footnote\wt1\target\tmp\k.db");
        let wt_state = PathBuf::from(r"C:\repo\.t3\worktrees\Footnote\wt1\target\tmp\state");
        let real_state = PathBuf::from(r"C:\Users\alice\AppData\Local\footnote");
        let real_db = PathBuf::from(r"C:\Users\alice\notes\k.db");

        assert!(super::should_skip_auto_corpus(&temp_db, &real_state));
        assert!(super::should_skip_auto_corpus(&temp_db, &temp_state));
        assert!(super::should_skip_auto_corpus(&temp_db, &wt_state));
        assert!(super::should_skip_auto_corpus(&wt_db, &real_state));

        assert!(!super::should_skip_auto_corpus(&wt_db, &wt_state));
        assert!(!super::should_skip_auto_corpus(&wt_db, &temp_state));
        assert!(!super::should_skip_auto_corpus(&real_db, &real_state));
    }

    /// #425: a folder's indexing job blocks its own corpus only, never one whose slug merely starts the same.
    #[test]
    fn a_folder_slug_owns_its_database_names_only() {
        assert!(super::slug_owns("foo", "foo"));
        assert!(super::slug_owns("foo-3fa9c1", "foo"));
        assert!(!super::slug_owns("foo-bar", "foo"));
        assert!(!super::slug_owns("foobar", "foo"));
        assert!(!super::slug_owns("foo-3fa9c1x", "foo"));
        assert!(!super::slug_owns("foo-3FA9C1", "foo"));
        assert!(!super::slug_owns("foo", ""));
    }
    #[cfg(all(feature = "code", any(feature = "memory", feature = "library")))]
    #[test]
    fn a_passage_names_a_symbol_only_as_code_or_a_clear_identifier() {
        use super::names;
        assert!(names("fixed in `usage` today", "usage"));
        assert!(names("calls usage(days) twice", "usage"));
        assert!(!names("token usage per day", "usage"));
        assert!(names("search_db opens the corpus", "search_db"));
        assert!(!names("search the db", "search_db"));
        assert!(!names("my_search_db_old", "search_db"));
        assert!(names("see Encoder.load and loadModel.", "loadModel"));
    }

    #[cfg(feature = "library")]
    fn ranked(corpus: usize, pos: usize, score: Option<f64>, id: u32) -> super::Ranked {
        super::Ranked {
            score,
            pos,
            corpus,
            hit: serde_json::json!({ "id": id }),
        }
    }
    #[cfg(feature = "library")]
    fn ids(hits: &[serde_json::Value]) -> Vec<u64> {
        hits.iter().map(|h| h["id"].as_u64().unwrap()).collect()
    }

    /// #670: 24 corpora each answering `limit` hits gave `24 x limit` hits in registration order, past the response cap.
    #[cfg(feature = "library")]
    #[test]
    fn hits_of_every_corpus_are_ranked_together_and_cut_to_the_limit() {
        // Three corpora, three hits each, best hits scattered; the best five by fusion score are 1..=5.
        let hits = vec![
            ranked(0, 0, Some(0.2), 10),
            ranked(0, 1, Some(0.1), 11),
            ranked(0, 2, Some(0.0), 12),
            ranked(1, 0, Some(0.9), 1),
            ranked(1, 1, Some(0.5), 3),
            ranked(1, 2, Some(0.3), 6),
            ranked(2, 0, Some(0.8), 2),
            ranked(2, 1, Some(0.4), 4),
            ranked(2, 2, Some(0.35), 5),
        ];
        assert_eq!(ids(&super::best(hits, 5)), [1, 2, 3, 4, 5]);
        // Equal scores keep the earlier corpus, then the earlier rank.
        let tie = vec![
            ranked(1, 0, Some(0.5), 3),
            ranked(0, 1, Some(0.5), 2),
            ranked(0, 0, Some(0.5), 1),
        ];
        assert_eq!(ids(&super::best(tie, 3)), [1, 2, 3]);
        assert!(super::best(vec![], 3).is_empty());
    }

    #[cfg(feature = "library")]
    #[test]
    fn a_corpus_searched_by_words_alone_is_placed_by_its_own_rank() {
        // Fusion scores and keyword hits (no score) are on different scales: every hit then counts by rank in its corpus.
        let hits = vec![
            ranked(0, 0, Some(5.0), 1),
            ranked(0, 1, Some(4.0), 3),
            ranked(1, 0, None, 2),
            ranked(1, 1, None, 4),
        ];
        assert_eq!(ids(&super::best(hits, 4)), [1, 2, 3, 4]);
    }

    /// #670: a weak answer fetched pages from every one of 24 corpora in turn.
    #[cfg(feature = "library")]
    #[test]
    fn a_library_of_many_corpora_fetches_live_only_when_it_came_up_short() {
        assert!(super::may_rescue(1, 5, 5), "one corpus: as before");
        assert!(super::may_rescue(2, 5, 5), "two corpora: as before");
        assert!(!super::may_rescue(24, 5, 5), "enough hits, however weak");
        assert!(!super::may_rescue(24, 20, 20));
        assert!(super::may_rescue(24, 4, 5), "fewer hits than asked for");
        assert!(super::may_rescue(24, 0, 5));
    }

    /// #286: the sweep covers the corpora folder and every docs site, frees only orphans, and reports the bytes.
    #[test]
    fn the_orphan_index_sweep_covers_corpora_and_docs() {
        let t = tempfile::tempdir().unwrap();
        let orphan = |dir: std::path::PathBuf, name: &str| {
            let d = dir.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("x"), [0u8; 10]).unwrap();
            d
        };
        let (corpora_dir, site) = (t.path().join("corpora"), t.path().join("docs").join("acme"));
        let a = orphan(corpora_dir.clone(), ".h.db.4242.part.tantivy");
        let b = orphan(site.clone(), "1.0.db.part.tantivy");
        let running = orphan(site.clone(), "2.0.db.part.tantivy");
        std::fs::write(site.join("2.0.db.part"), b"").unwrap();
        let zero = std::time::Duration::ZERO;
        let dry = super::sweep_orphans_older_than(t.path(), zero, true);
        assert_eq!(
            (dry["count"].as_u64(), dry["bytes_to_free"].as_u64()),
            (Some(2), Some(20))
        );
        assert!(a.exists() && b.exists(), "a dry run removes nothing");
        assert_eq!(
            super::sweep_orphan_indexes(t.path(), false)["count"],
            0,
            "too new for the real sweep"
        );
        let freed = super::sweep_orphans_older_than(t.path(), zero, false);
        assert_eq!(
            (freed["count"].as_u64(), freed["bytes_freed"].as_u64()),
            (Some(2), Some(20))
        );
        assert!(!a.exists() && !b.exists() && running.exists());
    }

    #[test]
    fn the_corpus_list_tolerates_a_missing_or_broken_file() {
        let t = tempfile::tempdir().unwrap();
        assert!(super::corpora(t.path()).is_empty());
        std::fs::write(t.path().join(super::LIST), "not json").unwrap();
        assert!(super::corpora(t.path()).is_empty());
    }

    #[cfg(feature = "library")]
    #[test]
    fn concurrent_roots_and_searched_updates_keep_every_entry() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let dir = dir.to_path_buf();
                std::thread::spawn(move || {
                    for j in 0..10 {
                        super::update_roots(&dir, |r| {
                            r.insert(format!("f{i}-{j}"), format!("{i}-{j}.db"));
                        })
                        .unwrap();
                        let db = dir.join(format!("{i}-{j}.db"));
                        super::record_searched(&dir, &[&db]);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let roots: std::collections::BTreeMap<String, String> =
            serde_json::from_slice(&std::fs::read(dir.join(".roots.json")).unwrap()).unwrap();
        assert_eq!(roots.len(), 80);
        assert_eq!(super::searched_map(dir).len(), 80);
    }

    #[cfg(feature = "library")]
    #[test]
    fn unused_and_prune_track_searched_corpora() {
        let t = tempfile::tempdir().unwrap();
        let used = t.path().join("used.db");
        let scratch = t.path().join("scratch.db");
        super::write(t.path(), &[used.clone(), scratch.clone()]).unwrap();
        super::record_searched(t.path(), &[&used]);

        let unused = super::corpora_unused(t.path()).unwrap();
        assert_eq!(unused["count"], 1);
        assert_eq!(
            unused["unused"][0]["path"],
            scratch.to_string_lossy().as_ref()
        );

        let dry = super::corpora_prune(t.path(), true).unwrap();
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["count"], 1);
        assert_eq!(super::corpora(t.path()).len(), 2);

        let pruned = super::corpora_prune(t.path(), false).unwrap();
        assert_eq!(pruned["count"], 1);
        assert_eq!(super::corpora(t.path()), vec![used]);
    }

    #[test]
    fn prune_missing_removes_only_nonexistent_entries_and_supports_dry_run() {
        let t = tempfile::tempdir().unwrap();
        let existing = t.path().join("present.db");
        std::fs::write(&existing, b"db").unwrap();
        let missing = t.path().join("gone.db");
        super::write(t.path(), &[existing.clone(), missing.clone()]).unwrap();

        let dry = super::corpora_prune_missing(t.path(), true).unwrap();
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["count"], 1);
        assert_eq!(dry["would_remove"][0], missing.to_string_lossy().as_ref());
        assert_eq!(super::corpora(t.path()).len(), 2);

        let pruned = super::corpora_prune_missing(t.path(), false).unwrap();
        assert_eq!(pruned["count"], 1);
        assert_eq!(super::corpora(t.path()), vec![existing.clone()]);
        assert!(existing.is_file(), "existing corpus file must stay on disk");
    }

    #[test]
    fn transient_corpus_paths_are_rejected_while_real_paths_pass() {
        use std::path::Path;
        let in_temp = std::env::temp_dir().join("scratch.db");
        assert!(super::is_transient_corpus_path(&in_temp));
        assert!(super::is_transient_corpus_path(Path::new(
            "D:/Projets/Footnote/bench/work/run-1/ens/k.db"
        )));
        assert!(super::is_transient_corpus_path(Path::new(
            "C:/Users/johan/.t3/worktrees/Footnote/feat-foo/BENCH/work/ens/k.db"
        )));
        assert!(super::is_transient_corpus_path(Path::new(
            "C:/Users/johan/.claude/worktrees/wt-1/scratch/k.db"
        )));
        assert!(super::is_transient_corpus_path(Path::new(
            "C:/Users/johan/.t3/worktrees/Footnote/feat-foo/target/tmp/k.db"
        )));
        assert!(!super::is_transient_corpus_path(Path::new(
            "D:/docs/atlas.db"
        )));
        assert!(!super::is_transient_corpus_path(Path::new(
            "C:/Users/johan/AppData/Local/footnote/docs/react/19.db"
        )));
    }

    /// A list that cannot be read is an error for every command that rewrites it, and it stays as it was: before,
    /// `prune` read it as empty and wrote `[]`, losing every registration.
    #[test]
    fn a_broken_list_is_never_replaced() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join(super::LIST), "not json").unwrap();
        assert!(super::corpora_prune_missing(t.path(), false).is_err());
        assert!(super::corpora_prune(t.path(), false).is_err());
        #[cfg(feature = "library")]
        {
            assert!(super::register(t.path(), &t.path().join("k.db")).is_err());
            assert!(super::unregister(t.path(), &[t.path().join("k.db")]).is_err());
        }
        assert_eq!(
            std::fs::read_to_string(t.path().join(super::LIST)).unwrap(),
            "not json"
        );
        // A broken search log would make every corpus look never searched: refused too.
        super::write(t.path(), &[t.path().join("a.db")]).unwrap();
        std::fs::write(t.path().join(super::SEARCHED), "not json").unwrap();
        assert!(super::corpora_prune(t.path(), false).is_err());
        assert_eq!(super::corpora(t.path()).len(), 1);
    }

    /// Nothing to remove, nothing written; the same file under another case is one entry on Windows.
    #[cfg(feature = "library")]
    #[test]
    fn writers_change_the_list_only_when_needed() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("k.db");
        super::unregister(t.path(), std::slice::from_ref(&db)).unwrap();
        assert!(!t.path().join(super::LIST).exists());
        super::register(t.path(), &db).unwrap();
        super::register(t.path(), &db).unwrap();
        assert_eq!(super::corpora(t.path()), vec![db.clone()]);
        #[cfg(windows)]
        {
            let upper = std::path::PathBuf::from(db.to_string_lossy().to_uppercase());
            super::register(t.path(), &upper).unwrap();
            assert_eq!(super::corpora(t.path()).len(), 1, "same file, other case");
        }
        assert!(
            std::fs::read_dir(t.path())
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().ends_with(".tmp")),
            "no temp file left behind"
        );
    }

    /// Present, gone, or unknown: a relative path, a drive or share that does not answer, a removable mount folder with no
    /// medium. Only "gone" is pruned.
    #[test]
    fn presence_tells_gone_from_unknown() {
        use std::path::Path;
        let t = tempfile::tempdir().unwrap();
        let here = t.path().join("here.db");
        std::fs::write(&here, b"db").unwrap();
        let mut probe = super::Presence::default();
        assert_eq!(probe.of(&here), Some(true));
        assert_eq!(probe.of(&t.path().join("run/gone.db")), Some(false));
        assert_eq!(probe.of(Path::new("relative/gone.db")), None);
        #[cfg(unix)]
        {
            let mount = |p: &str| super::mount_dir(Path::new(p));
            assert_eq!(mount("/mnt/e/books/k.db").unwrap(), Path::new("/mnt/e"));
            assert_eq!(
                mount("/media/me/USB/k.db").unwrap(),
                Path::new("/media/me/USB")
            );
            assert_eq!(
                mount("/run/media/me/USB/x/k.db").unwrap(),
                Path::new("/run/media/me/USB")
            );
            assert_eq!(
                mount("/Volumes/Disk/k.db").unwrap(),
                Path::new("/Volumes/Disk")
            );
            assert_eq!((mount("/mnt/e"), mount("/home/me/k.db")), (None, None));
            assert_eq!(
                probe.of(Path::new("/mnt/footnote-test-no-such-drive/books/k.db")),
                None
            );
        }
        #[cfg(windows)]
        {
            assert_eq!(
                super::volume_root(Path::new(r"E:\old\k.db")).unwrap(),
                Path::new(r"E:\")
            );
            assert_eq!(
                super::volume_root(Path::new(r"\\nas\share\corpora\k.db")).unwrap(),
                Path::new(r"\\nas\share\")
            );
            let free = (b'D'..=b'Z')
                .map(|l| format!("{}:\\", l as char))
                .find(|d| !Path::new(d).exists());
            if let Some(d) = free {
                assert_eq!(
                    probe.of(&Path::new(&d).join("old").join("k.db")),
                    None,
                    "{d}"
                );
            }
        }
        let listed = super::listing(&[here, t.path().join("gone.db"), "relative.db".into()]);
        let states: Vec<serde_json::Value> = listed.iter().map(|c| c["exists"].clone()).collect();
        assert_eq!(
            states,
            vec![
                serde_json::json!(true),
                serde_json::json!(false),
                serde_json::Value::Null
            ]
        );
    }

    /// A corpus whose folder cannot be read is not known to be gone: kept, and counted as unchecked.
    #[cfg(unix)]
    #[test]
    fn prune_missing_keeps_a_corpus_it_cannot_check() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let locked = t.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let db = locked.join("k.db");
        std::fs::write(&db, b"db").unwrap();
        super::write(t.path(), std::slice::from_ref(&db)).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Unchecked for a normal user (stat fails), on disk for root (permissions do not apply): kept either way.
        let blocked = std::fs::metadata(&db).is_err();
        let pruned = super::corpora_prune_missing(t.path(), false);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let pruned = pruned.unwrap();
        assert_eq!(pruned["count"], 0);
        assert_eq!(pruned["unchecked"], u64::from(blocked), "{pruned}");
        assert_eq!(super::corpora(t.path()), vec![db]);
    }

    /// Thousands of stale entries: the count is exact and the named paths are cut, so the answer stays small.
    #[test]
    fn a_long_prune_names_only_the_first_paths() {
        let t = tempfile::tempdir().unwrap();
        let n = super::SHOWN + 5;
        let gone: Vec<_> = (0..n)
            .map(|i| t.path().join(format!("run-{i}/k.db")))
            .collect();
        super::write(t.path(), &gone).unwrap();
        for dry_run in [true, false] {
            let v = super::corpora_prune_missing(t.path(), dry_run).unwrap();
            let named = if dry_run { "would_remove" } else { "removed" };
            assert_eq!(v["count"], n);
            assert_eq!(v[named].as_array().unwrap().len(), super::SHOWN);
            assert_eq!(v["truncated"], true);
        }
        assert!(super::corpora(t.path()).is_empty());
    }

    /// #217: a corpus's models are picked from the identities resolved once for the whole request, so no model file is read
    /// per corpus: with the model folder gone since, the configured model is still the one chosen (reading it again found none).
    #[cfg(any(feature = "memory", feature = "library"))]
    #[test]
    fn models_for_picks_from_models_resolved_once_per_request() {
        let t = tempfile::tempdir().unwrap();
        let model = t.path().join("model");
        std::fs::create_dir(&model).unwrap();
        std::fs::write(model.join("manifest.json"), br#"{"runtime":"onnx"}"#).unwrap();
        let configured = vec![crate::semantic::resolve(&model).unwrap()];
        let c = crate::app::open(&t.path().join("c.db"), true).unwrap();
        let id = &configured[0].1;
        c.execute("INSERT INTO embedding_models VALUES(?1,'{}','h',384)", [id])
            .unwrap();
        c.execute(
            "INSERT INTO embeddings VALUES(?1,'chunk',1,'sig',X'00')",
            [id],
        )
        .unwrap();
        std::fs::remove_dir_all(&model).unwrap();
        let models = super::SearchModels {
            configured: configured.clone(),
            installed_dirs: Vec::new(),
            installed: std::sync::OnceLock::from(configured),
        };
        let chosen = super::models_for(&c, &models, false);
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].0, model);

        // #384: an unembedded corpus short-circuits via `has_any_embeddings` and returns empty without scanning disk.
        let empty = crate::app::open(&t.path().join("empty.db"), true).unwrap();
        assert!(!super::has_any_embeddings(&empty));
        assert!(super::models_for(&empty, &models, false).is_empty());
    }

    #[cfg(feature = "library")]
    #[test]
    fn library_searches_multiple_corpora_in_parallel_and_preserves_ranking() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let mut dbs = Vec::new();
        for (idx, word) in ["alpha", "beta", "gamma"].iter().enumerate() {
            let db = state.join(format!("c{idx}.db"));
            let conn = crate::app::open(&db, true).unwrap();
            let path = format!("docs/{word}.md");
            conn.execute(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES(?1,?2,'h1',1,'indexed','md')",
                rusqlite::params![state.to_string_lossy().as_ref(), path.as_str()],
            )
            .unwrap();
            let src_id = conn.last_insert_rowid();
            let body = format!("parallel_find_token appears in corpus {word} number {idx}");
            footnote_search::store::add_chunk(
                &conn,
                src_id,
                &format!("Section {word}"),
                None,
                1,
                &body,
                word,
            )
            .unwrap();
            dbs.push(db);
        }
        super::write(state, &dbs).unwrap();
        let models = super::resolve_search_models(state);
        let timing = super::FindTiming::from_env();
        let out = super::library(state, "parallel_find_token", 5, &models, &timing);
        assert_eq!(out["state"], "ok", "{out}");
        assert_eq!(out["corpora"], 3);
        assert_eq!(out["results"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn daemon_find_rpc_executes_via_session_loop() {
        use interprocess::local_socket::{ListenerOptions, Stream, prelude::*};
        use std::io::BufReader;

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("corpus.db");
        crate::app::open(&db, true).unwrap();
        let token = "a".repeat(64);
        let shared = crate::mcp::Shared::new(&db, None, Some(token.clone()));
        let endpoint = format!("footnote-find-rpc-{}-{}", std::process::id(), 1);
        #[cfg(windows)]
        let name = {
            use interprocess::local_socket::GenericNamespaced;
            endpoint.clone().to_ns_name::<GenericNamespaced>().unwrap()
        };
        #[cfg(not(windows))]
        let name = {
            use interprocess::local_socket::GenericFilePath;
            dir.path()
                .join(format!("{endpoint}.sock"))
                .to_fs_name::<GenericFilePath>()
                .unwrap()
        };
        let listener = ListenerOptions::new().name(name).create_sync().unwrap();
        let server = std::thread::spawn(move || {
            let stream = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut out = &stream;
            let _ = crate::mcp::session_loop(&mut reader, &mut out, &shared, true);
        });

        #[cfg(windows)]
        let client_name = {
            use interprocess::local_socket::GenericNamespaced;
            endpoint.to_ns_name::<GenericNamespaced>().unwrap()
        };
        #[cfg(not(windows))]
        let client_name = {
            use interprocess::local_socket::GenericFilePath;
            dir.path()
                .join(format!("{endpoint}.sock"))
                .to_fs_name::<GenericFilePath>()
                .unwrap()
        };
        let stream = Stream::connect(client_name).unwrap();
        let mut reader = BufReader::new(&stream);
        let mut writer = &stream;
        let args = serde_json::json!({"query": "zyxq_daemon_find_rpc_probe_99481", "limit": 3});
        let nonce = "2222222222222222222222222222222222222222222222222222222222222222";
        let res = crate::daemon::call_over_rw(
            &mut reader,
            &mut writer,
            &token,
            nonce,
            "footnote_find",
            &args,
        )
        .unwrap();
        assert_eq!(res["query"], "zyxq_daemon_find_rpc_probe_99481");
        assert_eq!(res["products"].as_array().unwrap().len(), 3);
        drop(stream);
        server.join().unwrap();
    }

    #[cfg(feature = "library")]
    #[test]
    fn concurrent_corpora_index_on_same_folder_name_does_not_collide() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let corpora = t.path().join("corpora");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&corpora).unwrap();
        std::fs::write(
            state.join("config.toml"),
            format!(
                "[library]\ncorpora_dir = {:?}\n",
                corpora.to_string_lossy().as_ref()
            ),
        )
        .unwrap();

        let dir_a = t.path().join("a").join("docs");
        let dir_b = t.path().join("b").join("docs");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::write(dir_a.join("a.md"), "# Alpha\nalpha content\n").unwrap();
        std::fs::write(dir_b.join("b.md"), "# Beta\nbeta content\n").unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let run_one = |dir: std::path::PathBuf| {
            let s = state.clone();
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                super::corpora_index_with(&s, &dir, &[], 100, 64, false, true)
            })
        };
        let h1 = run_one(dir_a);
        let h2 = run_one(dir_b);
        let r1 = h1.join().unwrap().unwrap();
        let r2 = h2.join().unwrap().unwrap();
        assert_ne!(
            r1["db"], r2["db"],
            "two distinct */docs folders must not collide on the same db path"
        );
        let actual_corpora = std::path::PathBuf::from(r1["corpora_dir"].as_str().unwrap());
        let roots: std::collections::BTreeMap<String, String> =
            serde_json::from_slice(&std::fs::read(actual_corpora.join(".roots.json")).unwrap())
                .unwrap();
        assert_eq!(roots.len(), 2, "both roots must be recorded: {roots:?}");
    }

    #[test]
    fn lock_file_rejects_symlink_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("link");
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real, &link).is_ok();
        assert!(linked, "must create symlink/junction for test");

        let lock_path = link.join("test.lock");
        let err =
            super::lock_file(&lock_path).expect_err("lock_file must reject symlink/junction path");
        assert!(
            err.to_string().contains("link") || err.to_string().contains("junction"),
            "unexpected error: {err}"
        );
        #[cfg(windows)]
        let _ = std::fs::remove_dir(&link);
    }
}
