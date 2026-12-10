use super::{
    Job, Path, PathBuf, Result, Value, bail, cache_db_path, crawl, embed_todo, ensure, entries,
    find, index, jobs, json, now_with_queue, recover_interrupted_swap, remove_sqlite_files,
    rollback_part_and_pages, safe, status_with_total,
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

/// Whether `library.auto_docs` is enabled (default `true`, #633).
#[cfg(feature = "code")]
pub(crate) fn auto_enabled(state: &Path) -> bool {
    footnote_core::config::product_settings(state, "library")
        .ok()
        .and_then(|v| v["auto_docs"].as_bool())
        .unwrap_or(true)
}

/// Whether web doc crawling is enabled (`library.crawler_enabled`, default `true`, #135).
pub fn crawler_enabled(state: &Path) -> bool {
    footnote_core::config::product_settings(state, "library")
        .ok()
        .and_then(|v| v["crawler_enabled"].as_bool())
        .unwrap_or(true)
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
    if db.is_file() && !a.force {
        find::register(state, &db)?;
        return Ok(json!({"site": site, "version": version, "db": db, "reused": true}));
    }
    // One job spans the whole build, crawl to rename (#425): while it runs, `docs reindex` refuses this site and the
    // Library's Build index stays off, until the new database and its index are in place. A folder (`--from`) gets one too.
    let unit = if a.url.is_some() { "pages" } else { "files" };
    let mut job = Job::start(state, "docs.crawl", &site, unit).ok();
    let res = (|| -> Result<Value> {
        if let Some(parent) = db.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Crawl/build beside the final paths and swap at the end, so a failed run (including `--force`) leaves existing data intact.
        let part = db.with_extension("db.part");
        // Before anything is cleared: a run killed mid-swap left the only copy of the old pages at `pages.old` (#622).
        recover_interrupted_swap(
            &part,
            &db.with_extension("pages"),
            &db.with_extension("pages.old"),
        );
        remove_sqlite_files(&part);
        // An index an earlier run left at the `.part` name describes another database (#422): removed under its lock.
        let _ = crate::lexical::remove_orphan(&part);
        // The crawled pages stay beside the database: `docs refresh` re-checks them and re-indexes only what changed.
        let pages = db.with_extension("pages");
        let pages_part = db.with_extension("pages.part");
        let pages_old = db.with_extension("pages.old");
        let _ = std::fs::remove_dir_all(&pages_part);
        let _ = std::fs::remove_dir_all(&pages_old);
        let mut had_pages = false;
        let mut crawl_quarantined = 0u64;
        let mut crawl_quarantined_pages = Value::Null;
        let folder = match (a.url, a.from) {
            (Some(u), _) => {
                let hosts_file = state.join("crawl-hosts.json");
                let mut hosts: serde_json::Map<String, Value> =
                    std::fs::read_to_string(&hosts_file)
                        .ok()
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default();
                let host = url::Url::parse(u)
                    .ok()
                    .and_then(|parsed| parsed.host_str().map(str::to_string))
                    .unwrap_or_default();
                let remembered = hosts.get(&host).and_then(Value::as_u64).map(|n| n as usize);
                let options = crawl::Options {
                    start: u,
                    max_pages: a.max_pages,
                    exclude: None,
                    concurrency: remembered.unwrap_or(2),
                    pin_host,
                    allowed_hosts: None,
                };
                let res = crawl::crawl(&pages_part, &options, &mut |done, total| {
                    if let Some(j) = job.as_mut() {
                        j.progress(done, Some(total));
                    }
                });
                let report = res?;
                crawl_quarantined = report["quarantined"].as_u64().unwrap_or(0);
                crawl_quarantined_pages = report["quarantined_pages"].clone();
                if report["pages"].as_u64().unwrap_or(0) == 0 {
                    if crawl_quarantined > 0 {
                        let _ = std::fs::remove_dir_all(&pages_part);
                        let unit = if crawl_quarantined == 1 {
                            "page"
                        } else {
                            "pages"
                        };
                        bail!(
                            "{crawl_quarantined} {unit} quarantined; no safe pages left to index"
                        );
                    }
                    if let Some(empty) = report["empty_pages"].as_u64()
                        && empty > 0
                    {
                        let _ = std::fs::remove_dir_all(&pages_part);
                        let unit = if empty == 1 { "page" } else { "pages" };
                        bail!("{empty} {unit}, no text: the site may need JavaScript");
                    }
                }
                if let (false, Some(n)) = (host.is_empty(), report["concurrency"].as_u64()) {
                    hosts.insert(host, json!(n));
                    let _ = std::fs::write(&hosts_file, Value::Object(hosts).to_string());
                }
                had_pages = pages.exists();
                // Marks the swap as unfinished until `swap_in` renames it away, so a crash from here on is recoverable (#622).
                std::fs::File::create(&part)?;
                if had_pages {
                    std::fs::rename(&pages, &pages_old)?;
                }
                if let Err(e) = std::fs::rename(&pages_part, &pages) {
                    if had_pages {
                        let _ = std::fs::rename(&pages_old, &pages);
                    }
                    return Err(e.into());
                }
                pages.clone()
            }
            (None, Some(f)) => f.to_path_buf(),
            (None, None) => bail!("give a start URL or --from <folder>"),
        };
        let built = (|| {
            let mut c = crate::app::open(&part, true)?;
            // Before its index exists, so the index of the version this one replaces never reads as this one's (#286).
            crate::lexical::assign_identity(&c)?;
            let report = index(
                &mut c,
                &folder,
                std::slice::from_ref(&folder),
                100_000,
                2_048,
                &mut |_, _| {},
            )?;
            // A failure only means searches fall back to FTS5, as for `index`.
            let _ = crate::lexical::sync(&c);
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;")?;
            Ok::<_, anyhow::Error>(report)
        })();
        // An unreachable site or empty folder must not be cached as an empty corpus that later reads as ready.
        let built = built.and_then(|r| {
            ensure!(
                r["indexed"].as_u64().unwrap_or(0) > 0,
                "no pages found to index"
            );
            Ok(r)
        });
        let report = match built {
            Ok(r) => r,
            Err(e) => {
                rollback_part_and_pages(&part, &pages, &pages_old, a.url.is_some(), had_pages);
                return Err(e);
            }
        };
        // The lexical index was built beside `<db>.part` and moves with it, or the next search would build it inline (#421,
        // #422). The earlier version's index goes first, and the swap stops if it cannot (#286).
        if let Err(e) = crate::lexical::swap_in(&part, &db) {
            rollback_part_and_pages(&part, &pages, &pages_old, a.url.is_some(), had_pages);
            return Err(e);
        }
        if a.url.is_some() {
            let _ = std::fs::remove_dir_all(&pages_old);
        }
        find::register(state, &db)?;
        let mut out = json!({
            "site": site,
            "version": version,
            "db": db,
            "reused": false,
            "quarantined": crawl_quarantined,
            "index": report
        });
        if crawl_quarantined > 0 {
            out["quarantined_pages"] = crawl_quarantined_pages;
        }
        Ok(out)
    })();
    if let Some(j) = job {
        j.finish(&res);
    }
    res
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
