#[cfg(feature = "memory")]
use super::status;
use super::{
    Path, PathBuf, Result, Value, chunk_count, counts_status, effort, entries, is_paused, json,
    live_status, now_with_queue, ordered_queue_with, read_embed_counts,
};
use footnote_core::config::FileStamp;
use footnote_library::crawl;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

pub(crate) type ProjectLibs = Vec<(String, Vec<(String, String)>)>;

/// Each registered project's name and manifest libraries, read in parallel.
#[cfg(all(feature = "memory", feature = "code"))]
pub(crate) fn project_libs(state: &Path) -> Option<ProjectLibs> {
    let list = crate::projects::list(state, true).ok()?;
    let roots: Vec<(String, PathBuf)> = list["projects"]
        .as_array()?
        .iter()
        .filter_map(|p| {
            Some((
                p["name"].as_str()?.to_string(),
                PathBuf::from(p["path"].as_str()?),
            ))
        })
        .collect();
    // At most `WORKERS` threads, however many projects are registered; results keep the list's order.
    const WORKERS: usize = 8;
    Some(std::thread::scope(|s| {
        let runs: Vec<_> = roots
            .chunks(roots.len().div_ceil(WORKERS).max(1))
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|(name, root)| (name.clone(), crate::stack::manifest_libs(root)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        runs.into_iter()
            .filter_map(|h| h.join().ok())
            .flatten()
            .collect()
    }))
}

#[cfg(not(all(feature = "memory", feature = "code")))]
pub(crate) fn project_libs(_: &Path) -> Option<ProjectLibs> {
    None
}

pub(crate) const GENERIC_DOC_TOKENS: &[&str] = &[
    "book",
    "perf",
    "style",
    "google",
    "guide",
    "std",
    "docs",
    "reference",
    "tutorial",
];

pub(crate) fn site_tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty() && *t != "docsrs")
        .map(|t| {
            if t.len() > 4 {
                t.strip_suffix("js").unwrap_or(t)
            } else {
                t
            }
            .to_string()
        }) // nextjs ~ next
        .collect()
}

type TokenizedProject<'a> = (&'a str, Vec<(&'a str, Vec<String>)>);

pub(crate) fn tokenize_libraries(libs: &[(String, String)]) -> Vec<(&str, Vec<String>)> {
    libs.iter()
        .map(|(ecosystem, name)| (ecosystem.as_str(), site_tokens(name)))
        .collect()
}

pub(crate) fn lang_ecosystem(t: &str) -> Option<&'static str> {
    match t {
        "rust" => Some("cargo"),
        "python" => Some("pypi"),
        "go" | "golang" => Some("go"),
        "node" | "javascript" | "typescript" => Some("npm"),
        _ => None,
    }
}

pub(crate) fn within(a: &[String], b: &[String]) -> bool {
    !a.is_empty() && a.iter().all(|t| b.contains(t))
}

pub(crate) struct SiteMatcher {
    site_t: Vec<String>,
    keyword: Option<&'static str>,
    generic_lang_doc: bool,
}

impl SiteMatcher {
    #[must_use]
    fn new(site: &str) -> Self {
        let site_t = site_tokens(site);
        let keyword = if site.starts_with("docsrs-") {
            Some("cargo")
        } else {
            site_t.iter().find_map(|t| lang_ecosystem(t))
        };
        let generic_lang_doc = keyword.is_some()
            && site_t
                .iter()
                .all(|t| lang_ecosystem(t).is_some() || GENERIC_DOC_TOKENS.contains(&t.as_str()));
        Self {
            site_t,
            keyword,
            generic_lang_doc,
        }
    }

    #[must_use]
    fn direct_eco<'a>(&self, libs: &'a [(&str, Vec<String>)]) -> Option<&'a str> {
        libs.iter()
            .find(|(e, lib_t)| {
                self.keyword.is_none_or(|k| k == *e)
                    && (within(lib_t, &self.site_t) || within(&self.site_t, lib_t))
            })
            .map(|(e, _)| *e)
    }

    #[must_use]
    fn matches_generic(&self, libs: &[(&str, Vec<String>)]) -> bool {
        self.generic_lang_doc
            && self
                .keyword
                .is_some_and(|k| libs.iter().any(|(e, _)| *e == k))
    }
}

