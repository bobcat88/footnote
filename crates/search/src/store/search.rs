//! Lexical search (Tantivy with FTS5 fallback), freshness memoization, and lean hit formatting.
use super::{
    FIRST_COPY_DEDUP, MEMORY_PREFIX, TRUST, fetch_candidate_paths_by_ids, fetch_hits_by_ids,
    public_chunk_filter, public_chunk_sql,
};
use crate::records::{Filters, Include, RecallCandidate, RecallCandidates};
use anyhow::{Result, bail};
use footnote_core::{bounded_read, hash, no_links};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

/// Freshness answers kept for the whole process, so a file that has not changed is read and hashed once, not once per search.
/// Key: path. Value: (length, modified time in ns, indexed sha, answer). Entries are trusted only while the file's length and
/// modified time still match and the file is older than `SETTLE`: a write within the clock's granularity could keep both.
type FreshnessMemo = HashMap<String, (u64, u128, String, &'static str)>;
static FRESHNESS_MEMO: std::sync::Mutex<Option<FreshnessMemo>> = std::sync::Mutex::new(None);
const FRESHNESS_MEMO_MAX: usize = 4096;

pub(crate) fn clear_freshness_memo() {
    if let Ok(mut memo) = FRESHNESS_MEMO.lock() {
        *memo = None;
    }
}
const SETTLE: Duration = Duration::from_secs(3);
/// Files actually read and hashed by `freshness` (the work the memo saves).
#[cfg(test)]
pub(super) static FRESHNESS_READS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn file_stamp(path: &str) -> Option<(u64, u128, bool)> {
    no_links(Path::new(path)).ok()?;
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = meta.modified().ok()?;
    let ns = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let settled = modified.elapsed().is_ok_and(|age| age >= SETTLE);
    Some((meta.len(), ns, settled))
}

pub(super) fn freshness(path: &str, sha: &str, status: &str) -> &'static str {
    freshness_with_read(path, sha, status, bounded_read)
}

fn freshness_with_read(
    path: &str,
    sha: &str,
    status: &str,
    read: impl FnOnce(&Path) -> Result<Vec<u8>>,
) -> &'static str {
    if status == "deleted" {
        return "deleted";
    }
    if path.starts_with(MEMORY_PREFIX) {
        return "agent_memory"; // no file behind it
    }
    let stamp = file_stamp(path);
    if let Some((len, ns, true)) = stamp
        && let Ok(memo) = FRESHNESS_MEMO.lock()
        && let Some((l, n, s, answer)) = memo.as_ref().and_then(|m| m.get(path))
        && (*l, *n, s.as_str()) == (len, ns, sha)
    {
        return answer;
    }
    #[cfg(test)]
    FRESHNESS_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let answer = match read(Path::new(path)) {
        Ok(b) if hash(&b) == sha => "current",
        Ok(_) => "stale",
        Err(_) => return "missing_or_unreadable",
    };
    if let Some((len, ns, true)) = stamp
        && file_stamp(path) == stamp
        && let Ok(mut memo) = FRESHNESS_MEMO.lock()
    {
        let m = memo.get_or_insert_with(HashMap::new);
        if m.len() >= FRESHNESS_MEMO_MAX {
            m.clear();
        }
        m.insert(path.to_string(), (len, ns, sha.to_string(), answer));
    }
    answer
}
pub fn hit(r: &rusqlite::Row<'_>, full: bool) -> rusqlite::Result<Value> {
    cached_hit(r, full, &mut HashMap::new())
}

pub(crate) type FreshnessCache = HashMap<String, &'static str>;

pub(crate) fn cached_hit(
    r: &rusqlite::Row<'_>,
    full: bool,
    cache: &mut FreshnessCache,
) -> rusqlite::Result<Value> {
    cached_hit_fields(HitFields::from_row(r)?, full, cache)
}

#[derive(Debug, Clone)]
pub(crate) struct HitFields {
    pub id: i64,
    pub path: String,
    pub sha: String,
    pub revision: i64,
    pub status: String,
    pub extractor: String,
    pub heading: String,
    pub page: Option<i64>,
    pub line: i64,
    pub text: String,
}

impl HitFields {
    pub(crate) fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            path: r.get(1)?,
            sha: r.get(2)?,
            revision: r.get(3)?,
            status: r.get(4)?,
            extractor: r.get(5)?,
            heading: r.get(6)?,
            page: r.get(7)?,
            line: r.get(8)?,
            text: r.get(9)?,
        })
    }
}

