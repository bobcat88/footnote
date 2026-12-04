//! `footnote docs`: one documentation index per site and version on this machine, shared by every project.
//!
//! A corpus is searchable once its keyword index is built. Embeddings are computed afterwards by a detached `docs embed`
//! worker (one `docs.embed` job per library, smallest first) and search upgrades to hybrid by itself when the vectors are
//! committed. Embedding commits in batches: a crash leaves the keyword corpus intact with the batches already embedded, and
//! re-running `docs add` resumes from there.
//! Layout: `<state>/docs/<site>/<version>.db`, each registered in the corpora list so Search finds it.
//! Old-version rule: a new version is added beside the old ones and nothing is deleted on its own; `docs prune` deletes,
//! per site, every version older than the newest (numbers compare as numbers, so 10.0 > 9.2; any non-numeric version such
//! as `latest` counts as newer than every numeric one).
use crate::find;
use anyhow::{Context, Result, bail, ensure};
use footnote_core::jobs::{self, Job};
use footnote_library::{crawl, index};
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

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
fn parts(v: &str) -> Vec<(bool, u64, String)> {
    v.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .map(|p| match p.parse::<u64>() {
            Ok(n) => (false, n, String::new()),
            Err(_) => (true, 0, p.to_string()),
        })
        .collect()
}

fn compare(a: &str, b: &str) -> Ordering {
    parts(a).cmp(&parts(b))
}

fn root(state: &Path) -> PathBuf {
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
    out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| compare(&a.1, &b.1)));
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
fn import_rank(url: &str, library: Option<&str>, counts: &[((&str, String), usize)]) -> usize {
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

/// Whether background document embedding is paused (`library.embed_paused`, #632).
pub fn is_paused(state: &Path) -> bool {
    footnote_core::config::product_settings(state, "library")
        .ok()
        .and_then(|v| v["embed_paused"].as_bool())
        .unwrap_or(false)
}

/// Configured CPU effort for background document embedding (`library.embed_effort`, default `medium`, #632).
pub(crate) fn effort(state: &Path) -> crate::cores::Effort {
    let raw = footnote_core::config::product_settings(state, "library")
        .ok()
        .and_then(|v| v["embed_effort"].as_str().map(String::from))
        .unwrap_or_else(|| "medium".to_string());
    crate::cores::Effort::parse(&raw)
}

/// `footnote docs pause`: stop background document embedding after the batch in flight (#632).
pub fn pause(state: &Path) -> Result<Value> {
    footnote_core::config::set(state, "library.embed_paused", "true")?;
    Ok(json!({"paused": true}))
}

/// `footnote docs resume`: clear `library.embed_paused` and wake the background worker for queued or unfinished libraries (#632).
pub fn resume(state: &Path, models: &[PathBuf]) -> Result<Value> {
    footnote_core::config::set(state, "library.embed_paused", "false")?;
    let embedding = wake_with(state, models)?;
    Ok(json!({"paused": false, "embedding": embedding}))
}

/// Wake a background embedding worker for any queued or keyword-only cached doc sites when not paused.
pub fn wake(state: &Path) -> Result<Value> {
    wake_with(state, &[])
}

fn wake_with(state: &Path, models: &[PathBuf]) -> Result<Value> {
    if is_paused(state) {
        return Ok(json!("paused"));
    }
    let cur = now_with_queue(state, false);
    let mut seen = std::collections::HashSet::new();
    let mut candidates: Vec<(usize, PathBuf)> = Vec::new();
    for (rank, db) in read_queue(state) {
        if db.is_file() && seen.insert(db.clone()) {
            candidates.push((rank, db));
        }
    }
    for (_, _, db) in entries(state) {
        if seen.insert(db.clone()) {
            candidates.push((0, db));
        }
    }
    let todo: Vec<(std::cmp::Reverse<usize>, i64, PathBuf)> = candidates
        .into_iter()
        .filter_map(|(rank, db)| {
            let (st, chunks) = status_with_total(&db, &cur, true);
            (st.0 == "keyword-only").then_some((std::cmp::Reverse(rank), chunks, db))
        })
        .collect();
    if todo.is_empty() {
        return Ok(json!("nothing to embed"));
    }
    embed_todo(
        state,
        todo,
        &Add {
            url: None,
            from: None,
            site: None,
            version: None,
            max_pages: 0,
            models,
            no_embed: false,
            force: false,
        },
    )
}

/// A library's state with its `(done, total)` or `(position, total)` detail.
type Status = (&'static str, Option<(u64, u64)>);

/// The jobs and the embedding queue, read once per command.
struct Now {
    jobs: Vec<Value>,
    queue: Vec<PathBuf>,
}

fn now_with_queue(state: &Path, order_queue: bool) -> Now {
    let jobs = jobs::list(state)
        .ok()
        .and_then(|v| v["jobs"].as_array().cloned())
        .unwrap_or_default();
    let running_dbs: Vec<PathBuf> = jobs
        .iter()
        .filter(|j| j["kind"] == "docs.embed" && j["state"] == "running")
        .filter_map(|j| j["label"].as_str().map(PathBuf::from))
        .collect();
    let queue = if running_dbs.is_empty() {
        Vec::new()
    } else if order_queue {
        ordered_queue(state)
            .into_iter()
            .filter(|db| !running_dbs.iter().any(|r| r == db))
            .collect()
    } else {
        read_queue(state)
            .into_iter()
            .map(|(_, db)| db)
            .filter(|db| !running_dbs.iter().any(|r| r == db))
            .collect()
    };
    Now { jobs, queue }
}

fn now(state: &Path) -> Now {
    now_with_queue(state, true)
}

/// "embedding" with `(done, total)` while a live `docs.embed` job holds the database, "queued" with `(position, total)`
/// while it waits for the live worker, "ready" once every chunk has a vector, otherwise "keyword-only" (a corpus whose worker
/// died is keyword-only again, with the n/m already committed; its job shows as interrupted).
fn status(db: &Path, now: &Now) -> Status {
    status_with_total(db, now, false).0
}

/// `status`, and with `want_total` the number of chunks in the database (as `chunk_count`, 0 when the database was not opened),
/// read in the same open.
fn status_with_total(db: &Path, now: &Now, want_total: bool) -> (Status, i64) {
    status_with_conn(db, now, None, want_total)
}

fn status_with_conn(
    db: &Path,
    now: &Now,
    conn: Option<&rusqlite::Connection>,
    want_total: bool,
) -> (Status, i64) {
    let label = db.to_string_lossy();
    let running = |j: &&Value| j["kind"] == "docs.embed" && j["state"] == "running";
    if let Some(j) = now
        .jobs
        .iter()
        .filter(running)
        .find(|j| j["label"] == label.as_ref())
    {
        let n = |k: &str| j[k].as_u64().unwrap_or(0);
        return (("embedding", Some((n("done"), n("total")))), 0);
    }
    // shortcut: "a docs.embed job is running" stands for "the worker is alive"; between two libraries this reads
    // keyword-only for an instant. Upgrade if the Library list ever flickers.
    if let Some(pos) = now.queue.iter().position(|q| q == db)
        && now.jobs.iter().any(|j| running(&j))
    {
        return (
            ("queued", Some((pos as u64 + 1, now.queue.len() as u64))),
            0,
        );
    }
    let opened;
    let c = match conn {
        Some(c) => c,
        None => {
            let Ok(c) = crate::app::open(db, false) else {
                return (("keyword-only", None), 0);
            };
            opened = c;
            &opened
        }
    };
    let (chunks, embedded, total): (i64, i64, i64) = c
        .query_row(
            if want_total {
                "SELECT \
                    (SELECT count(*) FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed'), \
                    (SELECT coalesce(max(n),0) FROM (SELECT count(*) n FROM embeddings WHERE kind='chunk' GROUP BY model)), \
                    (SELECT count(*) FROM chunks)"
            } else {
                "SELECT \
                    (SELECT count(*) FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed'), \
                    (SELECT coalesce(max(n),0) FROM (SELECT count(*) n FROM embeddings WHERE kind='chunk' GROUP BY model)), \
                    0"
            },
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap_or((0, 0, 0));
    let state = if embedded >= chunks {
        ("ready", None)
    } else if embedded > 0 {
        // A killed worker's batches are committed: show the real n/m, the next run resumes there.
        ("keyword-only", Some((embedded as u64, chunks as u64)))
    } else {
        ("keyword-only", None)
    };
    (state, total)
}

/// Whether the cached corpus at `db` has every vector.
#[cfg(feature = "code")]
pub(crate) fn is_ready(state: &Path, db: &Path) -> bool {
    status(db, &now(state)).0 == "ready"
}

fn chunk_count(db: &Path) -> i64 {
    crate::app::open(db, false)
        .ok()
        .and_then(|c| {
            c.query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))
                .ok()
        })
        .unwrap_or(0)
}

/// Start one detached worker for the keyword-only corpora among `dbs`, smallest first so a big one never holds up the rest.
pub(crate) fn embed_missing(state: &Path, dbs: &[PathBuf], a: &Add) -> Result<Value> {
    let ranked: Vec<(usize, PathBuf)> = dbs.iter().map(|d| (0, d.clone())).collect();
    embed_ranked(state, &ranked, a)
}

/// Like `embed_missing`, most-imported library first, smallest first among equals.
fn embed_ranked(state: &Path, dbs: &[(usize, PathBuf)], a: &Add) -> Result<Value> {
    if a.no_embed {
        return Ok(json!("skipped (--no-embed)"));
    }
    let cur = now_with_queue(state, false);
    let todo: Vec<(std::cmp::Reverse<usize>, i64, PathBuf)> = dbs
        .iter()
        .filter_map(|(n, d)| {
            let (st, chunks) = status_with_total(d, &cur, true);
            (st.0 == "keyword-only").then_some((std::cmp::Reverse(*n), chunks, d.clone()))
        })
        .collect();
    embed_todo(state, todo, a)
}

fn embed_todo(
    state: &Path,
    mut todo: Vec<(std::cmp::Reverse<usize>, i64, PathBuf)>,
    a: &Add,
) -> Result<Value> {
    if a.no_embed {
        return Ok(json!("skipped (--no-embed)"));
    }
    if todo.is_empty() {
        return Ok(json!("nothing to embed"));
    }
    let models: Vec<PathBuf> = if a.models.is_empty() {
        crate::models::in_use(state)?
            .into_iter()
            .map(PathBuf::from)
            .collect()
    } else {
        a.models.to_vec()
    };
    if models.is_empty() {
        return Ok(json!(
            "no embedding models selected: keyword search only (`footnote models install`, `footnote models use`)"
        ));
    }
    todo.sort();
    // The live worker, if any, picks these up; otherwise the one started here drains the whole queue.
    enqueue(state, todo.iter().map(|(n, _, d)| (n.0, d.clone())))?;
    if is_paused(state) {
        return Ok(
            json!({"queued": todo.len(), "paused": true, "note": "embedding is paused (`footnote docs resume` continues where it stopped)"}),
        );
    }
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["docs", "embed"]);
    for m in &models {
        cmd.arg("--model").arg(m);
    }
    #[cfg(feature = "memory")]
    crate::hook::spawn_background(&mut cmd)?;
    #[cfg(not(feature = "memory"))]
    {
        use std::process::Stdio;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    Ok(
        json!({"started": todo.len(), "note": "search answers by keywords now and upgrades to hybrid as each library finishes; progress in `footnote jobs`"}),
    )
}

/// The machine-wide embedding queue (#628): one `<import rank>TAB<db>` line per library waiting for vectors.
fn with_queue<T>(state: &Path, f: impl FnOnce(&mut Vec<(usize, PathBuf)>) -> T) -> Result<T> {
    use std::io::{Read, Seek, Write};
    std::fs::create_dir_all(root(state))?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root(state).join("embed-queue"))?;
    file.lock()?; // released when `file` drops
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let mut q: Vec<(usize, PathBuf)> = text
        .lines()
        .filter_map(|l| {
            let (rank, db) = l.split_once('\t')?;
            Some((rank.parse().ok()?, PathBuf::from(db)))
        })
        .collect();
    let before = q.clone();
    let out = f(&mut q);
    if q != before {
        let body: String = q
            .iter()
            .map(|(r, d)| format!("{r}\t{}\n", d.display()))
            .collect();
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(body.as_bytes())?;
    }
    Ok(out)
}

