// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: library-077f89b4aa7934dd
// Not all who wander the corpus are lost; the Library knows where they went.

//! Footnote Library: document corpora. Extraction and folder indexing (ADR 0001); documentation crawling comes later.
use anyhow::{Result, bail};
use footnote_core::{bounded_read, hash, is_link, is_link_meta, no_links};
use footnote_search::store::{PlannedChunk, insert_chunks, is_memory_db, plan_chunks};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};
use walkdir::WalkDir;

pub mod clean;
pub mod crawl;
pub mod extract;
pub mod http;
pub mod miss;
pub mod office;
pub mod pdf;
pub mod robots;
/// Extractor of `.md` and `.txt` files; v4 redacts embedded credentials before chunking (#1064), so v3 sources re-index once.
pub const UTF8_EXTRACTOR: &str = "utf8-v4";
#[cfg(test)]
mod scan_tests;

/// Directory and file links for the tests that check links are refused.
#[cfg(test)]
pub(crate) mod test_links {
    use std::path::Path;

    /// Link a directory (a junction on Windows, which needs no privilege), panicking when it cannot be created.
    pub(crate) fn create_dir_link(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            let out = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .expect("create windows directory junction");
            assert!(
                out.status.success(),
                "mklink /J failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("create unix symlink");
    }

    /// Link a file; `false` when this Windows account lacks the symlink privilege.
    pub(crate) fn try_create_file_link(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(target, link);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(target, link);
        linked.is_ok()
    }
}

use footnote_core::metrics;

fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn excluded_name(name: &std::ffi::OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    bytes.starts_with(b".")
        || bytes.eq_ignore_ascii_case(b"node_modules")
        || bytes.eq_ignore_ascii_case(b"target")
        || bytes.eq_ignore_ascii_case(b"private")
        || bytes.eq_ignore_ascii_case(b"secrets")
        || bytes.eq_ignore_ascii_case(b"credentials")
        || bytes.eq_ignore_ascii_case(b"optimization-registry")
        || contains_ignore_ascii_case(bytes, b"secret")
        || contains_ignore_ascii_case(bytes, b"credential")
}

/// How [`index_with`] decides that a file has not changed since it was last hashed (#549).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    /// Read and hash every file, as before #549. Catches a rewrite that kept its size and restored its old timestamp.
    Full,
    /// Skip the read and hash of a file whose size and timestamps match the ones recorded when it was last hashed. The
    /// stored SHA-256 stays the source of truth: anything that does not match is read and hashed. With `verify_every`,
    /// each run also hashes the files whose `(source id + run) mod n = 0`, so every file is re-verified at least once
    /// every `n` runs.
    Precheck { verify_every: Option<NonZeroU32> },
}

impl Default for Scan {
    fn default() -> Self {
        Scan::Precheck {
            verify_every: NonZeroU32::new(VERIFY_EVERY),
        }
    }
}

/// Rolling re-verify period of the default scan (#549).
const VERIFY_EVERY: u32 = 16;
/// A recorded stat is trusted only if the file's modification time was at least this much older than the start of the
/// scan that hashed it. Covers coarse timestamps (FAT: 2 s), a second write inside the same tick, and a file server
/// whose clock is behind ours by up to Kerberos's default 5-minute tolerance. Younger files are hashed on every run.
const SETTLE_NS: i64 = 600 * 1_000_000_000;

/// Size and timestamps of a file, compared with the ones recorded when it was last hashed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    size: i64,
    mtime_ns: i64,
    /// Unix: the change time, which `touch -r` cannot set back. Windows: the creation time. Elsewhere 0.
    aux_ns: i64,
}

fn epoch_ns(t: std::time::SystemTime) -> Option<i64> {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).ok(),
        Err(e) => i64::try_from(e.duration().as_nanos()).ok().map(|n| -n),
    }
}

fn stamp(m: &fs::Metadata) -> Option<Stamp> {
    #[cfg(unix)]
    let aux_ns = {
        use std::os::unix::fs::MetadataExt;
        m.ctime()
            .checked_mul(1_000_000_000)?
            .checked_add(m.ctime_nsec())?
    };
    #[cfg(windows)]
    let aux_ns = {
        use std::os::windows::fs::MetadataExt;
        i64::try_from(m.creation_time()).ok()?
    };
    #[cfg(not(any(unix, windows)))]
    let aux_ns = 0;
    Some(Stamp {
        size: i64::try_from(m.len()).ok()?,
        mtime_ns: epoch_ns(m.modified().ok()?)?,
        aux_ns,
    })
}

/// True when a file can be treated as unchanged without reading it: its stamp equals the recorded one, the recorded
/// modification time had settled when it was hashed, and this run is not the file's re-verify turn.
#[must_use]
fn stat_trusted(
    scan: Scan,
    now: Option<Stamp>,
    recorded: Option<(Stamp, i64)>,
    id: i64,
    run: i64,
) -> bool {
    let Scan::Precheck { verify_every } = scan else {
        return false;
    };
    let (Some(now), Some((rec, hashed_at))) = (now, recorded) else {
        return false;
    };
    let due = verify_every.is_some_and(|n| (id + run).rem_euclid(i64::from(n.get())) == 0);
    now == rec && rec.mtime_ns.saturating_add(SETTLE_NS) <= hashed_at && !due
}

/// What the database knows about a path from its last index.
struct Known {
    id: i64,
    sha256: String,
    extractor: String,
    /// The stamp recorded when the file was last hashed, and when that scan started.
    recorded: Option<(Stamp, i64)>,
}

const STAT_TABLES: &str = "CREATE TABLE IF NOT EXISTS source_stats(source_id INTEGER PRIMARY KEY,size INTEGER NOT NULL,mtime_ns INTEGER NOT NULL,aux_ns INTEGER NOT NULL,hashed_at_ns INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS index_runs(root TEXT PRIMARY KEY,runs INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS index_scans(root TEXT PRIMARY KEY,started_at_ns INTEGER NOT NULL,finished_at_ns INTEGER);";

/// Index a folder with the default change scan ([`Scan::default`]).
pub fn index(
    c: &mut Connection,
    root: &Path,
    allow: &[PathBuf],
    max_files: usize,
    max_mib: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Value> {
    index_with(
        c,
        root,
        allow,
        max_files,
        max_mib,
        Scan::default(),
        progress,
    )
}

fn is_current_extractor(ext: &str, ex: &str) -> bool {
    match extract::Kind::of(ext) {
        extract::Kind::Text => ex == UTF8_EXTRACTOR,
        extract::Kind::Office => {
            ex.contains(office::OFFICE_EXTRACTOR) && ex.contains(extract::CHUNKER_TAG)
        }
        extract::Kind::Pdf => {
            ex.contains(extract::CHUNKER_TAG)
                && (ex.contains(pdf::PDF_EXTRACTOR) || ex.contains(extract::helper_hash()))
        }
        extract::Kind::Helper => {
            ex.contains(extract::helper_hash()) && ex.contains(extract::CHUNKER_TAG)
        }
    }
}

struct WorkItem {
    path: String,
    fs_path: PathBuf,
    ext: String,
    stamp: Option<Stamp>,
    old: Option<Known>,
    /// Size at the walk; already counted against the byte limit.
    stat_len: u64,
}

enum WorkKind {
    HashMatched {
        source_id: i64,
    },
    Extracted {
        sha: String,
        extraction: crate::extract::Extraction,
        /// Chunks of `extraction`, planned on the worker so the write transaction only inserts them.
        chunks: Vec<PlannedChunk>,
        /// Credential spans redacted from `extraction` before chunking (#1064).
        secrets_redacted: usize,
    },
    /// The extractor was unavailable for a previously indexed file: its rows stay as they were
    /// (stale hash on purpose, so the next run retries) and it is reported as a failure.
    KeptAfterTransient,
}

struct WorkResult {
    path: String,
    stamp: Option<Stamp>,
    bytes_len: u64,
    kind: WorkKind,
}

/// Files larger than the 1 MiB stream-hash buffer may be hashed without reading them whole.
const STREAM_HASH_THRESHOLD: u64 = 1 << 20;

struct CountingSink(u64);

impl std::io::Write for CountingSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

thread_local! {
    /// Reused by [`hash_file_bounded`] so each worker allocates its buffer once.
    static HASH_BUFFER: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; 1 << 20]);
}