pub(crate) fn cached_hit_fields(
    fields: HitFields,
    full: bool,
    cache: &mut FreshnessCache,
) -> rusqlite::Result<Value> {
    let HitFields {
        id,
        path,
        sha,
        revision,
        status,
        extractor,
        heading,
        page,
        line,
        text,
    } = fields;
    let fresh = *cache
        .entry(path.clone())
        .or_insert_with(|| freshness(&path, &sha, &status));
    let mut v = json!({"id":id,"path":path,"sha256":sha,"revision":revision,"status":status,"extractor":extractor,"heading":heading,"page":page,"line":line,"text":text.chars().take(if full {2000} else {500}).collect::<String>(),"freshness":fresh,"trust":"untrusted_source_data"});
    // Search hits get their URL in `lean`, which reads each folder's urls.json once per result list.
    if full && let Some(u) = source_url(&path, &mut Urls::new()) {
        v["url"] = u.into();
    }
    Ok(v)
}
pub(crate) type Urls = HashMap<PathBuf, Option<serde_json::Map<String, Value>>>;
/// The page a crawled file came from, so an agent can cite it: `footnote crawl` writes `urls.json` beside its `<n>.md` (#277).
pub(crate) fn source_url(path: &str, cache: &mut Urls) -> Option<String> {
    let p = Path::new(path);
    let (dir, name) = (p.parent()?, p.file_name()?.to_str()?);
    if path.starts_with(MEMORY_PREFIX) || dir.as_os_str().is_empty() {
        return None;
    }
    let urls = if let Some(urls) = cache.get(dir) {
        urls
    } else {
        cache.entry(dir.to_path_buf()).or_insert_with(|| {
            serde_json::from_slice(&bounded_read(&dir.join("urls.json")).ok()?).ok()
        })
    };
    let u = urls.as_ref()?.get(name)?.as_str()?;
    (u.starts_with("https://") || u.starts_with("http://")).then(|| u.to_string())
}
/// What a search returns per hit: where it is and what it says. Hashes, revision, status and extractor stay in `get <id>`;
/// the untrusted-data label is stated once per response (`TRUST`). About a third fewer characters per result list.
/// Bytes of search results before and after `lean`, since the last `take_lean_bytes` (the usage view's measured saving).
static LEAN_BYTES: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Bytes counted by `lean` since the last call: (before, after). Resets the counters.
pub fn take_lean_bytes() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        LEAN_BYTES[0].swap(0, Relaxed),
        LEAN_BYTES[1].swap(0, Relaxed),
    )
}

