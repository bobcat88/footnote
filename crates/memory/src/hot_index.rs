//! Immutable, generation-keyed columnar hot index over the memory metadata recall reads (#983).
//!
//! A long-lived process (the daemon, the MCP server) answers many recalls against a database that rarely changes, and
//! every recall used to re-run the same batched SQLite joins for metadata, tags, anchors and feature members. This
//! module keeps one read-only snapshot per database in RAM, as dense columns (one row per chunk) with CSR adjacency
//! (`row -> tags`, `row -> anchors`) and inverted posting lists (`tag | anchor | session -> sorted rows`). The snapshot
//! is keyed by `(db_path, application_id, instance_id, generation)`, where the persisted generation counter is bumped
//! by triggers on every table the index mirrors, plus the connection-local state key the candidate-pool cache already
//! uses. Any change on any connection or process therefore makes the snapshot stale before it can be read.
//!
//! The index never holds chunk text: callers that need text still read it from SQLite by chunk id. It is optional
//! everywhere: when it is absent or ineligible each caller runs the SQL it always ran, so results are identical.
//!
//! Boundaries:
//! - **SQLCipher**: an encrypted connection never builds, reads or retains an index; [`clear`] (reached from
//!   `clear_candidate_cache`) drops every snapshot.
//! - **Cost**: a snapshot is built only after repeated recalls on the same database in one process (a one-shot CLI call
//!   never pays for the build), only while every generation trigger is installed (older read-only databases keep SQL),
//!   and only when it fits [`MAX_INDEX_BYTES`]. All snapshots together stay under [`MAX_TOTAL_BYTES`] (LRU).

use super::{Connection, HashMap, HashSet, KINDS, MAX_TAGS, MEMORY_SCOPE, Result, bail};
use crate::metadata::{
    CandidatePool, MemoryMeta, conn_state_key, has_full_candidate_generation_ready, has_table,
    is_meta_tag, read_candidate_generation,
};
use footnote_search::store::is_encrypted_conn;
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;
#[cfg(not(test))]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// RAM one snapshot may hold; a larger database keeps using SQLite.
pub(crate) const MAX_INDEX_BYTES: usize = 32 * 1024 * 1024;
/// RAM all snapshots together may hold (least recently used leave first).
pub(crate) const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
/// A database with more chunks than this cannot fit [`MAX_INDEX_BYTES`]; skip it without reading a row.
const MAX_ROWS: usize = 250_000;
const MAP_ENTRY_BYTES: usize = size_of::<(i64, u32)>() * 8 / 7 + 1;
/// Fixed overhead of an empty [`MemoryHotIndex`] (struct size plus the 5 trailing CSR/posting offset sentinels).
const BASE_INDEX_BYTES: usize = size_of::<MemoryHotIndex>() + 5 * size_of::<u32>();
/// Per-row resident bytes of the dense columns plus the per-row `tag_off` and `anchor_off` CSR offsets.
const ROW_FIXED_BYTES: usize =
    size_of::<i64>() * 3 + size_of::<i32>() + size_of::<u32>() * 6 + size_of::<u8>() * 4;

fn map_bytes(len: usize) -> usize {
    len.saturating_mul(MAP_ENTRY_BYTES)
}
/// Recalls of one database in one process before its snapshot is built.
const WARM_CALLS_BEFORE_BUILD: u32 = 3;
const MAX_BACKOFF: u32 = 512;
const MAX_WARM_PATHS: usize = 64;
const MAX_CONN_CHECKS: usize = 8;

const NONE_ID: u32 = u32::MAX;
const NONE_CHUNK: i64 = i64::MIN;
const NONE_SOURCE: i64 = i64::MIN;

const F_HAS_MEM: u8 = 1;
const F_INDEXED: u8 = 1 << 1;
const F_PUBLIC: u8 = 1 << 2;
const F_SESSION_GLOBAL: u8 = 1 << 3;
const F_HANDOFF_TAG: u8 = 1 << 4;
const F_HANDOFF_CTX: u8 = 1 << 5;
/// A memory with no chunk row (the `LEFT JOIN chunks` of the candidate scan still counts it).
const F_NOCHUNK: u8 = 1 << 6;
/// The first row of its source: counts the source once however many chunks it has.
const F_FIRST: u8 = 1 << 7;
/// Live public memory: `s.status='indexed' AND <scope> <> 'personal'` over a `memories` row.
const LIVE: u8 = F_HAS_MEM | F_INDEXED | F_PUBLIC;

type ConnCheck = (u32, i64, i64, u64);

/// Sorted distinct strings in one buffer: the id of a string is its rank, so id order is byte order.
#[derive(Default)]
struct Strings {
    buf: String,
    ends: Vec<u32>,
}