fn hash_file_bounded(path: &Path) -> Result<(String, u64)> {
    use std::io::Read;
    no_links(path)?;
    let leaf_meta = fs::symlink_metadata(path)?;
    if is_link_meta(&leaf_meta) || !leaf_meta.is_file() {
        bail!("source must be a regular file");
    }
    if leaf_meta.len() > footnote_core::MAX_FILE {
        bail!("source exceeds 16 MiB");
    }
    let file = footnote_core::state::open_regular_read(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("source must be a regular file");
    }
    if meta.len() > footnote_core::MAX_FILE {
        bail!("source exceeds 16 MiB");
    }
    let mut sink = CountingSink(0);
    let sha = HASH_BUFFER.with_borrow_mut(|buffer| {
        footnote_core::hash_copy_with_buf(file.take(footnote_core::MAX_FILE + 1), &mut sink, buffer)
    })?;
    if sink.0 > footnote_core::MAX_FILE {
        bail!("source grew beyond bound");
    }
    Ok((sha, sink.0))
}

fn process_work_item(item: &WorkItem) -> Result<WorkResult> {
    if let Some(k) = &item.old
        && item.stat_len > STREAM_HASH_THRESHOLD
        && is_current_extractor(&item.ext, &k.extractor)
        // A moved stamp means the content most likely changed: read once below instead of hashing it twice.
        && item.stamp.zip(k.recorded).is_none_or(|(now, (then, _))| now == then)
    {
        let (sha, bytes_len) = hash_file_bounded(&item.fs_path)?;
        if k.sha256 == sha {
            return Ok(WorkResult {
                path: item.path.clone(),
                stamp: item.stamp,
                bytes_len,
                kind: WorkKind::HashMatched { source_id: k.id },
            });
        }
    }
    let bytes = bounded_read(&item.fs_path)?;
    let bytes_len = bytes.len() as u64;
    let sha = hash(&bytes);
    if let Some(k) = &item.old
        && k.sha256 == sha
        && is_current_extractor(&item.ext, &k.extractor)
    {
        return Ok(WorkResult {
            path: item.path.clone(),
            stamp: item.stamp,
            bytes_len,
            kind: WorkKind::HashMatched { source_id: k.id },
        });
    }
    process_changed(item, bytes_len, sha, bytes, extract::extract)
}

/// The redacted chunks to store for an extraction, in page order, plus the count of redacted
/// credential spans; none unless the extraction is `indexed`. Redacting the full page before
/// chunking covers multi-line PEM blocks spanning chunk boundaries and heading lines (#1064).
fn planned_chunks(extraction: &crate::extract::Extraction) -> (Vec<PlannedChunk>, usize) {
    if extraction.status != "indexed" {
        return (Vec::new(), 0);
    }
    let mut secrets_redacted = 0usize;
    let mut chunks = Vec::new();
    for p in &extraction.pages {
        let (redacted, count) = footnote_core::redact::redact_secrets(&p.text);
        secrets_redacted += count;
        chunks.extend(plan_chunks(
            redacted.as_ref(),
            (p.page != 0).then_some(p.page),
        ));
    }
    (chunks, secrets_redacted)
}

/// Extracts changed content. A transient extractor error on a file that was indexed keeps its
/// previous index entry; any other error replaces it with a failed one.
fn process_changed(
    item: &WorkItem,
    bytes_len: u64,
    sha: String,
    bytes: Vec<u8>,
    run_extract: impl FnOnce(&[u8], &str) -> Result<crate::extract::Extraction>,
) -> Result<WorkResult> {
    let extraction = if extract::is_utf8_text_ext(&item.ext) {
        extract::extract_text(&bytes, &item.ext)
    } else {
        match crate::metrics::timed!("index.extract", run_extract(&bytes, &item.ext)) {
            Ok(extraction) => extraction,
            Err(e) => {
                if item.old.is_some() && extract::is_transient(&e) {
                    return Ok(WorkResult {
                        path: item.path.clone(),
                        stamp: item.stamp,
                        bytes_len,
                        kind: WorkKind::KeptAfterTransient,
                    });
                }
                crate::extract::Extraction {
                    status: "unsupported_or_failed".into(),
                    extractor: "local-extractor-unavailable".into(),
                    pages: vec![],
                }
            }
        }
    };
    let (chunks, secrets_redacted) = planned_chunks(&extraction);
    Ok(WorkResult {
        path: item.path.clone(),
        stamp: item.stamp,
        bytes_len,
        kind: WorkKind::Extracted {
            sha,
            chunks,
            secrets_redacted,
            extraction,
        },
    })
}

pub fn index_with(
    c: &mut Connection,
    root: &Path,
    allow: &[PathBuf],
    max_files: usize,
    max_mib: u64,
    scan: Scan,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Value> {
    let root = validate_root(c, root, allow)?;
    let root_s = root.to_string_lossy().to_string();
    let max_bytes = max_mib.saturating_mul(1024 * 1024);
    let scan_start = epoch_ns(std::time::SystemTime::now()).unwrap_or(i64::MIN);
    let (next_run, previous_partial, known) = load_known(c, &root_s)?;
    let Collected {
        seen,
        unchanged,
        excluded_entries,
        mut total_bytes,
        mut limit_bytes,
        mut work_items,
        mut problems,
    } = collect_work_items(
        &root,
        known,
        CollectConfig {
            scan,
            next_run,
            max_files,
            max_mib,
            max_bytes,
        },
        progress,
    )?;
    let fast_len = partition_work_items(&mut work_items);
    let mut applier = Applier::new(c, root_s, scan_start);
    let mut hashed = 0_u64;
    let mut apply_item = |idx: usize, res: Result<WorkResult>| -> Result<()> {
        // A file that cannot be read (over 16 MiB, locked, removed after the walk) fails alone; the rest still index.
        let item = match res {
            Ok(item) => item,
            Err(e) => {
                problems
                    .failed
                    .push((work_items[idx].path.clone(), e.to_string()));
                return Ok(());
            }
        };
        total_bytes += item.bytes_len;
        let seen_so_far = unchanged + idx + 1;
        progress(seen_so_far as u64, total_bytes);
        // The walk already counted the stat size; only a file that grew since adds to the limit.
        limit_bytes += item.bytes_len.saturating_sub(work_items[idx].stat_len);
        if limit_bytes > max_bytes {
            bail!("index scan byte limit exceeded ({max_mib} MiB); raise it with --max-mib");
        }
        hashed += 1;
        applier.push(item)
    };
    let fast_workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 8);
    let streamed = stream_workers_with(&work_items[..fast_len], fast_workers, &mut |i, res| {
        apply_item(i, res)
    })
    .and_then(|()| {
        // Run PDF/OCR items in a dedicated single lane so they never stall fast items and reuse warm PDFium and OCR workers.
        stream_workers_with(&work_items[fast_len..], 1, &mut |i, res| {
            apply_item(fast_len + i, res)
        })
    });
    if let Err(e) = streamed {
        // Keep what was already extracted. The final pass (deleted-file marking, run bump) is
        // skipped: files the scan never reached must not be marked deleted.
        let _ = applier.write_batch(None);
        return Err(e);
    }
    let mut report = applier.finish(Outcome {
        seen,
        unchanged,
        hashed,
        excluded_entries,
        problems,
    })?;
    report["previous_scan_partial"] = json!(previous_partial);
    Ok(report)
}

fn validate_root(c: &Connection, root: &Path, allow: &[PathBuf]) -> Result<PathBuf> {
    no_links(root)?;
    let root = fs::canonicalize(root)?;
    if !root.is_dir() {
        bail!("root must be a directory");
    }
    let mut allowed = false;
    for p in allow {
        no_links(p)?;
        if root.starts_with(fs::canonicalize(p)?) {
            allowed = true;
        }
    }
    if !allowed {
        bail!("root is outside explicit allowlist");
    }
    if is_memory_db(c)? {
        bail!("this is an agent memory database; index documents into a separate corpus database");
    }
    Ok(root)
}