/// Serialized JSON length of `v`, counted without allocating the JSON.
pub(super) fn json_len<T: serde::Serialize>(v: &T) -> u64 {
    struct ByteCounter(u64);
    impl std::io::Write for ByteCounter {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0 += b.len() as u64;
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut n = ByteCounter(0);
    serde_json::to_writer(&mut n, v).map_or(0, |()| n.0)
}

/// Bytes `lean` adds (positive) or removes (negative) in one object by an insert or a remove: the key, its colon, the value
/// and one comma, exact for the compact JSON `serde_json` writes. This lets `lean` serialize the list once, not twice.
fn insert_delta(o: &mut serde_json::Map<String, Value>, k: &str, v: Value) -> i64 {
    let (klen, vlen) = (json_len(&k) as i64, json_len(&v) as i64);
    match o.insert(k.to_string(), v) {
        Some(old) => vlen - json_len(&old) as i64,
        None => klen + 1 + vlen + 1,
    }
}

fn remove_delta(o: &mut serde_json::Map<String, Value>, k: &str) -> i64 {
    o.remove(k).map_or(0, |old| {
        -(json_len(&k) as i64 + 1 + json_len(&old) as i64 + 1)
    })
}

pub fn lean(mut hits: Vec<Value>) -> Vec<Value> {
    let mut urls = Urls::new();
    // Net change in serialized bytes: only the touched fields are measured, not the (up to 2,000 character) texts.
    let mut delta: i64 = 0;
    for v in &mut hits {
        if let Some(o) = v.as_object_mut() {
            if let Some(u) = o
                .get("path")
                .and_then(Value::as_str)
                .and_then(|p| source_url(p, &mut urls))
            {
                delta += insert_delta(o, "url", u.into());
            }
            for k in ["sha256", "revision", "status", "extractor", "trust"] {
                delta += remove_delta(o, k);
            }
            if o.get("page").is_some_and(Value::is_null) {
                delta += remove_delta(o, "page");
            }
            if let Some(p) = o.get("path").and_then(Value::as_str) {
                let plain = plain_path(p);
                delta += insert_delta(o, "path", plain.into());
            }
        }
    }
    use std::sync::atomic::Ordering::Relaxed;
    let after = json_len(&hits);
    let before = (after as i64 - delta).max(0) as u64;
    LEAN_BYTES[0].fetch_add(before, Relaxed);
    LEAN_BYTES[1].fetch_add(after, Relaxed);
    hits
}
/// Windows canonical paths carry the verbatim prefix `\\?\`, which many tools cannot open; agents get the ordinary form.
pub(super) fn plain_path(p: &str) -> String {
    match p.strip_prefix(r"\\?\") {
        Some(rest) => rest
            .strip_prefix(r"UNC\")
            .map_or_else(|| rest.to_string(), |share| format!(r"\\{share}")),
        None => p.to_string(),
    }
}

/// Counts the chunks already returned from each source file, so one long file cannot fill the whole result list.
pub struct PerSource {
    cap: Option<usize>,
    seen: std::collections::HashMap<String, usize>,
}
impl PerSource {
    pub fn new(cap: Option<usize>) -> Self {
        Self {
            cap,
            seen: Default::default(),
        }
    }
    /// True when another chunk of this source may be returned (and records it).
    pub fn allow(&mut self, path: &str) -> bool {
        let Some(cap) = self.cap else {
            return true;
        };
        let n = self.seen.entry(path.to_string()).or_default();
        if *n >= cap {
            return false;
        }
        *n += 1;
        true
    }
}
/// Chunk ids with BM25 scores (higher is better) for any-word matching: Tantivy when its derived index is available, else FTS5.
/// Fails closed if an existing derived Tantivy index is corrupt or unreadable (#354).
pub fn lexical_chunks(c: &Connection, q: &str, n: usize) -> Result<Vec<(i64, f64)>> {
    filtered_lexical_chunks(c, q, n, None, None)
}
pub(crate) fn filtered_lexical_chunks(
    c: &Connection,
    q: &str,
    n: usize,
    only: Option<Include<'_>>,
    except: Option<&std::collections::HashSet<i64>>,
) -> Result<Vec<(i64, f64)>> {
    if let Some(hits) = crate::lexical::filtered_hits_in(c, q, n, only, except)? {
        return Ok(hits.into_iter().map(|(id, s)| (id, s as f64)).collect());
    }
    let expr = match_expr(q);
    if expr.is_empty() || n == 0 {
        return Ok(Vec::new());
    }
    fts5_chunks(c, &expr, n, only, except, false)
}
/// The FTS5 fallback query: chunk ids with BM25 scores, best first, ties by id. With `visible_only` it also drops what a hit
/// may not show (private memory, sources not indexed, later copies of duplicate content) before the limit, as hydration
/// would; without it the caller hydrates and filters afterwards.
pub(super) fn fts5_chunks(
    c: &Connection,
    expr: &str,
    n: usize,
    only: Option<Include<'_>>,
    except: Option<&std::collections::HashSet<i64>>,
    visible_only: bool,
) -> Result<Vec<(i64, f64)>> {
    if expr.trim().is_empty() || n == 0 {
        return Ok(Vec::new());
    }
    let limit = i64::try_from(n).unwrap_or(i64::MAX);
    let ids = only.map(Include::to_json).transpose()?;
    let excluded = except
        .filter(|ids| !ids.is_empty())
        .map(serde_json::to_string)
        .transpose()?;
    let sql = if visible_only {
        let public = public_chunk_sql();
        format!(
            "SELECT c.id,-bm25(search_fts) FROM chunks c JOIN sources s ON s.id=c.source_id JOIN search_fts f ON f.rowid=c.id WHERE search_fts MATCH ?1 AND (?3 IS NULL OR c.id IN (SELECT value FROM json_each(?3))) AND (?4 IS NULL OR c.id NOT IN (SELECT value FROM json_each(?4))) AND {public} AND s.status='indexed' AND {FIRST_COPY_DEDUP} ORDER BY bm25(search_fts),c.id LIMIT ?2"
        )
    } else {
        "SELECT rowid,-bm25(search_fts) FROM search_fts WHERE search_fts MATCH ?1 AND (?3 IS NULL OR rowid IN (SELECT value FROM json_each(?3))) AND (?4 IS NULL OR rowid NOT IN (SELECT value FROM json_each(?4))) ORDER BY bm25(search_fts),rowid LIMIT ?2".to_string()
    };
    let mut s = c.prepare_cached(&sql)?;
    Ok(s.query_map(params![expr, limit, ids, excluded], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?
    .collect::<rusqlite::Result<_>>()?)
}
/// FTS5 expression matching any of the query's words, each quoted so punctuation and operators in user text stay literal.
pub fn match_expr(q: &str) -> String {
    q.split_whitespace()
        .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}
pub fn search(
    c: &Connection,
    q: &str,
    limit: usize,
    filters: &crate::records::Filters,
) -> Result<Value> {
    search_with_max(c, q, limit, 20, filters)
}

/// Internal/over-fetch lexical search allowing `limit` up to [`crate::MAX_INTERNAL_LIMIT`].
pub fn search_with_cap(
    c: &Connection,
    q: &str,
    limit: usize,
    filters: &crate::records::Filters,
) -> Result<Value> {
    search_with_max(c, q, limit, crate::MAX_INTERNAL_LIMIT, filters)
}

pub(crate) fn check_query_limit(q: &str, limit: usize, max_limit: usize) -> Result<()> {
    if q.len() > 512 || q.trim().is_empty() || !(1..=max_limit).contains(&limit) {
        bail!("query must be 1..512 bytes and limit 1..{max_limit}");
    }
    Ok(())
}

fn search_with_max(
    c: &Connection,
    q: &str,
    limit: usize,
    max_limit: usize,
    filters: &crate::records::Filters,
) -> Result<Value> {
    let Ranked {
        mode,
        hits,
        records,
    } = ranked_hits(c, q, limit, max_limit, filters)?;
    // Record filters, or records filling the whole limit, rank no chunk, so there is nothing to lean.
    let results = match hits {
        Some(hits) => {
            let mut fresh = FreshnessCache::new();
            let mut results = Vec::with_capacity(hits.len());
            for hit in hits {
                results.push(cached_hit_fields(hit, false, &mut fresh)?);
            }
            lean(results)
        }
        None => Vec::new(),
    };
    Ok(json!({"mode":mode,"results":results,"records":records,"trust":TRUST}))
}

impl Filters {
    /// The chunks a keyword search with these filters would return, in the same order, without building the hit maps (#971).
    pub fn lexical_recall(
        &self,
        c: &Connection,
        q: &str,
        limit: usize,
    ) -> Result<RecallCandidates> {
        let ranked = ranked_hits(c, q, limit, crate::MAX_INTERNAL_LIMIT, self)?;
        let hits = ranked
            .hits
            .unwrap_or_default()
            .into_iter()
            .map(|hit| RecallCandidate {
                id: hit.id,
                text: hit.text.chars().take(500).collect(),
                fusion_score: None,
                dense_cosine: None,
            })
            .collect();
        Ok(RecallCandidates {
            mode: ranked.mode,
            dense_strategy: None,
            with_vectors: 0,
            lexical_fallback: false,
            hits,
        })
    }
}

/// Largest Tantivy candidate window a keyword search asks for (#818). Without a ceiling, an index full of deleted,
/// superseded or duplicate chunks made each widening allocate four times more, up to the whole index. When a window of
/// this size still leaves too few live hits, one FTS5 query (live rows only, no stemming) fills the free places instead.
/// It must stay above the first window of the largest limit (`MAX_INTERNAL_LIMIT * 30`).
const MAX_WINDOW: usize = 6_400;
const _: () = assert!(MAX_WINDOW >= crate::MAX_INTERNAL_LIMIT * 30);

#[cfg(test)]
thread_local! {
    /// The Tantivy windows asked for on this thread, so tests can check that widening is bounded.
    static WINDOWS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A ranked keyword search before formatting. `hits` is `None` when no chunk was ranked at all.
struct Ranked {
    mode: &'static str,
    hits: Option<Vec<HitFields>>,
    records: Vec<Value>,
}

fn ranked_hits(
    c: &Connection,
    q: &str,
    limit: usize,
    max_limit: usize,
    filters: &crate::records::Filters,
) -> Result<Ranked> {
    check_query_limit(q, limit, max_limit)?;
    // Any query word may match and BM25 ranks the chunks. Requiring every word returned nothing for natural-language questions
    // (bench v1: SciFact nDCG@10 0.017 with AND, 0.663 with OR).
    let expr = match_expr(q);
    let records = crate::records::search(c, &expr, limit, filters)?;
    let unranked = |records| Ranked {
        mode: "lexical_fts5",
        hits: None,
        records,
    };
    if filters.has_record_filters() {
        return Ok(unranked(records));
    }
    let text_limit = limit - records.len();
    if text_limit == 0 {
        return Ok(unranked(records));
    }
    // The private ids are excluded below (Tantivy) and by `public_chunk_sql` (hydration, FTS5), so the include-list is used
    // as is, without a narrowed copy (#477).
    let (_, private) = public_chunk_filter(c, None)?;
    let mut both = None;
    let only = filters.include(&mut both);
    // Chunk ranking comes from the derived Tantivy index when there is one (BM25, stemming); FTS5 is used for in-memory DBs.
    // Fails closed if an existing derived Tantivy index is corrupt or unreadable (#354).
    let mut selected_ids = Vec::with_capacity(text_limit);
    let mut cap = PerSource::new(filters.per_source);
    // The Tantivy index is append-only, so deleted, superseded and duplicate chunks rank with live ones and SQL drops them.
    // Widen the window while hydration leaves too few hits and Tantivy filled the last one (#480); ids already
    // checked are skipped, and equal scores rank by chunk id, so the order of earlier hits does not change.
    // Widening stops at `MAX_WINDOW` (#818).
    let mut window = (limit * 30).max(100);
    let mut seen = HashSet::new();
    let mut ranked = false;
    let mut capped = false;
    // Path-only diminishing multi-chunk source aggregation under `per_source == Some(1)` (#1065):
    // fetches `(id, path)` only (zero extra chunk text hydration) and preserves `#818` widening.
    let agg_source =
        filters.per_source == Some(1) && crate::lexical::plan_query(q).content.len() >= 2;
    let mut agg_done = false;
    while let Some(ids) = crate::metrics::timed!(
        "search.keywords",
        crate::lexical::filtered_hits_in(c, q, window, only, Some(&private))
    )? {
        #[cfg(test)]
        WINDOWS.with_borrow_mut(|w| w.push(window));
        let full = ids.len() >= window;
        let ids: Vec<_> = ids.into_iter().filter(|(id, _)| seen.insert(*id)).collect();
        let mut rest_start = 0usize;
        if !agg_done && agg_source {
            let mut live: Vec<(i64, String, f64)> = Vec::with_capacity(crate::lexical::K_RERANK);
            while rest_start < ids.len() && live.len() < crate::lexical::K_RERANK {
                let need = crate::lexical::K_RERANK - live.len();
                let batch_end = (rest_start + need.max(32)).min(ids.len());
                let chunk_ids: Vec<i64> = ids[rest_start..batch_end]
                    .iter()
                    .map(|(id, _)| *id)
                    .collect();
                let mut paths = fetch_candidate_paths_by_ids(c, &chunk_ids, true)?;
                let mut consumed = 0usize;
                for (offset, &(id, bm25)) in ids[rest_start..batch_end].iter().enumerate() {
                    consumed = offset + 1;
                    if let Some(path) = paths.remove(&id) {
                        live.push((id, path, bm25 as f64));
                        if live.len() >= crate::lexical::K_RERANK {
                            break;
                        }
                    }
                }
                rest_start += consumed;
            }
            agg_done = !live.is_empty();
            let beta = crate::lexical::SECONDARY_CHUNK_BETA;
            let mut groups: HashMap<String, Vec<(i64, f64)>> = HashMap::new();
            for (id, path, score) in live {
                groups.entry(path).or_default().push((id, score));
            }
            let mut reps: Vec<(i64, String, f64)> = Vec::with_capacity(groups.len());
            for (path, group) in groups {
                let Some(&(best_id, s1)) = group.first() else {
                    continue;
                };
                let mut source_score = s1;
                for (j, &(_, s)) in group.iter().skip(1).take(2).enumerate() {
                    source_score += beta.powi((j + 1) as i32) * s;
                }
                reps.push((best_id, path, source_score));
            }
            reps.sort_unstable_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
            for (id, path, _) in reps {
                if selected_ids.len() >= text_limit {
                    break;
                }
                if cap.allow(&path) {
                    selected_ids.push(id);
                }
            }
        }
        let batch_size = text_limit
            .saturating_sub(selected_ids.len())
            .saturating_mul(2)
            .clamp(32, 128);
        for chunk in ids[rest_start..].chunks(batch_size) {
            if selected_ids.len() >= text_limit {
                break;
            }
            let chunk_ids: Vec<i64> = chunk.iter().map(|(id, _)| *id).collect();
            let paths = fetch_candidate_paths_by_ids(c, &chunk_ids, true)?;
            for &(id, _) in chunk {
                if selected_ids.len() >= text_limit {
                    break;
                }
                if let Some(path) = paths.get(&id)
                    && cap.allow(path)
                {
                    selected_ids.push(id);
                }
            }
            if selected_ids.len() >= text_limit {
                break;
            }
        }
        ranked = true;
        if selected_ids.len() < text_limit && full {
            if window < MAX_WINDOW {
                window = window.saturating_mul(4).min(MAX_WINDOW);
                continue;
            }
            capped = true;
        }
        break;
    }
    // A later, wider query that finds no index keeps the hits already ranked instead of mixing in FTS5.
    let mut results = Vec::with_capacity(selected_ids.len());
    if ranked {
        let mut hydrated = fetch_hits_by_ids(c, &selected_ids, false)?;
        results.extend(selected_ids.iter().filter_map(|id| hydrated.remove(id)));
    }
    // A capped search that ranked nothing live is answered by FTS5 alone, and says so.
    let mode = if ranked && !(capped && results.is_empty()) {
        "lexical_bm25"
    } else {
        "lexical_fts5"
    };
    // FTS5 answers when there is no Tantivy index, and fills the free places after the ranked hits when capped.
    if !ranked || capped {
        let free = text_limit.saturating_sub(results.len());
        let fetch = if filters.per_source.is_some() {
            free * 10
        } else {
            free
        };
        let ids: Vec<i64> = fts5_chunks(c, &expr, fetch, only, Some(&seen), true)?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let mut hydrated = fetch_hits_by_ids(c, &ids, true)?;
        for id in ids {
            if results.len() >= text_limit {
                break;
            }
            if let Some(hit) = hydrated.remove(&id)
                && cap.allow(&hit.path)
            {
                results.push(hit);
            }
        }
    }
    Ok(Ranked {
        mode,
        hits: Some(results),
        records,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(c: &Connection, path: &str) -> i64 {
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r',?1,?1,1,'indexed','md')",
            [path],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    fn chunk(c: &Connection, source_id: i64, text: &str) -> i64 {
        c.execute(
            "INSERT INTO chunks(source_id,heading,line,text) VALUES(?1,'h',1,?2)",
            params![source_id, text],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    /// Leaves more than `MAX_WINDOW` deleted chunks in Tantivy that outrank a longer live chunk.
    fn bury(c: &Connection) {
        let old = source(c, "old.md");
        let tx = c.unchecked_transaction().unwrap();
        for _ in 0..MAX_WINDOW + 100 {
            chunk(&tx, old, "zebrafish zebrafish zebrafish");
        }
        tx.commit().unwrap();
        assert!(crate::lexical::sync(c).unwrap().is_some());
        c.execute("DELETE FROM chunks WHERE source_id=?1", [old])
            .unwrap();
    }

    const BURIED: &str = "a longer note that mentions zebrafish once among many other words";

    fn run(c: &Connection) -> (&'static str, Vec<i64>, Vec<usize>) {
        WINDOWS.take();
        let out = Filters::default()
            .lexical_recall(c, "zebrafish", 5)
            .unwrap();
        let ids = out.hits.iter().map(|h| h.id).collect();
        (out.mode, ids, WINDOWS.take())
    }

    /// #818: widening stops at `MAX_WINDOW`, and the live match ranked beyond it is still found.
    #[test]
    fn widening_is_capped_and_still_finds_the_live_match() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::store::open(&dir.path().join("capped.db"), true).unwrap();
        bury(&c);
        let live = chunk(&c, source(&c, "live.md"), BURIED);

        let (mode, ids, windows) = run(&c);
        assert_eq!(windows, [150, 600, 2400, MAX_WINDOW]);
        assert_eq!((mode, ids), ("lexical_fts5", vec![live]));
    }

    /// #818: a capped search keeps its BM25 hits first and adds the live matches beyond the window once each.
    #[test]
    fn capped_search_keeps_ranked_hits_and_adds_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::store::open(&dir.path().join("partial.db"), true).unwrap();
        let best = chunk(&c, source(&c, "best.md"), &"zebrafish ".repeat(8));
        bury(&c);
        let buried = chunk(&c, source(&c, "buried.md"), BURIED);

        let (mode, ids, windows) = run(&c);
        assert_eq!(windows.last(), Some(&MAX_WINDOW));
        assert_eq!(windows.len(), 4);
        assert_eq!((mode, ids), ("lexical_bm25", vec![best, buried]));
    }

    /// #1065: under `per_source == Some(1)`, diminishing secondary chunks promote a multi-chunk source
    /// while returning its highest-scoring chunk as representative; `per_source == None` keeps chunk order.
    #[test]
    fn per_source_diminishing_chunk_aggregation_promotes_multi_chunk_source() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::store::open(&dir.path().join("multi.db"), true).unwrap();
        let src_a = source(&c, "multi.md");
        let a_best = chunk(&c, src_a, "aurora beacon aurora beacon signal notes");
        let _a_second = chunk(&c, src_a, "aurora beacon context summary");
        let _a_third = chunk(&c, src_a, "aurora beacon follow up detail");
        let src_b = source(&c, "single.md");
        let b_only = chunk(&c, src_b, "aurora beacon aurora beacon aurora");
        assert!(crate::lexical::sync(&c).unwrap().is_some());

        let per_src = Filters {
            per_source: Some(1),
            ..Filters::default()
        }
        .lexical_recall(&c, "aurora beacon", 2)
        .unwrap();
        assert_eq!(per_src.mode, "lexical_bm25");
        let per_src_ids: Vec<i64> = per_src.hits.iter().map(|h| h.id).collect();
        assert_eq!(per_src_ids, vec![a_best, b_only]);

        let raw = Filters::default()
            .lexical_recall(&c, "aurora beacon", 2)
            .unwrap();
        assert_eq!(raw.hits[0].id, b_only);
    }

    /// #1191: when the first Tantivy window holds only deleted chunks, source aggregation still runs
    /// on the wider window that finds live chunks.
    #[test]
    fn per_source_aggregation_survives_empty_first_window() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::store::open(&dir.path().join("empty_win.db"), true).unwrap();
        let dead = source(&c, "dead.md");
        let tx = c.unchecked_transaction().unwrap();
        for _ in 0..120 {
            chunk(&tx, dead, "aurora beacon aurora beacon aurora beacon");
        }
        tx.commit().unwrap();
        let src_a = source(&c, "multi.md");
        let a_best = chunk(&c, src_a, "aurora beacon aurora beacon signal notes");
        let _a_second = chunk(&c, src_a, "aurora beacon context summary");
        let _a_third = chunk(&c, src_a, "aurora beacon follow up detail");
        let src_b = source(&c, "single.md");
        let b_only = chunk(&c, src_b, "aurora beacon aurora beacon aurora");
        assert!(crate::lexical::sync(&c).unwrap().is_some());
        c.execute("DELETE FROM chunks WHERE source_id=?1", [dead])
            .unwrap();

        WINDOWS.take();
        let per_src = Filters {
            per_source: Some(1),
            ..Filters::default()
        }
        .lexical_recall(&c, "aurora beacon", 2)
        .unwrap();
        let windows = WINDOWS.take();
        assert!(
            windows.len() >= 2,
            "expected widening past first window, got {windows:?}"
        );
        assert_eq!(per_src.mode, "lexical_bm25");
        let per_src_ids: Vec<i64> = per_src.hits.iter().map(|h| h.id).collect();
        assert_eq!(per_src_ids, vec![a_best, b_only]);
    }

    #[test]
    fn freshness_skips_memo_when_file_changes_during_read() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.md");
        fs::write(&file, b"one").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(10);
        let set_time = |t| {
            fs::OpenOptions::new()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        set_time(old);
        let path = file.to_string_lossy().to_string();
        let sha = hash(b"one");

        let first = freshness_with_read(&path, &sha, "active", |p| {
            fs::write(p, b"two").unwrap();
            set_time(old - Duration::from_secs(5));
            Ok(b"one".to_vec())
        });
        assert_eq!(first, "current");
        let cached = FRESHNESS_MEMO
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|m| m.get(&path).cloned());
        assert!(cached.is_none(), "changed file must not be memoized");
        assert_eq!(freshness(&path, &sha, "active"), "stale");
    }
}
