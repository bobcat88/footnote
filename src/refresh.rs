//! `footnote docs refresh [library]`: keep cached documentation fresh without crawling it again (#310).
//!
//! A crawled entry keeps its pages beside the database (`<version>.pages/`, with `refresh.json`: per page the fetched URL and
//! its validators). Refresh asks each page with a conditional request (ETag, Last-Modified, else a hash of the body), so an
//! unchanged site costs one small request per page and no re-indexing. A changed page is judged; a material one is rewritten and
//! the folder is indexed again (the indexer already skips unchanged files, drops removed ones and re-chunks changed ones), the
//! keyword index first and the embeddings afterwards through the usual `docs.embed` job, which embeds only chunks without a vector.
//! New pages come from the links of changed pages and the sitemap, up to the entry's original page cap.
//!
//! The judge: `ChangeJudge` decides "material or cosmetic" for a changed page; cosmetic leaves the indexed text and its
//! embeddings alone (the new validators are kept, so the page is not fetched in full again, and the next judgement still
//! compares against what is indexed, so small changes add up). The default, `TokenDiff`, is deterministic and offline. A
//! Haiku-class model can be plugged in by implementing `ChangeJudge` and passing it to `refresh`: it only answers true or false for
//! a pair of texts and never writes index content. It is not wired to any API key or flag, and `model_calls` in the report is 0.
//! Entries made before this existed, from a folder (`--from`) or installed from a bundle have no page data and are skipped.
use crate::docs::{self, Add};
use anyhow::{Context, Result, bail, ensure};
use footnote_library::crawl::{self, Client, Recheck, Validators};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Decides whether a changed page is worth re-indexing and re-embedding.
pub trait ChangeJudge: Sync {
    fn is_material(&self, old: &str, new: &str) -> bool;
}

/// Most changed words a cosmetic change may have (a typo fix, a renamed link), however long the page: "off" turning into "on by
/// default now" is 5 words of a long page and must not be skipped.
const TYPO_WORDS: i64 = 4;

/// Cosmetic when the share of changed words is below the threshold, at most `TYPO_WORDS` words changed, no changed word holds a
/// digit (a number, version or limit that moved is never cosmetic), and no word changed place: "run A, do not run B" and "do not
/// run A, run B" have the same words, not the same meaning (#431). Words compare case- and punctuation-insensitively, so
/// reflowed text is no change.
pub struct TokenDiff(pub f64);

impl Default for TokenDiff {
    fn default() -> Self {
        TokenDiff(0.01)
    }
}

/// Above this many cells, the reorder check gives up and calls the change material: re-indexing a page is cheap, keeping a
/// stale one is not. Pages that differ by a few words in one place stay far below it once the common start and end are cut.
const ORDER_CELLS: usize = 4_000_000;

fn words(s: &str) -> Vec<String> {
    s.split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

fn counts(words: &[String]) -> HashMap<&str, i64> {
    let mut m = HashMap::new();
    for w in words {
        *m.entry(w.as_str()).or_insert(0) += 1;
    }
    m
}

/// Whether some words changed place: an ordered diff needs more edits than the word counts explain (`moved`). A typo fix is one
/// word out and one in either way; a reordering needs edits although no count changed.
fn reordered(a: &[String], b: &[String], moved: i64) -> bool {
    let start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[start..], &b[start..]);
    let end = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a, b) = (&a[..a.len() - end], &b[..b.len() - end]);
    if a.is_empty() || b.is_empty() {
        return false; // only insertions or only deletions: the counts already tell
    }
    if a.len() * b.len() > ORDER_CELLS {
        return true;
    }
    // Longest common subsequence, two rows.
    let mut prev = vec![0usize; b.len() + 1];
    let mut row = vec![0usize; b.len() + 1];
    for x in a {
        for (j, y) in b.iter().enumerate() {
            row[j + 1] = if x == y {
                prev[j] + 1
            } else {
                row[j].max(prev[j + 1])
            };
        }
        std::mem::swap(&mut prev, &mut row);
    }
    let edits = a.len() + b.len() - 2 * prev[b.len()];
    edits as i64 > moved
}