/// A docs site's ecosystem (`cargo`, `npm`, `pypi`, `go`) and the projects whose manifests name it. Language docs
/// (`rust-book`, `python`) count as used by every project in that language. shortcut: matched on name tokens, not on
/// the site's URL; upgrade when #305 stores the URL per library.
pub(crate) fn usage(
    site: &str,
    projects: &[TokenizedProject<'_>],
) -> (Option<String>, Vec<String>) {
    let matcher = SiteMatcher::new(site);
    let (mut eco, mut users) = (matcher.keyword.map(str::to_string), Vec::new());
    for (name, libs) in projects {
        if let Some(e) = matcher.direct_eco(libs) {
            eco.get_or_insert_with(|| e.to_string());
            users.push((*name).to_string());
        }
    }
    if users.is_empty() && matcher.generic_lang_doc {
        users = projects
            .iter()
            .filter(|(_, libs)| matcher.matches_generic(libs))
            .map(|(n, _)| (*n).to_string())
            .collect();
    }
    (eco, users)
}

// shortcut: probes at most 32 matching doc sites at SessionStart/PreToolUse to stay under 15 ms; raise if a project caches >32 matching sites
#[cfg(feature = "memory")]
pub(crate) const MAX_DOCS_READY_PROBES: usize = 32;

#[cfg(feature = "memory")]
#[must_use]
pub(crate) fn ready_sites_from(
    state: &Path,
    entries: &[(String, String, PathBuf)],
    libs: &[(String, String)],
    include_generic: bool,
    skip: &[String],
) -> Vec<String> {
    if entries.is_empty() || libs.is_empty() {
        return Vec::new();
    }
    let lib_tokens = tokenize_libraries(libs);
    let mut matched: std::collections::BTreeMap<&str, Vec<&Path>> =
        std::collections::BTreeMap::new();
    let mut last_checked: Option<(&str, bool)> = None;
    for (site, _version, db) in entries {
        // Sites in `skip` (already shown this session) never reach the jobs list or a corpus open (#536).
        if skip.iter().any(|s| s.eq_ignore_ascii_case(site)) {
            continue;
        }
        let is_match = match last_checked {
            Some((prev, m)) if prev == site.as_str() => m,
            _ => {
                let matcher = SiteMatcher::new(site);
                let m = matcher.direct_eco(&lib_tokens).is_some()
                    || (include_generic && matcher.matches_generic(&lib_tokens));
                last_checked = Some((site.as_str(), m));
                m
            }
        };
        if is_match {
            matched.entry(site.as_str()).or_default().push(db.as_path());
        }
    }
    if matched.is_empty() {
        return Vec::new();
    }
    let current = now_with_queue(state, false);
    let mut ready = Vec::new();
    for (site, dbs) in matched.into_iter().take(MAX_DOCS_READY_PROBES) {
        if dbs
            .into_iter()
            .rev()
            .any(|db| status(db, &current).0 == "ready")
        {
            ready.push(site.to_string());
        }
    }
    ready
}

/// Sorted, deduplicated cached doc site names that match `libs` (direct or language-generic) and
/// have at least one ready corpus database on disk.
#[cfg(all(feature = "memory", feature = "code"))]
#[must_use]
pub(crate) fn ready_matching_sites_from(
    state: &Path,
    entries: &[(String, String, PathBuf)],
    libs: &[(String, String)],
) -> Vec<String> {
    ready_sites_from(state, entries, libs, true, &[])
}

/// Sorted, deduplicated cached doc site names directly matching one of the imported libraries in
/// `libs` (excluding generic language books) that have at least one ready corpus database on disk. Sites named in
/// `skip` (case-insensitive) are dropped before any readiness probe.
#[cfg(feature = "memory")]
#[must_use]
pub(crate) fn ready_direct_sites_from(
    state: &Path,
    entries: &[(String, String, PathBuf)],
    libs: &[(String, String)],
    skip: &[String],
) -> Vec<String> {
    ready_sites_from(state, entries, libs, false, skip)
}

/// What `docs list` reads from one corpus database.
#[derive(Clone, Copy)]
struct CorpusMeta {
    pages: Option<i64>,
    index: Option<&'static str>,
    /// Indexed chunks, embedded chunks and all chunks; `None` when they cannot be read.
    counts: Option<(i64, i64, i64)>,
}

/// Everything a cached [`CorpusMeta`] was read from, apart from the index lock, which is asked for each time.
#[derive(PartialEq, Eq)]
struct CorpusStamp {
    /// The database, its `-wal`, its derived index folder and that folder's `footnote.json`.
    files: [FileStamp; 4],
    /// The start of `-wal` and, on Windows, of `-shm`: NTFS may hold back the write time of a file a writer keeps
    /// open, and these change on a WAL restart and on every commit.
    headers: [Vec<u8>; 2],
}

/// More corpora than any library holds; an entry is a few hundred bytes.
const MAX_CACHED_CORPORA: usize = 4096;
/// Corpora probed side by side.
const PROBE_WORKERS: usize = 8;

static CACHE: Mutex<BTreeMap<PathBuf, (CorpusStamp, CorpusMeta)>> = Mutex::new(BTreeMap::new());

fn cache() -> MutexGuard<'static, BTreeMap<PathBuf, (CorpusStamp, CorpusMeta)>> {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Databases `docs list` opened, so a test can tell a cached corpus from a reopened one.
#[cfg(test)]
static OPENS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// `None` for a link or a file that cannot be read.
fn head(path: &Path, len: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    match std::fs::File::open(path) {
        Ok(file) => file.take(len).read_to_end(&mut out).ok().map(|_| out),
        Err(e) => (e.kind() == std::io::ErrorKind::NotFound).then_some(out),
    }
}

/// The stamp of `db` as it is now, or `None` when this corpus must be read afresh: a link anywhere `list` would refuse
/// one, a file that cannot be read, or one written too recently to tell from the next write.
fn corpus_stamp(db: &Path) -> Option<CorpusStamp> {
    let index = suffixed(db, ".tantivy");
    let lock = suffixed(db, ".tantivy.lock");
    let stamp = |meta: std::io::Result<std::fs::Metadata>| {
        let stamp = match meta {
            Ok(meta) if footnote_core::is_link_meta(&meta) => return None,
            Ok(meta) => FileStamp::from_metadata(&meta),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => FileStamp::missing(),
            Err(_) => return None,
        };
        stamp.is_cacheable().then_some(stamp)
    };
    let wal = suffixed(db, "-wal");
    let files = [
        stamp(footnote_core::no_links_leaf_meta(db).ok()?)?,
        stamp(std::fs::symlink_metadata(&wal))?,
        stamp(std::fs::symlink_metadata(&index))?,
        stamp(std::fs::symlink_metadata(index.join("footnote.json")))?,
    ];
    if footnote_core::is_link(&lock) {
        return None;
    }
    let wal_head = if files[1].exists {
        head(&wal, 32)?
    } else {
        Vec::new()
    };
    // Windows only: on Unix, closing any descriptor of `-shm` drops the locks SQLite holds on it in this process.
    #[cfg(windows)]
    let shm_head = {
        let shm = suffixed(db, "-shm");
        if footnote_core::is_link(&shm) {
            return None;
        }
        head(&shm, 48)?
    };
    #[cfg(not(windows))]
    let shm_head = Vec::new();
    Some(CorpusStamp {
        files,
        headers: [wal_head, shm_head],
    })
}

/// Whether a build or an extension holds the lock of `db`'s derived index, as `lexical::index_state` asks it.
fn index_is_locked(db: &Path) -> bool {
    std::fs::File::open(suffixed(db, ".tantivy.lock")).is_ok_and(|file| {
        matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
    })
}

/// Open `db` and read it. The flag says whether every read answered, so that the result may be kept.
fn read_corpus(db: &Path) -> (CorpusMeta, bool) {
    #[cfg(test)]
    OPENS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(db.to_path_buf());
    let Ok(c) = crate::app::open(db, false) else {
        let unreadable = CorpusMeta {
            pages: None,
            index: None,
            counts: None,
        };
        return (unreadable, false);
    };
    let pages = c.query_row(
        "SELECT count(*) FROM sources WHERE status='indexed'",
        [],
        |r| r.get::<_, i64>(0),
    );
    // The keyword index, read without building it (#425): `null` when the database cannot be read.
    let index = crate::lexical::index_state(&c);
    let counts = read_embed_counts(&c, true);
    let keep = pages.is_ok()
        && counts.is_ok()
        && match &index {
            Ok(Some(
                crate::lexical::IndexState::Building | crate::lexical::IndexState::Unreadable,
            )) => false,
            Ok(Some(crate::lexical::IndexState::Missing)) => {
                !suffixed(db, ".tantivy").join("footnote.json").exists()
            }
            state => state.is_ok(),
        };
    let meta = CorpusMeta {
        pages: pages.ok(),
        index: index.ok().flatten().map(crate::lexical::IndexState::as_str),
        counts: counts.ok(),
    };
    (meta, keep)
}

/// [`read_corpus`], or what it read before from the same files.
fn corpus_meta(db: &Path) -> CorpusMeta {
    // Stamped before the read, so a change made during it is seen next time.
    let stamp = corpus_stamp(db);
    if let Some(stamp) = &stamp {
        let hit = cache()
            .get(db)
            .and_then(|(then, meta)| (then == stamp).then_some(*meta));
        if let Some(mut meta) = hit {
            if meta.index.is_some() && index_is_locked(db) {
                meta.index = Some(crate::lexical::IndexState::Building.as_str());
            }
            return meta;
        }
    }
    let (meta, keep) = read_corpus(db);
    let mut cached = cache();
    match stamp {
        Some(stamp) if keep => {
            if cached.len() >= MAX_CACHED_CORPORA && !cached.contains_key(db) {
                cached.pop_first();
            }
            cached.insert(db.to_path_buf(), (stamp, meta));
        }
        _ => {
            cached.remove(db);
        }
    }
    meta
}

/// `probe` every item on a few threads; the results keep the items' order.
fn side_by_side<T: Sync, R: Send>(items: &[T], probe: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let mut done: Vec<(usize, R)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..items.len().min(PROBE_WORKERS))
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break };
                        done.push((i, probe(item)));
                    }
                    done
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    });
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, result)| result).collect()
}