fn has_table(c: &Connection, name: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |r| r.get::<_, i64>(0),
    )? != 0)
}

/// Strip Windows extended-length prefixes (`\\?\C:\...` and `\\?\UNC\...`) for JSON display
/// while leaving volume/device verbatim paths and all Unix paths untouched.
#[must_use]
fn display_scan_root(root: &str) -> String {
    #[cfg(windows)]
    if let Some(rest) = root.strip_prefix(r"\\?\") {
        if rest.len() > 4
            && rest
                .as_bytes()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"UNC\"))
        {
            return format!(r"\\{}", &rest[4..]);
        }
        if rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && rest.as_bytes().get(1..3) == Some(b":\\")
        {
            return rest.to_string();
        }
    }
    root.to_string()
}

/// Roots whose last scan committed batches without finishing. An actively running multi-batch scan also has an open
/// entry until its final commit.
pub fn partial_scans(c: &Connection) -> Result<Vec<Value>> {
    if !has_table(c, "index_scans")? {
        return Ok(Vec::new());
    }
    let mut stmt = c.prepare(
        "SELECT root,started_at_ns FROM index_scans WHERE finished_at_ns IS NULL ORDER BY started_at_ns,root",
    )?;
    let rows = stmt.query_map([], |r| {
        let root: String = r.get(0)?;
        let started_ns: i64 = r.get(1)?;
        let started_at_ms = (started_ns > 0).then_some(started_ns / 1_000_000);
        Ok(json!({
            "root": display_scan_root(&root),
            "started_at_ms": started_at_ms,
        }))
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn existing_stat_tables(c: &Connection) -> Result<(bool, bool, bool)> {
    let mut stmt = c.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('index_runs','index_scans','source_stats')",
    )?;
    let (mut has_runs, mut has_scans, mut has_stats) = (false, false, false);
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for row in rows {
        match row?.as_str() {
            "index_runs" => has_runs = true,
            "index_scans" => has_scans = true,
            "source_stats" => has_stats = true,
            _ => {}
        }
    }
    Ok((has_runs, has_scans, has_stats))
}

fn load_known(
    c: &Connection,
    root_s: &str,
) -> Result<(i64, bool, std::collections::HashMap<String, Known>)> {
    let (has_runs, has_scans, has_stats) = existing_stat_tables(c)?;
    let next_run: i64 = if has_runs {
        c.query_row(
            "SELECT runs FROM index_runs WHERE root=?1",
            [&root_s],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0)
            + 1
    } else {
        1
    };
    let previous_partial = if has_scans {
        c.query_row(
            "SELECT finished_at_ns IS NULL FROM index_scans WHERE root=?1",
            [root_s],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false)
    } else {
        false
    };
    let known_sql = if has_stats {
        "SELECT s.id,s.path,s.sha256,s.extractor,t.size,t.mtime_ns,t.aux_ns,t.hashed_at_ns FROM sources s LEFT JOIN source_stats t ON t.source_id=s.id WHERE s.status IN ('indexed','empty')"
    } else {
        "SELECT id,path,sha256,extractor,NULL,NULL,NULL,NULL FROM sources WHERE status IN ('indexed','empty')"
    };
    let mut known = std::collections::HashMap::new();
    let mut s = c.prepare(known_sql)?;
    let rows = s.query_map([], |r| {
        let recorded = match (r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?) {
            (Some(size), Some(mtime_ns), Some(aux_ns), Some(at)) => Some((
                Stamp {
                    size,
                    mtime_ns,
                    aux_ns,
                },
                at,
            )),
            _ => None,
        };
        Ok((
            r.get::<_, String>(1)?,
            Known {
                id: r.get(0)?,
                sha256: r.get(2)?,
                extractor: r.get(3)?,
                recorded,
            },
        ))
    })?;
    for row in rows {
        let (p, k) = row?;
        known.insert(p, k);
    }
    Ok((next_run, previous_partial, known))
}

struct CollectConfig {
    scan: Scan,
    next_run: i64,
    max_files: usize,
    max_mib: u64,
    max_bytes: u64,
}

fn collect_work_items(
    root: &Path,
    mut known: std::collections::HashMap<String, Known>,
    config: CollectConfig,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Collected> {
    let mut problems = Problems::default();
    let mut seen = std::collections::HashSet::new();
    let mut unchanged = 0;
    let mut excluded_entries = 0_usize;
    let mut total_bytes = 0_u64;
    // Unchanged and changed files by stat size: the limit is checked before anything is read.
    let mut limit_bytes = 0_u64;
    let mut work_items = Vec::new();
    // Sorted: the same files get the same ids on every platform (NTFS lists by name, Linux file systems do not).
    for entry in WalkDir::new(root)
        .sort_by_file_name()
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.path() == root {
                return true;
            }
            if excluded_name(e.file_name()) {
                excluded_entries += 1;
                return false;
            }
            // Only directories are checked here, to keep a junction from being entered. A file is
            // checked once below, on the metadata the scan needs anyway.
            !e.file_type().is_dir() || !is_link(e.path())
        })
    {
        let e = match entry {
            Ok(e) => e,
            Err(err) => {
                // An unreadable directory or entry: skip it and keep what the database already knows below it.
                if let Some(p) = err.path() {
                    problems.skipped.push((p.to_path_buf(), err.to_string()));
                }
                continue;
            }
        };
        if !e.file_type().is_file() {
            continue;
        }
        let Some(ext_str) = e.path().extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if !extract::is_supported_ext(ext_str) {
            continue;
        }
        let ext = ext_str.to_ascii_lowercase();
        // Taken before the read: if the file changes after this, the next run sees a newer stamp and hashes it again.
        // WalkDir already uses symlink_metadata when follow_links(false) is set.
        let meta = match e.metadata() {
            Ok(m) => m,
            Err(err) => {
                problems
                    .skipped
                    .push((e.path().to_path_buf(), err.to_string()));
                continue;
            }
        };
        if is_link_meta(&meta) {
            continue;
        }
        let path = e.path().to_string_lossy().to_string();
        let now = stamp(&meta);
        let old = known.remove(&path);
        let is_unchanged = old.as_ref().is_some_and(|k| {
            is_current_extractor(&ext, &k.extractor)
                && stat_trusted(config.scan, now, k.recorded, k.id, config.next_run)
        });
        seen.insert(path.clone());
        if seen.len() > config.max_files {
            bail!(
                "index file limit exceeded ({}); raise it with --max-files",
                config.max_files
            );
        }
        if is_unchanged {
            total_bytes += meta.len();
            progress(seen.len() as u64, total_bytes);
        }
        limit_bytes += meta.len();
        if limit_bytes > config.max_bytes {
            bail!(
                "index scan byte limit exceeded ({} MiB); raise it with --max-mib",
                config.max_mib
            );
        }
        if is_unchanged {
            unchanged += 1;
            continue;
        }
        work_items.push(WorkItem {
            path,
            fs_path: e.path().to_path_buf(),
            ext,
            stamp: now,
            old,
            stat_len: meta.len(),
        });
    }
    Ok(Collected {
        seen,
        unchanged,
        excluded_entries,
        total_bytes,
        limit_bytes,
        work_items,
        problems,
    })
}

/// What the walk and the reads could not handle. None of it aborts the run.
#[derive(Default)]
struct Problems {
    /// Files that were listed but failed to read (path, reason).
    failed: Vec<(String, String)>,
    /// Paths the walk could not enter or stat (path, reason). Anything the database knows at or below one stays.
    skipped: Vec<(PathBuf, String)>,
}

/// What the scan saw and handled, handed to [`apply_updates`].
struct Outcome {
    seen: std::collections::HashSet<String>,
    unchanged: usize,
    hashed: u64,
    excluded_entries: usize,
    problems: Problems,
}

struct Collected {
    seen: std::collections::HashSet<String>,
    unchanged: usize,
    excluded_entries: usize,
    total_bytes: u64,
    limit_bytes: u64,
    work_items: Vec<WorkItem>,
    problems: Problems,
}

/// Workers may run at most this many items per thread ahead of the next item to apply.
const WINDOW_PER_WORKER: usize = 4;
/// One transaction per this many files, or per this many bytes of extracted text.
const BATCH_FILES: usize = 100;
const BATCH_TEXT_BYTES: usize = 8 * 1024 * 1024;

struct GateState {
    applied: usize,
    cancel: bool,
}

struct Gate {
    state: std::sync::Mutex<GateState>,
    cv: std::sync::Condvar,
}

impl Gate {
    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn cancel(&self) {
        self.lock().cancel = true;
        self.cv.notify_all();
    }
}

/// Wakes the other workers if its thread unwinds, so none waits for an item that will never arrive.
struct CancelOnPanic<'a>(&'a Gate);

