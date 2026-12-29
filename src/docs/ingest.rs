use super::{
    Job, Path, PathBuf, Result, Value, bail, cache_db_path, checkpoint_to_single_file, crawl,
    embed_todo, ensure, entries, find, index, jobs, json, now_with_queue, recover_interrupted_swap,
    remove_sqlite_files, rollback_part_and_pages, safe, status_with_total,
};

pub struct Add<'a> {
    pub url: Option<&'a str>,
    pub from: Option<&'a Path>,
    pub site: Option<&'a str>,
    pub version: Option<&'a str>,
    pub max_pages: usize,
    /// Embedding model folders; empty means the models Footnote Memory uses.
    pub models: &'a [PathBuf],
    /// Keyword index only, no background embedding.
    pub no_embed: bool,
    /// Re-crawl and replace an existing `(site, version)` corpus.
    pub force: bool,
}

/// Keyword index first, then the background embedding when the corpus lacks vectors.
pub fn add(state: &Path, a: &Add) -> Result<Value> {
    let mut v = add_keyword(state, a)?;
    let db = PathBuf::from(v["db"].as_str().unwrap_or_default());
    let cur = now_with_queue(state, false);
    let (st, chunks) = status_with_total(&db, &cur, !a.no_embed);
    v["state"] = json!(st.0);
    let todo = (st.0 == "keyword-only")
        .then_some((std::cmp::Reverse(0), chunks, db))
        .into_iter()
        .collect();
    v["embedding"] = embed_todo(state, todo, a)?;
    Ok(v)
}

/// A library/site target for `ingest_targets`.
pub(crate) struct IngestTarget<'a> {
    pub url: &'a str,
    pub site: Option<&'a str>,
    pub version: Option<&'a str>,
    pub library: Option<&'a str>,
    pub pin_host: bool,
}

/// `docs ingest <url>...`: each library's keyword index in turn, then one worker embedding them, largest last. A library
/// that fails does not stop the others.
pub fn ingest(state: &Path, urls: &[String], a: &Add, project: Option<&Path>) -> Result<Value> {
    let targets: Vec<IngestTarget<'_>> = urls
        .iter()
        .map(|u| IngestTarget {
            url: u,
            site: None,
            version: None,
            library: None,
            pin_host: false,
        })
        .collect();
    ingest_targets(state, &targets, a, project)
}