impl Strings {
    fn from_sorted<'a>(sorted: impl Iterator<Item = &'a str>) -> Result<Self> {
        let mut out = Self::default();
        for s in sorted {
            out.buf.push_str(s);
            out.ends.push(u32::try_from(out.buf.len())?);
        }
        out.buf.shrink_to_fit();
        out.ends.shrink_to_fit();
        Ok(out)
    }

    fn get(&self, id: u32) -> &str {
        let i = id as usize;
        let end = self.ends.get(i).copied().unwrap_or(0) as usize;
        let start = i
            .checked_sub(1)
            .and_then(|p| self.ends.get(p))
            .copied()
            .unwrap_or(0) as usize;
        self.buf.get(start..end).unwrap_or("")
    }

    fn find(&self, s: &str) -> Option<u32> {
        let (mut lo, mut hi) = (0usize, self.ends.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.get(u32::try_from(mid).ok()?).cmp(s) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return u32::try_from(mid).ok(),
            }
        }
        None
    }

    fn len(&self) -> usize {
        self.ends.len()
    }

    fn heap_bytes(&self) -> usize {
        self.buf.capacity() + self.ends.capacity() * size_of::<u32>()
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildPhase {
    Columns,
    Sources,
    Tags,
    Anchors,
    Origins,
    Construct,
    Final,
    Built,
}

/// Incremental lower-bound tracker for the final [`MemoryHotIndex::compute_bytes`] footprint (#1015).
///
/// Every charge is a guaranteed lower bound on bytes the finished snapshot would hold, so bailing out
/// as soon as `used > limit` never rejects a database that would have fit `limit`.
struct Budget {
    used: usize,
    limit: usize,
    #[cfg(test)]
    phase: BuildPhase,
    #[cfg(test)]
    rows_pushed: usize,
    #[cfg(test)]
    pairs_read: usize,
}

impl Budget {
    fn new(limit: usize) -> Self {
        Self {
            used: BASE_INDEX_BYTES,
            limit,
            #[cfg(test)]
            phase: BuildPhase::Columns,
            #[cfg(test)]
            rows_pushed: 0,
            #[cfg(test)]
            pairs_read: 0,
        }
    }

    fn charge(&mut self, bytes: usize) -> bool {
        self.used = self.used.saturating_add(bytes);
        self.used <= self.limit
    }

    fn exceeded(&self) -> bool {
        self.used > self.limit
    }
}

/// Assigns provisional ids while rows stream in; [`Interner::finish`] ranks them.
#[derive(Default)]
struct Interner {
    ids: FxHashMap<String, u32>,
    order: Vec<String>,
}

impl Interner {
    fn insert_new(&mut self, s: &str) -> Result<u32> {
        let id = u32::try_from(self.order.len())?;
        if id == NONE_ID {
            bail!("hot index: too many distinct strings");
        }
        self.ids.insert(s.to_owned(), id);
        self.order.push(s.to_owned());
        Ok(id)
    }

    #[cfg(test)]
    fn intern(&mut self, s: &str) -> Result<u32> {
        if let Some(&id) = self.ids.get(s) {
            return Ok(id);
        }
        self.insert_new(s)
    }

    /// Intern `s` only if its minimum resident footprint fits `budget`; returns `Ok(None)` without
    /// allocating when adding `s` would exceed `budget`.
    fn intern_bounded(
        &mut self,
        s: &str,
        extra_per_distinct: usize,
        budget: &mut Budget,
    ) -> Result<Option<u32>> {
        if let Some(&id) = self.ids.get(s) {
            return Ok(Some(id));
        }
        let cost = s
            .len()
            .saturating_add(size_of::<u32>())
            .saturating_add(extra_per_distinct);
        if !budget.charge(cost) {
            return Ok(None);
        }
        self.insert_new(s).map(Some)
    }

    /// The strings in byte order and the provisional-id to rank map.
    fn finish(self) -> Result<(Strings, Vec<u32>)> {
        let mut by_rank: Vec<u32> = (0..u32::try_from(self.order.len())?).collect();
        by_rank.sort_unstable_by(|&a, &b| self.order[a as usize].cmp(&self.order[b as usize]));
        let mut remap = vec![NONE_ID; by_rank.len()];
        for (rank, &prov) in by_rank.iter().enumerate() {
            remap[prov as usize] = u32::try_from(rank)?;
        }
        let strings =
            Strings::from_sorted(by_rank.iter().map(|&p| self.order[p as usize].as_str()))?;
        Ok((strings, remap))
    }
}

fn remap_ids(ids: &mut [u32], remap: &[u32]) {
    for id in ids {
        if *id != NONE_ID {
            *id = remap.get(*id as usize).copied().unwrap_or(NONE_ID);
        }
    }
}

/// `off` (len `n + 1`) and `vals` of a CSR whose lists are the rows holding each id, in ascending row order.
fn invert(off: &[u32], vals: &[u32], n_ids: usize) -> (Vec<u32>, Vec<u32>) {
    let mut counts = vec![0u32; n_ids + 1];
    for &id in vals {
        if let Some(n) = counts.get_mut(id as usize + 1) {
            *n += 1;
        }
    }
    for i in 1..counts.len() {
        counts[i] += counts[i - 1];
    }
    let mut cursor = counts.clone();
    let mut rows = vec![0u32; vals.len()];
    for (row, w) in off.windows(2).enumerate() {
        let (start, end) = (w[0] as usize, w[1] as usize);
        for &id in vals.get(start..end).unwrap_or_default() {
            if let Some(at) = cursor.get_mut(id as usize) {
                if let Some(slot) = rows.get_mut(*at as usize) {
                    *slot = row as u32;
                }
                *at += 1;
            }
        }
    }
    (counts, rows)
}

fn invert_single(ids: &[u32], n_ids: usize) -> (Vec<u32>, Vec<u32>) {
    // One value per row at most: a row without one contributes an empty list.
    let vals: Vec<u32> = ids.iter().copied().filter(|&i| i != NONE_ID).collect();
    let mut off = Vec::with_capacity(ids.len() + 1);
    let mut kept = 0u32;
    off.push(0);
    for &id in ids {
        if id != NONE_ID {
            kept += 1;
        }
        off.push(kept);
    }
    invert(&off, &vals, n_ids)
}

fn posting<'a>(off: &'a [u32], rows: &'a [u32], id: u32) -> &'a [u32] {
    let i = id as usize;
    match (off.get(i), off.get(i + 1)) {
        (Some(&a), Some(&b)) => rows.get(a as usize..b as usize).unwrap_or_default(),
        _ => &[],
    }
}

/// The columnar snapshot. Row `r` is one chunk (or one chunkless memory, flagged [`F_NOCHUNK`]), in ascending chunk id.
pub(crate) struct MemoryHotIndex {
    generation: i64,
    instance_id: i64,
    schema_version: i64,
    has_tags_table: bool,
    has_live_corrections: bool,
    chunk_id: Vec<i64>,
    source_id: Vec<i64>,
    supersedes: Vec<i64>,
    /// `observed_at` as days since the epoch (`i32::MIN` when it is not a date).
    #[cfg_attr(not(test), allow(dead_code))]
    observed_days: Vec<i32>,
    /// Rank of the raw `observed_at` text in `dates`, so ordering by rank equals ordering by text.
    observed: Vec<u32>,
    scope_id: Vec<u32>,
    session_id: Vec<u32>,
    origin_id: Vec<u32>,
    kind: Vec<u8>,
    status: Vec<u8>,
    flags: Vec<u8>,
    non_meta_tag_len: Vec<u8>,
    row_by_chunk: FxHashMap<i64, u32>,
    first_row_of_source: FxHashMap<i64, u32>,
    tag_off: Vec<u32>,
    tag_ids: Vec<u32>,
    anchor_off: Vec<u32>,
    anchor_ids: Vec<u32>,
    tag_post_off: Vec<u32>,
    tag_post_rows: Vec<u32>,
    anchor_post_off: Vec<u32>,
    anchor_post_rows: Vec<u32>,
    session_post_off: Vec<u32>,
    session_post_rows: Vec<u32>,
    tags: Strings,
    anchors: Strings,
    sessions: Strings,
    scopes: Strings,
    origins: Strings,
    dates: Strings,
    statuses: Vec<String>,
    global_scope: u32,
    bytes: usize,
}

/// One row of [`MemoryHotIndex::anchored_in_scope`], in SQL result order.
pub(crate) struct HotAnchored {
    pub(crate) id: i64,
    pub(crate) kind: &'static str,
    pub(crate) scope: String,
    pub(crate) observed_at: String,
    /// The smallest matching anchor (`MIN(a.anchor)`).
    pub(crate) anchor: String,
}

/// What `endpoint_meta_sql` reads about one memory source.
#[cfg(any(test, feature = "experimental-memory"))]
pub(crate) struct HotEndpoint {
    pub(crate) chunk_id: Option<i64>,
    pub(crate) kind: String,
    /// The `MEMORY_SCOPE` text, not yet passed through `normalize_scope`.
    pub(crate) scope: String,
    pub(crate) status: String,
    pub(crate) observed_at: String,
    pub(crate) is_handoff: bool,
}

type MemberMap = BTreeMap<String, (usize, Vec<i64>)>;

impl MemoryHotIndex {
    pub(crate) fn is_at(&self, instance_id: i64, generation: i64) -> bool {
        self.instance_id == instance_id && self.generation == generation
    }

    /// Estimated resident bytes.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    pub(crate) fn rows(&self) -> usize {
        self.chunk_id.len()
    }

    fn row_of(&self, chunk: i64) -> Option<usize> {
        self.row_by_chunk.get(&chunk).map(|&r| r as usize)
    }

    fn flags_of(&self, row: usize) -> u8 {
        self.flags.get(row).copied().unwrap_or(0)
    }

    fn row_tags(&self, row: usize) -> &[u32] {
        match (self.tag_off.get(row), self.tag_off.get(row + 1)) {
            (Some(&a), Some(&b)) => self.tag_ids.get(a as usize..b as usize).unwrap_or_default(),
            _ => &[],
        }
    }

    fn row_anchors(&self, row: usize) -> &[u32] {
        match (self.anchor_off.get(row), self.anchor_off.get(row + 1)) {
            (Some(&a), Some(&b)) => self
                .anchor_ids
                .get(a as usize..b as usize)
                .unwrap_or_default(),
            _ => &[],
        }
    }

    fn at(&self, col: &[u32], row: usize) -> u32 {
        col.get(row).copied().unwrap_or(NONE_ID)
    }

    /// Global memories plus `project`; `project` as given (callers normalize it), compared like SQL's `=`.
    fn scope_ids(&self, project: Option<&str>) -> (u32, Option<u32>) {
        (self.global_scope, project.and_then(|p| self.scopes.find(p)))
    }

    fn in_scope(&self, row: usize, scopes: (u32, Option<u32>)) -> bool {
        let sid = self.at(&self.scope_id, row);
        sid != NONE_ID && (sid == scopes.0 || Some(sid) == scopes.1)
    }

    /// `recall_where`'s handoff exclusions; `with_ctx` adds the `memory_handoff_context` one.
    fn recall_ok(&self, row: usize, with_ctx: bool) -> bool {
        let f = self.flags_of(row);
        f & (F_SESSION_GLOBAL | F_HANDOFF_TAG) == 0 && (!with_ctx || f & F_HANDOFF_CTX == 0)
    }

    pub(crate) fn tags_for_ids(&self, ids: &[i64]) -> HashMap<i64, Vec<String>> {
        let mut out: HashMap<i64, Vec<String>> = HashMap::new();
        for &id in ids {
            let Some(row) = self.row_of(id) else { continue };
            let tags = self.row_tags(row);
            if !tags.is_empty() && !out.contains_key(&id) {
                out.insert(
                    id,
                    tags.iter().map(|&t| self.tags.get(t).to_owned()).collect(),
                );
            }
        }
        out
    }

    pub(crate) fn anchors_for_ids(&self, ids: &[i64]) -> HashMap<i64, Vec<String>> {
        let mut out: HashMap<i64, Vec<String>> = HashMap::new();
        for &id in ids {
            let Some(row) = self.row_of(id) else { continue };
            let anchors = self.row_anchors(row);
            if !anchors.is_empty() && !out.contains_key(&id) {
                out.insert(
                    id,
                    anchors
                        .iter()
                        .map(|&a| self.anchors.get(a).to_owned())
                        .collect(),
                );
            }
        }
        out
    }

    pub(crate) fn origins_for_ids(&self, ids: &[i64]) -> HashMap<i64, String> {
        let mut out: HashMap<i64, String> = HashMap::new();
        for &id in ids {
            let Some(row) = self.row_of(id) else { continue };
            let origin = self.at(&self.origin_id, row);
            if origin != NONE_ID {
                out.insert(id, self.origins.get(origin).to_owned());
            }
        }
        out
    }

    /// Active public memories only, like `metadata_for_ids`.
    pub(crate) fn metadata_for_ids(&self, ids: &[i64]) -> HashMap<i64, MemoryMeta> {
        let mut out: HashMap<i64, MemoryMeta> = HashMap::new();
        for &id in ids {
            let Some(row) = self.row_of(id) else { continue };
            if self.flags_of(row) & LIVE != LIVE || out.contains_key(&id) {
                continue;
            }
            let session = self.at(&self.session_id, row);
            out.insert(
                id,
                MemoryMeta {
                    kind: KINDS
                        .get(self.kind.get(row).copied().unwrap_or(u8::MAX) as usize)
                        .copied()
                        .unwrap_or_default()
                        .to_owned(),
                    scope: self.scopes.get(self.at(&self.scope_id, row)).to_owned(),
                    observed_at: self.dates.get(self.at(&self.observed, row)).to_owned(),
                    session: (session != NONE_ID).then(|| self.sessions.get(session).to_owned()),
                    source_id: self.source_id.get(row).copied().unwrap_or_default(),
                    supersedes: self
                        .supersedes
                        .get(row)
                        .copied()
                        .filter(|&s| s != NONE_SOURCE),
                },
            );
        }
        out
    }

    pub(crate) fn has_live_corrections(&self) -> bool {
        self.has_live_corrections
    }

    fn members(
        &self,
        strings: &Strings,
        post: (&[u32], &[u32]),
        project: &str,
        values: &[String],
        only: &HashSet<i64>,
    ) -> MemberMap {
        let scopes = self.scope_ids(Some(project));
        let mut out = MemberMap::new();
        for value in values {
            let Some(id) = strings.find(value) else {
                continue;
            };
            let (mut df, mut in_pool) = (0usize, Vec::new());
            for &r in posting(post.0, post.1, id) {
                let row = r as usize;
                if self.flags_of(row) & (LIVE | F_NOCHUNK) != LIVE
                    || !self.recall_ok(row, true)
                    || !self.in_scope(row, scopes)
                {
                    continue;
                }
                df += 1;
                if let Some(&chunk) = self.chunk_id.get(row)
                    && only.contains(&chunk)
                {
                    in_pool.push(chunk);
                }
            }
            if df > 0 {
                in_pool.sort_unstable();
                out.insert(value.clone(), (df, in_pool));
            }
        }
        out
    }

    /// The live global and `project` memories holding each of `values` as a tag: exact global `df` plus the members in `only`.
    pub(crate) fn tag_members(
        &self,
        project: &str,
        values: &[String],
        only: &HashSet<i64>,
    ) -> MemberMap {
        self.members(
            &self.tags,
            (&self.tag_post_off, &self.tag_post_rows),
            project,
            values,
            only,
        )
    }

    /// [`Self::tag_members`] for code anchors.
    pub(crate) fn anchor_members(
        &self,
        project: &str,
        values: &[String],
        only: &HashSet<i64>,
    ) -> MemberMap {
        self.members(
            &self.anchors,
            (&self.anchor_post_off, &self.anchor_post_rows),
            project,
            values,
            only,
        )
    }

    /// Session members like `session_members_for_pool`: a session of no live member, or of more than `max_df`, is left out.
    pub(crate) fn session_members(
        &self,
        project: &str,
        sessions: &[String],
        only: &HashSet<i64>,
        max_df: usize,
    ) -> MemberMap {
        let mut out = self.members(
            &self.sessions,
            (&self.session_post_off, &self.session_post_rows),
            project,
            sessions,
            only,
        );
        out.retain(|_, (df, _)| *df <= max_df);
        out
    }

    fn prompt_row_ok(&self, row: usize, scopes: (u32, Option<u32>)) -> bool {
        self.flags_of(row) & LIVE == LIVE && self.recall_ok(row, true) && self.in_scope(row, scopes)
    }

    fn tag_has_prompt_row(&self, tag: u32, scopes: (u32, Option<u32>)) -> bool {
        posting(&self.tag_post_off, &self.tag_post_rows, tag)
            .iter()
            .any(|&r| self.prompt_row_ok(r as usize, scopes))
    }

    /// `prompt_tags_ngram_sql`: the sorted `ngrams` that tag a live, recall-visible memory of `scope`, at most [`MAX_TAGS`].
    pub(crate) fn prompt_tags_by_ngrams(&self, scope: &str, ngrams: &[String]) -> Vec<String> {
        let scopes = self.scope_ids(Some(scope));
        let mut out: Vec<String> = Vec::new();
        for ngram in ngrams {
            if out.len() >= MAX_TAGS {
                break;
            }
            if is_meta_tag(ngram) || out.last().is_some_and(|l| l == ngram) {
                continue;
            }
            if self
                .tags
                .find(ngram)
                .is_some_and(|t| self.tag_has_prompt_row(t, scopes))
            {
                out.push(ngram.clone());
            }
        }
        out
    }

    /// `prompt_tags_fallback_sql`: every non-meta tag (sorted) of a live, recall-visible memory of `scope`.
    pub(crate) fn prompt_tags_in_scope(&self, scope: &str) -> Vec<String> {
        let scopes = self.scope_ids(Some(scope));
        (0..self.tags.len())
            .filter_map(|t| u32::try_from(t).ok())
            .filter(|&t| !is_meta_tag(self.tags.get(t)) && self.tag_has_prompt_row(t, scopes))
            .map(|t| self.tags.get(t).to_owned())
            .collect()
    }

    /// `candidate_pool_uncached` over the snapshot: the same ids, newest date and memory count.
    pub(crate) fn candidate_pool(&self, scope: Option<&str>, tags: &[String]) -> CandidatePool {
        let scope = scope.map(crate::normalize_scope);
        let scopes = scope.as_deref().map(|s| self.scope_ids(Some(s)));
        let has_filter = self.has_tags_table && !tags.is_empty();
        let wanted: Vec<u32> = if has_filter {
            tags.iter().filter_map(|t| self.tags.find(t)).collect()
        } else {
            Vec::new()
        };
        let mut pool = CandidatePool {
            ids: HashSet::with_capacity(self.rows()),
            newest: None,
            memories: 0,
        };
        let mut newest: Option<u32> = None;
        for row in 0..self.rows() {
            let f = self.flags_of(row);
            if f & LIVE != LIVE || !self.recall_ok(row, true) {
                continue;
            }
            if scopes.is_some_and(|s| !self.in_scope(row, s)) {
                continue;
            }
            let observed = self.at(&self.observed, row);
            if newest.is_none_or(|n| observed > n) {
                newest = Some(observed);
            }
            if f & F_FIRST != 0 {
                pool.memories += 1;
            }
            let by_tag = !has_filter
                || self.non_meta_tag_len.get(row).copied().unwrap_or(0) == 0
                || self.row_tags(row).iter().any(|t| wanted.contains(t));
            if by_tag
                && f & F_NOCHUNK == 0
                && let Some(&chunk) = self.chunk_id.get(row)
            {
                pool.ids.insert(chunk);
            }
        }
        pool.newest = newest.map(|n| self.dates.get(n).to_owned());
        pool
    }

    /// `anchored_in_scope_sql`: live, recall-visible memories anchored to any of `anchors`, `fix` first, newest first.
    /// `scope` is the normalized project (global memories always match; `None` matches every scope).
    pub(crate) fn anchored_in_scope(
        &self,
        anchors: &[String],
        scope: Option<&str>,
        limit: usize,
    ) -> Vec<HotAnchored> {
        let scopes = scope.map(|s| self.scope_ids(Some(s)));
        let mut hits: Vec<(u32, u32)> = Vec::new();
        for anchor in anchors {
            let Some(id) = self.anchors.find(anchor) else {
                continue;
            };
            for &r in posting(&self.anchor_post_off, &self.anchor_post_rows, id) {
                let row = r as usize;
                if self.flags_of(row) & (LIVE | F_NOCHUNK) == LIVE
                    && self.recall_ok(row, true)
                    && scopes.is_none_or(|s| self.in_scope(row, s))
                {
                    hits.push((r, id));
                }
            }
        }
        hits.sort_unstable();
        hits.dedup_by_key(|h| h.0);
        let fix = KINDS
            .iter()
            .position(|k| *k == "fix")
            .map_or(u8::MAX, |i| i as u8);
        hits.sort_by(|a, b| {
            let (ra, rb) = (a.0 as usize, b.0 as usize);
            let key = |row: usize| {
                (
                    u8::from(self.kind.get(row).copied() != Some(fix)),
                    std::cmp::Reverse(self.at(&self.observed, row)),
                    std::cmp::Reverse(self.chunk_id.get(row).copied().unwrap_or(0)),
                )
            };
            key(ra).cmp(&key(rb))
        });
        hits.truncate(limit);
        hits.into_iter()
            .filter_map(|(r, anchor)| {
                let row = r as usize;
                Some(HotAnchored {
                    id: *self.chunk_id.get(row)?,
                    kind: KINDS.get(*self.kind.get(row)? as usize)?,
                    scope: self.scopes.get(self.at(&self.scope_id, row)).to_owned(),
                    observed_at: self.dates.get(self.at(&self.observed, row)).to_owned(),
                    anchor: self.anchors.get(anchor).to_owned(),
                })
            })
            .collect()
    }

    /// `endpoint_meta_sql` for one memory source.
    #[cfg(any(test, feature = "experimental-memory"))]
    pub(crate) fn endpoint(&self, source: i64) -> Option<HotEndpoint> {
        let row = *self.first_row_of_source.get(&source)? as usize;
        let f = self.flags_of(row);
        if f & F_HAS_MEM == 0 {
            return None;
        }
        Some(HotEndpoint {
            chunk_id: (f & F_NOCHUNK == 0)
                .then(|| self.chunk_id.get(row).copied())
                .flatten(),
            kind: KINDS
                .get(self.kind.get(row).copied().unwrap_or(u8::MAX) as usize)
                .copied()
                .unwrap_or_default()
                .to_owned(),
            scope: self.scopes.get(self.at(&self.scope_id, row)).to_owned(),
            status: self
                .statuses
                .get(self.status.get(row).copied().unwrap_or(u8::MAX) as usize)
                .cloned()
                .unwrap_or_default(),
            observed_at: self.dates.get(self.at(&self.observed, row)).to_owned(),
            is_handoff: f & (F_HANDOFF_TAG | F_HANDOFF_CTX) != 0,
        })
    }

    /// The source behind each chunk id (`chunk_to_source_map`), for the ids the index knows.
    #[cfg(any(test, feature = "experimental-memory"))]
    pub(crate) fn sources_for_chunks(&self, ids: &[i64]) -> HashMap<i64, i64> {
        ids.iter()
            .filter_map(|&id| {
                let row = self.row_of(id)?;
                Some((id, *self.source_id.get(row)?))
            })
            .collect()
    }

    /// `observed_at` of `chunk` as days since the epoch, when it is a date.
    #[cfg(test)]
    pub(crate) fn observed_days_of(&self, chunk: i64) -> Option<i32> {
        let d = *self.observed_days.get(self.row_of(chunk)?)?;
        (d != i32::MIN).then_some(d)
    }

    /// Tags that are not meta tags on the row of `chunk` (the column the candidate scan reads).
    #[cfg(test)]
    pub(crate) fn non_meta_tag_len_of(&self, chunk: i64) -> Option<u8> {
        self.non_meta_tag_len.get(self.row_of(chunk)?).copied()
    }

    fn compute_bytes(&self) -> usize {
        fn v<T>(x: &[T]) -> usize {
            std::mem::size_of_val(x)
        }
        v(&self.chunk_id)
            + v(&self.source_id)
            + v(&self.supersedes)
            + v(&self.observed_days)
            + v(&self.observed)
            + v(&self.scope_id)
            + v(&self.session_id)
            + v(&self.origin_id)
            + v(&self.kind)
            + v(&self.status)
            + v(&self.flags)
            + v(&self.non_meta_tag_len)
            + map_bytes(self.row_by_chunk.len())
            + map_bytes(self.first_row_of_source.len())
            + v(&self.tag_off)
            + v(&self.tag_ids)
            + v(&self.anchor_off)
            + v(&self.anchor_ids)
            + v(&self.tag_post_off)
            + v(&self.tag_post_rows)
            + v(&self.anchor_post_off)
            + v(&self.anchor_post_rows)
            + v(&self.session_post_off)
            + v(&self.session_post_rows)
            + self.tags.heap_bytes()
            + self.anchors.heap_bytes()
            + self.sessions.heap_bytes()
            + self.scopes.heap_bytes()
            + self.origins.heap_bytes()
            + self.dates.heap_bytes()
            + self.statuses.iter().map(String::capacity).sum::<usize>()
            + size_of::<Self>()
    }
}