impl Drop for CancelOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.cancel();
        }
    }
}

fn is_slow_work_item(item: &WorkItem) -> bool {
    matches!(
        extract::Kind::of(&item.ext),
        extract::Kind::Pdf | extract::Kind::Helper
    )
}

/// Orders fast (`Text`, `Office`) work items ahead of slow (`Pdf`, `Helper`) items while
/// preserving deterministic order within each lane. Returns the count of fast items.
fn partition_work_items(work_items: &mut [WorkItem]) -> usize {
    work_items.sort_by_key(is_slow_work_item);
    work_items
        .iter()
        .take_while(|item| !is_slow_work_item(item))
        .count()
}

/// Runs the work items on a worker pool and hands each result to `on_result` in index order.
///
/// Resident results are bounded: a worker waits until its item is within `WINDOW_PER_WORKER *
/// workers` of the next one to apply, so the channel plus the reorder buffer never hold more than
/// that many extractions, however many files changed. An error from `on_result` stops the pool.
fn stream_workers_with(
    work_items: &[WorkItem],
    max_workers: usize,
    on_result: &mut dyn FnMut(usize, Result<WorkResult>) -> Result<()>,
) -> Result<()> {
    let len = work_items.len();
    if len == 0 {
        return Ok(());
    }
    if len == 1 || max_workers <= 1 {
        let _warm = crate::extract::WarmScope::enter();
        for (i, item) in work_items.iter().enumerate() {
            on_result(i, process_work_item(item))?;
        }
        return Ok(());
    }
    let workers = max_workers.clamp(1, 8).min(len);
    let window = workers * WINDOW_PER_WORKER;
    let next_idx = AtomicUsize::new(0);
    let gate = Gate {
        state: std::sync::Mutex::new(GateState {
            applied: 0,
            cancel: false,
        }),
        cv: std::sync::Condvar::new(),
    };
    let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, Result<WorkResult>)>(window);
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let tx = tx.clone();
                let (next_idx, gate) = (&next_idx, &gate);
                s.spawn(move || {
                    let _guard = CancelOnPanic(gate);
                    let _warm = crate::extract::WarmScope::enter();
                    loop {
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        if i >= len {
                            break;
                        }
                        {
                            let mut st = gate.lock();
                            while !st.cancel && i >= st.applied + window {
                                st = gate.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                            }
                            if st.cancel {
                                break;
                            }
                        }
                        if tx.send((i, process_work_item(&work_items[i]))).is_err() {
                            break;
                        }
                    }
                })
            })
            .collect();
        drop(tx);
        let mut ready: std::collections::BTreeMap<usize, Result<WorkResult>> =
            std::collections::BTreeMap::new();
        let mut next = 0;
        let outcome = (|| -> Result<()> {
            while next < len {
                let Ok((i, res)) = rx.recv() else {
                    bail!("a library worker thread stopped before every item was processed");
                };
                ready.insert(i, res);
                while let Some(res) = ready.remove(&next) {
                    on_result(next, res)?;
                    next += 1;
                    gate.lock().applied = next;
                    gate.cv.notify_all();
                }
            }
            Ok(())
        })();
        if outcome.is_err() {
            gate.cancel();
        }
        drop(rx);
        let mut panicked = false;
        for handle in handles {
            panicked |= handle.join().is_err();
        }
        if panicked {
            bail!("library worker thread panicked");
        }
        outcome
    })
}

/// Writes results to the database in batches, one transaction each.
struct Applier<'a> {
    c: &'a mut Connection,
    root_s: String,
    scan_start: i64,
    batch: Vec<WorkResult>,
    batch_text: usize,
    indexed: usize,
    hash_matched: usize,
    failed: usize,
    secrets_redacted: usize,
    failures: Vec<Value>,
    tables_ensured: bool,
}

impl<'a> Applier<'a> {
    fn new(c: &'a mut Connection, root_s: String, scan_start: i64) -> Self {
        Self {
            c,
            root_s,
            scan_start,
            batch: Vec::new(),
            batch_text: 0,
            indexed: 0,
            hash_matched: 0,
            failed: 0,
            secrets_redacted: 0,
            failures: Vec::new(),
            tables_ensured: false,
        }
    }

    fn push(&mut self, mut item: WorkResult) -> Result<()> {
        if let WorkKind::Extracted {
            extraction,
            secrets_redacted,
            ..
        } = &mut item.kind
        {
            // The chunks hold the text from here on: do not keep it twice until the commit.
            let pages = std::mem::take(&mut extraction.pages);
            self.batch_text += pages.iter().map(|p| p.text.len()).sum::<usize>();
            self.secrets_redacted += *secrets_redacted;
        }
        self.batch.push(item);
        if self.batch.len() >= BATCH_FILES || self.batch_text >= BATCH_TEXT_BYTES {
            self.write_batch(None)?;
        }
        Ok(())
    }

    fn finish(mut self, outcome: Outcome) -> Result<Value> {
        let Outcome {
            seen,
            unchanged,
            hashed,
            excluded_entries,
            problems,
        } = outcome;
        let deleted = self.write_batch(Some((&seen, &problems)))?;
        let mut failures = Vec::new();
        for (path, reason) in problems.failed.iter().take(20) {
            failures.push(json!({"path": path, "status": "unreadable", "reason": reason}));
        }
        let skipped = problems.skipped.len();
        for (path, reason) in problems
            .skipped
            .iter()
            .take(20usize.saturating_sub(failures.len()))
        {
            failures.push(
                json!({"path": path.to_string_lossy(), "status": "skipped", "reason": reason}),
            );
        }
        let room = 20usize.saturating_sub(failures.len());
        failures.extend(self.failures.drain(..).take(room));
        let failed = problems.failed.len() + self.failed;
        let (indexed, unchanged) = (self.indexed, unchanged + self.hash_matched);
        let mut report = json!({
            "indexed": indexed,
            "unchanged": unchanged,
            "deleted": deleted,
            "failed": failed,
            "failures": failures,
            "skipped": skipped,
            "excluded_entries": excluded_entries,
            "hashed": hashed,
        });
        if self.secrets_redacted > 0 {
            report["secrets_redacted"] = json!(self.secrets_redacted);
        }
        if indexed + unchanged == 0 && excluded_entries > 0 {
            let unit = if excluded_entries == 1 {
                "entry"
            } else {
                "entries"
            };
            report["warning"] = json!(format!(
                "no files indexed; {excluded_entries} {unit} excluded by name rules (dot-prefixed, build, or private/secret names)"
            ));
        }
        Ok(report)
    }