fn enqueue(state: &Path, dbs: impl IntoIterator<Item = (usize, PathBuf)>) -> Result<()> {
    with_queue(state, |q| {
        for (rank, db) in dbs {
            if !q.iter().any(|e| e.1 == db) {
                q.push((rank, db));
            }
        }
    })
}

fn read_queue(state: &Path) -> Vec<(usize, PathBuf)> {
    with_queue(state, |q| q.clone()).unwrap_or_default()
}

/// The next library to embed: most-imported first, then the fewest chunks.
fn pick(q: &[(usize, PathBuf)], mut size: impl FnMut(&Path) -> i64) -> Option<PathBuf> {
    q.iter()
        .min_by_key(|(rank, db)| (std::cmp::Reverse(*rank), size(db)))
        .map(|e| e.1.clone())
}

/// Open `db` once to read both total chunks (for queue sort) and remaining unembedded chunks (for ETA).
fn queue_counts(db: &Path) -> (i64, u64) {
    let Ok(c) = crate::app::open(db, false) else {
        return (0, 0);
    };
    c.query_row(
        "SELECT \
            (SELECT count(*) FROM chunks), \
            (SELECT count(*) FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed'), \
            (SELECT coalesce(max(n),0) FROM (SELECT count(*) n FROM embeddings WHERE kind='chunk' GROUP BY model))",
        [],
        |r| {
            let total: i64 = r.get(0)?;
            let indexed: i64 = r.get(1)?;
            let embedded: i64 = r.get(2)?;
            Ok((total, (indexed - embedded).max(0) as u64))
        },
    )
    .unwrap_or((0, 0))
}

fn ordered_queue_with(state: &Path, size: impl Fn(&Path) -> i64) -> Vec<PathBuf> {
    let q = read_queue(state);
    let mut items: Vec<(usize, i64, PathBuf)> = q
        .into_iter()
        .map(|(rank, db)| (rank, size(&db), db))
        .collect();
    items.sort_by_key(|(rank, chunks, _)| (std::cmp::Reverse(*rank), *chunks));
    items.into_iter().map(|(_, _, db)| db).collect()
}

/// The embedding queue in the exact order `pick` will drain it, releasing the queue lock before SQLite opens.
fn ordered_queue(state: &Path) -> Vec<PathBuf> {
    ordered_queue_with(state, chunk_count)
}