impl ChangeJudge for TokenDiff {
    fn is_material(&self, old: &str, new: &str) -> bool {
        // Identical text has no moved word; a zero threshold still calls everything material.
        if self.0 > 0.0 && old == new {
            return false;
        }
        let (wa, wb) = (words(old), words(new));
        let (a, b) = (counts(&wa), counts(&wb));
        let total = (wa.len() + wb.len()) as i64;
        let mut moved = 0;
        for w in a.keys().chain(b.keys()).collect::<HashSet<_>>() {
            let d = (a.get(w).unwrap_or(&0) - b.get(w).unwrap_or(&0)).abs();
            if d > 0 && w.chars().any(|c| c.is_ascii_digit()) {
                return true;
            }
            moved += d;
        }
        if total > 0 && (moved > TYPO_WORDS || moved as f64 / total as f64 >= self.0) {
            return true;
        }
        reordered(&wa, &wb, moved)
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PageRec {
    pub url: String,
    pub validators: Validators,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Sidecar {
    pub scope: String,
    pub max_pages: usize,
    pub pages: BTreeMap<String, PageRec>,
    #[serde(default)]
    pub refreshed_unix: u64,
    /// Pages a refresh fetched and found empty (page key -> when, Unix seconds), skipped until `RETRY_EMPTY` has passed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub empty: BTreeMap<String, u64>,
}

/// How long a page found empty is skipped before a refresh fetches it again, in case it gained content: 30 days.
const RETRY_EMPTY: u64 = 30 * 24 * 3600;

use crate::find::is_not_found;

/// Reject any `Sidecar.pages` key that is not a single plain `*.md` filename in the pages folder.
pub(crate) fn validate_page_key(key: &str) -> Result<()> {
    let valid = key.strip_suffix(".md").is_some_and(|stem| !stem.is_empty())
        && !key.contains('/')
        && !key.contains('\\')
        && !key.contains("..")
        && !key.chars().any(char::is_control)
        && {
            let mut comps = Path::new(key).components();
            matches!(
                (comps.next(), comps.next()),
                (Some(std::path::Component::Normal(name)), None)
                    if name == std::ffi::OsStr::new(key)
            )
        };
    ensure!(valid, "invalid refresh.json page key: {key:?}");
    Ok(())
}

fn page_path(dir: &Path, key: &str) -> Result<PathBuf> {
    validate_page_key(key)?;
    Ok(dir.join(key))
}

fn read_existing_page(path: &Path) -> Result<Option<Vec<u8>>> {
    match footnote_core::bounded_read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if is_not_found(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// The file beside the pages that maps each `N.md` to the URL it came from (written by the crawler).
pub(crate) const URLS: &str = "urls.json";

/// Drop and set entries of `urls.json` in one atomic write. A missing file counts as empty; a corrupt one is an error.
fn update_urls(dir: &Path, drop: &[String], put: &[(String, String)]) -> Result<()> {
    let path = dir.join(URLS);
    footnote_core::no_links(&path)?;
    let mut map: serde_json::Map<String, Value> = match read_existing_page(&path)? {
        Some(b) => serde_json::from_slice(&b)
            .with_context(|| format!("{} is not valid JSON; fix or remove it", path.display()))?,
        None => serde_json::Map::new(),
    };
    for k in drop {
        map.remove(k);
    }
    for (k, v) in put {
        map.insert(k.clone(), json!(v));
    }
    crate::atomic::write_bytes_atomic(&path, &serde_json::to_vec_pretty(&map)?)
}

/// Put `urls.json` back as it was (`None`: it did not exist).
pub(crate) fn restore_urls(dir: &Path, before: Option<Vec<u8>>) {
    restore_pages(&[(dir.join(URLS), before)]);
}

/// The bytes of `urls.json`, to hand to `restore_urls`.
pub(crate) fn snapshot_urls(dir: &Path) -> Result<Option<Vec<u8>>> {
    read_existing_page(&dir.join(URLS))
}

impl Sidecar {
    /// Load and validate `refresh.json` without following links or exceeding `MAX_FILE`.
    pub(crate) fn load(sidecar_path: &Path) -> Result<Self> {
        let bytes = footnote_core::bounded_read(sidecar_path)?;
        let side: Self = serde_json::from_slice(&bytes)?;
        side.validate_page_keys()?;
        Ok(side)
    }

    /// Reject any page map key that is not a plain `*.md` filename.
    pub(crate) fn validate_page_keys(&self) -> Result<()> {
        for key in self.pages.keys() {
            validate_page_key(key)?;
        }
        Ok(())
    }
    /// The page keys the entry already holds (see `crawl::key_of`), and the pages found empty less than `RETRY_EMPTY` ago.
    pub fn known(&self) -> HashSet<String> {
        let now = footnote_core::now_secs();
        self.pages
            .values()
            .filter_map(|p| crawl::key_of(&p.url))
            .chain(
                self.empty
                    .iter()
                    .filter(|(_, at)| now.saturating_sub(**at) < RETRY_EMPTY)
                    .map(|(k, _)| k.clone()),
            )
            .collect()
    }

    /// Remember the pages just found empty, and forget those whose wait is over (they were fetched again if listed).
    fn remember_empty(&mut self, keys: Vec<String>, now: u64) {
        self.empty
            .retain(|_, at| now.saturating_sub(*at) < RETRY_EMPTY);
        self.empty.extend(keys.into_iter().map(|k| (k, now)));
    }

    /// Write newly found pages beside the entry's others and record their URLs in `urls.json`; returns how many.
    /// On an error nothing new is left behind (the page files are removed, `urls.json` is put back).
    pub fn add(&mut self, dir: &Path, found: Vec<crawl::Found>) -> Result<usize> {
        footnote_core::no_links(dir)?;
        self.validate_page_keys()?;
        let mut n = self
            .pages
            .keys()
            .filter_map(|f| f.strip_suffix(".md")?.parse::<usize>().ok())
            .max()
            .unwrap_or(0);
        let added = found.len();
        let urls_before = read_existing_page(&dir.join(URLS))?;
        let mut written = Vec::new();
        let mut puts = Vec::new();
        let mut recs = Vec::new();
        let mut failed = None;
        for f in found {
            n += 1;
            let path = dir.join(format!("{n}.md"));
            if let Err(e) = crate::atomic::write_bytes_atomic(&path, f.text.as_bytes()) {
                failed = Some(e);
                break;
            }
            written.push(path);
            puts.push((format!("{n}.md"), crawl::page_url(&f.url)));
            recs.push((
                format!("{n}.md"),
                PageRec {
                    url: f.url.to_string(),
                    validators: f.validators,
                },
            ));
        }
        if failed.is_none()
            && let Err(e) = update_urls(dir, &[], &puts)
        {
            failed = Some(e);
        }
        if let Some(e) = failed {
            for p in written {
                let _ = std::fs::remove_file(p);
            }
            restore_urls(dir, urls_before);
            return Err(e);
        }
        self.pages.extend(recs);
        Ok(added)
    }
}

/// Index the entry's page folder again (changed pages are re-chunked, removed ones dropped), keywords only.
pub(crate) fn reindex(db: &Path, dir: &Path) -> Result<()> {
    let mut c = crate::app::open(db, true)?;
    footnote_library::index(
        &mut c,
        dir,
        std::slice::from_ref(&dir.to_path_buf()),
        100_000,
        2_048,
        &mut |_, _| {},
    )?;
    let _ = crate::lexical::sync(&c); // a failure only means searches fall back to FTS5, as for `add`
    Ok(())
}

pub fn run(
    state: &Path,
    library: Option<&str>,
    judge: &dyn ChangeJudge,
    a: &Add,
    max_pages: Option<usize>,
) -> Result<Value> {
    ensure!(
        docs::crawler_enabled(state),
        "web crawler is disabled (`library.crawler_enabled = false`); enable it with `footnote config set library.crawler_enabled true`"
    );
    let site = library.map(|l| docs::safe("library", l)).transpose()?;
    let wanted: Vec<_> = docs::entries(state)
        .into_iter()
        .filter(|e| site.as_ref().is_none_or(|s| &e.0 == s))
        .collect();
    if let Some(l) = library
        && wanted.is_empty()
    {
        bail!("{l} is not in the docs cache (see `footnote docs list`)");
    }
    let client = Client::default();
    let (mut rows, mut touched) = (Vec::new(), Vec::new());
    let results = by_host(&wanted, |db| one(&client, judge, db, max_pages));
    for ((site, version, db), result) in wanted.into_iter().zip(results) {
        match result {
            Ok(mut v) => {
                if v["changed"].as_u64().unwrap_or(0)
                    + v["added"].as_u64().unwrap_or(0)
                    + v["removed"].as_u64().unwrap_or(0)
                    > 0
                {
                    touched.push(db);
                }
                v["site"] = json!(site);
                v["version"] = json!(version);
                rows.push(v);
            }
            Err(e) => {
                rows.push(json!({"site": site, "version": version, "error": format!("{e:#}")}))
            }
        }
    }
    let embedding = docs::embed_missing(state, &touched, a)?;
    Ok(json!({"refreshed": rows, "embedding": embedding, "model_calls": 0}))
}

/// Most hosts refreshed at once.
const HOST_WORKERS: usize = 4;

/// The host (with port) an entry was crawled from; empty for an entry without page data, which asks no server.
fn host_of(db: &Path) -> String {
    let sidecar = db.with_extension("pages").join("refresh.json");
    Sidecar::load(&sidecar)
        .ok()
        .and_then(|side| {
            std::iter::once(side.scope.as_str())
                .chain(side.pages.values().map(|p| p.url.as_str()))
                .find_map(|u| {
                    let url = url::Url::parse(u).ok()?;
                    Some(format!(
                        "{}:{}",
                        url.host_str()?.to_ascii_lowercase(),
                        url.port_or_known_default()?
                    ))
                })
        })
        .unwrap_or_default()
}

/// `f` over every entry, results in entry order: entries of one host one after the other, different hosts side by side.
fn by_host<T: Send>(
    entries: &[(String, String, PathBuf)],
    f: impl Fn(&Path) -> T + Sync,
) -> Vec<T> {
    let mut hosts: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, (_, _, db)) in entries.iter().enumerate() {
        hosts.entry(host_of(db)).or_default().push(i);
    }
    let hosts: Vec<Vec<usize>> = hosts.into_values().collect();
    let next = AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        while let Some(group) = hosts.get(next.fetch_add(1, Ordering::Relaxed)) {
            done.extend(group.iter().map(|&i| (i, f(&entries[i].2))));
        }
        done
    };
    let mut done = std::thread::scope(|scope| {
        let handles: Vec<_> = (1..hosts.len().min(HOST_WORKERS))
            .map(|_| scope.spawn(work))
            .collect();
        let mut done = work();
        for handle in handles {
            match handle.join() {
                Ok(more) => done.extend(more),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        done
    });
    done.sort_unstable_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, v)| v).collect()
}

fn markdown_links(base: &str, text: &str) -> Vec<url::Url> {
    let Ok(base_url) = url::Url::parse(base) else {
        return Vec::new();
    };
    crawl::markdown_links(&base_url, text)
}

/// Most conditional requests in flight while a refresh rechecks the known pages of one entry. Entries of one host are refreshed
/// one after the other (`by_host`), so this is also the most to one host; half of the crawler's `MAX_CONCURRENCY`.
const RECHECK_WORKERS: usize = 4;
/// Most retries per page after a 429/503 slowdown response.
const RECHECK_MAX_RETRIES: usize = 2;
/// Longest single pause honored from a 429/503 `Retry-After` during refresh.
const RECHECK_MAX_PAUSE: Duration = Duration::from_secs(60);

struct Pause {
    until: Mutex<Option<Instant>>,
}

impl Pause {
    fn wait(&self) {
        loop {
            let remaining = {
                let guard = self.until.lock().unwrap_or_else(PoisonError::into_inner);
                guard.and_then(|t| t.checked_duration_since(Instant::now()))
            };
            match remaining {
                Some(d) if !d.is_zero() => std::thread::sleep(d),
                _ => return,
            }
        }
    }

    fn extend(&self, wait: Duration) {
        let target = Instant::now() + wait;
        let mut guard = self.until.lock().unwrap_or_else(PoisonError::into_inner);
        match *guard {
            Some(existing) if existing >= target => {}
            _ => *guard = Some(target),
        }
    }
}

fn recheck_one(
    client: &Client,
    page: &PageRec,
    pause: &Pause,
    delay: Option<Duration>,
    last_req_done: &mut Option<Instant>,
) -> Recheck {
    let mut attempts = 0usize;
    loop {
        if let (Some(d), Some(prev)) = (delay, *last_req_done) {
            let rem = d.saturating_sub(prev.elapsed());
            if !rem.is_zero() {
                std::thread::sleep(rem);
            }
        }
        pause.wait();
        let outcome = client.recheck(&page.url, &page.validators);
        *last_req_done = Some(Instant::now());
        match outcome {
            Recheck::SlowDown(wait) if attempts < RECHECK_MAX_RETRIES => {
                attempts += 1;
                let bounded = wait
                    .min(RECHECK_MAX_PAUSE)
                    .max(delay.unwrap_or(Duration::ZERO));
                pause.extend(bounded);
            }
            other => return other,
        }
    }
}

/// Recheck every page, at most `RECHECK_WORKERS` at a time (or 1 when `delay` is positive). The outcomes come back in
/// the order of `pages`, so applying them gives what one request at a time gave. A worker that panicked is an error: no
/// outcome is applied.
fn recheck_all(
    client: &Client,
    pages: &[&PageRec],
    delay: Option<Duration>,
) -> Result<Vec<Recheck>> {
    let delay = delay.filter(|d| !d.is_zero());
    let workers = if delay.is_some() {
        1
    } else {
        pages.len().min(RECHECK_WORKERS)
    };
    let pause = Pause {
        until: Mutex::new(None),
    };
    if workers <= 1 {
        let mut last_req_done = None;
        return Ok(pages
            .iter()
            .map(|p| recheck_one(client, p, &pause, delay, &mut last_req_done))
            .collect());
    }
    let next = AtomicUsize::new(0);
    // Every handle is joined here: a panic left to the scope's own join would panic this thread too.
    let joined: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    let mut last_req_done = None;
                    loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        let Some(page) = pages.get(idx) else {
                            break;
                        };
                        local.push((
                            idx,
                            recheck_one(client, page, &pause, delay, &mut last_req_done),
                        ));
                    }
                    local
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join()).collect()
    });
    let mut done = Vec::with_capacity(pages.len());
    for local in joined {
        let Ok(local) = local else {
            bail!("a page recheck worker panicked; nothing was changed for this entry");
        };
        done.extend(local);
    }
    done.sort_unstable_by_key(|(idx, _)| *idx);
    ensure!(
        done.len() == pages.len() && done.iter().enumerate().all(|(n, (idx, _))| n == *idx),
        "page recheck lost a result; nothing was changed for this entry"
    );
    Ok(done.into_iter().map(|(_, outcome)| outcome).collect())
}