pub fn list(state: &Path) -> Result<Value> {
    // Unordered: the queue is ordered below from the chunk counts read while each database is open anyway.
    let mut now = now_with_queue(state, false);
    let projects = project_libs(state);
    let tokenized_projects: Option<Vec<TokenizedProject<'_>>> = projects.as_ref().map(|ps| {
        ps.iter()
            .map(|(name, libs)| (name.as_str(), tokenize_libraries(libs)))
            .collect()
    });
    let mut usage_cache: std::collections::HashMap<String, (Option<String>, Vec<String>)> =
        std::collections::HashMap::new();
    // At most one open per database, none for an unchanged one. A queued database is read without its position, which
    // needs every queued size first.
    let mut sizes: std::collections::HashMap<PathBuf, i64> = std::collections::HashMap::new();
    let unordered = std::mem::take(&mut now.queue);
    let found = entries(state);
    let read = side_by_side(&found, |(_, _, db)| {
        let quarantined_path = db.with_extension("pages").join("quarantined.json");
        let quarantined: Vec<crawl::QuarantinedPage> = footnote_core::no_links(&quarantined_path)
            .and_then(|()| footnote_core::bounded_read(&quarantined_path))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        (corpus_meta(db), std::fs::metadata(db).ok(), quarantined)
    });
    let probed: Vec<_> = found
        .into_iter()
        .zip(read)
        .map(|((site, version, db), (corpus, meta, quarantined))| {
            if unordered.contains(&db) {
                sizes.insert(db.clone(), corpus.counts.map_or(0, |(_, _, all)| all));
            }
            // A running or queued job is asked for every time; only the database's own counts are remembered.
            let progress = live_status(&db, &now).unwrap_or_else(|| {
                corpus
                    .counts
                    .map_or(("unreadable", None), |(chunks, embedded, _)| {
                        counts_status(chunks, embedded)
                    })
            });
            (site, version, db, corpus, progress, meta, quarantined)
        })
        .collect();
    if !unordered.is_empty() {
        now.queue = ordered_queue_with(state, |db| {
            sizes.get(db).copied().unwrap_or_else(|| chunk_count(db))
        });
        now.queue.retain(|db| unordered.contains(db));
    }
    let rows: Vec<Value> = probed
        .into_iter()
        .map(|(site, version, db, corpus, mut progress, meta, quarantined_list)| {
            // `status_with_conn`'s order: a running job wins, then the queue, then the database's own counts.
            if progress.0 != "embedding"
                && now.has_running_embed()
                && let Some(pos) = now.queue.iter().position(|q| q == &db)
            {
                progress = ("queued", Some((pos as u64 + 1, now.queue.len() as u64)));
            }
            let date = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs());
            let state_text = match progress {
                ("queued", _) => "queued".to_string(),
                (s, Some((d, t))) => format!("{s} {d}/{t}"),
                (s, None) => s.to_string(),
            };
            let mut v = json!({"site": site, "version": version, "state": state_text, "pages": corpus.pages, "bytes": meta.map(|m| m.len()), "modified_unix": date, "db": db, "index": corpus.index});
            v["quarantined"] = json!(quarantined_list.len());
            if !quarantined_list.is_empty() {
                v["quarantined_pages"] = json!(quarantined_list);
            }
            if let Some((d, t)) = progress.1 {
                if progress.0 == "queued" {
                    v["queue_position"] = json!(d);
                    v["queue_total"] = json!(t);
                } else {
                    v["done"] = json!(d);
                    v["total"] = json!(t);
                }
            }
            // Absent, not empty, when the build cannot read projects: the launcher then shows no usage at all.
            if let Some(tp) = &tokenized_projects {
                let (eco, users) = usage_cache
                    .entry(site.clone())
                    .or_insert_with(|| usage(&site, tp));
                v["ecosystem"] = json!(eco);
                v["used_by"] = json!(users);
            }
            v
        })
        .collect();
    Ok(json!({
        "docs": rows,
        "paused": is_paused(state),
        "effort": effort(state).as_str(),
    }))
}