/// Ingest `targets`, most-imported first in `project`, keyword index first, then background embedding (#628, #633).
pub(crate) fn ingest_targets(
    state: &Path,
    targets: &[IngestTarget<'_>],
    a: &Add,
    project: Option<&Path>,
) -> Result<Value> {
    ensure!(
        crawler_enabled(state),
        "web crawler is disabled (`library.crawler_enabled = false`); enable it in Library or index local folders offline"
    );
    let (mut todo, mut libraries) = (Vec::new(), Vec::new());
    #[cfg(feature = "code")]
    let counts: Vec<((&str, String), usize)> = project
        .map(footnote_code::import_counts)
        .unwrap_or_default();
    #[cfg(not(feature = "code"))]
    let counts: Vec<((&str, String), usize)> = {
        let _ = project; // import ranking needs the code feature
        Vec::new()
    };
    let mut ranked: Vec<(usize, &IngestTarget<'_>)> = targets
        .iter()
        .map(|t| (import_rank(t.url, t.library, &counts), t))
        .collect();
    ranked.sort_by_key(|(n, _)| std::cmp::Reverse(*n)); // stable: equal ranks keep the given order
    for (rank, t) in ranked {
        let one = Add {
            url: Some(t.url),
            from: None,
            site: t.site,
            version: t.version,
            max_pages: a.max_pages,
            models: a.models,
            no_embed: a.no_embed,
            force: a.force,
        };
        match add_keyword_with_pin(state, &one, t.pin_host) {
            Ok(mut v) => {
                let db = PathBuf::from(v["db"].as_str().unwrap_or_default());
                let cur = now_with_queue(state, false);
                let (st, chunks) = status_with_total(&db, &cur, !a.no_embed);
                v["state"] = json!(st.0);
                if let Some(lib) = t.library {
                    v["library"] = json!(lib);
                }
                if st.0 == "keyword-only" {
                    todo.push((std::cmp::Reverse(rank), chunks, db));
                }
                libraries.push(v);
            }
            Err(e) => libraries
                .push(json!({"url": t.url, "library": t.library, "error": format!("{e:#}")})),
        }
    }
    Ok(json!({"libraries": libraries, "embedding": embed_todo(state, todo, a)?}))
}

/// How many import statements of the project name the library a docs target belongs to: exact library name if known,
/// else the most-imported package whose name is part of the URL.
pub(crate) fn import_rank(
    url: &str,
    library: Option<&str>,
    counts: &[((&str, String), usize)],
) -> usize {
    let norm = |t: &str| t.to_lowercase().replace('_', "-");
    if let Some(lib) = library {
        let needle = norm(lib);
        if let Some(n) = counts
            .iter()
            .filter(|((_, name), _)| norm(name) == needle)
            .map(|(_, n)| *n)
            .max()
        {
            return n;
        }
    }
    let url = norm(url);
    counts
        .iter()
        .filter(|((_, name), _)| name.len() >= 3 && url.contains(&norm(name)))
        .map(|(_, n)| *n)
        .max()
        .unwrap_or(0)
}

/// Whether `library.auto_docs` is enabled (default `true`, #633). Fails closed on policy or settings errors.
#[cfg(feature = "code")]
pub(crate) fn auto_enabled(state: &Path) -> bool {
    footnote_core::config::policy_bool_switch(state, "library.auto_docs", true)
}

/// Whether web doc crawling is enabled (`library.crawler_enabled`, default `true`, #135). Fails closed on policy or
/// settings errors.
pub fn crawler_enabled(state: &Path) -> bool {
    footnote_core::config::policy_bool_switch(state, "library.crawler_enabled", true)
}

/// Whether `(site, version)` is already cached on disk (#633).
#[cfg(feature = "code")]
pub(crate) fn is_cached(state: &Path, site: &str, version: &str) -> Result<bool> {
    let site = safe("site", site)?;
    let version = safe("version", version)?;
    Ok(cache_db_path(state, &site, &version).is_file())
}

pub(crate) fn add_keyword(state: &Path, a: &Add) -> Result<Value> {
    add_keyword_with_pin(state, a, false)
}

pub(crate) fn add_keyword_with_pin(state: &Path, a: &Add, pin_host: bool) -> Result<Value> {
    ensure!(
        a.url.is_some() != a.from.is_some(),
        "give a start URL or --from <folder>, not both"
    );
    if a.url.is_some() {
        ensure!(
            crawler_enabled(state),
            "web crawler is disabled (`library.crawler_enabled = false`); enable it in Library or index local folders offline"
        );
    }
    let site = match (a.site, a.url) {
        (Some(s), _) => s.to_string(),
        (None, Some(u)) => url::Url::parse(u)?
            .host_str()
            .unwrap_or_default()
            .to_string(),
        (None, None) => bail!("give --site when indexing a folder with --from"),
    };
    let site = safe("site", &site)?;
    let version = safe("version", a.version.unwrap_or("latest"))?;
    let db = cache_db_path(state, &site, &version);
    let _entry_lock = super::store::lock_entry(&db)?;
    footnote_core::no_links(&db)?;
    if db.is_file() && !a.force {
        if let Some(u) = a.url {
            ensure_reuse_covers(&db, u, &site, &version)?;
        }
        find::register(state, &db)?;
        return Ok(json!({"site": site, "version": version, "db": db, "reused": true}));
    }
    // One job spans the whole build, crawl to rename (#425): while it runs, `docs reindex` refuses this site and the
    // Library's Build index stays off, until the new database and its index are in place. A folder (`--from`) gets one too.
    let unit = if a.url.is_some() { "pages" } else { "files" };
    let mut job = Job::start(state, "docs.crawl", &site, unit).ok();
    let res = (|| -> Result<Value> {
        let s = Staging::prepare(&db)?;
        let crawled = match a.url {
            Some(u) => {
                super::compact::keep_compression(&s.pages, &s.pages_part);
                crawl_into_pages(state, u, a.max_pages, pin_host, &s.pages_part, job.as_mut())?
            }
            None => CrawlOutcome::default(),
        };
        let report = swap_in_build(&db, &s, a.from)?;
        find::register(state, &db)?;
        cleanup_stale_pages(&s, a.from)?;
        let mut out = json!({
            "site": site,
            "version": version,
            "db": db,
            "reused": false,
            "quarantined": crawled.quarantined,
            "index": report
        });
        if crawled.quarantined > 0 {
            out["quarantined_pages"] = crawled.quarantined_pages;
        }
        Ok(out)
    })();
    if let Some(j) = job {
        j.finish(&res);
    }
    res
}

/// Whether the crawl scope `stored` (from `refresh.json`) covers the requested start URL `want`. A different host is
/// not judged: a site that moved hosts keeps its original request as the scope's origin only until redirected (#1124).
fn scope_covers(stored: &str, want: &str) -> bool {
    let (Ok(s), Ok(w)) = (url::Url::parse(stored), url::Url::parse(want)) else {
        return true;
    };
    if s.host_str().map(str::to_ascii_lowercase) != w.host_str().map(str::to_ascii_lowercase) {
        return true;
    }
    if s.port_or_known_default() != w.port_or_known_default() {
        let both_default = s.port().is_none() && w.port().is_none();
        if !both_default {
            return false;
        }
    }
    let dir = footnote_library::crawl::urls::scope_dir(&s);
    let req = footnote_library::crawl::urls::scope_dir(&w);
    req == dir || req.strip_prefix(dir).is_some_and(|t| t.starts_with('/'))
}

/// Reuse of a cached entry without `--force` must not hand back another library's docs when two start URLs on one host
/// default to the same site key (#1124): the stored crawl scope has to cover the requested URL.
fn ensure_reuse_covers(db: &Path, url: &str, site: &str, version: &str) -> Result<()> {
    let sidecar = db.with_extension("pages").join("refresh.json");
    let Ok(side) = crate::refresh::Sidecar::load(&sidecar) else {
        return Ok(());
    };
    ensure!(
        scope_covers(&side.scope, url),
        "docs site {site:?} ({version}) is already cached from {}, which does not cover {url}; \
         pass --site <name> to keep it as a separate entry, or --force to replace the cached one",
        side.scope
    );
    Ok(())
}
/// The concurrency level each host reached on its last crawl (`<state>/crawl-hosts.json`), so a site that slowed us
/// down starts low next time. Advisory: an unreadable file is an empty memory, and a failed write is dropped.
struct HostConcurrency {
    file: PathBuf,
    levels: serde_json::Map<String, Value>,
    host: String,
}

impl HostConcurrency {
    fn load(state: &Path, url: &str) -> Self {
        let file = state.join("crawl-hosts.json");
        let levels = footnote_core::bounded_read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let host = url::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_string))
            .unwrap_or_default();
        Self { file, levels, host }
    }

    /// The level this host reached last time, if any.
    fn remembered(&self) -> Option<usize> {
        self.levels
            .get(&self.host)
            .and_then(Value::as_u64)
            .map(|n| n as usize)
    }

    /// Record the level the crawl ended at; nothing is written without a host or a level.
    fn remember(mut self, level: Option<u64>) {
        if let (false, Some(n)) = (self.host.is_empty(), level) {
            self.levels.insert(self.host, json!(n));
            let _ = crate::atomic::write_bytes_atomic(
                &self.file,
                Value::Object(self.levels).to_string().as_bytes(),
            );
        }
    }
}