    /// Commits the pending batch. With `last`, the same transaction also bumps the run counter
    /// and marks files that vanished from the root as deleted; call it once, after every file
    /// was seen, so a partial scan never marks unseen files deleted. Returns the deleted count.
    fn write_batch(
        &mut self,
        last: Option<(&std::collections::HashSet<String>, &Problems)>,
    ) -> Result<usize> {
        let batch = std::mem::take(&mut self.batch);
        self.batch_text = 0;
        if batch.is_empty() && last.is_none() {
            return Ok(0);
        }
        let (root_s, scan_start) = (self.root_s.clone(), self.scan_start);
        let tx = self
            .c
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !self.tables_ensured {
            tx.execute_batch(STAT_TABLES)?;
            self.tables_ensured = true;
        }
        if last.is_some() {
            let _run: i64 = tx.query_row(
                "INSERT INTO index_runs(root,runs) VALUES(?1,1) ON CONFLICT(root) DO UPDATE SET runs=runs+1 RETURNING runs",
                [&root_s],
                |r| r.get(0),
            )?;
        }
        let finished_at: Option<i64> = last.is_some().then(|| {
            epoch_ns(std::time::SystemTime::now())
                .unwrap_or(scan_start)
                .max(scan_start)
        });
        tx.execute(
            "INSERT INTO index_scans(root,started_at_ns,finished_at_ns) VALUES(?1,?2,?3) ON CONFLICT(root) DO UPDATE SET started_at_ns=excluded.started_at_ns,finished_at_ns=excluded.finished_at_ns",
            params![root_s, scan_start, finished_at],
        )?;
        let (mut indexed, mut failed, mut hash_matched) = (0, 0, 0);
        let mut failures = Vec::new();
        if !batch.is_empty() {
            let mut upsert_stat = tx.prepare_cached(
                "INSERT INTO source_stats(source_id,size,mtime_ns,aux_ns,hashed_at_ns) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(source_id) DO UPDATE SET size=excluded.size,mtime_ns=excluded.mtime_ns,aux_ns=excluded.aux_ns,hashed_at_ns=excluded.hashed_at_ns",
            )?;
            let mut delete_stat =
                tx.prepare_cached("DELETE FROM source_stats WHERE source_id=?1")?;
            let mut upsert_source = tx.prepare_cached(
                "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES(?1,?2,?3,1,?4,?5) ON CONFLICT(path) DO UPDATE SET root=excluded.root,sha256=excluded.sha256,revision=sources.revision+1,status=excluded.status,extractor=excluded.extractor RETURNING id",
            )?;
            let mut delete_chunks = tx.prepare_cached("DELETE FROM chunks WHERE source_id=?1")?;
            let mut record_stat = |id: i64, st: Option<Stamp>| -> Result<()> {
                if let Some(s) = st {
                    upsert_stat.execute(params![id, s.size, s.mtime_ns, s.aux_ns, scan_start])?;
                } else {
                    // No usable stamp: forget the old one, so it can never vouch for this content.
                    delete_stat.execute([id])?;
                }
                Ok(())
            };

            for item in batch {
                match item.kind {
                    WorkKind::HashMatched { source_id } => {
                        record_stat(source_id, item.stamp)?;
                        hash_matched += 1;
                    }
                    WorkKind::KeptAfterTransient => {
                        // Drop the stamp (and its hashed_at) so the next scan re-hashes and retries.
                        tx.execute(
                            "DELETE FROM source_stats WHERE source_id=(SELECT id FROM sources WHERE path=?1)",
                            [&item.path],
                        )?;
                        failed += 1;
                        failures.push(
                            json!({"path": item.path, "status": "unsupported_or_failed", "reason": "extractor unavailable; previous index kept"}),
                        );
                    }
                    WorkKind::Extracted {
                        sha,
                        extraction,
                        chunks,
                        ..
                    } => {
                        if extraction.status != "indexed" {
                            failed += 1;
                            failures.push(json!({"path": item.path, "status": extraction.status}));
                        }
                        let id: i64 = upsert_source.query_row(
                            params![
                                root_s,
                                item.path,
                                sha,
                                extraction.status,
                                extraction.extractor
                            ],
                            |r| r.get(0),
                        )?;
                        record_stat(id, item.stamp)?;
                        delete_chunks.execute([id])?;
                        if extraction.status == "indexed" {
                            insert_chunks(&tx, id, &chunks)?;
                            indexed += 1;
                        }
                    }
                }
            }
        }
        let mut deleted = 0;
        if let Some((seen, problems)) = last {
            let mut to_delete = Vec::new();
            {
                let mut s = tx.prepare_cached(
                    "SELECT id,path FROM sources WHERE root=?1 AND status!='deleted'",
                )?;
                let mut rows = s.query([&root_s])?;
                while let Some(r) = rows.next()? {
                    let id: i64 = r.get(0)?;
                    let p = r.get_ref(1)?.as_str()?;
                    // A path under a skipped entry was not looked at, so it is not known to be gone.
                    if !seen.contains(p)
                        && !problems
                            .skipped
                            .iter()
                            .any(|(s, _)| Path::new(p).starts_with(s))
                    {
                        to_delete.push(id);
                    }
                }
            }
            if !to_delete.is_empty() {
                let mut mark_deleted = tx.prepare_cached(
                    "UPDATE sources SET status='deleted',revision=revision+1 WHERE id=?1",
                )?;
                for id in to_delete {
                    mark_deleted.execute([id])?;
                    deleted += 1;
                }
            }
        }
        tx.commit()?;
        self.indexed += indexed;
        self.failed += failed;
        self.hash_matched += hash_matched;
        let room = 20usize.saturating_sub(self.failures.len());
        self.failures.extend(failures.into_iter().take(room));
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::test_links::{create_dir_link, try_create_file_link};
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn parallel_index_with_preserves_determinism_and_guards() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        let root = dir.path().join("corpus");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(root.join("secrets")).unwrap();
        fs::write(outside.join("leak.md"), "# Secret\nnever index\n").unwrap();
        fs::write(root.join("secrets/key.md"), "# Key\nnever index\n").unwrap();

        let old = SystemTime::now() - Duration::from_secs(86_400);
        for i in 0..14 {
            let p = root.join(format!("doc_{i:02}.md"));
            fs::write(
                &p,
                format!("# Doc {i}\nRead [guide](https://example.com/{i}) for details.\n"),
            )
            .unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let empty = root.join("empty.txt");
        fs::write(&empty, "   \n").unwrap();

        let link_dir = root.join("linked_out");
        create_dir_link(&outside, &link_dir);

        let db = dir.path().join("lib.db");
        let mut c = footnote_search::store::open(&db, true).unwrap();
        let mut progress_calls = 0usize;
        let first = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            1_000,
            128,
            Scan::Precheck { verify_every: None },
            &mut |_, _| progress_calls += 1,
        )
        .unwrap();
        assert_eq!(first["indexed"], 14);
        assert_eq!(first["failed"], 1);
        assert_eq!(first["hashed"], 15);
        assert_eq!(progress_calls, 15);

        let paths: Vec<String> = c
            .prepare("SELECT path FROM sources ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(paths.len(), 15);
        assert!(
            !paths
                .iter()
                .any(|p| p.contains("leak.md") || p.contains("key.md"))
        );
        assert!(paths[0].ends_with("doc_00.md"));
        assert!(paths[13].ends_with("doc_13.md"));
        assert!(paths[14].ends_with("empty.txt"));

        // Second run with settled stamps skips reads/hashes for all 14 indexed docs.
        let second = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            1_000,
            128,
            Scan::Precheck { verify_every: None },
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(second["unchanged"], 15);
        assert_eq!(second["hashed"], 1); // empty.txt has status='empty' and hits hash_matched

        #[cfg(windows)]
        let _ = fs::remove_dir(&link_dir);
    }

    #[test]
    fn existing_stat_tables_reports_presence_in_one_query() {
        let c = Connection::open_in_memory().unwrap();
        assert_eq!(existing_stat_tables(&c).unwrap(), (false, false, false));
        c.execute_batch(
            "CREATE TABLE index_runs(root TEXT PRIMARY KEY, runs INTEGER NOT NULL);
             CREATE TABLE source_stats(source_id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        assert_eq!(existing_stat_tables(&c).unwrap(), (true, false, true));
        c.execute_batch("CREATE TABLE index_scans(root TEXT PRIMARY KEY, started_at_ns INTEGER NOT NULL, finished_at_ns INTEGER);")
            .unwrap();
        assert_eq!(existing_stat_tables(&c).unwrap(), (true, true, true));
    }

    #[test]
    fn partition_work_items_orders_fast_before_slow() {
        let make = |name: &str, ext: &str| WorkItem {
            path: name.into(),
            fs_path: PathBuf::from(name),
            ext: ext.into(),
            stamp: None,
            old: None,
            stat_len: 0,
        };
        let mut items = vec![
            make("a.pdf", "pdf"),
            make("b.png", "png"),
            make("c.md", "md"),
            make("d.docx", "docx"),
            make("e.txt", "txt"),
        ];
        let fast_len = partition_work_items(&mut items);
        assert_eq!(fast_len, 3);
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(paths, vec!["c.md", "d.docx", "e.txt", "a.pdf", "b.png"]);
    }

    #[test]
    fn hash_file_bounded_matches_core_hash_and_checks_limit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.bin");
        let payload = vec![b'x'; 256 * 1024];
        fs::write(&file, &payload).unwrap();
        let (sha, len) = hash_file_bounded(&file).unwrap();
        assert_eq!(len, payload.len() as u64);
        assert_eq!(sha, hash(&payload));
    }

    #[test]
    fn hash_file_bounded_rejects_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();
        let err = hash_file_bounded(&sub).unwrap_err();
        assert!(err.to_string().contains("regular file"), "{err}");

        let target = dir.path().join("target.bin");
        fs::write(&target, b"hello").unwrap();
        let link = dir.path().join("link.bin");
        if try_create_file_link(&target, &link) {
            let err = hash_file_bounded(&link).unwrap_err();
            assert!(
                err.to_string().contains("link") || err.to_string().contains("reparse"),
                "{err}"
            );
        }

        #[cfg(unix)]
        {
            let fifo = dir.path().join("pipe");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo");
            assert!(status.success(), "mkfifo failed");
            let err = hash_file_bounded(&fifo).unwrap_err();
            assert!(err.to_string().contains("regular file"), "{err}");
        }
    }

    #[test]
    fn large_files_keep_the_hash_verdict_whatever_their_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.txt");
        let payload = vec![b'x'; STREAM_HASH_THRESHOLD as usize + 1];
        fs::write(&file, &payload).unwrap();
        let now = stamp(&fs::metadata(&file).unwrap()).unwrap();
        let moved = Stamp {
            mtime_ns: now.mtime_ns - 1,
            ..now
        };
        let run = |recorded, sha256: String| {
            let item = WorkItem {
                path: "big.txt".into(),
                fs_path: file.clone(),
                ext: "txt".into(),
                stamp: Some(now),
                old: Some(Known {
                    id: 7,
                    sha256,
                    extractor: UTF8_EXTRACTOR.into(),
                    recorded,
                }),
                stat_len: payload.len() as u64,
            };
            process_work_item(&item).unwrap().kind
        };
        for recorded in [None, Some((now, 0)), Some((moved, 0))] {
            assert!(matches!(
                run(recorded, hash(&payload)),
                WorkKind::HashMatched { source_id: 7 }
            ));
            assert!(matches!(
                run(recorded, "old".into()),
                WorkKind::Extracted { sha, .. } if sha == hash(&payload)
            ));
        }
    }