/// Put page files back as they were (newest change undone first); `None` means the file did not exist.
pub(crate) fn restore_pages(undo: &[(PathBuf, Option<Vec<u8>>)]) {
    for (path, old) in undo.iter().rev() {
        match old {
            Some(bytes) => {
                let _ = crate::atomic::write_bytes_atomic(path, bytes);
            }
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn one(
    client: &Client,
    judge: &dyn ChangeJudge,
    db: &Path,
    max_pages: Option<usize>,
) -> Result<Value> {
    let _entry_lock = docs::lock_entry(db)?;
    let dir = db.with_extension("pages");
    footnote_core::no_links(&dir)?;
    let sidecar_path = dir.join("refresh.json");
    let mut side = match Sidecar::load(&sidecar_path) {
        Ok(side) => side,
        Err(err) if is_not_found(&err) => {
            return Ok(json!({
                "skipped": "no page data (added before refresh existed, from a folder, or installed from a bundle); run `docs add` for it again"
            }));
        }
        Err(err) => return Err(err),
    };
    if let Some(cap) = max_pages {
        side.max_pages = cap;
    }
    let (mut same, mut changed, mut cosmetic, mut removed, mut unreachable) = (0, 0, 0, 0, 0);
    let mut seeds = Vec::new();
    // Page files as they were before this run touched them (`None`: the run created it), so a failure puts them back.
    let mut undo: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    undo.push((dir.join(URLS), read_existing_page(&dir.join(URLS))?));
    let mut gone = Vec::new();
    let delay = if side.pages.is_empty() {
        None
    } else {
        client.crawl_delay_for(&side.scope)
    };
    let outcomes = recheck_all(client, &side.pages.values().collect::<Vec<_>>(), delay)?;
    let files: Vec<String> = side.pages.keys().cloned().collect();
    // What a page file holds now, for the pages already read or written, so the link scan below does not read them again.
    let mut current: HashMap<String, String> = HashMap::new();
    for (file, outcome) in files.into_iter().zip(outcomes) {
        match outcome {
            Recheck::Same(v) => {
                same += 1;
                if let Some(entry) = side.pages.get_mut(&file) {
                    entry.validators = v;
                }
            }
            Recheck::Changed(text, v, links) => {
                seeds.extend(links);
                let target = match page_path(&dir, &file) {
                    Ok(target) => target,
                    Err(e) => {
                        restore_pages(&undo);
                        return Err(e);
                    }
                };
                let before = match read_existing_page(&target) {
                    Ok(before) => before,
                    Err(e) => {
                        restore_pages(&undo);
                        return Err(e);
                    }
                };
                let old = before
                    .as_deref()
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .unwrap_or_default()
                    .to_string();
                if let Some(entry) = side.pages.get_mut(&file) {
                    entry.validators = v;
                }
                if judge.is_material(&old, &text) {
                    undo.push((target.clone(), before));
                    if let Err(e) = crate::atomic::write_bytes_atomic(&target, text.as_bytes()) {
                        restore_pages(&undo);
                        return Err(e);
                    }
                    changed += 1;
                    current.insert(file, text);
                } else {
                    cosmetic += 1;
                    if !old.is_empty() {
                        current.insert(file, old);
                    }
                }
            }
            Recheck::Gone => {
                let target = match page_path(&dir, &file) {
                    Ok(target) => target,
                    Err(e) => {
                        restore_pages(&undo);
                        return Err(e);
                    }
                };
                let before = match read_existing_page(&target) {
                    Ok(before) => before,
                    Err(e) => {
                        restore_pages(&undo);
                        return Err(e);
                    }
                };
                let existed = before.is_some();
                if existed
                    && let Err(e) = std::fs::remove_file(&target)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    restore_pages(&undo);
                    return Err(anyhow::Error::new(e)
                        .context(format!("could not remove {}", target.display())));
                }
                undo.push((target.clone(), before));
                side.pages.remove(&file);
                gone.push(file);
                removed += 1;
            }
            Recheck::SlowDown(_) | Recheck::Unreachable | _ => unreachable += 1,
        }
    }
    // A dropped page must not keep its slot in `urls.json`, or the page that takes the number later would cite it.
    if !gone.is_empty()
        && let Err(e) = update_urls(&dir, &gone, &[])
    {
        restore_pages(&undo);
        return Err(e);
    }
    let known = side.known();
    let room = side.max_pages.saturating_sub(side.pages.len());
    let (found, empty) = if room > 0 {
        for (file, rec) in &side.pages {
            if let Some(md) = current.get(file) {
                seeds.extend(markdown_links(&rec.url, md));
            } else {
                let target = match page_path(&dir, file) {
                    Ok(target) => target,
                    Err(e) => {
                        restore_pages(&undo);
                        return Err(e);
                    }
                };
                let before = match read_existing_page(&target) {
                    Ok(before) => before,
                    Err(e) => {
                        restore_pages(&undo);
                        return Err(e);
                    }
                };
                if let Some(bytes) = before
                    && let Ok(md) = String::from_utf8(bytes)
                {
                    seeds.extend(markdown_links(&rec.url, &md));
                }
            }
        }
        client.find_new(&side.scope, &known, seeds, room)
    } else {
        (Vec::new(), Vec::new())
    };
    let before: HashSet<String> = side.pages.keys().cloned().collect();
    let finish = (|| -> Result<usize> {
        let added = side.add(&dir, found)?;
        for name in side.pages.keys().filter(|k| !before.contains(*k)) {
            undo.push((dir.join(name), None));
        }
        if changed + removed + added > 0 {
            reindex(db, &dir)?;
        }
        side.refreshed_unix = footnote_core::now_secs();
        side.remember_empty(empty, side.refreshed_unix);
        crate::atomic::write_bytes_atomic(&sidecar_path, &serde_json::to_vec_pretty(&side)?)?;
        Ok(added)
    })();
    let added = match finish {
        Ok(added) => added,
        Err(e) => {
            // The sidecar was not written, so the pages must match it again.
            restore_pages(&undo);
            let _ = reindex(db, &dir);
            return Err(e);
        }
    };
    Ok(json!({
        "summary": format!("{same} unchanged, {changed} changed, {added} added, {removed} removed"),
        "unchanged": same, "changed": changed, "added": added, "removed": removed,
        "cosmetic_skipped": cosmetic, "unreachable": unreachable, "pages": side.pages.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// How many requests a mock server holds at once, and how many it saw.
    #[derive(Default)]
    struct Gauge {
        active: AtomicUsize,
        max: AtomicUsize,
        hits: AtomicUsize,
    }

    impl Gauge {
        fn hold(&self, d: Duration) {
            self.hits.fetch_add(1, Ordering::SeqCst);
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(d);
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// A loopback server, one thread per connection: `reply` gets the request path and returns the whole response.
    fn serve(reply: impl Fn(&str) -> String + Send + Sync + 'static) -> u16 {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let reply = Arc::new(reply);
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let reply = Arc::clone(&reply);
                std::thread::spawn(move || {
                    let mut buf = [0u8; 2048];
                    let n = c.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    let _ = c.write_all(reply(path).as_bytes());
                });
            }
        });
        port
    }

    fn status(line: &str) -> String {
        format!("HTTP/1.1 {line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    fn recs(port: u16, n: usize) -> Vec<PageRec> {
        (0..n)
            .map(|i| PageRec {
                url: format!("http://127.0.0.1:{port}/p/{i}"),
                validators: Validators {
                    etag: Some("\"v1\"".into()),
                    ..Default::default()
                },
            })
            .collect()
    }

    #[test]
    fn entries_of_one_host_run_in_order_and_hosts_run_side_by_side() {
        let t = tempfile::tempdir().unwrap();
        let entries: Vec<(String, String, PathBuf)> = ["a", "b", "a", "b"]
            .iter()
            .enumerate()
            .map(|(i, host)| {
                let db = t.path().join(format!("{i}.db"));
                let dir = db.with_extension("pages");
                std::fs::create_dir_all(&dir).unwrap();
                let side =
                    json!({"scope": format!("http://{host}.test/"), "max_pages": 1, "pages": {}});
                std::fs::write(dir.join("refresh.json"), side.to_string()).unwrap();
                (host.to_string(), i.to_string(), db)
            })
            .collect();
        // Both hosts must be inside `f` at once to pass the barrier.
        let both = std::sync::Barrier::new(2);
        let seen = std::sync::Mutex::new(Vec::new());
        let out = by_host(&entries, |db| {
            let name = db.file_stem().unwrap().to_string_lossy().into_owned();
            both.wait();
            seen.lock().unwrap().push(name.clone());
            name
        });
        assert_eq!(out, ["0", "1", "2", "3"]);
        let seen = seen.into_inner().unwrap();
        let at = |n: &str| seen.iter().position(|s| s == n).unwrap();
        assert!(at("0") < at("2") && at("1") < at("3"), "{seen:?}");
    }

    #[test]
    fn default_judge_skips_typos_and_reflow_but_not_numbers_or_new_text() {
        let base = "Connections are reused from the pool. ".repeat(30)
            + "The colour of the badge is blue.";
        let judge = TokenDiff::default();
        assert!(!judge.is_material(&base, &base.replace("colour", "color")));
        assert!(!judge.is_material(&base, &base.replace(". ", ".\n").to_uppercase()));
        assert!(judge.is_material(&base, &base.replace("blue", "blue 42")));
        assert!(judge.is_material(
            &base,
            &(base.clone() + " A whole new paragraph about timeouts and retries follows.")
        ));
    }

    #[test]
    fn reordered_words_are_material_even_on_a_long_page() {
        let filler = "Connections are reused from the pool. ".repeat(200);
        let page = |rule: &str| format!("{filler}{rule} {filler}");
        let judge = TokenDiff::default();
        // Same words, same counts, other meaning (#431).
        assert!(judge.is_material(
            &page("Run the migration, do not run the backup."),
            &page("Do not run the migration, run the backup.")
        ));
        assert!(judge.is_material(
            &page("Allow reads, deny writes."),
            &page("Deny reads, allow writes.")
        ));
        // Reflowed text, same order: still no change.
        let rule = page("Run the migration, do not run the backup.");
        assert!(!judge.is_material(&rule, &rule.replace(", ", ",\n").replace(". ", ".\n\n")));
        // A typo fix in the middle is not a reordering.
        assert!(!judge.is_material(
            &page("The colour of the badge is blue."),
            &page("The color of the badge is blue.")
        ));
    }

    #[test]
    fn refresh_with_larger_max_pages_fetches_new_pages() {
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
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string(),
                };
                let _ = c.write_all(reply.as_bytes());
            }
        });

        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let docs_url = format!("http://127.0.0.1:{port}/docs/");
        let added = docs::add(
            state,
            &Add {
                url: Some(&docs_url),
                from: None,
                site: Some("mockrefresh"),
                version: None,
                max_pages: 1,
                models: &[],
                no_embed: true,
                force: false,
            },
        )
        .unwrap();
        assert_eq!(added["index"]["indexed"], 1);

        let refreshed = run(
            state,
            Some("mockrefresh"),
            &TokenDiff::default(),
            &Add {
                url: None,
                from: None,
                site: None,
                version: None,
                max_pages: 3,
                models: &[],
                no_embed: true,
                force: false,
            },
            Some(3),
        )
        .unwrap();
        let row = &refreshed["refreshed"][0];
        assert_eq!(row["added"], 2);
        assert_eq!(row["pages"], 3);
    }

    fn html(status_line: &str, title: &str, links: &[&str]) -> String {
        let text = "Documentation paragraph with enough words to pass extraction. ".repeat(4);
        let links: String = links
            .iter()
            .map(|l| format!("<a href=\"{l}\">{l}</a>"))
            .collect();
        let body =
            format!("<html><body><main><h1>{title}</h1><p>{text}</p>{links}</main></body></html>");
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn refresh_cites_the_new_page_not_the_dead_one_it_replaced() {
        let moved = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let m = Arc::clone(&moved);
        let port = serve(move |path| {
            let moved = m.load(Ordering::SeqCst);
            match path {
                "/docs/" if moved => html("200 OK", "Home", &["/docs/b/"]),
                "/docs/" => html("200 OK", "Home", &["/docs/a/"]),
                "/docs/a/" if !moved => html("200 OK", "Page A", &[]),
                "/docs/b/" if moved => html("200 OK", "Page B", &[]),
                _ => status("404 Not Found"),
            }
        });
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let docs_url = format!("http://127.0.0.1:{port}/docs/");
        let add = |max_pages| Add {
            url: Some(&docs_url),
            from: None,
            site: Some("mockurls"),
            version: None,
            max_pages,
            models: &[],
            no_embed: true,
            force: false,
        };
        let added = docs::add(state, &add(2)).unwrap();
        assert_eq!(added["index"]["indexed"], 2);
        let (_, _, db) = docs::entries(state).into_iter().next().unwrap();
        let dir = db.with_extension("pages");
        let urls_of = |dir: &Path| -> Value {
            serde_json::from_slice(&std::fs::read(dir.join("urls.json")).unwrap()).unwrap()
        };
        assert_eq!(urls_of(&dir)["2.md"], format!("{docs_url}a/"));

        moved.store(true, Ordering::SeqCst);
        let refreshed = run(
            state,
            Some("mockurls"),
            &TokenDiff::default(),
            &add(2),
            Some(2),
        )
        .unwrap();
        let row = &refreshed["refreshed"][0];
        assert_eq!(
            (row["removed"].as_u64(), row["added"].as_u64()),
            (Some(1), Some(1)),
            "{row}"
        );

        let urls = urls_of(&dir);
        let expected = format!("{docs_url}b/");
        let new_page = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .find(|n| n != "1.md" && n.ends_with(".md"))
            .expect("the new page is on disk");
        assert_eq!(urls[&new_page], expected, "{urls}");
        assert!(
            !urls.to_string().contains("/docs/a/"),
            "a dead page is still cited: {urls}"
        );
        let mut hits = vec![json!({"path": dir.join(&new_page).to_string_lossy()})];
        hits = footnote_search::store::lean(hits);
        assert_eq!(hits[0]["url"], expected);
    }

    #[test]
    fn recheck_asks_several_pages_at_once_but_never_more_than_the_cap() {
        let gauge = Arc::new(Gauge::default());
        let g = Arc::clone(&gauge);
        let port = serve(move |_| {
            g.hold(Duration::from_millis(100));
            status("304 Not Modified")
        });
        let client = Client::default();
        for (n, most) in [
            (0, 0),
            (1, 1),
            (2, 2),
            (3 * RECHECK_WORKERS, RECHECK_WORKERS),
        ] {
            gauge.max.store(0, Ordering::SeqCst);
            gauge.hits.store(0, Ordering::SeqCst);
            let pages = recs(port, n);
            let out = recheck_all(&client, &pages.iter().collect::<Vec<_>>(), None).unwrap();
            assert_eq!(out.len(), n);
            assert!(out.iter().all(|r| matches!(r, Recheck::Same(_))));
            assert_eq!(
                gauge.hits.load(Ordering::SeqCst),
                n,
                "each page is asked once"
            );
            let max = gauge.max.load(Ordering::SeqCst);
            assert!(max <= most, "{n} pages: {max} in flight");
            assert!(max >= most.min(2), "{n} pages: {max} in flight");
        }
    }

    #[test]
    fn recheck_of_slow_pages_takes_less_than_half_the_serial_time() {
        const PAGES: usize = 2 * RECHECK_WORKERS;
        const DELAY: Duration = Duration::from_millis(150);
        let port = serve(|path| {
            if path != "/warm" {
                std::thread::sleep(DELAY);
            }
            status("304 Not Modified")
        });
        let client = Client::default();
        // Builds the loopback agent outside the timed part.
        let _ = client.recheck(
            &format!("http://127.0.0.1:{port}/warm"),
            &Validators::default(),
        );
        let pages = recs(port, PAGES);
        let started = Instant::now();
        let out = recheck_all(&client, &pages.iter().collect::<Vec<_>>(), None).unwrap();
        let took = started.elapsed();
        assert_eq!(out.len(), PAGES);
        // One at a time takes at least PAGES * DELAY (1.2 s); four at a time is two rounds (0.3 s).
        assert!(took < DELAY * PAGES as u32 / 2, "{took:?}");
        assert!(took >= DELAY * (PAGES / RECHECK_WORKERS) as u32, "{took:?}");
    }

    #[test]
    fn mixed_outcomes_are_applied_like_one_request_at_a_time() {
        const TEXT: &str = "Documentation paragraph with enough words to pass extraction. ";
        let html = |word: &str| {
            format!(
                "<html><body><main><h1>Page</h1><p>{}{word}</p></main></body></html>",
                TEXT.repeat(4)
            )
        };
        let same_body = html("same");
        let (pages, discovery) = (Arc::new(Gauge::default()), Arc::new(Gauge::default()));
        let (pg, dg, same) = (
            Arc::clone(&pages),
            Arc::clone(&discovery),
            same_body.clone(),
        );
        let port = serve(move |path| {
            let Some(n) = path.strip_prefix("/p/").and_then(|n| n.parse::<u64>().ok()) else {
                dg.hold(Duration::from_millis(20)); // robots.txt, sitemap
                return status("404 Not Found");
            };
            // The first pages answer last, so the answers arrive out of page order.
            pg.hold(Duration::from_millis(10 * 10u64.saturating_sub(n)));
            let page = |body: &str| {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nETag: \"v2\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            match n {
                2 => status("404 Not Found"),
                3 => status("503 Service Unavailable"),
                4 => page(&html("cosmetic")),
                5 => page(&same),
                6 => status("410 Gone"),
                10 => page(&html("MATERIAL")),
                _ => status("304 Not Modified"),
            }
        });

        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("latest.db");
        let dir = db.with_extension("pages");
        std::fs::create_dir_all(&dir).unwrap();
        let old = |n: usize| Validators {
            etag: Some("\"v1\"".into()),
            last_modified: None,
            hash: if n == 5 {
                footnote_core::hash(same_body.as_bytes())
            } else {
                format!("old-{n}")
            },
            fetched_at: 1,
        };
        let mut side = Sidecar {
            scope: format!("http://127.0.0.1:{port}/p/"),
            max_pages: 10,
            pages: BTreeMap::new(),
            refreshed_unix: 0,
            empty: BTreeMap::new(),
        };
        for n in 1..=10 {
            let url = if n == 7 {
                "not a url".to_string()
            } else {
                format!("http://127.0.0.1:{port}/p/{n}")
            };
            side.pages.insert(
                format!("{n}.md"),
                PageRec {
                    url,
                    validators: old(n),
                },
            );
            std::fs::write(dir.join(format!("{n}.md")), format!("old text of page {n}")).unwrap();
        }
        std::fs::write(dir.join("refresh.json"), serde_json::to_vec(&side).unwrap()).unwrap();

        // The pool gives what one request at a time gives, in page order (1, 10, 2, 3, ... 9).
        let client = Client::default();
        let refs: Vec<&PageRec> = side.pages.values().collect();
        let shape = |r: &Recheck| match r {
            Recheck::Same(v) => format!("same {:?} {}", v.etag, v.hash),
            Recheck::Changed(text, v, links) => {
                format!("changed {:?} {} {text} {links:?}", v.etag, v.hash)
            }
            Recheck::Gone => "gone".to_string(),
            _ => "unreachable".to_string(),
        };
        let serial: Vec<String> = refs
            .iter()
            .map(|p| shape(&client.recheck(&p.url, &p.validators)))
            .collect();
        let kinds: Vec<&str> = serial.iter().filter_map(|s| s.split(' ').next()).collect();
        assert_eq!(
            kinds,
            [
                "same",
                "changed",
                "gone",
                "unreachable",
                "changed",
                "same",
                "gone",
                "unreachable",
                "same",
                "same"
            ]
        );
        let pooled: Vec<String> = recheck_all(&client, &refs, None)
            .unwrap()
            .iter()
            .map(shape)
            .collect();
        assert_eq!(pooled, serial);

        struct Marker;
        impl ChangeJudge for Marker {
            fn is_material(&self, _: &str, new: &str) -> bool {
                new.contains("MATERIAL")
            }
        }
        pages.max.store(0, Ordering::SeqCst);
        let row = one(&client, &Marker, &db, None).unwrap();
        assert_eq!(row["summary"], "4 unchanged, 1 changed, 0 added, 2 removed");
        assert_eq!(row["unchanged"], 4);
        assert_eq!(row["changed"], 1);
        assert_eq!(row["cosmetic_skipped"], 1);
        assert_eq!(row["removed"], 2);
        assert_eq!(row["unreachable"], 2);
        assert_eq!(row["added"], 0);
        assert_eq!(row["pages"], 8);

        let after: Sidecar =
            serde_json::from_slice(&std::fs::read(dir.join("refresh.json")).unwrap()).unwrap();
        assert_eq!(
            after.pages.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "1.md", "10.md", "3.md", "4.md", "5.md", "7.md", "8.md", "9.md"
            ]
        );
        for n in [1, 3, 7, 8, 9] {
            assert_eq!(
                after.pages[&format!("{n}.md")].validators,
                old(n),
                "page {n}"
            );
        }
        for n in [4, 5, 10] {
            let v = &after.pages[&format!("{n}.md")].validators;
            assert_eq!(v.etag.as_deref(), Some("\"v2\""), "page {n}");
            assert!(v.fetched_at > 1, "page {n}");
        }
        assert_eq!(after.pages["5.md"].validators.hash, old(5).hash);
        assert_ne!(after.pages["10.md"].validators.hash, "old-10");
        assert!(after.refreshed_unix > 0);
        let read = |n: usize| std::fs::read_to_string(dir.join(format!("{n}.md"))).unwrap();
        for n in [2, 6] {
            assert!(!dir.join(format!("{n}.md")).exists(), "page {n}");
        }
        for n in [1, 3, 4, 5, 7, 8, 9] {
            assert_eq!(read(n), format!("old text of page {n}"), "page {n}");
        }
        assert!(read(10).contains("MATERIAL"));
        assert!(db.is_file(), "a changed entry is indexed again");

        // Known pages: several at once, never more than the cap. New-page discovery: one request at a time.
        let most = pages.max.load(Ordering::SeqCst);
        assert!(most > 1 && most <= RECHECK_WORKERS, "{most}");
        assert!(discovery.hits.load(Ordering::SeqCst) >= 1);
        assert_eq!(discovery.max.load(Ordering::SeqCst), 1);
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
    fn sidecar_rejects_invalid_page_keys() {
        for ok in ["1.md", "42.md", "guide-v1_2.md"] {
            assert!(validate_page_key(ok).is_ok(), "should accept {ok:?}");
        }
        let bad_keys = [
            "",
            ".md",
            "..md",
            "a..b.md",
            "../escape.md",
            "..\\escape.md",
            "/abs/page.md",
            "\\abs\\page.md",
            "C:\\abs\\page.md",
            "sub/page.md",
            "sub\\page.md",
            "page.txt",
            "refresh.json",
            "bad\0.md",
            "bad\n.md",
        ];
        for bad in bad_keys {
            assert!(validate_page_key(bad).is_err(), "should reject {bad:?}");
        }

        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("latest.db");
        let dir = db.with_extension("pages");
        std::fs::create_dir_all(&dir).unwrap();
        let outside = t.path().join("escape.md");
        std::fs::write(&outside, b"do not touch").unwrap();

        let client = Client::default();
        for bad in [
            "../escape.md",
            "..\\escape.md",
            "/abs/page.md",
            "sub/page.md",
            "page.txt",
        ] {
            let mut pages = BTreeMap::new();
            pages.insert(
                bad.to_string(),
                PageRec {
                    url: "http://127.0.0.1:1/p".into(),
                    validators: Validators::default(),
                },
            );
            let side = Sidecar {
                scope: "http://127.0.0.1:1/".into(),
                max_pages: 10,
                pages,
                refreshed_unix: 0,
                empty: BTreeMap::new(),
            };
            std::fs::write(dir.join("refresh.json"), serde_json::to_vec(&side).unwrap()).unwrap();
            let err = one(&client, &TokenDiff::default(), &db, None).unwrap_err();
            assert!(
                err.to_string().contains("invalid refresh.json page key"),
                "{bad}: {err:#}"
            );
        }
        assert_eq!(std::fs::read(&outside).unwrap(), b"do not touch");
    }

    #[test]
    fn one_rejects_oversized_and_linked_refresh_json() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("latest.db");
        let dir = db.with_extension("pages");
        std::fs::create_dir_all(&dir).unwrap();
        let client = Client::default();

        // Valid JSON padded past `MAX_FILE` must fail on size, not skip or parse unboundedly.
        let sidecar_path = dir.join("refresh.json");
        let mut oversized = br#"{"scope":"http://127.0.0.1:1/","max_pages":1,"pages":{}}"#.to_vec();
        oversized.resize(footnote_core::MAX_FILE as usize + 1, b' ');
        std::fs::write(&sidecar_path, &oversized).unwrap();
        let err = one(&client, &TokenDiff::default(), &db, None).unwrap_err();
        assert!(
            format!("{err:#}").contains("16 MiB"),
            "oversized refresh.json must fail with size cap: {err:#}"
        );

        // Direct symlink at `refresh.json` (always tested on Unix; best-effort on Windows).
        let outside_dir = t.path().join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_sidecar = outside_dir.join("refresh.json");
        std::fs::write(
            &outside_sidecar,
            br#"{"scope":"http://127.0.0.1:1/","max_pages":1,"pages":{}}"#,
        )
        .unwrap();
        std::fs::remove_file(&sidecar_path).unwrap();
        if link_file(&outside_sidecar, &sidecar_path) {
            let err = one(&client, &TokenDiff::default(), &db, None).unwrap_err();
            assert!(
                format!("{err:#}").contains("symlinks/reparse points"),
                "symlinked refresh.json must fail: {err:#}"
            );
            std::fs::remove_file(&sidecar_path).unwrap();
        }

        // Symlinked/junctioned `.pages` directory must fail cleanly on every OS.
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(link_dir(&outside_dir, &dir));
        let err = one(&client, &TokenDiff::default(), &db, None).unwrap_err();
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "linked pages dir must fail: {err:#}"
        );
        remove_dir_link(&dir);
    }

    #[test]
    fn refresh_honors_robots_crawl_delay_and_serializes_requests() {
        let gauge = Arc::new(Gauge::default());
        let times: Arc<std::sync::Mutex<Vec<Instant>>> = Arc::default();
        let (g, ts) = (Arc::clone(&gauge), Arc::clone(&times));
        let port = serve(move |path| {
            if path == "/robots.txt" {
                let body = "User-agent: *\nCrawl-delay: 1\n";
                return format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
            if path.starts_with("/p/") {
                ts.lock().unwrap().push(Instant::now());
                g.hold(Duration::from_millis(80));
                return status("304 Not Modified");
            }
            status("404 Not Found")
        });

        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("latest.db");
        let dir = db.with_extension("pages");
        std::fs::create_dir_all(&dir).unwrap();
        let mut pages = BTreeMap::new();
        for n in 1..=5 {
            pages.insert(
                format!("{n}.md"),
                PageRec {
                    url: format!("http://127.0.0.1:{port}/p/{n}"),
                    validators: Validators::default(),
                },
            );
            std::fs::write(dir.join(format!("{n}.md")), format!("page {n}")).unwrap();
        }
        let side = Sidecar {
            scope: format!("http://127.0.0.1:{port}/p/"),
            max_pages: 5,
            pages,
            refreshed_unix: 0,
            empty: BTreeMap::new(),
        };
        std::fs::write(dir.join("refresh.json"), serde_json::to_vec(&side).unwrap()).unwrap();

        let client = Client::default();
        let row = one(&client, &TokenDiff::default(), &db, None).unwrap();
        assert_eq!(row["unchanged"], 5, "{row}");
        assert_eq!(row["unreachable"], 0, "{row}");
        assert_eq!(
            gauge.max.load(Ordering::SeqCst),
            1,
            "Crawl-delay must run with 1 worker"
        );
        let stamps = times.lock().unwrap().clone();
        assert_eq!(stamps.len(), 5, "each page requested once");
        for pair in stamps.windows(2) {
            let gap = pair[1].duration_since(pair[0]);
            assert!(
                gap >= Duration::from_millis(900),
                "expected >= 900ms between requests under Crawl-delay: 1, got {gap:?}"
            );
        }
    }

    #[test]
    fn refresh_retries_429_with_retry_after() {
        let p1_times: Arc<std::sync::Mutex<Vec<Instant>>> = Arc::default();
        let p1_hits = Arc::new(AtomicUsize::new(0));
        let (ts, hits) = (Arc::clone(&p1_times), Arc::clone(&p1_hits));
        let port = serve(move |path| match path {
            "/robots.txt" => status("404 Not Found"),
            "/p/1" => {
                ts.lock().unwrap().push(Instant::now());
                if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                } else {
                    status("304 Not Modified")
                }
            }
            p if p.starts_with("/p/") => status("304 Not Modified"),
            _ => status("404 Not Found"),
        });

        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("latest.db");
        let dir = db.with_extension("pages");
        std::fs::create_dir_all(&dir).unwrap();
        let mut pages = BTreeMap::new();
        for n in 1..=4 {
            pages.insert(
                format!("{n}.md"),
                PageRec {
                    url: format!("http://127.0.0.1:{port}/p/{n}"),
                    validators: Validators::default(),
                },
            );
            std::fs::write(dir.join(format!("{n}.md")), format!("page {n}")).unwrap();
        }
        let side = Sidecar {
            scope: format!("http://127.0.0.1:{port}/p/"),
            max_pages: 4,
            pages,
            refreshed_unix: 0,
            empty: BTreeMap::new(),
        };
        std::fs::write(dir.join("refresh.json"), serde_json::to_vec(&side).unwrap()).unwrap();

        let client = Client::default();
        let row = one(&client, &TokenDiff::default(), &db, None).unwrap();
        assert_eq!(row["unreachable"], 0, "429 must be retried: {row}");
        assert_eq!(row["unchanged"], 4, "{row}");
        let stamps = p1_times.lock().unwrap().clone();
        assert_eq!(stamps.len(), 2, "page 1 must be retried once");
        let gap = stamps[1].duration_since(stamps[0]);
        assert!(
            gap >= Duration::from_millis(900),
            "expected >= 900ms before retrying 429 with Retry-After: 1, got {gap:?}"
        );
    }

    #[test]
    fn gone_page_remove_error_leaves_sidecar_urls_and_index_unchanged() {
        let port = serve(|_| status("404 Not Found"));
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("latest.db");
        let dir = db.with_extension("pages");
        std::fs::create_dir_all(&dir).unwrap();
        let page_file = dir.join("1.md");
        std::fs::write(
            &page_file,
            "# GonePage\nGonePageSentinel documentation content with enough words.\n",
        )
        .unwrap();
        let urls_bytes = serde_json::to_vec(&serde_json::json!({
            "1.md": format!("http://127.0.0.1:{port}/p/1")
        }))
        .unwrap();
        let urls_path = dir.join(URLS);
        std::fs::write(&urls_path, &urls_bytes).unwrap();
        reindex(&db, &dir).unwrap();

        let mut pages = BTreeMap::new();
        pages.insert(
            "1.md".to_string(),
            PageRec {
                url: format!("http://127.0.0.1:{port}/p/1"),
                validators: Validators::default(),
            },
        );
        let side = Sidecar {
            scope: format!("http://127.0.0.1:{port}/p/"),
            max_pages: 5,
            pages,
            refreshed_unix: 0,
            empty: BTreeMap::new(),
        };
        let sidecar_bytes = serde_json::to_vec(&side).unwrap();
        let sidecar_path = dir.join("refresh.json");
        std::fs::write(&sidecar_path, &sidecar_bytes).unwrap();

        #[cfg(windows)]
        let _lock_handle = {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_SHARE_READ only: allows reading the page while denying delete.
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&page_file)
                .unwrap()
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&dir).unwrap().permissions();
            perms.set_mode(0o555);
            std::fs::set_permissions(&dir, perms).unwrap();
        }

        let client = Client::default();
        let res = one(&client, &TokenDiff::default(), &db, None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&dir).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&dir, perms).unwrap();
        }
        #[cfg(windows)]
        drop(_lock_handle);

        assert!(res.is_err(), "expected remove_file failure, got {res:?}");
        assert!(page_file.is_file(), "page file must remain");
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), sidecar_bytes);
        assert_eq!(std::fs::read(&urls_path).unwrap(), urls_bytes);
        let c = crate::app::open(&db, true).unwrap();
        let hits =
            footnote_search::store::search(&c, "GonePageSentinel", 5, &Default::default()).unwrap();
        assert!(
            !hits["results"].as_array().unwrap().is_empty(),
            "index must remain unchanged: {hits}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn failed_sidecar_write_reindexes_so_added_page_is_not_searchable() {
        let port = serve(|path| match path {
            "/robots.txt" => status("404 Not Found"),
            "/p/1" => {
                let text = "AlbatrossKeepOne paragraph with enough words. ".repeat(4);
                let body = format!(
                    "<html><body><main><h1>One</h1><p>{text}</p><a href=\"/p/2\">two</a></main></body></html>"
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }
            "/p/2" => {
                let text = "FlamingoDropTwo paragraph with enough words. ".repeat(4);
                let body =
                    format!("<html><body><main><h1>Two</h1><p>{text}</p></main></body></html>");
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            }
            _ => status("404 Not Found"),
        });

        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("latest.db");
        let dir = db.with_extension("pages");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("1.md"),
            "# One\nAlbatrossKeepOne paragraph with enough words.\n",
        )
        .unwrap();
        reindex(&db, &dir).unwrap();

        let mut pages = BTreeMap::new();
        pages.insert(
            "1.md".to_string(),
            PageRec {
                url: format!("http://127.0.0.1:{port}/p/1"),
                validators: Validators::default(),
            },
        );
        let side = Sidecar {
            scope: format!("http://127.0.0.1:{port}/p/"),
            max_pages: 5,
            pages,
            refreshed_unix: 0,
            empty: BTreeMap::new(),
        };
        let sidecar_bytes = serde_json::to_vec(&side).unwrap();
        let sidecar_path = dir.join("refresh.json");
        std::fs::write(&sidecar_path, &sidecar_bytes).unwrap();

        // FILE_SHARE_READ only: Sidecar::load can read refresh.json, while replacing it fails.
        let _lock_handle = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&sidecar_path)
                .unwrap()
        };

        let client = Client::default();
        let res = one(&client, &TokenDiff::default(), &db, None);
        drop(_lock_handle);
        let err = res.expect_err("expected refresh.json write failure");
        assert!(
            format!("{err:#}").contains("refresh.json"),
            "unexpected error (expected refresh.json write failure): {err:#}"
        );
        assert!(!dir.join("2.md").exists(), "added page must be removed");
        assert_eq!(std::fs::read(&sidecar_path).unwrap(), sidecar_bytes);
        let c = crate::app::open(&db, true).unwrap();
        let added_hits =
            footnote_search::store::search(&c, "FlamingoDropTwo", 5, &Default::default()).unwrap();
        assert!(
            added_hits["results"].as_array().unwrap().is_empty(),
            "added page must not remain searchable after failed refresh.json write: {added_hits}"
        );
        let existing_hits =
            footnote_search::store::search(&c, "AlbatrossKeepOne", 5, &Default::default()).unwrap();
        assert!(
            !existing_hits["results"].as_array().unwrap().is_empty(),
            "existing page must remain searchable: {existing_hits}"
        );
    }

    #[test]
    fn update_urls_rejects_corrupt_json_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let urls_path = tmp.path().join(URLS);
        let corrupt = b"{not valid json";
        std::fs::write(&urls_path, corrupt).unwrap();

        let err = update_urls(
            tmp.path(),
            &[],
            &[("1.md".to_string(), "https://example.com/1".to_string())],
        )
        .expect_err("corrupt urls.json must return an error");
        let msg = format!("{err:#}");
        assert!(msg.contains(URLS), "unexpected error: {msg}");
        assert!(msg.contains("not valid JSON"), "unexpected error: {msg}");
        assert_eq!(std::fs::read(&urls_path).unwrap(), corrupt);
    }
}