/// Raw columns while rows stream in; strings hold provisional ids until [`Columns::finish`] ranks them.
#[derive(Default)]
struct Columns {
    chunk_id: Vec<i64>,
    source_id: Vec<i64>,
    supersedes: Vec<i64>,
    observed_days: Vec<i32>,
    observed: Vec<u32>,
    scope_id: Vec<u32>,
    session_id: Vec<u32>,
    kind: Vec<u8>,
    status: Vec<u8>,
    flags: Vec<u8>,
    scopes: Interner,
    sessions: Interner,
    dates: Interner,
    statuses: Vec<String>,
}

/// One row as SQLite reports it.
struct RawRow<'a> {
    chunk_id: i64,
    source_id: i64,
    status: &'a str,
    memory: Option<RawMemory<'a>>,
}

struct RawMemory<'a> {
    kind: &'a str,
    scope: &'a str,
    observed_at: &'a str,
    session: Option<&'a str>,
    supersedes: Option<i64>,
}

impl Columns {
    /// Append one row if its minimum resident footprint fits `budget`; returns `Ok(false)` on overflow.
    fn push(&mut self, row: &RawRow<'_>, budget: &mut Budget) -> Result<bool> {
        let mut row_bytes = ROW_FIXED_BYTES;
        if row.chunk_id != NONE_CHUNK && self.chunk_id.last().copied() != Some(row.chunk_id) {
            row_bytes = row_bytes.saturating_add(MAP_ENTRY_BYTES);
        }
        if row.memory.as_ref().and_then(|m| m.session).is_some() {
            row_bytes = row_bytes.saturating_add(size_of::<u32>());
        }
        if !budget.charge(row_bytes) {
            return Ok(false);
        }
        let status = match self.statuses.iter().position(|s| s == row.status) {
            Some(i) => i,
            None => {
                if !budget.charge(row.status.len()) {
                    return Ok(false);
                }
                self.statuses.push(row.status.to_owned());
                self.statuses.len() - 1
            }
        };
        let mut flags = 0u8;
        if row.status == "indexed" {
            flags |= F_INDEXED;
        }
        if row.chunk_id == NONE_CHUNK {
            flags |= F_NOCHUNK;
        }
        let (mut kind, mut scope_id, mut observed, mut session_id) =
            (u8::MAX, NONE_ID, NONE_ID, NONE_ID);
        let mut days = i32::MIN;
        let mut supersedes = NONE_SOURCE;
        if let Some(m) = &row.memory {
            flags |= F_HAS_MEM;
            let Some(k) = KINDS.iter().position(|k| *k == m.kind) else {
                bail!("hot index: unknown memory kind {:?}", m.kind);
            };
            kind = u8::try_from(k)?;
            if m.scope != "personal" {
                flags |= F_PUBLIC;
            }
            if m.kind == "session" && m.scope == "global" {
                flags |= F_SESSION_GLOBAL;
            }
            let Some(sid) = self.scopes.intern_bounded(m.scope, 0, budget)? else {
                return Ok(false);
            };
            scope_id = sid;
            let Some(obs) = self.dates.intern_bounded(m.observed_at, 0, budget)? else {
                return Ok(false);
            };
            observed = obs;
            days = crate::dates::parse_days(m.observed_at)
                .and_then(|d| i32::try_from(d).ok())
                .unwrap_or(i32::MIN);
            if let Some(s) = m.session {
                let Some(sess) = self.sessions.intern_bounded(s, size_of::<u32>(), budget)? else {
                    return Ok(false);
                };
                session_id = sess;
            }
            supersedes = m.supersedes.unwrap_or(NONE_SOURCE);
        }
        self.chunk_id.push(row.chunk_id);
        self.source_id.push(row.source_id);
        self.supersedes.push(supersedes);
        self.observed_days.push(days);
        self.observed.push(observed);
        self.scope_id.push(scope_id);
        self.session_id.push(session_id);
        self.kind.push(kind);
        self.status.push(u8::try_from(status)?);
        self.flags.push(flags);
        #[cfg(test)]
        {
            budget.rows_pushed += 1;
        }
        Ok(true)
    }
}

/// Group row indices by source: `order` sorts `(source, row)`, `range` maps a source to its slice of `order`.
struct SourceRows {
    order: Vec<u32>,
    range: FxHashMap<i64, (u32, u32)>,
}