    #[test]
    fn byte_limit_bails_before_any_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("corpus");
        fs::create_dir_all(&root).unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("lib.db"), true).unwrap();
        // Over the 16 MiB read cap: a read would fail this file alone and the scan would succeed.
        fs::File::create(root.join("huge.txt"))
            .unwrap()
            .set_len(17 * 1024 * 1024)
            .unwrap();
        let err = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            1_000,
            1,
            Scan::Full,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("byte limit"), "{err}");
    }

    #[test]
    fn aborted_scan_keeps_committed_files_and_does_not_mark_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("corpus");
        fs::create_dir_all(&root).unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("lib.db"), true).unwrap();
        let run = |c: &mut Connection, mib| {
            index_with(
                c,
                &root,
                std::slice::from_ref(&root),
                1_000,
                mib,
                Scan::Full,
                &mut |_, _| {},
            )
        };
        fs::write(root.join("old.txt"), "# Old\ntext\n").unwrap();
        run(&mut c, 128).unwrap();
        fs::remove_file(root.join("old.txt")).unwrap();

        // The walk counts every file by stat size, so 8 x 200 kB trips the 1 MiB limit before any read.
        for i in 0..8 {
            fs::write(root.join(format!("big_{i}.txt")), "word ".repeat(40_000)).unwrap();
        }
        let err = run(&mut c, 1).unwrap_err();
        assert!(err.to_string().contains("byte limit"), "{err}");

        let count = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(
            count("SELECT count(*) FROM sources WHERE path LIKE '%big_%'"),
            0,
            "the early bail reads and applies nothing"
        );
        assert_eq!(
            count("SELECT count(*) FROM sources WHERE path LIKE '%old.txt' AND status='indexed'"),
            1,
            "a partial scan must not mark unseen files deleted"
        );
    }

    #[test]
    fn file_links_are_skipped_and_vanished_files_are_marked_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("corpus");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("real.md"),
            "# Real