fn format_eta(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn site_version(state: &Path, db: &Path) -> (String, String) {
    if let Ok(rel) = db.strip_prefix(root(state)) {
        let mut comps = rel.components();
        let site = comps
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        let version = comps
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        let version = version.strip_suffix(".db").unwrap_or(&version).to_string();
        if !site.is_empty() && !version.is_empty() {
            return (site, version);
        }
    }
    let name = db
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    (name, String::new())
}

fn measured_rate(jobs: &[Value]) -> Option<f64> {
    let rate_of = |j: &Value| -> Option<f64> {
        let done = j["done"].as_u64()?;
        let started = j["started"].as_u64()?;
        let updated = j["updated"].as_u64()?;
        if done == 0 || updated <= started {
            return None;
        }
        let secs = (updated - started) as f64 / 1000.0;
        (secs > 0.0).then_some(done as f64 / secs)
    };
    jobs.iter()
        .filter(|j| j["kind"] == "docs.embed" && j["state"] == "running")
        .find_map(rate_of)
        .or_else(|| {
            jobs.iter()
                .filter(|j| {
                    j["kind"] == "docs.embed"
                        && matches!(j["state"].as_str(), Some("done" | "cancelled"))
                })
                .find_map(rate_of)
        })
}

/// Add measured `chunks_per_sec`, ETA, and `embed_queue` positions/ETAs to `footnote jobs` output.
pub fn attach_embed_queue(state: &Path, jobs_out: &mut Value) {
    attach_embed_queue_with(state, jobs_out, queue_counts);
}

fn attach_embed_queue_with(
    state: &Path,
    jobs_out: &mut Value,
    counts: impl Fn(&Path) -> (i64, u64),
) {
    let rate = jobs_out["jobs"].as_array().and_then(|j| measured_rate(j));
    let mut running_dbs = Vec::new();
    let mut running_remaining = 0u64;
    if let Some(jobs) = jobs_out["jobs"].as_array_mut() {
        for j in jobs.iter_mut() {
            if j["kind"] == "docs.embed" && j["state"] == "running" {
                if let Some(label) = j["label"].as_str() {
                    running_dbs.push(PathBuf::from(label));
                }
                let done = j["done"].as_u64().unwrap_or(0);
                let total = j["total"].as_u64().unwrap_or(0);
                let rem = total.saturating_sub(done);
                running_remaining += rem;
                if let Some(r) = rate
                    && r > 0.0
                    && total > 0
                {
                    let eta_s = (rem as f64 / r).ceil() as u64;
                    j["chunks_per_sec"] = json!((r * 10.0).round() / 10.0);
                    j["eta_seconds"] = json!(eta_s);
                    j["eta"] = json!(format_eta(eta_s));
                }
            }
        }
    }
    let mut waiting: Vec<(usize, i64, u64, PathBuf)> = read_queue(state)
        .into_iter()
        .filter(|(_, db)| !running_dbs.iter().any(|r| r == db))
        .map(|(rank, db)| {
            let (total, unembedded) = counts(&db);
            (rank, total, unembedded, db)
        })
        .collect();
    waiting.sort_by_key(|(rank, total, _, _)| (std::cmp::Reverse(*rank), *total));
    let queue_total = waiting.len();
    let mut cum_chunks = running_remaining;
    let queue_rows: Vec<Value> = waiting
        .into_iter()
        .enumerate()
        .map(|(i, (_, _, chunks, db))| {
            let pos = i + 1;
            cum_chunks += chunks;
            let (site, version) = site_version(state, &db);
            let mut row = json!({
                "id": if version.is_empty() { site.clone() } else { format!("{site}/{version}") },
                "site": site,
                "version": version,
                "db": db,
                "status": format!("queued {pos}/{queue_total}"),
                "queue_position": pos,
                "queue_total": queue_total,
                "chunks": chunks,
            });
            if let Some(r) = rate
                && r > 0.0
            {
                let eta_s = (cum_chunks as f64 / r).ceil() as u64;
                row["eta_seconds"] = json!(eta_s);
                row["eta"] = json!(format_eta(eta_s));
            }
            row
        })
        .collect();
    if let Some(r) = rate
        && r > 0.0
    {
        jobs_out["chunks_per_sec"] = json!((r * 10.0).round() / 10.0);
    }
    jobs_out["embed_queue"] = json!(queue_rows);
}

fn matches_target(state: &Path, db: &Path, target: &str) -> bool {
    if db.to_string_lossy() == target {
        return true;
    }
    let (site, version) = site_version(state, db);
    target == site || (!version.is_empty() && target == format!("{site}/{version}"))
}

/// Cancel a running `docs.embed` job or drop a queued library from `embed-queue`, keeping its keyword index intact.
pub fn cancel_job(state: &Path, id: &str) -> Result<Value> {
    let jobs = jobs::list(state)
        .ok()
        .and_then(|v| v["jobs"].as_array().cloned())
        .unwrap_or_default();
    if let Some(j) = jobs.iter().find(|j| {
        j["kind"] == "docs.embed"
            && j["state"] == "running"
            && (j["id"].as_str() == Some(id)
                || j["label"]
                    .as_str()
                    .is_some_and(|l| matches_target(state, Path::new(l), id)))
    }) {
        let job_id = j["id"].as_str().unwrap_or_default();
        let db = PathBuf::from(j["label"].as_str().unwrap_or_default());
        crate::state::ensure_private_dir(&state.join("jobs"))?;
        let cancel = jobs::cancel_path(state, job_id).context("invalid job id")?;
        std::fs::write(cancel, b"1")?;
        with_queue(state, |q| q.retain(|e| e.1 != db))?;
        return Ok(json!({"cancelled": true, "id": job_id, "db": db, "was": "running"}));
    }
    let removed = with_queue(state, |q| {
        let before = q.len();
        let mut dropped = Vec::new();
        q.retain(|e| {
            if matches_target(state, &e.1, id) {
                dropped.push(e.1.clone());
                false
            } else {
                true
            }
        });
        (before - q.len(), dropped)
    })?;
    if removed.0 > 0 {
        return Ok(
            json!({"cancelled": true, "db": removed.1.first(), "removed": removed.1, "was": "queued"}),
        );
    }
    bail!("no running or queued embedding job matching '{id}'")
}

/// Drop one or more libraries from the embedding queue (or cancel them if running), keeping keyword search working.
pub fn skip_embed(state: &Path, names: &[String]) -> Result<Value> {
    let mut skipped = Vec::new();
    for name in names {
        skipped.push(cancel_job(state, name)?);
    }
    Ok(json!({"skipped": skipped}))
}

/// The detached worker: `dbs` join the queue, then whichever worker holds `embed.lock` drains it one library at a time,
/// applying the configured CPU effort (`low`, `medium`, `high`). A library leaves the queue once its run ends, so a crash
/// or `docs pause` resumes from the committed batches on the next run. A worker that finds the lock taken exits: the holder
/// takes its libraries.
pub fn embed(state: &Path, dbs: &[PathBuf], models: &[PathBuf]) -> Result<Value> {
    enqueue(state, dbs.iter().map(|d| (0, d.clone())))?;
    if is_paused(state) {
        return Ok(json!({"paused": true, "embedded": []}));
    }
    // This process embeds documents in bulk: a build with a GPU backend may use it (#657); the CPU path is the fallback.
    footnote_search::device::allow_gpu_for_bulk();
    let lock = std::fs::File::create(root(state).join("embed.lock"))?;
    let mut done = Vec::new();
    let mut current_effort = None;
    loop {
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => break,
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let mut paused = false;
        let mut chunk_counts: std::collections::HashMap<PathBuf, i64> =
            std::collections::HashMap::new();
        while let Some(db) = pick(&read_queue(state), |p| {
            *chunk_counts
                .entry(p.to_path_buf())
                .or_insert_with(|| chunk_count(p))
        }) {
            if is_paused(state) {
                paused = true;
                break;
            }
            let out = embed_one(state, &db, models, &mut current_effort);
            let stopped_for_pause = out["paused"] == true;
            done.push(out);
            if stopped_for_pause {
                paused = true;
                break;
            }
            with_queue(state, |q| q.retain(|e| e.1 != db))?;
        }
        lock.unlock()?;
        if paused || is_paused(state) {
            return Ok(json!({"paused": true, "embedded": done}));
        }
        // A library queued after the last pick found the lock taken and its worker left: take it now.
        if with_queue(state, |q| q.is_empty())? {
            break;
        }
    }
    Ok(json!({"embedded": done}))
}

fn embed_one(
    state: &Path,
    db: &Path,
    models: &[PathBuf],
    current_effort: &mut Option<crate::cores::Effort>,
) -> Value {
    let Ok(mut job) = Job::start(state, "docs.embed", &db.to_string_lossy(), "chunks") else {
        return json!({"db": db, "ok": false});
    };
    let job_id = job.id().to_string();
    let mut total = 0;
    let mut paused = false;
    let mut cancelled = false;
    let r = (|| {
        anyhow::ensure!(
            db.is_file(),
            "docs database no longer exists: {}",
            db.display()
        );
        let mut c = crate::app::open(db, true)?;
        footnote_search::semantic::rebuild_while_in_state(&mut c, models, state, &mut |d, t| {
            total = t as u64;
            job.progress(d as u64, Some(total));
            let want = effort(state);
            if *current_effort != Some(want) {
                let prev = current_effort.replace(want);
                crate::cores::apply(want);
                if prev.is_some() {
                    footnote_search::semantic::unload();
                }
            }
            if jobs::is_cancelled(state, &job_id) {
                cancelled = true;
                return false;
            }
            if is_paused(state) {
                paused = true;
                return false;
            }
            true
        })
    })();
    if cancelled {
        job.cancel();
        jobs::clear_cancel(state, &job_id);
        return json!({"db": db, "ok": false, "cancelled": true});
    }
    if r.is_ok() && !paused {
        job.progress(total, Some(total)); // the throttled writes may stop short of the end
    }
    job.finish(&r);
    crate::status::note_embed_device(state);
    let mut out = json!({"db": db, "ok": r.is_ok(), "device": footnote_search::device::used()});
    if let Ok(ref rep) = r {
        out["embedded"] = rep["embedded"].clone();
        out["cache_hits"] = rep["cache_hits"].clone();
        out["cache_misses"] = rep["cache_misses"].clone();
    }
    if paused {
        out["paused"] = json!(true);
    }
    out
}

fn add_keyword(state: &Path, a: &Add) -> Result<Value> {
    add_keyword_with_pin(state, a, false)
}

fn add_keyword_with_pin(state: &Path, a: &Add, pin_host: bool) -> Result<Value> {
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

/// Cache path for a site and version that the caller has already validated.
pub(crate) fn cache_db_path(state: &Path, site: &str, version: &str) -> PathBuf {
    root(state).join(site).join(format!("{version}.db"))
}

type ProjectLibs = Vec<(String, Vec<(String, String)>)>;

/// Each registered project's name and manifest libraries, read in parallel.
#[cfg(all(feature = "memory", feature = "code"))]
fn project_libs(state: &Path) -> Option<ProjectLibs> {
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
    Some(std::thread::scope(|s| {
        let runs: Vec<_> = roots
            .iter()
            .map(|(name, root)| s.spawn(move || (name.clone(), crate::stack::manifest_libs(root))))
            .collect();
        runs.into_iter().filter_map(|h| h.join().ok()).collect()
    }))
}

#[cfg(not(all(feature = "memory", feature = "code")))]
fn project_libs(_: &Path) -> Option<ProjectLibs> {
    None
}

const GENERIC_DOC_TOKENS: &[&str] = &[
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

fn site_tokens(s: &str) -> Vec<String> {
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

fn lang_ecosystem(t: &str) -> Option<&'static str> {
    match t {
        "rust" => Some("cargo"),
        "python" => Some("pypi"),
        "go" | "golang" => Some("go"),
        "node" | "javascript" | "typescript" => Some("npm"),
        _ => None,
    }
}

fn within(a: &[String], b: &[String]) -> bool {
    !a.is_empty() && a.iter().all(|t| b.contains(t))
}

struct SiteMatcher {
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
    fn direct_eco_tokens<'a>(&self, libs: &'a [(&str, Vec<String>)]) -> Option<&'a str> {
        libs.iter()
            .find(|(e, lib_t)| {
                self.keyword.is_none_or(|k| k == *e)
                    && (within(lib_t, &self.site_t) || within(&self.site_t, lib_t))
            })
            .map(|(e, _)| *e)
    }

    #[must_use]
    fn matches_generic_tokens(&self, libs: &[(&str, Vec<String>)]) -> bool {
        self.generic_lang_doc
            && self
                .keyword
                .is_some_and(|k| libs.iter().any(|(e, _)| *e == k))
    }

    #[must_use]
    fn direct_eco<'a>(&self, libs: &'a [(String, String)]) -> Option<&'a str> {
        libs.iter()
            .find(|(e, n)| {
                let lib_t = site_tokens(n);
                self.keyword.is_none_or(|k| k == e)
                    && (within(&lib_t, &self.site_t) || within(&self.site_t, &lib_t))
            })
            .map(|(e, _)| e.as_str())
    }

    #[must_use]
    fn matches_generic(&self, libs: &[(String, String)]) -> bool {
        self.generic_lang_doc
            && self
                .keyword
                .is_some_and(|k| libs.iter().any(|(e, _)| e == k))
    }
}