/// What a crawl that may be indexed adds to the `docs add` answer.
#[derive(Default)]
struct CrawlOutcome {
    quarantined: u64,
    quarantined_pages: Value,
}

/// Crawl `url` into `pages_part`. An error leaves no `pages_part` behind. Touches only `pages_part` and the host memory.
fn crawl_into_pages(
    state: &Path,
    url: &str,
    max_pages: usize,
    pin_host: bool,
    pages_part: &Path,
    mut job: Option<&mut Job>,
) -> Result<CrawlOutcome> {
    let memory = HostConcurrency::load(state, url);
    let options = crawl::Options {
        start: url,
        max_pages,
        exclude: None,
        concurrency: memory.remembered().unwrap_or(2),
        pin_host,
        allowed_hosts: None,
    };
    let crawled = crawl::crawl(pages_part, &options, &mut |done, total| {
        if let Some(j) = job.as_deref_mut() {
            j.progress(done, Some(total));
        }
    })
    .and_then(|report| ensure_pages_kept(&report).map(|()| report));
    let report = match crawled {
        Ok(report) => report,
        Err(e) => {
            let _ = std::fs::remove_dir_all(pages_part);
            return Err(e);
        }
    };
    memory.remember(report["concurrency"].as_u64());
    Ok(CrawlOutcome {
        quarantined: report["quarantined"].as_u64().unwrap_or(0),
        quarantined_pages: report["quarantined_pages"].clone(),
    })
}