text
",
        )
        .unwrap();
        fs::write(
            root.join("gone.md"),
            "# Gone
text
",
        )
        .unwrap();
        let target = dir.path().join("target.md");
        fs::write(
            &target,
            "# Target
never via link
",
        )
        .unwrap();
        let link = root.join("link.md");
        let linked = try_create_file_link(&target, &link);
        // Creating a file symlink needs a privilege on Windows; the check is best effort there.
        let mut c = footnote_search::store::open(&dir.path().join("lib.db"), true).unwrap();
        let run = |c: &mut Connection| {
            index_with(
                c,
                &root,
                std::slice::from_ref(&root),
                1_000,
                128,
                Scan::Full,
                &mut |_, _| {},
            )
            .unwrap()
        };
        let first = run(&mut c);
        assert_eq!(first["indexed"], 2);
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM sources WHERE path LIKE '%link.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "linked file must not be indexed (linked={linked})");

        fs::remove_file(root.join("gone.md")).unwrap();
        let second = run(&mut c);
        assert_eq!(second["deleted"], 1);
        let status: String = c
            .query_row(
                "SELECT status FROM sources WHERE path LIKE '%gone.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "deleted");
    }

    #[test]
    fn filter_entry_excludes_names_and_matches_extensions_case_insensitively() {
        use std::ffi::OsStr;
        assert!(excluded_name(OsStr::new(".git")));
        assert!(excluded_name(OsStr::new("NODE_MODULES")));
        assert!(excluded_name(OsStr::new("Target")));
        assert!(excluded_name(OsStr::new("my_Secrets_dir")));
        assert!(excluded_name(OsStr::new("credentials.json")));
        assert!(!excluded_name(OsStr::new("docs")));
        assert!(extract::is_supported_ext("Xlsx"));
        assert!(extract::is_supported_ext("MD"));
        assert!(!extract::is_supported_ext("exe"));
    }

    fn text_outcome(ext: &str, bytes: Vec<u8>) -> crate::extract::Extraction {
        let item = WorkItem {
            path: format!("note.{ext}"),
            fs_path: PathBuf::new(),
            ext: ext.into(),
            stamp: None,
            old: None,
            stat_len: 0,
        };
        let run = |_: &[u8], _: &str| -> Result<crate::extract::Extraction> { unreachable!() };
        match process_changed(&item, bytes.len() as u64, "sha".into(), bytes, run)
            .unwrap()
            .kind
        {
            WorkKind::Extracted { extraction, .. } => extraction,
            _ => unreachable!(),
        }
    }

    #[test]
    fn utf16_and_windows_1252_text_files_are_indexed() {
        let utf16 = |le: bool| -> Vec<u8> {
            let mut out = if le {
                vec![0xff, 0xfe]
            } else {
                vec![0xfe, 0xff]
            };
            for u in "Café crème".encode_utf16() {
                out.extend(if le { u.to_le_bytes() } else { u.to_be_bytes() });
            }
            out
        };
        for bytes in [utf16(true), utf16(false)] {
            let e = text_outcome("txt", bytes);
            assert_eq!(e.status, "indexed");
            assert_eq!(e.pages[0].text, "Café crème");
        }
        let e = text_outcome("md", b"caf\xe9 cr\xe8me \x93quoted\x94".to_vec());
        assert_eq!(e.status, "indexed");
        assert!(
            e.pages[0].text.contains("café crème “quoted”"),
            "{:?}",
            e.pages[0].text
        );
        let e = text_outcome("txt", b"\xef\xbb\xbfplain bom".to_vec());
        assert_eq!(e.pages[0].text, "plain bom");
    }

    #[test]
    fn decoded_text_files_still_obey_the_size_limit() {
        // 0xE9 is 1 byte in windows-1252 but 2 once decoded to UTF-8.
        let e = text_outcome("txt", vec![0xe9; extract::MAX_UTF8_BYTES / 2 + 1]);
        assert_eq!(e.status, "failed");
        assert!(e.pages.is_empty());
    }

    #[test]
    fn over_limit_text_fails_with_the_stored_utf8_extractor() {
        // Valid UTF-8 over the character cap, and windows-1252 bytes that decode past the byte cap.
        let over_chars = "a".repeat(extract::MAX_CHARS + 1).into_bytes();
        let over_bytes = vec![0xe9; extract::MAX_UTF8_BYTES / 2 + 1];
        for (ext, bytes) in [("txt", over_chars), ("md", over_bytes)] {
            for e in [
                text_outcome(ext, bytes.clone()),
                extract::extract_text(&bytes, ext),
            ] {
                assert_eq!(e.status, "failed");
                assert_eq!(e.extractor, "utf8-v4");
                assert!(e.pages.is_empty());
            }
        }
    }

    fn extractor_outcome(
        c: &mut Connection,
        old: Option<Known>,
        run: impl FnOnce(&[u8], &str) -> Result<crate::extract::Extraction>,
    ) -> Value {
        let item = WorkItem {
            path: "scan.png".into(),
            fs_path: PathBuf::new(),
            ext: "png".into(),
            stamp: None,
            old,
            stat_len: 0,
        };
        let r = process_changed(&item, 1, "new-sha".into(), vec![1], run).unwrap();
        let mut applier = Applier::new(c, "root".into(), 0);
        applier.push(r).unwrap();
        applier
            .finish(Outcome {
                seen: ["scan.png".to_string()].into(),
                unchanged: 0,
                hashed: 1,
                excluded_entries: 0,
                problems: Problems {
                    failed: vec![],
                    skipped: vec![],
                },
            })
            .unwrap()
    }

    #[test]
    fn transient_extractor_error_keeps_chunks_but_corrupt_content_drops_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("lib.db"), true).unwrap();
        let ok = |_: &[u8], _: &str| {
            Ok(crate::extract::Extraction {
                status: "indexed".into(),
                extractor: "t".into(),
                pages: vec![crate::extract::Page {
                    page: 1,
                    text: "zebra crossing notes".into(),
                }],
            })
        };
        let first = extractor_outcome(&mut c, None, ok);
        assert_eq!(first["indexed"], 1);
        let (id, status): (i64, String) = c
            .query_row("SELECT id,status FROM sources", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(status, "indexed");
        let known = || Known {
            id,
            sha256: "old-sha".into(),
            extractor: "t".into(),
            recorded: None,
        };
        let count =
            |c: &Connection, sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
        let fts = "SELECT count(*) FROM search_fts WHERE search_fts MATCH 'zebra'";
        assert_eq!(count(&c, fts), 1);

        // The helper is unavailable: the old entry stays searchable and the file is reported.
        let down = |_: &[u8], _: &str| {
            Err(anyhow::anyhow!("no python").context(extract::TransientExtraction))
        };
        let kept = extractor_outcome(&mut c, Some(known()), down);
        assert_eq!(kept["failed"], 1);
        assert_eq!(kept["failures"][0]["path"], "scan.png");
        assert_eq!(count(&c, "SELECT count(*) FROM chunks"), 1);
        assert_eq!(count(&c, fts), 1);
        let (status, sha): (String, String) = c
            .query_row("SELECT status,sha256 FROM sources", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((status.as_str(), sha.as_str()), ("indexed", "new-sha"));

        // The new content cannot be read at all: the file fails and loses its stale chunks.
        let corrupt = |_: &[u8], _: &str| Err(anyhow::anyhow!("not a valid file"));
        let dropped = extractor_outcome(&mut c, Some(known()), corrupt);
        assert_eq!(dropped["failed"], 1);
        assert_eq!(count(&c, "SELECT count(*) FROM chunks"), 0);
        assert_eq!(count(&c, fts), 0);
        let status: String = c
            .query_row("SELECT status FROM sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "unsupported_or_failed");
    }

    #[test]
    fn unchanged_scan_skips_content_statements_and_preserves_counts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("corpus");
        fs::create_dir_all(&root).unwrap();
        let old = SystemTime::now() - Duration::from_secs(86_400);
        for i in 0..8 {
            let p = root.join(format!("doc_{i:02}.md"));
            fs::write(&p, format!("# Doc {i}\nBody text {i}\n")).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let empty = root.join("empty.txt");
        fs::write(&empty, "  \n").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&empty)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let db = dir.path().join("lib.db");
        let mut c = footnote_search::store::open(&db, true).unwrap();
        let first = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            100,
            10,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(first["indexed"], 8);
        assert_eq!(first["deleted"], 0);

        let second = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            100,
            10,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(second["indexed"], 0);
        assert_eq!(second["unchanged"], 9);
        assert_eq!(second["hashed"], 0);
        assert_eq!(second["deleted"], 0);
    }

    #[test]
    fn deletion_heavy_scan_marks_only_missing_paths_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("corpus");
        fs::create_dir_all(&root).unwrap();
        for i in 0..20 {
            fs::write(
                root.join(format!("doc_{i:02}.md")),
                format!("# Doc {i}\nBody {i}\n"),
            )
            .unwrap();
        }
        let db = dir.path().join("lib.db");
        let mut c = footnote_search::store::open(&db, true).unwrap();
        let first = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            100,
            10,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(first["indexed"], 20);

        for i in 0..15 {
            fs::remove_file(root.join(format!("doc_{i:02}.md"))).unwrap();
        }
        let second = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            100,
            10,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(second["deleted"], 15);
        assert_eq!(second["indexed"], 0);

        let active: i64 = c
            .query_row(
                "SELECT count(*) FROM sources WHERE status!='deleted'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(active, 5);
    }

    #[test]
    fn ignored_and_skipped_paths_are_preserved_on_scan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("corpus");
        fs::create_dir_all(&root).unwrap();
        let kept = root.join("kept.md");
        fs::write(&kept, "# Kept\ncontent\n").unwrap();
        let db = dir.path().join("lib.db");
        let mut c = footnote_search::store::open(&db, true).unwrap();
        index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            100,
            10,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();

        let (root_s, kept_s): (String, String) = c
            .query_row("SELECT root, path FROM sources LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let applier = Applier::new(&mut c, root_s, 0);
        let outcome = applier
            .finish(Outcome {
                seen: std::collections::HashSet::new(),
                unchanged: 0,
                hashed: 0,
                excluded_entries: 0,
                problems: Problems {
                    failed: vec![],
                    skipped: vec![(PathBuf::from(&kept_s), "permission denied".into())],
                },
            })
            .unwrap();
        assert_eq!(outcome["deleted"], 0);
        let status: String = c
            .query_row("SELECT status FROM sources WHERE path=?1", [&kept_s], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status, "indexed");
    }

    #[test]
    fn partial_scan_does_not_mark_unseen_paths_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("corpus");
        fs::create_dir_all(&root).unwrap();
        for i in 0..5 {
            fs::write(root.join(format!("doc_{i:02}.md")), format!("# Doc {i}\n")).unwrap();
        }
        let db = dir.path().join("lib.db");
        let mut c = footnote_search::store::open(&db, true).unwrap();
        index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            100,
            10,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();

        let err = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            2,
            10,
            Scan::default(),
            &mut |_, _| {},
        );
        assert!(err.is_err());
        let active: i64 = c
            .query_row(
                "SELECT count(*) FROM sources WHERE status!='deleted'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(active, 5);
    }

    #[test]
    #[ignore]
    fn bench_unchanged_and_deletion_heavy_scans() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("corpus");
        fs::create_dir_all(&root).unwrap();
        let n = 500usize;
        let old = SystemTime::now() - Duration::from_secs(86_400);
        for i in 0..n {
            let p = root.join(format!("doc_{i:04}.md"));
            fs::write(&p, format!("# Doc {i}\nSome body content {i}.\n")).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let db = dir.path().join("lib.db");
        let mut c = footnote_search::store::open(&db, true).unwrap();
        let first = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            10_000,
            100,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(first["indexed"], n);

        let t0 = std::time::Instant::now();
        let unchanged = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            10_000,
            100,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();
        let unchanged_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(unchanged["unchanged"], n);

        for i in 0..(n * 3 / 4) {
            fs::remove_file(root.join(format!("doc_{i:04}.md"))).unwrap();
        }
        let t1 = std::time::Instant::now();
        let deleted = index_with(
            &mut c,
            &root,
            std::slice::from_ref(&root),
            10_000,
            100,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();
        let deleted_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(deleted["deleted"], n * 3 / 4);

        println!(
            "bench_unchanged_and_deletion_heavy_scans (n={n}): unchanged={unchanged_ms:.2}ms deleted={deleted_ms:.2}ms (deleted_count={})",
            n * 3 / 4
        );
    }

    fn assert_no_secret_bytes_under(root: &Path, skip_dir: Option<&Path>, needles: &[&str]) {
        for entry in WalkDir::new(root) {
            let entry = entry.unwrap();
            if let Some(skip) = skip_dir
                && entry.path().starts_with(skip)
            {
                continue;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let bytes = fs::read(entry.path()).unwrap();
            for needle in needles {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                    "secret needle leaked in {}",
                    entry.path().display()
                );
            }
        }
    }

    #[test]
    fn library_index_redacts_secrets_across_chunks_sqlite_and_tantivy() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = dir.path().join("corpus");
        fs::create_dir_all(&corpus).unwrap();

        let ghp1 = format!("ghp_{}", "aB12".repeat(9));
        let ghp2 = format!("ghp_{}", "Zx90".repeat(9));
        let glpat1 = format!("glpat-{}", "a1b2c3".repeat(4));
        let glpat2 = format!("glpat-{}", "Z9Y8X7".repeat(4));
        let akia1 = "AKIA0123456789ABCDEF";
        let akia2 = "AKIAFEDCBA9876543210";
        let rsa_body = format!("MIIE{}", "aB12".repeat(12));
        let ssh_body = format!("b3Bl{}", "Zy98".repeat(12));
        let url_pw1 = "s3cr3tPassWord1234";
        let url_pw2 = "b0tPass@Word567890";
        let bearer = "BearerTok_1234567890";
        let mysql_pw = "Sup3rS3cretMysqlVal";
        let heading_pat = format!("ghp_{}", "Hd77".repeat(9));

        // Pad so the redacted prefix ends just below 2,000 chars and the RSA PEM block crosses the chunk boundary.
        let padding = "alpha beta gamma delta epsilon zeta eta theta.\n".repeat(31);
        let rsa_pem_lines = format!("{rsa_body}\n").repeat(6);
        let doc = format!(
            "# Runbook {heading_pat}\n\
             SearchableMarkerTop token sightings: {ghp1}, {ghp2}, {glpat1}, {glpat2}, {akia1}, {akia2}.\n\
             Git URLs: https://svc_ab12:{url_pw1}@internal.example.invalid/repo.git and https://bot_xy98:{url_pw2}@git.example.invalid/app.git.\n\
             Header: Authorization: Bearer {bearer}\n\
             Env: MYSQL_PASSWORD='{mysql_pw}'\n\
             {padding}\
             -----BEGIN RSA PRIVATE KEY-----\n\
             {rsa_pem_lines}\
             -----END RSA PRIVATE KEY-----\n\
             -----BEGIN OPENSSH PRIVATE KEY-----\n\
             {ssh_body}\n\
             -----END OPENSSH PRIVATE KEY-----\n\
             SearchableMarkerTail remains indexed.\n"
        );
        let pem_pos = doc.find("-----BEGIN RSA PRIVATE KEY-----").unwrap();
        let pem_end = doc.find("-----END RSA PRIVATE KEY-----").unwrap()
            + "-----END RSA PRIVATE KEY-----".len();
        assert!(
            pem_pos < 2000 && pem_end > 2000,
            "expected RSA PEM to span 2,000-char chunk boundary: {pem_pos}..{pem_end}"
        );
        fs::write(corpus.join("runbook.md"), &doc).unwrap();

        let db_dir = dir.path().join("store");
        fs::create_dir_all(&db_dir).unwrap();
        let db = db_dir.join("lib.db");
        let mut c = footnote_search::store::open(&db, true).unwrap();
        let report = index_with(
            &mut c,
            &corpus,
            std::slice::from_ref(&corpus),
            100,
            64,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(report["indexed"], 1, "{report}");
        assert_eq!(report["secrets_redacted"], 13, "{report}");
        let sync = footnote_search::lexical::maybe_sync(&c).unwrap();
        assert!(sync.is_some(), "expected Tantivy lexical index sync");

        let needles = [
            ghp1.as_str(),
            ghp2.as_str(),
            glpat1.as_str(),
            glpat2.as_str(),
            akia1,
            akia2,
            rsa_body.as_str(),
            ssh_body.as_str(),
            "BEGIN RSA PRIVATE KEY",
            "BEGIN OPENSSH PRIVATE KEY",
            url_pw1,
            url_pw2,
            bearer,
            mysql_pw,
            heading_pat.as_str(),
        ];

        // Verify SQLite chunks, headings, and FTS5 table contain zero raw secrets.
        let mut stmt = c.prepare("SELECT heading, text FROM chunks").unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        drop(stmt);
        let combined = rows
            .iter()
            .map(|(h, t)| format!("{h}\n{t}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(combined.contains("SearchableMarkerTop"), "{combined}");
        assert!(combined.contains("SearchableMarkerTail"), "{combined}");
        assert!(
            combined.contains(footnote_core::redact::REDACTED_PLACEHOLDER),
            "{combined}"
        );
        for needle in needles {
            assert!(!combined.contains(needle), "chunk leaked {needle}");
        }
        // Confirm surrounding non-secret markers stay searchable via Tantivy lexical search.
        let hits = footnote_search::lexical::top_hits(&c, "SearchableMarkerTail", 5)
            .unwrap()
            .expect("expected Tantivy hits");
        assert!(
            !hits.is_empty(),
            "expected lexical hit for non-secret marker"
        );

        // Flush WAL and verify raw DB, WAL/SHM, and Tantivy files contain zero secret bytes.
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        drop(c);
        assert_no_secret_bytes_under(&db_dir, None, &needles);

        // Re-index reports unchanged (raw file SHA-256 stays stable).
        let mut c = footnote_search::store::open(&db, true).unwrap();
        let second = index_with(
            &mut c,
            &corpus,
            std::slice::from_ref(&corpus),
            100,
            64,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(second["unchanged"], 1, "{second}");
        assert_eq!(second["indexed"], 0, "{second}");

        // Legacy `utf8-v3` sources re-index once to `utf8-v4`.
        c.execute("UPDATE sources SET extractor='utf8-v3'", [])
            .unwrap();
        let third = index_with(
            &mut c,
            &corpus,
            std::slice::from_ref(&corpus),
            100,
            64,
            Scan::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(third["indexed"], 1, "{third}");
        let ex: String = c
            .query_row("SELECT extractor FROM sources LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ex, UTF8_EXTRACTOR);
    }
}