type TokenizedProject<'a> = (&'a str, Vec<(&'a str, Vec<String>)>);

fn usage_tokenized(site: &str, projects: &[TokenizedProject<'_>]) -> (Option<String>, Vec<String>) {
    let matcher = SiteMatcher::new(site);
    let (mut eco, mut users) = (matcher.keyword.map(str::to_string), Vec::new());
    for (name, libs) in projects {
        if let Some(e) = matcher.direct_eco_tokens(libs) {
            eco.get_or_insert_with(|| e.to_string());
            users.push((*name).to_string());
        }
    }
    if users.is_empty() && matcher.generic_lang_doc {
        users = projects
            .iter()
            .filter(|(_, libs)| matcher.matches_generic_tokens(libs))
            .map(|(n, _)| (*n).to_string())
            .collect();
    }
    (eco, users)
}

/// A docs site's ecosystem (`cargo`, `npm`, `pypi`, `go`) and the projects whose manifests name it. Language docs
/// (`rust-book`, `python`) count as used by every project in that language. shortcut: matched on name tokens, not on
/// the site's URL; upgrade when #305 stores the URL per library.
#[cfg_attr(not(test), allow(dead_code))]
fn usage(
    site: &str,
    projects: &[(String, Vec<(String, String)>)],
) -> (Option<String>, Vec<String>) {
    let matcher = SiteMatcher::new(site);
    let (mut eco, mut users) = (matcher.keyword.map(str::to_string), Vec::new());
    for (name, libs) in projects {
        if let Some(e) = matcher.direct_eco(libs) {
            eco.get_or_insert_with(|| e.to_string());
            users.push(name.clone());
        }
    }
    if users.is_empty() && matcher.generic_lang_doc {
        users = projects
            .iter()
            .filter(|(_, libs)| matcher.matches_generic(libs))
            .map(|(n, _)| n.clone())
            .collect();
    }
    (eco, users)
}

// shortcut: probes at most 32 matching doc sites at SessionStart/PreToolUse to stay under 15 ms; raise if a project caches >32 matching sites
#[cfg(feature = "memory")]
const MAX_DOCS_READY_PROBES: usize = 32;

#[cfg(feature = "memory")]
#[must_use]
fn ready_sites_from(
    state: &Path,
    entries: &[(String, String, PathBuf)],
    libs: &[(String, String)],
    include_generic: bool,
) -> Vec<String> {
    if entries.is_empty() || libs.is_empty() {
        return Vec::new();
    }
    let lib_tokens: Vec<(&str, Vec<String>)> = libs
        .iter()
        .map(|(e, n)| (e.as_str(), site_tokens(n)))
        .collect();
    let mut matched: std::collections::BTreeMap<&str, Vec<&Path>> =
        std::collections::BTreeMap::new();
    let mut last_checked: Option<(&str, bool)> = None;
    for (site, _version, db) in entries {
        let is_match = match last_checked {
            Some((prev, m)) if prev == site.as_str() => m,
            _ => {
                let matcher = SiteMatcher::new(site);
                let m = matcher.direct_eco_tokens(&lib_tokens).is_some()
                    || (include_generic && matcher.matches_generic_tokens(&lib_tokens));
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
    ready_sites_from(state, entries, libs, true)
}

/// Sorted, deduplicated cached doc site names directly matching one of the imported libraries in
/// `libs` (excluding generic language books) that have at least one ready corpus database on disk.
#[cfg(feature = "memory")]
#[must_use]
pub(crate) fn ready_direct_sites_from(
    state: &Path,
    entries: &[(String, String, PathBuf)],
    libs: &[(String, String)],
) -> Vec<String> {
    ready_sites_from(state, entries, libs, false)
}

pub fn list(state: &Path) -> Result<Value> {
    let now = now(state);
    let projects = project_libs(state);
    let tokenized_projects: Option<Vec<TokenizedProject<'_>>> = projects.as_ref().map(|ps| {
        ps.iter()
            .map(|(name, libs)| {
                (
                    name.as_str(),
                    libs.iter()
                        .map(|(e, n)| (e.as_str(), site_tokens(n)))
                        .collect(),
                )
            })
            .collect()
    });
    let mut usage_cache: std::collections::HashMap<String, (Option<String>, Vec<String>)> =
        std::collections::HashMap::new();
    let rows: Vec<Value> = entries(state)
        .into_iter()
        .map(|(site, version, db)| {
            let conn = crate::app::open(&db, false).ok();
            let pages: Option<i64> = conn.as_ref().and_then(|c| {
                c.query_row("SELECT count(*) FROM sources WHERE status='indexed'", [], |r| r.get(0))
                    .ok()
            });
            // The keyword index, read without building it (#425): `null` when the database cannot be read.
            let index = conn
                .as_ref()
                .and_then(|c| crate::lexical::index_state(c).ok().flatten())
                .map(crate::lexical::IndexState::as_str);
            let progress = status_with_conn(&db, &now, conn.as_ref(), false).0;
            drop(conn);
            let meta = std::fs::metadata(&db).ok();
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
            let mut v = json!({"site": site, "version": version, "state": state_text, "pages": pages, "bytes": meta.map(|m| m.len()), "modified_unix": date, "db": db, "index": index});
            let quarantined_list: Vec<crawl::QuarantinedPage> =
                std::fs::read(db.with_extension("pages").join("quarantined.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or_default();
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
                    .or_insert_with(|| usage_tokenized(&site, tp));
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

/// Whether a crawl of `site` is running (`docs add` labels its job with the site).
fn crawling(state: &Path, site: &str) -> bool {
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

fn remove_sqlite_files(db: &Path) {
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", db.display()));
    }
}

fn rollback_part_and_pages(
    part: &Path,
    pages: &Path,
    pages_old: &Path,
    clean_pages: bool,
    had_pages: bool,
) {
    remove_sqlite_files(part);
    let _ = crate::lexical::remove_orphan(part);
    if clean_pages {
        let _ = std::fs::remove_dir_all(pages);
        if had_pages {
            let _ = std::fs::rename(pages_old, pages);
        }
    }
}

fn remove_db_files(db: &Path) {
    remove_sqlite_files(db);
    let _ = crate::lexical::remove_orphan(db);
    let _ = std::fs::remove_file(licence_sidecar(db));
    let _ = std::fs::remove_dir_all(db.with_extension("pages"));
}

/// Delete every version older than the newest of its site, and drop it from the corpora list.
pub fn prune(state: &Path) -> Result<Value> {
    let all = entries(state);
    let mut removed = Vec::new();
    let mut dropped = Vec::new();
    for (i, (site, version, db)) in all.iter().enumerate() {
        if all.get(i + 1).is_some_and(|n| &n.0 == site) {
            remove_db_files(db);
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
        remove_db_files(db);
    }
    let _ = std::fs::remove_dir(root(state).join(&site_safe));
    find::unregister(state, &dropped)?;
    Ok(json!({"removed": removed, "count": removed.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docs_sites_map_to_the_projects_that_use_them() {
        let lib = |e: &str, n: &str| (e.to_string(), n.to_string());
        let projects = vec![
            (
                "web".to_string(),
                vec![lib("npm", "next"), lib("npm", "@tanstack/react-table")],
            ),
            (
                "tool".to_string(),
                vec![lib("cargo", "pyo3"), lib("cargo", "serde")],
            ),
            (
                "data".to_string(),
                vec![lib("pypi", "numpy"), lib("pypi", "pandas")],
            ),
        ];
        let u = |site: &str| usage(site, &projects);
        assert_eq!(u("nextjs"), (Some("npm".into()), vec!["web".into()]));
        assert_eq!(
            u("tanstack-table"),
            (Some("npm".into()), vec!["web".into()])
        );
        assert_eq!(u("pyo3-guide"), (Some("cargo".into()), vec!["tool".into()]));
        assert_eq!(
            u("docsrs-pyo3"),
            (Some("cargo".into()), vec!["tool".into()])
        );
        // The Rust numpy crate's docs are not the Python project's numpy.
        assert_eq!(u("docsrs-numpy"), (Some("cargo".into()), vec![]));
        assert_eq!(
            u("rust-perf-book"),
            (Some("cargo".into()), vec!["tool".into()])
        );
        assert_eq!(u("python"), (Some("pypi".into()), vec!["data".into()]));
        // A library named with its language is not every project's docs in that language.
        assert_eq!(u("polars-python"), (Some("pypi".into()), vec![]));
        assert_eq!(u("duckdb"), (None, vec![]));
    }

    /// #422: the lexical index built beside `<v>.db.part` is moved with the database, so no search builds it inline, and a
    /// forced re-build never keeps the previous version's index.
    #[test]
    fn a_built_corpus_keeps_its_lexical_index() {
        let t = tempfile::tempdir().unwrap();
        let (state, pages) = (t.path().join("state"), t.path().join("pages"));
        std::fs::create_dir_all(&pages).unwrap();
        std::fs::write(pages.join("guide.md"), "# Guide\n\nThe alpha widget.\n").unwrap();
        let mut a = Add {
            url: None,
            from: Some(&pages),
            site: Some("demo"),
            version: Some("1"),
            max_pages: 10,
            models: &[],
            no_embed: true,
            force: false,
        };
        let v = add_keyword(&state, &a).unwrap();
        let db = PathBuf::from(v["db"].as_str().unwrap());
        let index = PathBuf::from(format!("{}.tantivy", db.display()));
        let orphan = PathBuf::from(format!("{}.part.tantivy", db.display()));
        assert!(index.join("footnote.json").is_file(), "{v}");
        assert!(!orphan.exists(), "no index left at the .part name");
        std::fs::write(index.join("earlier"), b"x").unwrap();
        a.force = true;
        add_keyword(&state, &a).unwrap();
        assert!(!index.join("earlier").exists(), "the earlier index went");
        let c = crate::app::open(&db, false).unwrap();
        assert!(
            footnote_search::lexical::ready_only(|| footnote_search::lexical::top_ids(
                &c, "alpha", 5
            ))
            .unwrap()
            .is_some_and(|ids| !ids.is_empty()),
            "the index is current"
        );
    }

    #[test]
    fn the_queue_takes_the_most_imported_then_the_smallest() {
        let q = |v: &[(usize, &str)]| {
            v.iter()
                .map(|(r, d)| (*r, PathBuf::from(d)))
                .collect::<Vec<_>>()
        };
        let size = |d: &Path| match d.to_str() {
            Some("big") => 900,
            Some("mid") => 50,
            _ => 5,
        };
        assert_eq!(
            pick(&q(&[(0, "big"), (0, "mid"), (0, "small")]), size),
            Some("small".into())
        );
        assert_eq!(
            pick(&q(&[(0, "small"), (3, "big"), (1, "mid")]), size),
            Some("big".into())
        );
        assert_eq!(pick(&[], size), None);
    }

    #[test]
    fn libraries_rank_by_how_often_the_project_imports_them() {
        let counts = vec![
            (("python", "requests".to_string()), 12),
            (("python", "sqlalchemy".to_string()), 3),
        ];
        let urls = [
            "https://docs.sqlalchemy.org/en/20/",
            "https://docs.rs/serde/",
            "https://requests.readthedocs.io/",
        ];
        let mut ranked: Vec<(usize, &str)> = urls
            .iter()
            .map(|u| (import_rank(u, None, &counts), *u))
            .collect();
        ranked.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
        assert_eq!(ranked.iter().map(|r| r.0).collect::<Vec<_>>(), [12, 3, 0]);
        assert!(ranked[0].1.contains("requests") && ranked[2].1.contains("serde"));
    }

    fn make_corpus_with_chunks(db: &Path, text: &str, count: usize) {
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let dir = db.with_extension("src");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..count {
            std::fs::write(
                dir.join(format!("p{i}.md")),
                format!("# Page {i}\n\n{text} item {i}\n"),
            )
            .unwrap();
        }
        let mut c = crate::app::open(db, true).unwrap();
        index(
            &mut c,
            &dir,
            std::slice::from_ref(&dir),
            100_000,
            2_048,
            &mut |_, _| {},
        )
        .unwrap();
        let _ = crate::lexical::sync(&c);
    }

    #[test]
    fn queue_position_and_eta_are_reported_in_jobs() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let alpha = root(state).join("alpha").join("latest.db");
        let beta = root(state).join("beta").join("latest.db");
        let gamma = root(state).join("gamma").join("latest.db");
        make_corpus_with_chunks(&alpha, "alpha documentation content", 2);
        make_corpus_with_chunks(&beta, "beta documentation content", 4);
        make_corpus_with_chunks(&gamma, "gamma documentation content", 1);
        enqueue(
            state,
            [(0, beta.clone()), (0, alpha.clone()), (0, gamma.clone())],
        )
        .unwrap();

        let jobs_dir = state.join("jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        std::fs::write(
            jobs_dir.join("run.json"),
            json!({
                "id": "job-gamma",
                "kind": "docs.embed",
                "label": gamma.to_string_lossy(),
                "unit": "chunks",
                "pid": std::process::id(),
                "state": "running",
                "done": 20,
                "total": 40,
                "started": now - 2000,
                "updated": now,
            })
            .to_string(),
        )
        .unwrap();

        let mut out = jobs::list(state).unwrap();
        attach_embed_queue(state, &mut out);
        assert_eq!(out["chunks_per_sec"], 10.0);
        let q = out["embed_queue"].as_array().unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0]["site"], "alpha");
        assert_eq!(q[0]["status"], "queued 1/2");
        assert_eq!(q[0]["queue_position"], 1);
        assert_eq!(q[0]["queue_total"], 2);
        assert!(q[0]["eta_seconds"].as_u64().unwrap() >= 2);
        assert_eq!(q[1]["site"], "beta");
        assert_eq!(q[1]["status"], "queued 2/2");
        assert_eq!(q[1]["queue_position"], 2);
    }

    #[test]
    fn cancelling_a_queued_or_running_embedding_keeps_keyword_search() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let alpha = root(state).join("alpha").join("latest.db");
        let beta = root(state).join("beta").join("latest.db");
        make_corpus_with_chunks(&alpha, "unique_keyword_needle in alpha", 1);
        make_corpus_with_chunks(&beta, "beta documentation content", 1);
        enqueue(state, [(0, alpha.clone()), (0, beta.clone())]).unwrap();

        let res = cancel_job(state, "alpha").unwrap();
        assert_eq!(res["cancelled"], true);
        assert_eq!(res["was"], "queued");
        let remaining = ordered_queue(state);
        assert_eq!(remaining, vec![beta.clone()]);

        // Keyword search on the cancelled corpus still works.
        let c = crate::app::open(&alpha, false).unwrap();
        let found = crate::app::search(
            &c,
            "unique_keyword_needle",
            5,
            &crate::records::Filters::default(),
        )
        .unwrap();
        assert!(
            !found["results"].as_array().unwrap().is_empty(),
            "keyword search must still return results after cancelling embedding"
        );
    }

    #[test]
    fn add_force_recrawls_with_larger_cap_and_js_page_warns() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let mut buf = [0u8; 2048];
                let n = c.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let text =
                    "Documentation paragraph with enough words to pass extraction. ".repeat(4);
                let reply = match path.as_str() {
                    "/docs/" => {
                        let body = format!(
                            "<html><body><main><h1>Home</h1><p>{text}</p><a href=\"/docs/p2/\">p2</a><a href=\"/docs/p3/\">p3</a></main></body></html>"
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/docs/p2/" | "/docs/p3/" => {
                        let body = format!(
                            "<html><body><main><h1>{path}</h1><p>{text}</p></main></body></html>"
                        );
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/js/" => {
                        let body = "<html><body><div id=\"root\"></div><script src=\"/app.js\"></script></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = c.write_all(reply.as_bytes());
            }
        });

        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let docs_url = format!("http://127.0.0.1:{port}/docs/");
        let first = add(
            state,
            &Add {
                url: Some(&docs_url),
                from: None,
                site: Some("mockdocs"),
                version: None,
                max_pages: 1,
                models: &[],
                no_embed: true,
                force: false,
            },
        )
        .unwrap();
        assert_eq!(first["reused"], false);
        assert_eq!(first["index"]["indexed"], 1);

        let reused = add(
            state,
            &Add {
                url: Some(&docs_url),
                from: None,
                site: Some("mockdocs"),
                version: None,
                max_pages: 3,
                models: &[],
                no_embed: true,
                force: false,
            },
        )
        .unwrap();
        assert_eq!(reused["reused"], true);

        let forced = add(
            state,
            &Add {
                url: Some(&docs_url),
                from: None,
                site: Some("mockdocs"),
                version: None,
                max_pages: 3,
                models: &[],
                no_embed: true,
                force: true,
            },
        )
        .unwrap();
        assert_eq!(forced["reused"], false);
        assert_eq!(forced["index"]["indexed"], 3);

        let js_url = format!("http://127.0.0.1:{port}/js/");
        let err = add(
            state,
            &Add {
                url: Some(&js_url),
                from: None,
                site: Some("jsdocs"),
                version: None,
                max_pages: 5,
                models: &[],
                no_embed: true,
                force: false,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("1 page, no text: the site may need JavaScript"),
            "unexpected error: {err}"
        );
    }

    #[cfg(all(feature = "memory", feature = "code"))]
    #[test]
    fn ready_matching_sites_filters_by_stack_and_readiness() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let mark_ready = |db: &Path| {
            let c = crate::app::open(db, true).unwrap();
            c.execute(
                "INSERT INTO embedding_models(identity, manifest, helper_sha256, dimension) VALUES('m', '{}', 'h', 2)",
                [],
            )
            .unwrap();
            c.execute_batch(
                "INSERT INTO embeddings(model, kind, id, signature, vector)
                 SELECT 'm', 'chunk', id, 'sig', '[1.0,0.0]' FROM chunks;",
            )
            .unwrap();
        };

        let serde_v1 = root(state).join("serde").join("1.0.db");
        let serde_v2 = root(state).join("serde").join("2.0.db");
        let tokio_db = root(state).join("docsrs-tokio").join("1.0.db");
        let clap_db = root(state).join("clap").join("4.0.db");
        let flask_db = root(state).join("flask").join("3.0.db");
        let numpy_rs_db = root(state).join("docsrs-numpy").join("0.20.db");

        make_corpus_with_chunks(&serde_v1, "serde serialization docs", 1);
        mark_ready(&serde_v1);
        // Newer version of serde is keyword-only; older ready version still keeps serde surfaceable once.
        make_corpus_with_chunks(&serde_v2, "serde v2 serialization docs", 1);

        make_corpus_with_chunks(&tokio_db, "tokio async runtime docs", 1);
        mark_ready(&tokio_db);

        // Matching dependency but keyword-only (unembedded): must be excluded.
        make_corpus_with_chunks(&clap_db, "clap cli parser docs", 1);

        // Ready but unrelated to stack or wrong ecosystem: must be excluded.
        make_corpus_with_chunks(&flask_db, "flask python web docs", 1);
        mark_ready(&flask_db);
        make_corpus_with_chunks(&numpy_rs_db, "rust-numpy docs", 1);
        mark_ready(&numpy_rs_db);

        let libs = vec![
            ("cargo".to_string(), "serde".to_string()),
            ("cargo".to_string(), "tokio".to_string()),
            ("cargo".to_string(), "clap".to_string()),
            ("pypi".to_string(), "numpy".to_string()),
        ];
        let all = entries(state);
        assert_eq!(
            ready_matching_sites_from(state, &all, &libs),
            vec!["docsrs-tokio".to_string(), "serde".to_string()]
        );
    }

    #[test]
    fn remove_deletes_one_version_or_whole_site_and_unregisters_corpora() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let v1 = root(state).join("demo").join("1.0.db");
        let v2 = root(state).join("demo").join("2.0.db");
        make_corpus_with_chunks(&v1, "demo v1 docs content", 1);
        make_corpus_with_chunks(&v2, "demo v2 docs content", 1);
        std::fs::create_dir_all(v1.with_extension("pages")).unwrap();
        std::fs::write(v1.with_extension("pages").join("1.md"), "page").unwrap();
        std::fs::write(v1.with_extension("licence.json"), "{}").unwrap();
        find::register(state, &v1).unwrap();
        find::register(state, &v2).unwrap();
        enqueue(state, [(0, v1.clone()), (0, v2.clone())]).unwrap();

        let one = remove(state, "demo", Some("1.0")).unwrap();
        assert_eq!(one["count"], 1, "{one}");
        assert!(!v1.exists());
        assert!(!v1.with_extension("pages").exists());
        assert!(!v1.with_extension("licence.json").exists());
        assert!(v2.exists());
        assert_eq!(ordered_queue(state), vec![v2.clone()]);

        let all = remove(state, "demo", None).unwrap();
        assert_eq!(all["count"], 1, "{all}");
        assert!(!v2.exists());
        assert!(ordered_queue(state).is_empty());
        assert!(remove(state, "demo", None).is_err());
    }

    #[test]
    fn ordered_queue_releases_lock_before_db_inspect_and_attach_opens_each_waiting_db_once() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let alpha = root(state).join("alpha").join("latest.db");
        let beta = root(state).join("beta").join("latest.db");
        let gamma = root(state).join("gamma").join("latest.db");
        make_corpus_with_chunks(&alpha, "alpha docs", 5);
        make_corpus_with_chunks(&beta, "beta docs", 20);
        make_corpus_with_chunks(&gamma, "gamma docs", 40);
        enqueue(
            state,
            [(0, beta.clone()), (0, alpha.clone()), (0, gamma.clone())],
        )
        .unwrap();

        let assert_queue_unlocked = || {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(root(state).join("embed-queue"))
                .unwrap();
            assert!(
                f.try_lock().is_ok(),
                "embed-queue file lock must be released before inspecting SQLite DBs"
            );
        };

        let ordered = ordered_queue_with(state, |db| {
            assert_queue_unlocked();
            chunk_count(db)
        });
        assert_eq!(ordered, vec![alpha.clone(), beta.clone(), gamma.clone()]);

        let jobs_dir = state.join("jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        std::fs::write(
            jobs_dir.join("run.json"),
            json!({
                "id": "job-gamma",
                "kind": "docs.embed",
                "label": gamma.to_string_lossy(),
                "unit": "chunks",
                "pid": std::process::id(),
                "state": "running",
                "done": 20,
                "total": 40,
                "started": now - 2000,
                "updated": now,
            })
            .to_string(),
        )
        .unwrap();

        let opens: std::cell::RefCell<std::collections::HashMap<PathBuf, usize>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
        let mut out = jobs::list(state).unwrap();
        attach_embed_queue_with(state, &mut out, |db| {
            assert_queue_unlocked();
            *opens.borrow_mut().entry(db.to_path_buf()).or_insert(0) += 1;
            queue_counts(db)
        });

        let counts_by_db = opens.into_inner();
        assert_eq!(counts_by_db.get(&alpha).copied(), Some(1));
        assert_eq!(counts_by_db.get(&beta).copied(), Some(1));
        assert_eq!(
            counts_by_db.get(&gamma),
            None,
            "actively running DB should not be opened at all"
        );
        let q = out["embed_queue"].as_array().unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0]["site"], "alpha");
        assert_eq!(q[0]["chunks"], 5);
        assert_eq!(q[1]["site"], "beta");
        assert_eq!(q[1]["chunks"], 20);
    }

    #[test]
    fn remove_and_prune_clean_tantivy_and_empty_site_dir() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let site_dir = root(state).join("site");
        std::fs::create_dir_all(&site_dir).unwrap();
        let db1 = site_dir.join("1.0.db");
        let db2 = site_dir.join("2.0.db");
        std::fs::write(&db1, b"").unwrap();
        std::fs::write(&db2, b"").unwrap();
        let t1 = PathBuf::from(format!("{}.tantivy", db1.display()));
        let l1 = PathBuf::from(format!("{}.tantivy.lock", db1.display()));
        std::fs::create_dir_all(&t1).unwrap();
        std::fs::write(t1.join("meta.json"), b"{}").unwrap();
        std::fs::write(&l1, b"").unwrap();
        let t2 = PathBuf::from(format!("{}.tantivy", db2.display()));
        let l2 = PathBuf::from(format!("{}.tantivy.lock", db2.display()));
        std::fs::create_dir_all(&t2).unwrap();
        std::fs::write(t2.join("meta.json"), b"{}").unwrap();
        std::fs::write(&l2, b"").unwrap();

        prune(state).unwrap();
        assert!(!t1.exists(), "prune leaked tantivy dir");
        assert!(!l1.exists(), "prune leaked tantivy lock");

        remove(state, "site", None).unwrap();
        assert!(!t2.exists(), "remove leaked tantivy dir");
        assert!(!l2.exists(), "remove leaked tantivy lock");
        assert!(!site_dir.exists(), "empty site dir was not removed");
    }

    #[test]
    fn prune_strips_embed_queue_and_embed_one_skips_missing_db() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let site_dir = root(state).join("site");
        std::fs::create_dir_all(&site_dir).unwrap();
        let db1 = site_dir.join("1.0.db");
        let db2 = site_dir.join("2.0.db");
        std::fs::write(&db1, b"").unwrap();
        std::fs::write(&db2, b"").unwrap();
        with_queue(state, |q| q.push((0, db1.clone()))).unwrap();

        prune(state).unwrap();
        let left = with_queue(state, |q| q.clone()).unwrap();
        assert!(
            left.iter().all(|e| e.1 != db1),
            "pruned db remained in embed-queue: {left:?}"
        );

        let missing = site_dir.join("gone.db");
        let mut eff = None;
        let out = embed_one(state, &missing, &[], &mut eff);
        assert_eq!(out["ok"], false);
        assert!(!missing.exists(), "embed_one created a ghost db file");
    }

    #[test]
    fn rollback_swap_failure_restores_pages_old_and_cleans_part_sidecars() {
        let t = tempfile::tempdir().unwrap();
        let part = t.path().join("site.db.part");
        let pages = t.path().join("site.pages");
        let pages_old = t.path().join("site.pages.old");
        std::fs::write(&part, b"part").unwrap();
        std::fs::write(format!("{}-wal", part.display()), b"wal").unwrap();
        std::fs::write(format!("{}-shm", part.display()), b"shm").unwrap();
        let part_tantivy = PathBuf::from(format!("{}.tantivy", part.display()));
        std::fs::create_dir_all(&part_tantivy).unwrap();
        std::fs::create_dir_all(&pages).unwrap();
        std::fs::write(pages.join("new.html"), b"new").unwrap();
        std::fs::create_dir_all(&pages_old).unwrap();
        std::fs::write(pages_old.join("old.html"), b"old").unwrap();

        rollback_part_and_pages(&part, &pages, &pages_old, true, true);

        assert!(!part.exists());
        assert!(!PathBuf::from(format!("{}-wal", part.display())).exists());
        assert!(!PathBuf::from(format!("{}-shm", part.display())).exists());
        assert!(!part_tantivy.exists());
        assert!(!pages_old.exists());
        assert!(pages.join("old.html").exists());
        assert!(!pages.join("new.html").exists());
    }

    #[test]
    fn now_skips_queue_when_idle_and_ready_sites_skips_ordering() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db1 = state.join("docs").join("tokio").join("1.0.db");
        let db2 = state.join("docs").join("serde").join("1.0.db");
        enqueue(state, [(0, db1.clone()), (1, db2.clone())]).unwrap();

        let idle = now(state);
        assert!(
            idle.queue.is_empty(),
            "idle now() should skip reading/ordering queue"
        );

        let _job = Job::start(state, "docs.embed", &db1.to_string_lossy(), "chunks").unwrap();
        let active_unsorted = now_with_queue(state, false);
        assert_eq!(active_unsorted.queue, vec![db2.clone()]);
        assert_eq!(status(&db1, &active_unsorted).0, "embedding");
        assert_eq!(status(&db2, &active_unsorted).0, "queued");
    }

    #[test]
    fn usage_tokenized_matches_usage_parity() {
        let projects = vec![
            (
                "app-a".to_string(),
                vec![
                    ("cargo".to_string(), "tokio".to_string()),
                    ("npm".to_string(), "next".to_string()),
                ],
            ),
            (
                "app-b".to_string(),
                vec![("pypi".to_string(), "requests".to_string())],
            ),
        ];
        let tokenized: Vec<TokenizedProject<'_>> = projects
            .iter()
            .map(|(n, libs)| {
                (
                    n.as_str(),
                    libs.iter()
                        .map(|(e, lib)| (e.as_str(), site_tokens(lib)))
                        .collect(),
                )
            })
            .collect();
        for site in ["docsrs-tokio", "nextjs", "rust-book", "python", "unknown"] {
            assert_eq!(
                usage_tokenized(site, &tokenized),
                usage(site, &projects),
                "parity mismatch for {site}"
            );
        }
    }

    #[test]
    fn status_with_conn_reuses_connection_and_matches_status() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db = state.join("docs").join("tokio").join("1.0.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let conn = crate::app::open(&db, true).unwrap();
        let cur = now(state);
        assert_eq!(
            status_with_conn(&db, &cur, Some(&conn), false).0,
            status(&db, &cur)
        );
    }

    #[test]
    fn corrupt_corpus_keeps_keyword_only_status() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("docs").join("broken").join("1.0.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::write(&db, b"not a sqlite database").unwrap();

        assert_eq!(status(&db, &now(t.path())), ("keyword-only", None));
    }

    #[test]
    fn pick_with_cached_chunk_count_opens_each_db_once() {
        let q = vec![
            (0, PathBuf::from("a.db")),
            (0, PathBuf::from("b.db")),
            (0, PathBuf::from("c.db")),
        ];
        let mut remaining = q;
        let mut opens: std::collections::HashMap<PathBuf, usize> = std::collections::HashMap::new();
        let mut cache: std::collections::HashMap<PathBuf, i64> = std::collections::HashMap::new();
        let mut order = Vec::new();
        while let Some(db) = pick(&remaining, |p| {
            *cache.entry(p.to_path_buf()).or_insert_with(|| {
                *opens.entry(p.to_path_buf()).or_insert(0) += 1;
                match p.to_str() {
                    Some("a.db") => 30,
                    Some("b.db") => 10,
                    _ => 20,
                }
            })
        }) {
            order.push(db.clone());
            remaining.retain(|e| e.1 != db);
        }
        assert_eq!(
            order,
            vec![
                PathBuf::from("b.db"),
                PathBuf::from("c.db"),
                PathBuf::from("a.db"),
            ]
        );
        assert!(opens.values().all(|&n| n == 1));
    }
}