/// A crawl that kept no page because every one was quarantined, or had no text, fails with its reason. One that found
/// nothing at all is left to the build ("no pages found to index").
fn ensure_pages_kept(report: &Value) -> Result<()> {
    if report["pages"].as_u64().unwrap_or(0) > 0 {
        return Ok(());
    }
    let quarantined = report["quarantined"].as_u64().unwrap_or(0);
    if quarantined > 0 {
        let unit = if quarantined == 1 { "page" } else { "pages" };
        bail!("{quarantined} {unit} quarantined; no safe pages left to index");
    }
    if let Some(empty) = report["empty_pages"].as_u64()
        && empty > 0
    {
        let unit = if empty == 1 { "page" } else { "pages" };
        bail!("{empty} {unit}, no text: the site may need JavaScript");
    }
    Ok(())
}

/// Index `folder` into a new database at `part`, with its keyword index beside it. The connection is closed on return,
/// so the caller may rename or remove `part`.
fn build_part(part: &Path, folder: &Path) -> Result<Value> {
    let mut c = crate::app::open(part, true)?;
    // Before its index exists, so the index of the version this one replaces never reads as this one's (#286).
    crate::lexical::assign_identity(&c)?;
    let allow = [folder.to_path_buf()];
    let report = index(&mut c, folder, &allow, 100_000, 2_048, &mut |_, _| {})?;
    // A failure only means searches fall back to FTS5, as for `index`.
    let _ = crate::lexical::sync(&c);
    checkpoint_to_single_file(&c)?;
    // An unreachable site or empty folder must not be cached as an empty corpus that later reads as ready.
    ensure!(
        report["indexed"].as_u64().unwrap_or(0) > 0,
        "no pages found to index"
    );
    Ok(report)
}

/// Where one build of a database works: beside the final paths, so a failed run (including `--force`) leaves
/// existing data intact.
struct Staging {
    part: PathBuf,
    /// The crawled pages stay beside the database: `docs refresh` re-checks them and re-indexes only what changed.
    pages: PathBuf,
    pages_part: PathBuf,
    pages_old: PathBuf,
}

impl Staging {
    fn prepare(db: &Path) -> Result<Self> {
        footnote_core::no_links(db)?;
        if let Some(parent) = db.parent() {
            footnote_core::state::ensure_private_dir(parent)?;
        }
        let s = Self {
            part: db.with_extension("db.part"),
            pages: db.with_extension("pages"),
            pages_part: db.with_extension("pages.part"),
            pages_old: db.with_extension("pages.old"),
        };
        for p in [&s.part, &s.pages, &s.pages_part, &s.pages_old] {
            footnote_core::no_links(p)?;
        }
        // Before anything is cleared: a run killed mid-swap left the only copy of the old pages at `pages.old` (#622).
        recover_interrupted_swap(&s.part, &s.pages, &s.pages_old)?;
        remove_sqlite_files(&s.part)?;
        // An index an earlier run left at the `.part` name describes another database (#422): removed under its lock.
        let _ = crate::lexical::remove_orphan(&s.part);
        let _ = std::fs::remove_dir_all(&s.pages_part);
        let _ = std::fs::remove_dir_all(&s.pages_old);
        Ok(s)
    }
}

/// Whether `path` is `dir` itself or lives inside it. Fails closed on canonicalization errors.
fn is_same_or_inside(path: &Path, dir: &Path) -> bool {
    match (std::fs::canonicalize(path), std::fs::canonicalize(dir)) {
        (Ok(p), Ok(d)) => p.starts_with(&d),
        _ => true,
    }
}

fn cleanup_stale_pages(s: &Staging, from: Option<&Path>) -> Result<()> {
    if let Some(src) = from {
        if s.pages.exists() && !is_same_or_inside(src, &s.pages) {
            std::fs::remove_dir_all(&s.pages).map_err(|e| {
                anyhow::anyhow!(
                    "could not remove stale crawled pages at {}: {e}",
                    s.pages.display()
                )
            })?;
        }
    } else {
        let _ = std::fs::remove_dir_all(&s.pages_old);
    }
    Ok(())
}