impl SourceRows {
    fn new(source_id: &[i64]) -> Result<Self> {
        let mut order: Vec<u32> = (0..u32::try_from(source_id.len())?).collect();
        order.sort_by_key(|&r| (source_id.get(r as usize).copied().unwrap_or(0), r));
        let mut range: FxHashMap<i64, (u32, u32)> = FxHashMap::default();
        let mut start = 0usize;
        while start < order.len() {
            let src = source_id
                .get(order[start] as usize)
                .copied()
                .unwrap_or_default();
            let mut end = start + 1;
            while end < order.len() && source_id.get(order[end] as usize).copied() == Some(src) {
                end += 1;
            }
            range.insert(src, (u32::try_from(start)?, u32::try_from(end)?));
            start = end;
        }
        Ok(Self { order, range })
    }

    fn rows(&self, source: i64) -> &[u32] {
        self.range
            .get(&source)
            .and_then(|&(a, b)| self.order.get(a as usize..b as usize))
            .unwrap_or_default()
    }
}

/// A per-row CSR of the `(source, value)` pairs `rows` gives (sorted by source, then value): every row of a source
/// holds the source's values.
fn csr_by_row(
    n_rows: usize,
    sources: &SourceRows,
    pairs: &[(i64, u32)],
) -> Result<(Vec<u32>, Vec<u32>)> {
    let mut counts = vec![0u32; n_rows + 1];
    for &(src, _) in pairs {
        for &r in sources.rows(src) {
            if let Some(n) = counts.get_mut(r as usize + 1) {
                *n += 1;
            }
        }
    }
    for i in 1..counts.len() {
        counts[i] += counts[i - 1];
    }
    let total = counts.last().copied().unwrap_or(0) as usize;
    let mut vals = vec![0u32; total];
    let mut cursor = counts.clone();
    for &(src, value) in pairs {
        for &r in sources.rows(src) {
            if let Some(at) = cursor.get_mut(r as usize) {
                if let Some(slot) = vals.get_mut(*at as usize) {
                    *slot = value;
                }
                *at += 1;
            }
        }
    }
    Ok((counts, vals))
}

/// Resident byte cost of a side table streamed by [`read_pairs`].
#[derive(Clone, Copy)]
struct PairLayout {
    /// Extra bytes per distinct interned string (posting offset entry when inverted).
    per_distinct: usize,
    /// Bytes per `(row, value)` expansion in the final snapshot (CSR + inverted posting list).
    per_row_hit: usize,
}

impl PairLayout {
    const POSTED: Self = Self {
        per_distinct: size_of::<u32>(),
        per_row_hit: 2 * size_of::<u32>(),
    };
    const COLUMN_ONLY: Self = Self {
        per_distinct: 0,
        per_row_hit: 0,
    };
}

fn read_pairs(
    c: &Connection,
    sql: &str,
    sources: &SourceRows,
    interner: &mut Interner,
    layout: PairLayout,
    budget: &mut Budget,
) -> Result<Option<Vec<(i64, u32)>>> {
    let mut s = c.prepare(sql)?;
    let mut rows = s.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let src = r.get::<_, i64>(0)?;
        let val = r.get_ref(1)?.as_str()?;
        let Some(id) = interner.intern_bounded(val, layout.per_distinct, budget)? else {
            return Ok(None);
        };
        if layout.per_row_hit > 0 {
            let hit_bytes = sources.rows(src).len().saturating_mul(layout.per_row_hit);
            if !budget.charge(hit_bytes) {
                return Ok(None);
            }
        }
        #[cfg(test)]
        {
            budget.pairs_read += 1;
        }
        out.push((src, id));
    }
    Ok(Some(out))
}

/// Read every table the index mirrors in one snapshot. `Ok(None)`: the database is too large for the budget.
pub(crate) fn build(c: &Connection) -> Result<Option<MemoryHotIndex>> {
    build_with_budget(c, MAX_INDEX_BYTES)
}

fn build_with_budget(c: &Connection, budget_bytes: usize) -> Result<Option<MemoryHotIndex>> {
    let mut budget = Budget::new(budget_bytes);
    build_with_budget_state(c, &mut budget)
}

fn build_with_budget_state(c: &Connection, budget: &mut Budget) -> Result<Option<MemoryHotIndex>> {
    // Every caller checks too; this keeps a new one from copying SQLCipher rows into a plain snapshot (#995).
    if is_encrypted_conn(c) || budget.exceeded() {
        return Ok(None);
    }
    let tx = c.unchecked_transaction()?;
    let Some((generation, instance_id)) = read_candidate_generation(&tx)? else {
        return Ok(None);
    };
    let schema_version: i64 = tx
        .prepare_cached("PRAGMA schema_version")?
        .query_row([], |r| r.get(0))?;
    let n_chunks: i64 = tx.query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))?;
    if usize::try_from(n_chunks).is_ok_and(|n| n > MAX_ROWS) {
        return Ok(None);
    }
    let has_tags = has_table(&tx, "memory_tags")?;
    let has_anchors = has_table(&tx, "memory_anchors")?;
    let has_ctx = has_table(&tx, "memory_handoff_context")?;
    let has_origin = has_table(&tx, "memory_origin")?;

    let mut cols = Columns::default();
    {
        let mut s = tx.prepare(&format!(
            "SELECT c.id, c.source_id, s.status, m.source_id IS NOT NULL, m.kind, {MEMORY_SCOPE}, m.observed_at, m.session, m.supersedes
             FROM chunks c JOIN sources s ON s.id=c.source_id LEFT JOIN memories m ON m.source_id=c.source_id
             ORDER BY c.id"
        ))?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let memory = if r.get::<_, bool>(3)? {
                Some(RawMemory {
                    kind: r.get_ref(4)?.as_str()?,
                    scope: r.get_ref(5)?.as_str()?,
                    observed_at: r.get_ref(6)?.as_str()?,
                    session: r.get_ref(7)?.as_str_or_null()?,
                    supersedes: r.get(8)?,
                })
            } else {
                None
            };
            if !cols.push(
                &RawRow {
                    chunk_id: r.get(0)?,
                    source_id: r.get(1)?,
                    status: r.get_ref(2)?.as_str()?,
                    memory,
                },
                budget,
            )? {
                return Ok(None);
            }
        }
    }
    {
        // A memory with no chunk: the candidate scan (a `LEFT JOIN chunks`) still counts it.
        let mut s = tx.prepare(&format!(
            "SELECT m.source_id, s.status, m.kind, {MEMORY_SCOPE}, m.observed_at, m.session, m.supersedes
             FROM memories m JOIN sources s ON s.id=m.source_id
             WHERE NOT EXISTS(SELECT 1 FROM chunks c WHERE c.source_id=m.source_id)
             ORDER BY m.source_id"
        ))?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            if !cols.push(
                &RawRow {
                    chunk_id: NONE_CHUNK,
                    source_id: r.get(0)?,
                    status: r.get_ref(1)?.as_str()?,
                    memory: Some(RawMemory {
                        kind: r.get_ref(2)?.as_str()?,
                        scope: r.get_ref(3)?.as_str()?,
                        observed_at: r.get_ref(4)?.as_str()?,
                        session: r.get_ref(5)?.as_str_or_null()?,
                        supersedes: r.get(6)?,
                    }),
                },
                budget,
            )? {
                return Ok(None);
            }
        }
    }
    let n_rows = cols.chunk_id.len();
    #[cfg(test)]
    {
        budget.phase = BuildPhase::Sources;
    }
    let sources = SourceRows::new(&cols.source_id)?;
    if !budget.charge(map_bytes(sources.range.len())) {
        return Ok(None);
    }

    let mut tag_interner = Interner::default();
    let mut anchor_interner = Interner::default();
    let mut origin_interner = Interner::default();
    #[cfg(test)]
    {
        budget.phase = BuildPhase::Tags;
    }
    let tag_pairs = if has_tags {
        let Some(pairs) = read_pairs(
            &tx,
            "SELECT source_id, tag FROM memory_tags ORDER BY source_id, tag",
            &sources,
            &mut tag_interner,
            PairLayout::POSTED,
            budget,
        )?
        else {
            return Ok(None);
        };
        pairs
    } else {
        Vec::new()
    };
    #[cfg(test)]
    {
        budget.phase = BuildPhase::Anchors;
    }
    let anchor_pairs = if has_anchors {
        let Some(pairs) = read_pairs(
            &tx,
            "SELECT source_id, anchor FROM memory_anchors ORDER BY source_id, anchor",
            &sources,
            &mut anchor_interner,
            PairLayout::POSTED,
            budget,
        )?
        else {
            return Ok(None);
        };
        pairs
    } else {
        Vec::new()
    };
    #[cfg(test)]
    {
        budget.phase = BuildPhase::Origins;
    }
    let origin_pairs = if has_origin {
        let Some(pairs) = read_pairs(
            &tx,
            "SELECT source_id, origin FROM memory_origin ORDER BY source_id",
            &sources,
            &mut origin_interner,
            PairLayout::COLUMN_ONLY,
            budget,
        )?
        else {
            return Ok(None);
        };
        pairs
    } else {
        Vec::new()
    };
    let mut ctx_sources: Vec<i64> = Vec::new();
    if has_ctx {
        let mut s = tx.prepare("SELECT source_id FROM memory_handoff_context")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            ctx_sources.push(r.get(0)?);
        }
    }
    drop(tx);

    #[cfg(test)]
    {
        budget.phase = BuildPhase::Construct;
    }

    let (tags, tag_remap) = tag_interner.finish()?;
    let (anchors, anchor_remap) = anchor_interner.finish()?;
    let (origins, origin_remap) = origin_interner.finish()?;
    let (scopes, scope_remap) = cols.scopes.finish()?;
    let (sessions, session_remap) = cols.sessions.finish()?;
    let (dates, date_remap) = cols.dates.finish()?;

    let (tag_off, mut tag_ids) = csr_by_row(n_rows, &sources, &tag_pairs)?;
    let (anchor_off, mut anchor_ids) = csr_by_row(n_rows, &sources, &anchor_pairs)?;
    remap_ids(&mut tag_ids, &tag_remap);
    remap_ids(&mut anchor_ids, &anchor_remap);
    // Ranks follow byte order, which is the SQL `ORDER BY tag`; keep each row's list ascending regardless.
    for (off, ids) in [(&tag_off, &mut tag_ids), (&anchor_off, &mut anchor_ids)] {
        for w in off.windows(2) {
            if let Some(list) = ids.get_mut(w[0] as usize..w[1] as usize) {
                list.sort_unstable();
            }
        }
    }

    let mut scope_id = cols.scope_id;
    let mut session_id = cols.session_id;
    let mut observed = cols.observed;
    remap_ids(&mut scope_id, &scope_remap);
    remap_ids(&mut session_id, &session_remap);
    remap_ids(&mut observed, &date_remap);

    let mut origin_id = vec![NONE_ID; n_rows];
    for &(src, prov) in &origin_pairs {
        let rank = origin_remap.get(prov as usize).copied().unwrap_or(NONE_ID);
        for &r in sources.rows(src) {
            if let Some(slot) = origin_id.get_mut(r as usize) {
                *slot = rank;
            }
        }
    }

    let mut flags = cols.flags;
    let handoff_tag = tags.find("handoff");
    let mut non_meta_tag_len = vec![0u8; n_rows];
    for (row, flag) in flags.iter_mut().enumerate() {
        let list = match (tag_off.get(row), tag_off.get(row + 1)) {
            (Some(&a), Some(&b)) => tag_ids.get(a as usize..b as usize).unwrap_or_default(),
            _ => &[],
        };
        let mut non_meta = 0u8;
        for &t in list {
            if Some(t) == handoff_tag {
                *flag |= F_HANDOFF_TAG;
            }
            if !is_meta_tag(tags.get(t)) {
                non_meta = non_meta.saturating_add(1);
            }
        }
        if let Some(slot) = non_meta_tag_len.get_mut(row) {
            *slot = non_meta;
        }
    }
    for src in ctx_sources {
        for &r in sources.rows(src) {
            if let Some(f) = flags.get_mut(r as usize) {
                *f |= F_HANDOFF_CTX;
            }
        }
    }
    let mut first_row_of_source: FxHashMap<i64, u32> = FxHashMap::default();
    first_row_of_source.reserve(sources.range.len());
    for (&src, &(start, _)) in &sources.range {
        if let Some(&row) = sources.order.get(start as usize) {
            first_row_of_source.insert(src, row);
            if let Some(f) = flags.get_mut(row as usize) {
                *f |= F_FIRST;
            }
        }
    }
    let mut row_by_chunk: FxHashMap<i64, u32> = FxHashMap::default();
    row_by_chunk.reserve(n_rows);
    for (row, &chunk) in cols.chunk_id.iter().enumerate() {
        if chunk != NONE_CHUNK {
            row_by_chunk.insert(chunk, u32::try_from(row)?);
        }
    }

    let (tag_post_off, tag_post_rows) = invert(&tag_off, &tag_ids, tags.len());
    let (anchor_post_off, anchor_post_rows) = invert(&anchor_off, &anchor_ids, anchors.len());
    let (session_post_off, session_post_rows) = invert_single(&session_id, sessions.len());
    let global_scope = scopes.find("global").unwrap_or(NONE_ID);

    let has_live_corrections = (0..n_rows).any(|row| {
        if flags[row] & (F_HAS_MEM | F_INDEXED) != (F_HAS_MEM | F_INDEXED) {
            return false;
        }
        let sup = cols.supersedes[row];
        sup != NONE_SOURCE
            && first_row_of_source
                .get(&sup)
                .is_some_and(|&old_row| flags[old_row as usize] & F_INDEXED != 0)
    });

    let mut index = MemoryHotIndex {
        generation,
        instance_id,
        schema_version,
        has_tags_table: has_tags,
        has_live_corrections,
        chunk_id: cols.chunk_id,
        source_id: cols.source_id,
        supersedes: cols.supersedes,
        observed_days: cols.observed_days,
        observed,
        scope_id,
        session_id,
        origin_id,
        kind: cols.kind,
        status: cols.status,
        flags,
        non_meta_tag_len,
        row_by_chunk,
        first_row_of_source,
        tag_off,
        tag_ids,
        anchor_off,
        anchor_ids,
        tag_post_off,
        tag_post_rows,
        anchor_post_off,
        anchor_post_rows,
        session_post_off,
        session_post_rows,
        tags,
        anchors,
        sessions,
        scopes,
        origins,
        dates,
        statuses: cols.statuses,
        global_scope,
        bytes: 0,
    };
    index.bytes = index.compute_bytes();
    #[cfg(test)]
    {
        budget.phase = BuildPhase::Final;
    }
    if index.bytes > budget.limit || index.bytes > MAX_INDEX_BYTES {
        return Ok(None);
    }
    #[cfg(test)]
    {
        budget.phase = BuildPhase::Built;
    }
    Ok(Some(index))
}