/// Drop what `list` remembers about the corpora under `state`.
#[cfg(test)]
fn forget(state: &Path) {
    cache().retain(|db, _| !db.starts_with(state));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus(state: &Path, site: &str) -> PathBuf {
        let db = state.join("docs").join(site).join("1.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let c = crate::app::open(&db, true).unwrap();
        add_page(&c, "a", "alpha");
        crate::lexical::sync(&c).unwrap();
        db
    }

    fn add_page(c: &rusqlite::Connection, path: &str, text: &str) {
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r',?1,'h',1,'indexed','md')",
            [path],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chunks(source_id,line,heading,text) VALUES(last_insert_rowid(),1,?1,?1)",
            [text],
        )
        .unwrap();
    }

    fn opens(db: &Path) -> usize {
        OPENS.lock().unwrap().iter().filter(|p| *p == db).count()
    }

    /// A file written within the last 50 ms is never cached.
    fn settle() {
        std::thread::sleep(std::time::Duration::from_millis(120));
    }

    /// The listing once the cache is warm: the first read of a WAL database may create its `-wal`, itself a change.
    fn warm(state: &Path) -> Value {
        settle();
        list(state).unwrap();
        settle();
        list(state).unwrap()
    }

    fn row<'a>(listed: &'a Value, site: &str) -> &'a Value {
        listed["docs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["site"] == site)
            .unwrap()
    }

    #[test]
    fn an_unchanged_corpus_is_listed_without_reopening_its_database() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let dbs = [corpus(state, "one"), corpus(state, "two")];
        let first = warm(state);
        let before = dbs.each_ref().map(|db| opens(db));
        assert_eq!(list(state).unwrap(), first);
        assert_eq!(dbs.each_ref().map(|db| opens(db)), before);
    }

    /// Every change is made while the corpus is cached, and the cached listing must match an uncached one.
    #[test]
    fn a_changed_corpus_or_index_is_read_again() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db = corpus(state, "one");
        assert_eq!(row(&warm(state), "one")["pages"], 1);
        assert_eq!(row(&warm(state), "one")["index"], "built");

        // A writer that stays open leaves its rows in the `-wal`.
        let writer = crate::app::open(&db, true).unwrap();
        add_page(&writer, "b", "beta");
        settle();
        let changed = list(state).unwrap();
        assert_eq!(row(&changed, "one")["pages"], 2, "{changed}");
        assert_eq!(row(&changed, "one")["index"], "stale", "{changed}");

        // Only the derived index changes.
        warm(state);
        crate::lexical::sync(&writer).unwrap();
        settle();
        assert_eq!(row(&list(state).unwrap(), "one")["index"], "built");

        // A build holding the index lock is seen on a cached corpus, and forgotten when it lets go.
        warm(state);
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("{}.tantivy.lock", db.display()))
            .unwrap();
        lock.lock().unwrap();
        assert_eq!(row(&list(state).unwrap(), "one")["index"], "building");
        lock.unlock().unwrap();
        assert_eq!(row(&list(state).unwrap(), "one")["index"], "built");

        // Cached and uncached listings are the same value.
        drop(writer);
        let cached = warm(state);
        forget(state);
        assert_eq!(list(state).unwrap(), cached);
    }

    fn link_dir(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    fn remove_dir_link(link: &Path) {
        #[cfg(windows)]
        let _ = std::fs::remove_dir(link);
        #[cfg(unix)]
        let _ = std::fs::remove_file(link);
    }

    fn link_file(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    #[test]
    fn list_rejects_oversized_and_linked_quarantined_json() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let db = state.join("docs").join("demo").join("1.0.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let conn = crate::app::open(&db, true).unwrap();
        drop(conn);

        let pages = db.with_extension("pages");
        std::fs::create_dir_all(&pages).unwrap();
        let qpath = pages.join("quarantined.json");
        let valid_payload = serde_json::to_vec(&vec![crawl::QuarantinedPage {
            url: "https://example.test/bad".into(),
            sha256: "abc".into(),
            fetched_at: 1,
            reason: "prompt injection".into(),
        }])
        .unwrap();

        // Sanity check: a normal regular quarantined.json is reported.
        std::fs::write(&qpath, &valid_payload).unwrap();
        let out = list(&state).unwrap();
        assert_eq!(out["docs"][0]["quarantined"], 1);
        assert!(out["docs"][0].get("quarantined_pages").is_some());

        // Valid JSON padded past `MAX_FILE` is rejected cleanly.
        let mut oversized = valid_payload.clone();
        oversized.resize(footnote_core::MAX_FILE as usize + 1, b' ');
        std::fs::write(&qpath, &oversized).unwrap();
        let out = list(&state).unwrap();
        assert_eq!(out["docs"][0]["quarantined"], 0);
        assert!(out["docs"][0].get("quarantined_pages").is_none());

        // Direct symlink at `quarantined.json` (Unix always; best-effort on Windows).
        let outside = t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_q = outside.join("quarantined.json");
        std::fs::write(&outside_q, &valid_payload).unwrap();
        std::fs::remove_file(&qpath).unwrap();
        if link_file(&outside_q, &qpath) {
            let out = list(&state).unwrap();
            assert_eq!(out["docs"][0]["quarantined"], 0);
            assert!(out["docs"][0].get("quarantined_pages").is_none());
            std::fs::remove_file(&qpath).unwrap();
        }

        // Symlinked/junctioned `.pages` directory is rejected on every OS.
        std::fs::remove_dir_all(&pages).unwrap();
        assert!(link_dir(&outside, &pages));
        let out = list(&state).unwrap();
        assert_eq!(out["docs"][0]["quarantined"], 0);
        assert!(out["docs"][0].get("quarantined_pages").is_none());
        remove_dir_link(&pages);
    }

    #[test]
    fn corrupt_index_meta_lists_as_unreadable_and_is_not_cached() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db = corpus(state, "one");
        let meta = suffixed(&db, ".tantivy").join("footnote.json");
        std::fs::write(&meta, b"{not json").unwrap();
        settle();
        assert_eq!(row(&list(state).unwrap(), "one")["index"], "unreadable");
        let after_first = opens(&db);
        assert_eq!(row(&list(state).unwrap(), "one")["index"], "unreadable");
        assert!(
            opens(&db) > after_first,
            "unreadable index state must not be cached"
        );
    }
}