/// Put a finished crawl (`from` is `None`) or the folder `from` in place as `db`. Every undo of a failed build is here
/// and only here: on an error the database, its index and its pages are the ones that were there before.
fn swap_in_build(db: &Path, s: &Staging, from: Option<&Path>) -> Result<Value> {
    let crawled = from.is_none();
    let had_pages = crawled && s.pages.exists();
    // Set once the earlier pages are out of the way: from then on `pages` is this build's, and an undo may remove it.
    let mut pages_swapped = false;
    let built = (|| -> Result<Value> {
        if crawled {
            // Marks the swap as unfinished until `swap_in` renames it away, so a crash from here on is recoverable (#622).
            std::fs::File::create(&s.part)?;
            if had_pages {
                footnote_core::state::rename_retrying(
                    &s.pages,
                    &s.pages_old,
                    std::time::Duration::from_millis(250),
                )?;
                pages_swapped = true;
            }
            footnote_core::state::rename_retrying(
                &s.pages_part,
                &s.pages,
                std::time::Duration::from_millis(250),
            )?;
            pages_swapped = true;
        }
        let report = build_part(&s.part, from.unwrap_or(&s.pages))?;
        // The lexical index was built beside `<db>.part` and moves with it, or the next search would build it inline
        // (#421, #422). The earlier version's index goes first, and the swap stops if it cannot (#286).
        crate::lexical::swap_in(&s.part, db)?;
        Ok(report)
    })();
    match built {
        Ok(report) => Ok(report),
        Err(e) => {
            let restored =
                rollback_part_and_pages(&s.part, &s.pages, &s.pages_old, pages_swapped, had_pages);
            if crawled {
                let _ = std::fs::remove_dir_all(&s.pages_part);
            }
            Err(match restored {
                Ok(()) => e,
                Err(r) => e.context(format!("rollback failed: {r:#}")),
            })
        }
    }
}