struct Slot {
    app_id: i64,
    checks: Vec<ConnCheck>,
    index: Arc<MemoryHotIndex>,
    used: u64,
}

#[derive(Default)]
struct Warm {
    calls: u32,
    backoff: u32,
    building: bool,
}

#[derive(Default)]
struct Registry {
    tick: u64,
    bytes: usize,
    slots: HashMap<String, Slot>,
    warm: HashMap<String, Warm>,
}

impl Registry {
    fn remove(&mut self, path: &str) {
        if let Some(slot) = self.slots.remove(path) {
            self.bytes = self.bytes.saturating_sub(slot.index.bytes());
        }
    }
}

static ENABLED: AtomicBool = AtomicBool::new(true);
static HITS: AtomicU64 = AtomicU64::new(0);

#[cfg(not(test))]
fn registry_cell() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(Mutex::default)
}

/// Unit tests get one registry per test thread (#994): tests run in parallel, and another test's [`clear`], its
/// warm-up paths overflowing [`MAX_WARM_PATHS`] or its snapshots filling [`MAX_TOTAL_BYTES`] would drop this test's
/// state between two calls.
#[cfg(test)]
fn registry_cell() -> &'static Mutex<Registry> {
    thread_local! {
        static REGISTRY: &'static Mutex<Registry> = Box::leak(Box::default());
    }
    REGISTRY.with(|r| *r)
}

fn registry() -> MutexGuard<'static, Registry> {
    registry_cell()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn application_id(c: &Connection) -> Result<i64> {
    Ok(c.prepare_cached("PRAGMA application_id")?
        .query_row([], |r| r.get(0))?)
}

/// Drop every snapshot and every warm-up count. Called by `clear_candidate_cache`.
pub(crate) fn clear() {
    let mut reg = registry();
    reg.slots.clear();
    reg.warm.clear();
    reg.bytes = 0;
}

/// The snapshot of `c`'s database, only while it is exactly the database state `c` sees now.
///
/// Allocation-free and lock-only when nothing is cached for the path. Never returns (or keeps) a snapshot for an
/// encrypted connection, an in-memory database, or a connection inside a transaction.
pub(crate) fn get(c: &Connection) -> Option<Arc<MemoryHotIndex>> {
    let path = c.path().filter(|p| !p.is_empty())?;
    if !registry().slots.contains_key(path) {
        return None;
    }
    if !c.is_autocommit() {
        return None;
    }
    if is_encrypted_conn(c) {
        registry().remove(path);
        return None;
    }
    let app_id = application_id(c).ok()?;
    let check = conn_state_key(c).ok()?;
    {
        let mut reg = registry();
        reg.tick = reg.tick.wrapping_add(1);
        let tick = reg.tick;
        let slot = reg.slots.get_mut(path)?;
        if slot.app_id != app_id {
            return None;
        }
        if slot.index.schema_version == check.2 && slot.checks.contains(&check) {
            slot.used = tick;
            HITS.fetch_add(1, Ordering::Relaxed);
            return Some(Arc::clone(&slot.index));
        }
    }
    // Another connection or process (or this one) changed something: compare the persisted generation.
    if !has_full_candidate_generation_ready(c) {
        registry().remove(path);
        return None;
    }
    let (generation, instance_id) = read_candidate_generation(c).ok().flatten()?;
    let mut reg = registry();
    let tick = reg.tick;
    let slot = reg.slots.get_mut(path)?;
    if slot.index.is_at(instance_id, generation) && slot.index.schema_version == check.2 {
        if slot.checks.len() >= MAX_CONN_CHECKS {
            slot.checks.remove(0);
        }
        slot.checks.push(check);
        slot.used = tick;
        HITS.fetch_add(1, Ordering::Relaxed);
        return Some(Arc::clone(&slot.index));
    }
    reg.remove(path);
    None
}

fn store(path: &str, app_id: i64, check: ConnCheck, index: Arc<MemoryHotIndex>) {
    let mut reg = registry();
    reg.remove(path);
    reg.tick = reg.tick.wrapping_add(1);
    let tick = reg.tick;
    reg.bytes = reg.bytes.saturating_add(index.bytes());
    reg.slots.insert(
        path.to_owned(),
        Slot {
            app_id,
            checks: vec![check],
            index,
            used: tick,
        },
    );
    while reg.bytes > MAX_TOTAL_BYTES {
        let Some(victim) = reg
            .slots
            .iter()
            .filter(|(p, _)| p.as_str() != path)
            .min_by_key(|(_, s)| s.used)
            .map(|(p, _)| p.clone())
        else {
            break;
        };
        reg.remove(&victim);
    }
}

fn build_and_store(c: &Connection, path: &str) -> Option<Arc<MemoryHotIndex>> {
    if is_encrypted_conn(c) || !c.is_autocommit() || !has_full_candidate_generation_ready(c) {
        return None;
    }
    let app_id = application_id(c).ok()?;
    // Read the connection state before the snapshot and the generation after it: a write in between is rejected below
    // or shows up as a changed state on the next call.
    let check = conn_state_key(c).ok()?;
    let index = build(c).ok().flatten()?;
    let after = read_candidate_generation(c).ok().flatten()?;
    if after != (index.generation, index.instance_id) || check.2 != index.schema_version {
        return None;
    }
    let index = Arc::new(index);
    store(path, app_id, check, Arc::clone(&index));
    Some(index)
}

/// [`get`], counting this call toward building the snapshot: a database seen by repeated recalls in one process gets
/// one, a one-shot call never does.
pub(crate) fn observe(c: &Connection) -> Option<Arc<MemoryHotIndex>> {
    if !enabled() {
        return None;
    }
    if let Some(hot) = get(c) {
        return Some(hot);
    }
    let path = c.path().filter(|p| !p.is_empty())?;
    if !c.is_autocommit() || is_encrypted_conn(c) {
        return None;
    }
    {
        let mut reg = registry();
        if reg.warm.len() >= MAX_WARM_PATHS && !reg.warm.contains_key(path) {
            reg.warm.clear();
        }
        if !reg.warm.contains_key(path) {
            reg.warm.insert(path.to_owned(), Warm::default());
        }
        let warm = reg.warm.get_mut(path)?;
        warm.calls = warm.calls.saturating_add(1);
        if warm.building || warm.calls < WARM_CALLS_BEFORE_BUILD.saturating_add(warm.backoff) {
            return None;
        }
        warm.building = true;
    }
    let built = build_and_store(c, path);
    let mut reg = registry();
    if let Some(warm) = reg.warm.get_mut(path) {
        warm.building = false;
        warm.calls = 0;
        warm.backoff = if built.is_some() {
            0
        } else {
            warm.backoff.saturating_mul(2).clamp(8, MAX_BACKOFF)
        };
    }
    built
}

/// Build the snapshot of `c`'s database now when it is eligible (file-backed, not encrypted, every generation trigger
/// installed, within the RAM cap), without waiting for repeated recalls. Returns whether one is resident afterwards.
/// A daemon can call this once after startup; recall works the same either way.
pub fn warm_hot_index(c: &Connection) -> bool {
    if !enabled() {
        return false;
    }
    // Both calls below refuse SQLCipher (`is_encrypted_conn` fails closed).
    if get(c).is_some() {
        return true;
    }
    let Some(path) = c.path().filter(|p| !p.is_empty()) else {
        return false;
    };
    build_and_store(c, path).is_some()
}

/// Whether a snapshot of `c`'s database file is resident (of any generation: a stale one leaves on its next lookup).
#[must_use]
pub fn hot_index_resident(c: &Connection) -> bool {
    c.path()
        .filter(|p| !p.is_empty())
        .is_some_and(|p| registry().slots.contains_key(p))
}

/// How many lookups a resident snapshot has answered in this process.
#[must_use]
pub fn hot_index_hits() -> u64 {
    HITS.load(Ordering::Relaxed)
}

/// Estimated bytes all resident snapshots hold.
#[must_use]
pub fn hot_index_bytes() -> usize {
    registry().bytes
}