/// Whether a crawl of `site` is running (`docs add` labels its job with the site).
pub(crate) fn crawling(state: &Path, site: &str) -> bool {
    jobs::list(state)
        .ok()
        .and_then(|v| v["jobs"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .any(|j| j["kind"] == "docs.crawl" && j["state"] == "running" && j["label"] == site)
}

/// Build or extend the keyword index of one cached doc site (all versions, or only `--version`) now (#425), so its
/// searches stop falling back to the slower full-text scan. Each version is refused while the site is crawled (its job
/// spans crawl to rename), and waits for any build or search holding its index. One result per version; an error only
/// when no version was built.
pub fn reindex(state: &Path, site: &str, version: Option<&str>) -> Result<Value> {
    let site_safe = safe("site", site)?;
    let ver_safe = version.map(|v| safe("version", v)).transpose()?;
    let dbs: Vec<(String, PathBuf)> = entries(state)
        .into_iter()
        .filter(|(s, v, _)| *s == site_safe && ver_safe.as_ref().is_none_or(|want| v == want))
        .map(|(_, v, db)| (v, db))
        .collect();
    if dbs.is_empty() {
        match ver_safe {
            Some(v) => bail!("{site_safe}@{v} is not in the docs cache (see `footnote docs list`)"),
            None => bail!("{site_safe} is not in the docs cache (see `footnote docs list`)"),
        }
    }
    // One result per version: a version that fails, or whose site starts crawling meanwhile, does not stop the others.
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for (version, db) in dbs {
        let built = (|| {
            let _entry_lock = super::store::lock_entry(&db)?;
            ensure!(
                !crawling(state, &site_safe),
                "{site_safe} is being crawled; build its search index when the crawl ends"
            );
            // An index an interrupted crawl left at the `.part` name describes no database (#421, #422): removed under
            // its lock, never while a crawl holds or has rebuilt it.
            crate::lexical::remove_orphan(&db.with_extension("db.part"))?;
            find::build_index(&db)
        })();
        let mut row = match built {
            Ok(row) => row,
            Err(e) => {
                errors.push(format!("{site_safe}@{version}: {e:#}"));
                json!({"db": db, "error": format!("{e:#}")})
            }
        };
        row["site"] = json!(site_safe);
        row["version"] = json!(version);
        out.push(row);
    }
    // Nothing built: an error, so a caller asking for one version sees why.
    if errors.len() == out.len() {
        bail!("{}", errors.join("; "));
    }
    Ok(json!({"built": out}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_swap_that_fails_before_the_pages_move_keeps_the_live_pages() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("site.db");
        let s = Staging::prepare(&db).unwrap();
        std::fs::create_dir_all(&s.pages).unwrap();
        std::fs::write(s.pages.join("old.md"), b"# Old\n").unwrap();
        std::fs::create_dir_all(&s.pages_part).unwrap();
        // A directory at `part` makes `File::create(&s.part)` fail on every OS.
        std::fs::create_dir_all(&s.part).unwrap();

        let err = swap_in_build(&db, &s, None).unwrap_err();
        assert!(!err.to_string().is_empty());
        assert!(s.pages.join("old.md").exists(), "live pages must stay");
        assert!(!s.pages_part.exists(), "pages.part must be cleaned");
        assert!(!s.pages_old.exists(), "pages.old must not exist");
    }

    #[test]
    fn a_failed_build_puts_the_old_pages_back_and_leaves_no_staging() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("site.db");
        let s = Staging::prepare(&db).unwrap();
        std::fs::write(&db, b"live-db-sentinel").unwrap();
        std::fs::create_dir_all(&s.pages).unwrap();
        std::fs::write(s.pages.join("old.md"), b"# Old\n").unwrap();
        // Empty `pages_part` causes `build_part` to fail with "no pages found to index".
        std::fs::create_dir_all(&s.pages_part).unwrap();

        let err = swap_in_build(&db, &s, None).unwrap_err();
        assert!(
            err.to_string().contains("no pages found to index"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&db).unwrap(), b"live-db-sentinel");
        assert!(
            s.pages.join("old.md").exists(),
            "old pages must be restored"
        );
        assert!(!s.part.exists(), "part db must be removed");
        assert!(
            !PathBuf::from(format!("{}.tantivy", s.part.display())).exists(),
            "part tantivy index must be removed"
        );
        assert!(!s.pages_part.exists(), "pages.part must be removed");
        assert!(!s.pages_old.exists(), "pages.old must be removed");
    }

    #[test]
    fn a_checkpoint_leaves_one_file_in_rollback_journal_mode() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("single.db");
        let c = crate::app::open(&db, true).unwrap();
        checkpoint_to_single_file(&c).unwrap();
        let mode: String = c
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .unwrap();
        drop(c);
        assert_eq!(mode.to_lowercase(), "delete");
        assert!(!PathBuf::from(format!("{}-wal", db.display())).exists());
        assert!(!PathBuf::from(format!("{}-shm", db.display())).exists());
    }

    #[test]
    fn concurrent_add_with_force_on_same_site_version_is_serialized() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let src = t.path().join("pages");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.md"), "# Page\nHello world documentation.\n").unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let run_one = || {
            let st = state.clone();
            let fr = src.clone();
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                add_keyword_with_pin(
                    &st,
                    &Add {
                        url: None,
                        from: Some(&fr),
                        site: Some("demo"),
                        version: Some("1.0"),
                        max_pages: 10,
                        models: &[],
                        no_embed: true,
                        force: true,
                    },
                    false,
                )
            })
        };
        let h1 = run_one();
        let h2 = run_one();
        h1.join().unwrap().unwrap();
        h2.join().unwrap().unwrap();
    }

    #[test]
    fn docs_switches_fail_closed_on_policy_and_user_errors() {
        const CHILD: &str = "FOOTNOTE_DOCS_POLICY_FAIL_CLOSED_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let t = tempfile::tempdir().unwrap();
            let state = t.path().join("state");
            std::fs::create_dir_all(&state).unwrap();
            let policy = t.path().join("policy.json");
            // SAFETY: isolated child process with no concurrent env readers.
            unsafe { std::env::set_var("FOOTNOTE_POLICY_FILE", &policy) };

            // Valid empty policy + missing user settings -> defaults remain true.
            std::fs::write(&policy, "{}").unwrap();
            assert!(crawler_enabled(&state));
            #[cfg(feature = "code")]
            assert!(auto_enabled(&state));

            // Policy lock false + corrupt user file -> false.
            std::fs::write(
                &policy,
                r#"{"options":{"library.crawler_enabled":{"value":false},"library.auto_docs":{"value":false}}}"#,
            )
            .unwrap();
            std::fs::write(state.join("library.json"), "{broken").unwrap();
            assert!(!crawler_enabled(&state));
            #[cfg(feature = "code")]
            assert!(!auto_enabled(&state));

            // Malformed policy -> false.
            std::fs::remove_file(state.join("library.json")).unwrap();
            std::fs::write(&policy, "{not json").unwrap();
            assert!(!crawler_enabled(&state));
            #[cfg(feature = "code")]
            assert!(!auto_enabled(&state));

            // Valid empty policy + corrupt user file -> false.
            std::fs::write(&policy, "{}").unwrap();
            std::fs::write(state.join("library.json"), "{broken").unwrap();
            assert!(!crawler_enabled(&state));
            #[cfg(feature = "code")]
            assert!(!auto_enabled(&state));
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "docs::ingest::tests::docs_switches_fail_closed_on_policy_and_user_errors",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    #[test]
    fn scope_covers_checks_ports_versions_redirects_and_moved_hosts() {
        assert!(!scope_covers(
            "http://localhost:3000/docs/",
            "http://localhost:8080/docs/"
        ));
        assert!(scope_covers(
            "http://example.com/docs/",
            "https://example.com/docs/"
        ));
        assert!(!scope_covers(
            "https://docs.rs/tokio/1.40.0",
            "https://docs.rs/tokio/1.41.0"
        ));
        assert!(scope_covers(
            "https://docs.python.org/3.12/",
            "https://docs.python.org/3.12"
        ));
        assert!(scope_covers(
            "https://vite.dev/guide/",
            "https://vitejs.dev/guide/"
        ));
    }

    #[test]
    fn host_concurrency_load_rejects_oversized_and_linked_file() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let file = state.join("crawl-hosts.json");
        let url = "https://docs.example.test/guide/";

        // Sanity check: a normal regular crawl-hosts.json is read.
        std::fs::write(&file, br#"{"docs.example.test":4}"#).unwrap();
        assert_eq!(HostConcurrency::load(&state, url).remembered(), Some(4));

        // Valid JSON padded past `MAX_FILE` is rejected cleanly.
        let mut oversized = br#"{"docs.example.test":4}"#.to_vec();
        oversized.resize(footnote_core::MAX_FILE as usize + 1, b' ');
        std::fs::write(&file, &oversized).unwrap();
        assert_eq!(HostConcurrency::load(&state, url).remembered(), None);

        // Direct symlink at `crawl-hosts.json` (Unix always; best-effort on Windows).
        let outside = t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("crawl-hosts.json");
        std::fs::write(&outside_file, br#"{"docs.example.test":4}"#).unwrap();
        std::fs::remove_file(&file).unwrap();
        #[cfg(windows)]
        let file_linked = std::os::windows::fs::symlink_file(&outside_file, &file).is_ok();
        #[cfg(unix)]
        let file_linked = std::os::unix::fs::symlink(&outside_file, &file).is_ok();
        if file_linked {
            assert_eq!(HostConcurrency::load(&state, url).remembered(), None);
            std::fs::remove_file(&file).unwrap();
        }

        // Symlinked/junctioned state directory is rejected on every OS.
        let linked_state = t.path().join("linked-state");
        #[cfg(windows)]
        let dir_linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&linked_state)
            .arg(&outside)
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let dir_linked = std::os::unix::fs::symlink(&outside, &linked_state).is_ok();
        assert!(dir_linked, "failed to create linked state dir");
        assert_eq!(HostConcurrency::load(&linked_state, url).remembered(), None);
        #[cfg(windows)]
        let _ = std::fs::remove_dir(&linked_state);
        #[cfg(unix)]
        let _ = std::fs::remove_file(&linked_state);
    }

    #[test]
    fn is_same_or_inside_matches_self_and_children_not_prefix_siblings() {
        let t = tempfile::tempdir().unwrap();
        let pages = t.path().join("latest.pages");
        let child = pages.join("sub");
        let sibling = t.path().join("latest.pages-other");
        let missing = t.path().join("does-not-exist");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();

        assert!(is_same_or_inside(&pages, &pages));
        assert!(is_same_or_inside(&child, &pages));
        assert!(!is_same_or_inside(&sibling, &pages));
        assert!(!is_same_or_inside(t.path(), &pages));
        assert!(is_same_or_inside(&missing, &pages));
        assert!(is_same_or_inside(&pages, &missing));
    }

    #[test]
    fn add_keyword_refuses_linked_cached_db() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let outside = t.path().join("outside");
        let src = t.path().join("src");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.md"), "# Doc\nHello world documentation.\n").unwrap();
        let outside_db = outside.join("target.db");
        std::fs::write(&outside_db, b"external").unwrap();

        let db = cache_db_path(&state, "demo", "1.0");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let add_args = Add {
            url: None,
            from: Some(&src),
            site: Some("demo"),
            version: Some("1.0"),
            max_pages: 5,
            models: &[],
            no_embed: true,
            force: false,
        };

        #[cfg(windows)]
        let file_linked = std::os::windows::fs::symlink_file(&outside_db, &db).is_ok();
        #[cfg(unix)]
        let file_linked = std::os::unix::fs::symlink(&outside_db, &db).is_ok();
        if file_linked {
            assert!(add_keyword_with_pin(&state, &add_args, false).is_err());
            assert!(find::corpora(&state).is_empty());
            std::fs::remove_file(&db).unwrap();
        }

        // Also verify a directory junction/symlink at the db path fails closed on every OS.
        #[cfg(windows)]
        let dir_linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&db)
            .arg(&outside)
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let dir_linked = std::os::unix::fs::symlink(&outside, &db).is_ok();
        assert!(dir_linked, "failed to create linked db path");
        assert!(add_keyword_with_pin(&state, &add_args, false).is_err());
        assert!(find::corpora(&state).is_empty());
        #[cfg(windows)]
        let _ = std::fs::remove_dir(&db);
        #[cfg(unix)]
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn stale_pages_cleanup_failure_still_registers_live_db() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let src = t.path().join("local-docs");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("new.md"),
            "# New\nLiveDbRegisteredSentinel documentation paragraph.\n",
        )
        .unwrap();

        let db = cache_db_path(&state, "demo", "1.0");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        // A regular file where a directory is expected makes `remove_dir_all` fail on every OS.
        std::fs::write(db.with_extension("pages"), b"not a directory").unwrap();

        let err = add_keyword(
            &state,
            &Add {
                url: None,
                from: Some(&src),
                site: Some("demo"),
                version: Some("1.0"),
                max_pages: 5,
                models: &[],
                no_embed: true,
                force: true,
            },
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("could not remove stale crawled pages"),
            "unexpected error: {err:#}"
        );
        assert!(db.is_file(), "new db must be live");
        assert_eq!(find::corpora(&state), [db], "live db must be registered");
    }

    #[test]
    fn crawl_then_from_force_deletes_pages_skips_refresh_and_drops_old_hits() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let n = c.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/");
                let reply = if path == "/docs/" {
                    let text =
                        "ZebraQuantumOld documentation paragraph with enough text. ".repeat(4);
                    let body =
                        format!("<html><body><main><h1>Old</h1><p>{text}</p></main></body></html>");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = c.write_all(reply.as_bytes());
            }
        });

        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let url = format!("http://127.0.0.1:{port}/docs/");
        let crawled = add_keyword(
            &state,
            &Add {
                url: Some(&url),
                from: None,
                site: Some("demo"),
                version: Some("1.0"),
                max_pages: 5,
                models: &[],
                no_embed: true,
                force: false,
            },
        )
        .unwrap();
        let db = PathBuf::from(crawled["db"].as_str().unwrap());
        let pages_dir = db.with_extension("pages");
        assert!(pages_dir.join("refresh.json").is_file());

        let local_src = t.path().join("local-docs");
        std::fs::create_dir_all(&local_src).unwrap();
        std::fs::write(
            local_src.join("new.md"),
            "# New\nMangoOrbitNew documentation paragraph with enough words.\n",
        )
        .unwrap();

        add_keyword(
            &state,
            &Add {
                url: None,
                from: Some(&local_src),
                site: Some("demo"),
                version: Some("1.0"),
                max_pages: 5,
                models: &[],
                no_embed: true,
                force: true,
            },
        )
        .unwrap();

        assert!(
            !pages_dir.exists(),
            "stale .pages dir must be deleted after --from --force"
        );
        let refreshed = crate::refresh::run(
            &state,
            Some("demo"),
            &crate::refresh::TokenDiff::default(),
            &Add {
                url: None,
                from: None,
                site: Some("demo"),
                version: Some("1.0"),
                max_pages: 5,
                models: &[],
                no_embed: true,
                force: false,
            },
            None,
        )
        .unwrap();
        assert!(
            refreshed["refreshed"][0]["skipped"].is_string(),
            "expected skipped after --from --force, got {refreshed}"
        );
        let c = crate::app::open(&db, true).unwrap();
        let old_hits =
            footnote_search::store::search(&c, "ZebraQuantumOld", 5, &Default::default()).unwrap();
        assert!(
            old_hits["results"].as_array().unwrap().is_empty(),
            "old crawled page must not be searchable: {old_hits}"
        );
        let new_hits =
            footnote_search::store::search(&c, "MangoOrbitNew", 5, &Default::default()).unwrap();
        assert!(
            !new_hits["results"].as_array().unwrap().is_empty(),
            "new local page must be searchable: {new_hits}"
        );
    }

    #[test]
    fn from_pages_dir_never_deletes_its_own_source() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let db = cache_db_path(&state, "demo", "1.0");
        let pages_dir = db.with_extension("pages");
        std::fs::create_dir_all(&pages_dir).unwrap();
        std::fs::write(
            pages_dir.join("a.md"),
            "# Kept\nKeptSourceSentinel documentation paragraph.\n",
        )
        .unwrap();

        add_keyword(
            &state,
            &Add {
                url: None,
                from: Some(&pages_dir),
                site: Some("demo"),
                version: Some("1.0"),
                max_pages: 5,
                models: &[],
                no_embed: true,
                force: true,
            },
        )
        .unwrap();

        assert!(
            pages_dir.join("a.md").is_file(),
            "--from <version>.pages must never delete its own source"
        );
    }
}