/// Set the hot index off (or back on) for this process; off also drops every snapshot. On by default.
pub fn set_hot_index_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
    if !on {
        clear();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    //! The snapshot must answer exactly what the SQL it replaces answers (#983).

    use super::*;
    use crate::metadata::{
        anchors_for_ids_sql, candidate_pool_uncached, metadata_for_ids_from_db,
        origins_for_ids_unchecked, prompt_tags_from_db, tags_for_ids_unchecked,
        tags_named_in_prompt,
    };
    use crate::{json, remember};
    use footnote_search::store;

    /// A memory database exercising every column the index mirrors: tags (meta and plain), anchors, origins,
    /// sessions, legacy scope spellings, a pending memory, a handoff, a session-global row, a handoff-context row, a
    /// two-chunk memory and a memory with no chunk.
    pub(crate) fn seeded(dir: &std::path::Path) -> Result<Connection> {
        let mut c = store::open(&dir.join("mem.db"), true)?;
        let items = json!([
            {"kind":"fact","scope":"proj","observed_at":"2026-12-01","text":"The daemon in src/daemon.rs reuses one tokio runtime.","tags":["rust","daemon"],"session":"s1","code":["src/daemon.rs"]},
            {"kind":"fix","scope":"proj","observed_at":"2026-12-03","text":"Fix the lock timeout in src/store.rs by opening read-only.","tags":["rust","locked"],"session":"s1","code":["src/store.rs","open_probe"]},
            {"kind":"preference","scope":"global","observed_at":"2026-11-20","text":"Prefer small commits.","tags":["binding","t3-code"]},
            {"kind":"fact","scope":"other","observed_at":"2026-12-02","text":"Other project uses Postgres in src/daemon.rs.","tags":["sql"],"code":["src/daemon.rs"]},
            {"kind":"fact","scope":"personal","observed_at":"2026-12-02","text":"Personal dentist note.","tags":["health"]},
            {"kind":"session","scope":"proj","observed_at":"2026-12-04","text":"Handoff: continue the hot index work.","tags":["handoff"],"session":"s2"},
            {"kind":"session","scope":"proj","observed_at":"2026-12-04","text":"Session note that will read as global.","tags":["rust"],"session":"s2"},
            {"kind":"fix","scope":"global","observed_at":"2026-12-05","text":"Global fix for cargo lock in src/store.rs.","tags":["cargo"],"session":"s1","code":["src/store.rs"]},
            {"kind":"fact","scope":"proj","observed_at":"2026-12-06","text":"Untagged project fact about caching."},
            {"kind":"fact","scope":"proj","observed_at":"2026-12-07","text":"Padded legacy scope spelling.","tags":["daemon"]},
            {"kind":"fact","scope":"proj","observed_at":"2026-12-08","text":"Memory with a second chunk.","tags":["rust"]},
            {"kind":"fact","scope":"proj","observed_at":"2026-12-10","text":"Memory dated oddly for ordering.","tags":["odd"]}
        ]);
        remember(&mut c, &items, &[], "cli")?;
        let by_text =
            |like: &str| format!("(SELECT source_id FROM chunks WHERE text LIKE '{like}%')");
        c.execute_batch(&format!(
            "UPDATE memories SET scope=' Proj ' WHERE source_id={};
             UPDATE memories SET scope='global' WHERE source_id={};
             UPDATE sources SET status='pending' WHERE id={};
             INSERT INTO memory_handoff_context(source_id,context) VALUES({},'branch-a');
             UPDATE memory_origin SET origin='mcp' WHERE source_id={};
             UPDATE memories SET session='  s3  ' WHERE source_id={};
             UPDATE memories SET observed_at='soon' WHERE source_id={};
             INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES({},'',NULL,2,'second chunk body','');
             INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('memory:proj','memory:proj:nochunk','hnc',1,'indexed','memory-v1');
             INSERT INTO memories(source_id,kind,scope,observed_at,session,supersedes) VALUES(last_insert_rowid(),'fact','proj','2026-12-09','s1',NULL);
             INSERT INTO memory_tags(source_id,tag) VALUES((SELECT id FROM sources WHERE path='memory:proj:nochunk'),'rust');",
            by_text("Padded legacy"),
            by_text("Session note that"),
            by_text("Other project"),
            by_text("Global fix"),
            by_text("Fix the lock"),
            by_text("Untagged project"),
            by_text("Memory dated oddly"),
            by_text("Memory with a second"),
        ))?;
        Ok(c)
    }

    fn all_chunk_ids(c: &Connection) -> Result<Vec<i64>> {
        let mut ids: Vec<i64> = c
            .prepare("SELECT id FROM chunks ORDER BY id")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        ids.extend([0, -1, 9_999_999, ids.first().copied().unwrap_or(1)]);
        Ok(ids)
    }

    type MetaView = std::collections::BTreeMap<i64, (String, String, String, Option<String>)>;

    fn meta_view(m: HashMap<i64, MemoryMeta>) -> MetaView {
        m.into_iter()
            .map(|(id, m)| (id, (m.kind, m.scope, m.observed_at, m.session)))
            .collect()
    }

    #[test]
    fn index_reads_equal_the_sql_reads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = seeded(dir.path())?;
        let hot = build(&c)?.expect("a small database fits the cap");
        let ids = all_chunk_ids(&c)?;

        assert_eq!(hot.tags_for_ids(&ids), tags_for_ids_unchecked(&c, &ids)?);
        let mut sql_anchors = HashMap::new();
        anchors_for_ids_sql(&c, &ids, &mut sql_anchors)?;
        assert_eq!(hot.anchors_for_ids(&ids), sql_anchors);
        assert_eq!(
            hot.origins_for_ids(&ids),
            origins_for_ids_unchecked(&c, &ids)?
        );
        assert_eq!(
            meta_view(hot.metadata_for_ids(&ids)),
            meta_view(metadata_for_ids_from_db(&c, &ids)?)
        );
        assert!(
            hot.rows() >= ids.len() - 4,
            "one row per chunk plus the chunkless memory"
        );

        let tag_sets: [&[&str]; 6] = [
            &[],
            &["rust"],
            &["rust", "locked"],
            &["nope"],
            &["daemon", "sql", "cargo", "odd"],
            &[
                "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "rust",
            ],
        ];
        for scope in [
            None,
            Some("proj"),
            Some(" Proj "),
            Some("global"),
            Some("other"),
            Some(""),
            Some("personal"),
            Some("user"),
        ] {
            for tags in tag_sets {
                let tags: Vec<String> = tags.iter().map(|t| (*t).to_owned()).collect();
                let sql = candidate_pool_uncached(&c, scope, &tags)?;
                let fast = hot.candidate_pool(scope, &tags);
                assert_eq!(fast.ids, sql.ids, "ids {scope:?} {tags:?}");
                assert_eq!(fast.newest, sql.newest, "newest {scope:?} {tags:?}");
                assert_eq!(fast.memories, sql.memories, "memories {scope:?} {tags:?}");
            }
        }

        let all_tags: Vec<String> = [
            "rust", "daemon", "t3-code", "sql", "cargo", "odd", "health", "handoff", "locked",
            "binding", "absent",
        ]
        .iter()
        .map(|t| (*t).to_owned())
        .collect();
        let mut sorted = all_tags.clone();
        sorted.sort_unstable();
        let padded = " rust daemon t3 code sql cargo odd health absent ".to_owned();
        for scope in ["proj", "global", "other", "", "personal"] {
            assert_eq!(
                hot.prompt_tags_by_ngrams(scope, &sorted),
                prompt_tags_from_db(&c, &padded, scope, Some(sorted.clone()))?,
                "ngram prompt tags in {scope:?}"
            );
            assert_eq!(
                tags_named_in_prompt(hot.prompt_tags_in_scope(scope), &padded),
                prompt_tags_from_db(&c, &padded, scope, None)?,
                "fallback prompt tags in {scope:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn index_holds_no_chunk_text_and_counts_its_memory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = seeded(dir.path())?;
        let hot = build(&c)?.expect("fits");
        let text_bytes: usize = c.query_row("SELECT sum(length(text)) FROM chunks", [], |r| {
            r.get::<_, i64>(0)
        })? as usize;
        assert!(hot.bytes() > 0 && hot.bytes() < MAX_INDEX_BYTES);
        let haystack = [
            hot.tags.buf.as_str(),
            hot.anchors.buf.as_str(),
            hot.sessions.buf.as_str(),
            hot.scopes.buf.as_str(),
            hot.origins.buf.as_str(),
            hot.dates.buf.as_str(),
        ]
        .concat();
        assert!(!haystack.contains("tokio runtime") && !haystack.contains("dentist"));
        assert!(text_bytes > 0);
        // The recency and tag-count columns line up with the rows they describe.
        let first = c.query_row(
            "SELECT id FROM chunks WHERE text LIKE 'The daemon%'",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        assert_eq!(
            hot.observed_days_of(first),
            crate::dates::parse_days("2026-12-01").map(|d| d as i32)
        );
        assert_eq!(hot.non_meta_tag_len_of(first), Some(2));
        let odd = c.query_row(
            "SELECT id FROM chunks WHERE text LIKE 'Memory dated oddly%'",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        assert_eq!(hot.observed_days_of(odd), None);
        Ok(())
    }

    #[test]
    fn anchored_rows_equal_the_sql_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = seeded(dir.path())?;
        // No snapshot is registered for this path, so the public calls run SQL.
        assert!(!hot_index_resident(&c));
        let hot = build(&c)?.expect("fits");
        let anchor_sets: [&[&str]; 4] = [
            &["src/store.rs"],
            &["src/daemon.rs"],
            &["src/store.rs", "src/daemon.rs", "open_probe", "missing"],
            &["nothing"],
        ];
        for anchors in anchor_sets {
            let anchors: Vec<String> = anchors.iter().map(|a| (*a).to_owned()).collect();
            for project in [
                None,
                Some("proj"),
                Some("other"),
                Some("global"),
                Some("nope"),
            ] {
                for limit in [1usize, 2, 50] {
                    let sql = crate::anchored_in_scope_with_anchor(&c, &anchors, project, limit)?;
                    let norm: Vec<String> =
                        anchors.iter().filter_map(|a| crate::anchor(a)).collect();
                    let fast = hot.anchored_in_scope(
                        &norm,
                        project.map(crate::normalize_scope).as_deref(),
                        limit,
                    );
                    let view =
                        |v: &[serde_json::Value]| -> Vec<(i64, String, String, String, String)> {
                            v.iter()
                                .map(|m| {
                                    (
                                        m["id"].as_i64().unwrap_or_default(),
                                        m["kind"].as_str().unwrap_or_default().to_owned(),
                                        m["scope"].as_str().unwrap_or_default().to_owned(),
                                        m["observed_at"].as_str().unwrap_or_default().to_owned(),
                                        m["matched_anchor"].as_str().unwrap_or_default().to_owned(),
                                    )
                                })
                                .collect()
                        };
                    let fast_view: Vec<_> = fast
                        .iter()
                        .map(|r| {
                            (
                                r.id,
                                r.kind.to_owned(),
                                r.scope.clone(),
                                r.observed_at.clone(),
                                r.anchor.clone(),
                            )
                        })
                        .collect();
                    assert_eq!(
                        fast_view,
                        view(&sql),
                        "{anchors:?} {project:?} limit {limit}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn snapshot_follows_every_mirrored_table_across_connections() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let writer = seeded(dir.path())?;
        let reader = store::open(&dir.path().join("mem.db"), false)?;
        assert!(
            warm_hot_index(&reader),
            "all generation triggers are installed"
        );
        assert!(hot_index_resident(&reader));
        let first = get(&reader).expect("resident and current");
        assert!(Arc::ptr_eq(&first, &get(&reader).expect("again")));

        let id = writer.query_row(
            "SELECT id FROM chunks WHERE text LIKE 'The daemon%'",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        let source: i64 =
            writer.query_row("SELECT source_id FROM chunks WHERE id=?1", [id], |r| {
                r.get(0)
            })?;
        let steps: [(&str, &str); 9] = [
            (
                "anchor insert",
                "INSERT INTO memory_anchors(source_id,anchor) VALUES({s},'zz_new_anchor')",
            ),
            (
                "anchor rename",
                "UPDATE memory_anchors SET anchor='zz_renamed' WHERE source_id={s} AND anchor='zz_new_anchor'",
            ),
            (
                "anchor delete",
                "DELETE FROM memory_anchors WHERE source_id={s} AND anchor='zz_renamed'",
            ),
            (
                "handoff context insert",
                "INSERT INTO memory_handoff_context(source_id,context) VALUES({s},'wt')",
            ),
            (
                "handoff context delete",
                "DELETE FROM memory_handoff_context WHERE source_id={s}",
            ),
            (
                "origin update",
                "UPDATE memory_origin SET origin='mcp' WHERE source_id={s}",
            ),
            (
                "origin delete",
                "DELETE FROM memory_origin WHERE source_id={s}",
            ),
            (
                "session update",
                "UPDATE memories SET session='moved' WHERE source_id={s}",
            ),
            (
                "tag insert",
                "INSERT INTO memory_tags(source_id,tag) VALUES({s},'zz-tag')",
            ),
        ];
        let mut last = first;
        for (what, sql) in steps {
            writer.execute_batch(&sql.replace("{s}", &source.to_string()))?;
            assert!(
                get(&reader).is_none(),
                "{what}: the snapshot is stale and must not be served"
            );
            assert!(
                !hot_index_resident(&reader),
                "{what}: a stale snapshot leaves on its first lookup"
            );
            assert!(warm_hot_index(&reader), "{what}");
            let now = get(&reader).expect("rebuilt");
            assert!(!Arc::ptr_eq(&last, &now), "{what}: a new snapshot");
            let ids = [id];
            assert_eq!(
                now.tags_for_ids(&ids),
                tags_for_ids_unchecked(&reader, &ids)?,
                "{what}"
            );
            let mut sql_anchors = HashMap::new();
            anchors_for_ids_sql(&reader, &ids, &mut sql_anchors)?;
            assert_eq!(now.anchors_for_ids(&ids), sql_anchors, "{what}");
            assert_eq!(
                now.origins_for_ids(&ids),
                origins_for_ids_unchecked(&reader, &ids)?,
                "{what}"
            );
            assert_eq!(
                meta_view(now.metadata_for_ids(&ids)),
                meta_view(metadata_for_ids_from_db(&reader, &ids)?),
                "{what}"
            );
            let pool_sql = candidate_pool_uncached(&reader, Some("proj"), &[])?;
            let pool_hot = now.candidate_pool(Some("proj"), &[]);
            assert_eq!(
                (pool_hot.ids, pool_hot.memories),
                (pool_sql.ids, pool_sql.memories),
                "{what}"
            );
            last = now;
        }
        clear();
        assert!(!hot_index_resident(&reader));
        Ok(())
    }

    #[test]
    fn databases_without_every_trigger_stay_on_sql() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = seeded(dir.path())?;
        c.execute_batch("DROP TRIGGER trg_cand_gen_anc_ins")?;
        assert!(
            !warm_hot_index(&c),
            "a missing anchor trigger means anchor edits would go unseen"
        );
        assert!(!hot_index_resident(&c));
        let tx = c.unchecked_transaction()?;
        crate::metadata::ensure_candidate_generation(&tx)?;
        tx.commit()?;
        assert!(
            warm_hot_index(&c),
            "ensure_candidate_generation reinstalls the set"
        );
        clear();
        Ok(())
    }

    #[cfg(feature = "encryption")]
    #[test]
    fn encrypted_connections_never_read_or_populate_the_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let plain = seeded(dir.path())?;
        let foreign = Arc::new(build(&plain)?.expect("fits"));
        let mut c = store::open_encrypted(&dir.path().join("enc.db"), true, &[0x42; 32])?;
        let items = json!([
            {"kind":"fact","scope":"proj","observed_at":"2026-12-02","text":"Encrypted note on src/vault.rs.","tags":["vault"],"session":"s9","code":["src/vault.rs"]}
        ]);
        remember(&mut c, &items, &[], "cli")?;
        let path = c.path().unwrap_or_default().to_owned();
        let ids = all_chunk_ids(&c)?;

        assert!(build(&c)?.is_none(), "build refuses SQLCipher");
        for _ in 0..=WARM_CALLS_BEFORE_BUILD {
            assert!(observe(&c).is_none());
        }
        assert!(!warm_hot_index(&c));
        assert!(!hot_index_resident(&c));
        assert!(!registry().warm.contains_key(&path), "not even counted");

        // A snapshot left under this path (here another database's) is dropped unread by every entry point.
        let plant = || store(&path, 0, (1, 1, 1, 1), Arc::clone(&foreign));
        type Served = fn(&Connection) -> bool;
        let entries: [(&str, Served); 3] = [
            ("get", |c| get(c).is_some()),
            ("observe", |c| observe(c).is_some()),
            ("warm_hot_index", warm_hot_index),
        ];
        for (what, served) in entries {
            plant();
            assert!(!served(&c), "{what}");
            assert!(!hot_index_resident(&c), "{what}");
        }

        // Anchors, tags and metadata come from SQLite, never from that snapshot.
        plant();
        let mut anchors = HashMap::new();
        anchors_for_ids_sql(&c, &ids, &mut anchors)?;
        assert!(!anchors.is_empty());
        assert_eq!(crate::metadata::anchors_for_ids(&c, &ids)?, anchors);
        plant();
        let tags = tags_for_ids_unchecked(&c, &ids)?;
        assert!(!tags.is_empty());
        assert_eq!(crate::metadata::tags_for_ids(&c, &ids)?, tags);
        plant();
        let meta = meta_view(metadata_for_ids_from_db(&c, &ids)?);
        assert!(!meta.is_empty());
        assert_eq!(
            meta_view(crate::metadata::metadata_for_ids(&c, &ids)?),
            meta
        );
        assert!(!hot_index_resident(&c));
        Ok(())
    }

    #[test]
    fn one_shot_calls_never_build_and_repeated_recalls_do() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = seeded(dir.path())?;
        for _ in 0..(WARM_CALLS_BEFORE_BUILD - 1) {
            assert!(observe(&c).is_none());
            assert!(
                !hot_index_resident(&c),
                "fewer repeats than the threshold never pay the build"
            );
        }
        assert!(observe(&c).is_some(), "the threshold call builds");
        assert!(hot_index_resident(&c));
        clear();
        Ok(())
    }

    #[test]
    fn connections_inside_a_transaction_and_in_memory_databases_are_ineligible() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = seeded(dir.path())?;
        assert!(warm_hot_index(&c));
        let tx = c.unchecked_transaction()?;
        assert!(
            get(&c).is_none(),
            "uncommitted rows are not in any generation"
        );
        drop(tx);
        assert!(get(&c).is_some());
        let mem = Connection::open_in_memory()?;
        assert!(!warm_hot_index(&mem) && get(&mem).is_none());
        clear();
        Ok(())
    }

    #[test]
    fn total_ram_is_capped_least_recently_used_first() -> Result<()> {
        let dir_a = tempfile::tempdir()?;
        let dir_b = tempfile::tempdir()?;
        let (a, b) = (seeded(dir_a.path())?, seeded(dir_b.path())?);
        let (path_a, path_b) = (
            a.path().unwrap_or_default().to_owned(),
            b.path().unwrap_or_default().to_owned(),
        );
        let big = |c: &Connection| -> Result<Arc<MemoryHotIndex>> {
            let mut index = build(c)?.expect("fits");
            index.bytes = MAX_TOTAL_BYTES / 2 + 1;
            Ok(Arc::new(index))
        };
        store(&path_a, 0, (1, 1, 1, 1), big(&a)?);
        store(&path_b, 0, (1, 1, 1, 1), big(&b)?);
        let reg = registry();
        assert!(
            !reg.slots.contains_key(&path_a),
            "the older snapshot was evicted"
        );
        assert!(reg.slots.contains_key(&path_b));
        assert!(reg.bytes <= MAX_TOTAL_BYTES);
        drop(reg);
        clear();
        Ok(())
    }

    #[test]
    fn warm_index_reads_stay_under_the_984_allocation_ceilings() -> Result<()> {
        use crate::test_alloc::count_allocs;
        let dir = tempfile::tempdir()?;
        let c = seeded(dir.path())?;
        let anchors = vec!["src/store.rs".to_owned()];
        let ids: Vec<i64> = all_chunk_ids(&c)?.into_iter().take(8).collect();
        // The SQL paths, before any snapshot exists (the #984 ceilings).
        let _ = crate::anchored_in_scope(&c, &anchors, Some("proj"), 5)?;
        let (sql_rows, sql_allocs) =
            count_allocs(|| crate::anchored_in_scope(&c, &anchors, Some("proj"), 5).unwrap());
        assert!(
            sql_allocs <= 150,
            "anchored_in_scope(single) SQL allocs={sql_allocs}"
        );

        assert!(warm_hot_index(&c));
        let _ = crate::anchored_in_scope(&c, &anchors, Some("proj"), 5)?;
        let (hot_rows, hot_allocs) =
            count_allocs(|| crate::anchored_in_scope(&c, &anchors, Some("proj"), 5).unwrap());
        assert_eq!(hot_rows, sql_rows);
        assert!(
            hot_allocs <= 150,
            "anchored_in_scope(single) hot allocs={hot_allocs}"
        );

        let _ = crate::metadata::metadata_for_ids(&c, &ids)?;
        let (_, meta_allocs) =
            count_allocs(|| crate::metadata::metadata_for_ids(&c, &ids).unwrap());
        assert!(
            meta_allocs <= 60,
            "metadata_for_ids hot allocs={meta_allocs}"
        );
        // A lookup that finds no snapshot costs no allocation at all.
        clear();
        let (_, cold) = count_allocs(|| get(&c).is_none());
        assert_eq!(cold, 0, "a cold probe must not allocate");
        Ok(())
    }

    #[test]
    fn string_pool_ids_are_byte_ranks() -> Result<()> {
        let mut interner = Interner::default();
        let provisional: Vec<u32> = ["b", "a", "ab", "b", "é", "B"]
            .iter()
            .map(|s| interner.intern(s))
            .collect::<Result<_>>()?;
        assert_eq!(provisional, [0, 1, 2, 0, 3, 4]);
        let (strings, remap) = interner.finish()?;
        let sorted: Vec<&str> = (0..strings.len() as u32).map(|i| strings.get(i)).collect();
        assert_eq!(sorted, ["B", "a", "ab", "b", "é"]);
        assert_eq!(remap, [3, 1, 2, 4, 0]);
        for (i, s) in sorted.iter().enumerate() {
            assert_eq!(strings.find(s), Some(i as u32));
        }
        assert_eq!(strings.find("zz"), None);
        assert_eq!(strings.find(""), None);
        Ok(())
    }

    /// Typed-relation recall in every shape the hot index serves: seed chunks, endpoints and expansions.
    fn relation_view(c: &Connection) -> Result<Vec<crate::Value>> {
        use crate::relations::{RelationMode, RelationRecallConfig, recall_with_relations};
        [
            ("daemon lock timeout", 6),
            ("daemon tokio runtime", 1),
            ("untagged caching", 1),
        ]
        .into_iter()
        .map(|(query, limit)| {
            let found = recall_with_relations(
                c,
                query,
                Some("proj"),
                limit,
                &[],
                &[],
                RelationMode::OneHopTyped,
                &RelationRecallConfig::DEFAULT,
            )?;
            Ok(found.to_json())
        })
        .collect()
    }

    /// The relation half of `tests/hot_index_983.rs`: relations are gated (#940), so an integration test cannot
    /// name them under default features. The oracle is a copy read inside a transaction, which never uses the index.
    #[test]
    fn relation_recall_is_identical_with_and_without_the_hot_index() -> Result<()> {
        use crate::relations::{NewRelation, RelationKind, add_relation};
        let dir = tempfile::tempdir()?;
        let writer = seeded(dir.path())?;
        let source_of = |like: &str| -> Result<i64> {
            Ok(writer.query_row(
                "SELECT source_id FROM chunks WHERE text LIKE ?1",
                [format!("{like}%")],
                |r| r.get(0),
            )?)
        };
        let daemon = source_of("The daemon in src")?;
        let fix = source_of("Fix the lock timeout")?;
        let untagged = source_of("Untagged project")?;
        for (from, to, relation) in [
            (fix, daemon, RelationKind::Rationale),
            (daemon, untagged, RelationKind::Exception),
        ] {
            add_relation(
                &writer,
                &NewRelation {
                    from_source_id: from,
                    to_source_id: to,
                    relation,
                    observed_at: "2026-12-10".into(),
                    source_origin: "test".into(),
                    evidence_note: Some("because".into()),
                },
            )?;
        }
        let oracle_view = |n: usize| -> Result<Vec<crate::Value>> {
            let path = dir.path().join(format!("oracle-{n}.db"));
            writer.execute("VACUUM INTO ?1", [path.to_string_lossy()])?;
            let oracle = store::open(&path, false)?;
            oracle.execute_batch("BEGIN")?;
            relation_view(&oracle)
        };

        let reader = store::open(&dir.path().join("mem.db"), false)?;
        assert!(
            !hot_index_resident(&reader),
            "nothing is resident before the first warm-up"
        );
        let want = oracle_view(0)?;
        assert!(warm_hot_index(&reader));
        let hits = hot_index_hits();
        let mut previous = relation_view(&reader)?;
        assert_eq!(previous, want, "warm");
        assert!(hot_index_hits() > hits, "the snapshot served the reads");
        assert_eq!(relation_view(&writer)?, want, "writer");
        assert!(
            want.iter().any(|v| v.to_string().contains("because")),
            "a relation expands: {want:?}"
        );

        let steps = [
            format!("INSERT INTO memory_anchors(source_id,anchor) VALUES({fix},'src/new.rs')"),
            format!("DELETE FROM memory_anchors WHERE source_id={fix} AND anchor='src/new.rs'"),
            format!("UPDATE memory_origin SET origin='mcp' WHERE source_id={daemon}"),
            format!("INSERT INTO memory_handoff_context(source_id,context) VALUES({fix},'wt-a')"),
            format!("DELETE FROM memory_handoff_context WHERE source_id={fix}"),
            format!("UPDATE memories SET session='s9' WHERE source_id={fix}"),
            format!("UPDATE sources SET status='pending' WHERE id={fix}"),
        ];
        let mut changed = 0;
        for (n, sql) in steps.iter().enumerate() {
            writer.execute_batch(sql)?;
            let want = oracle_view(n + 1)?;
            // The very next read never serves the old snapshot.
            let got = relation_view(&reader)?;
            assert_eq!(got, want, "{sql}");
            assert!(warm_hot_index(&reader), "{sql}: rebuilds after the change");
            let hits = hot_index_hits();
            assert_eq!(relation_view(&reader)?, want, "{sql}: rebuilt");
            assert!(
                hot_index_hits() > hits,
                "{sql}: the rebuilt snapshot serves"
            );
            changed += usize::from(got != previous);
            previous = got;
        }
        assert!(
            changed >= 4,
            "the mutations must be visible to reads, saw {changed} changes"
        );
        Ok(())
    }

    #[test]
    fn side_tables_over_budget_bail_early_before_csr_and_postings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = seeded(dir.path())?;
        let baseline = build(&c)?.expect("seeded DB fits MAX_INDEX_BYTES");
        let baseline_bytes = baseline.bytes();
        let total_rows = baseline.rows();

        // Exact boundary behavior for a normal DB under MAX_INDEX_BYTES.
        let mut exact_budget = Budget::new(baseline_bytes);
        let exact = build_with_budget_state(&c, &mut exact_budget)?
            .expect("exact byte budget still builds");
        assert_eq!(exact_budget.phase, BuildPhase::Built);
        assert!(
            exact_budget.used <= exact.bytes(),
            "incremental estimate {} must not exceed computed bytes {}",
            exact_budget.used,
            exact.bytes()
        );
        assert!(build_with_budget(&c, baseline_bytes.saturating_sub(1))?.is_none());

        // Columns::push early bailout before finishing the chunk/memory scan.
        let mut col_budget =
            Budget::new(BASE_INDEX_BYTES + (ROW_FIXED_BYTES + MAP_ENTRY_BYTES) * 4);
        assert!(build_with_budget_state(&c, &mut col_budget)?.is_none());
        assert_eq!(col_budget.phase, BuildPhase::Columns);
        assert!(
            col_budget.rows_pushed > 0 && col_budget.rows_pushed < total_rows,
            "expected partial column scan, got {}/{total_rows}",
            col_budget.rows_pushed
        );

        let sources: Vec<i64> = c
            .prepare("SELECT DISTINCT source_id FROM memories ORDER BY source_id")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert!(!sources.is_empty());

        // Side table 1: oversized memory_tags bails during Tags scan, before Anchors/Origins/CSR/postings.
        {
            let tx = c.unchecked_transaction()?;
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO memory_tags(source_id, tag) VALUES (?1, ?2)")?;
            for i in 0..200usize {
                let src = sources[i % sources.len()];
                stmt.execute(rusqlite::params![
                    src,
                    format!("bulk-tag-{i:04}-{}", "x".repeat(48))
                ])?;
            }
            drop(stmt);
            tx.commit()?;
        }
        let total_tags: usize = c.query_row("SELECT count(*) FROM memory_tags", [], |r| {
            r.get::<_, i64>(0)
        })? as usize;
        let full_with_tags = build(&c)?.expect("still well under MAX_INDEX_BYTES");
        assert!(full_with_tags.bytes() > baseline_bytes + 8_000);

        let tag_limit = baseline_bytes + 1_024;
        let mut tag_budget = Budget::new(tag_limit);
        assert!(build_with_budget_state(&c, &mut tag_budget)?.is_none());
        assert_eq!(
            tag_budget.phase,
            BuildPhase::Tags,
            "must bail while streaming memory_tags, before CSR/posting construction"
        );
        assert!(
            tag_budget.pairs_read < total_tags,
            "stopped early after reading {}/{total_tags} tag pairs",
            tag_budget.pairs_read
        );

        // Side table 2: small tags fit, oversized memory_anchors bails during Anchors scan.
        c.execute("DELETE FROM memory_tags WHERE tag LIKE 'bulk-tag-%'", [])?;
        {
            let tx = c.unchecked_transaction()?;
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO memory_anchors(source_id, anchor) VALUES (?1, ?2)",
            )?;
            for i in 0..200usize {
                let src = sources[i % sources.len()];
                stmt.execute(rusqlite::params![
                    src,
                    format!("src/module_{i:04}/{}.rs", "y".repeat(48))
                ])?;
            }
            drop(stmt);
            tx.commit()?;
        }
        let total_tags_after: usize = c.query_row("SELECT count(*) FROM memory_tags", [], |r| {
            r.get::<_, i64>(0)
        })? as usize;
        let total_anchors: usize = c.query_row("SELECT count(*) FROM memory_anchors", [], |r| {
            r.get::<_, i64>(0)
        })? as usize;

        let mut anchor_budget = Budget::new(baseline_bytes + 1_024);
        assert!(build_with_budget_state(&c, &mut anchor_budget)?.is_none());
        assert_eq!(
            anchor_budget.phase,
            BuildPhase::Anchors,
            "must bail while streaming memory_anchors, before CSR/posting construction"
        );
        assert!(
            anchor_budget.pairs_read < total_tags_after + total_anchors,
            "stopped early after reading {}/{} pairs",
            anchor_budget.pairs_read,
            total_tags_after + total_anchors
        );

        // Side table 3: small tags/anchors fit, oversized memory_origin bails during Origins scan.
        c.execute(
            "DELETE FROM memory_anchors WHERE anchor LIKE 'src/module_%'",
            [],
        )?;
        {
            let tx = c.unchecked_transaction()?;
            let mut stmt =
                tx.prepare("UPDATE memory_origin SET origin = ?2 WHERE source_id = ?1")?;
            for (i, &src) in sources.iter().enumerate() {
                stmt.execute(rusqlite::params![
                    src,
                    format!("origin-{i:04}-{}", "z".repeat(512))
                ])?;
            }
            drop(stmt);
            tx.commit()?;
        }
        let mut origin_budget = Budget::new(baseline_bytes + 1_024);
        assert!(build_with_budget_state(&c, &mut origin_budget)?.is_none());
        assert_eq!(
            origin_budget.phase,
            BuildPhase::Origins,
            "must bail while streaming memory_origin, before CSR/posting construction"
        );

        // High CSR/posting fan-out: short tags on a multi-chunk source exceed budget via per-row hits,
        // not string length alone.
        c.execute("UPDATE memory_origin SET origin = 'cli'", [])?;
        let heavy_src = sources[0];
        {
            let tx = c.unchecked_transaction()?;
            let mut stmt = tx.prepare(
                "INSERT INTO chunks(source_id, heading, page, line, text, title) VALUES (?1, '', NULL, ?2, 'body', '')",
            )?;
            for line in 10..110i64 {
                stmt.execute(rusqlite::params![heavy_src, line])?;
            }
            drop(stmt);
            tx.commit()?;
        }
        let multi_chunk_base = build(&c)?.expect("fits before fan-out tags").bytes();
        {
            let tx = c.unchecked_transaction()?;
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO memory_tags(source_id, tag) VALUES (?1, ?2)")?;
            for i in 0..50usize {
                stmt.execute(rusqlite::params![heavy_src, format!("t{i:02}")])?;
            }
            drop(stmt);
            tx.commit()?;
        }
        let mut fanout_full = Budget::new(MAX_INDEX_BYTES);
        let built_fanout =
            build_with_budget_state(&c, &mut fanout_full)?.expect("fits MAX_INDEX_BYTES");
        assert_eq!(fanout_full.phase, BuildPhase::Built);
        assert!(fanout_full.used <= built_fanout.bytes());

        // 50 3-byte tags add < 600 string bytes, so only CSR/posting hit accounting crosses +1_024.
        let mut fanout_budget = Budget::new(multi_chunk_base + 1_024);
        assert!(build_with_budget_state(&c, &mut fanout_budget)?.is_none());
        assert_eq!(
            fanout_budget.phase,
            BuildPhase::Tags,
            "must bail on CSR/posting hit charge during memory_tags scan"
        );
        Ok(())
    }
}
