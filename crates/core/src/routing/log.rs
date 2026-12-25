//! The locked, rotated `routing.jsonl` log: appends, backwards decision lookup and linked reads.
use super::records::{DecisionRecord, OutcomeRecord};
use crate::state::FileUnlockGuard;
use anyhow::{Context, Result, bail, ensure};
use memchr::{memchr, memmem, memrchr};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::HashMap,
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
pub(super) struct DecisionLookup<'a> {
    #[serde(borrow)]
    pub(super) kind: Cow<'a, str>,
    #[serde(borrow)]
    pub(super) decision_id: Cow<'a, str>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RoutingRecord {
    Decision(DecisionRecord),
    Outcome(OutcomeRecord),
}

/// Longest record line a reader accepts. A longer line is skipped and never buffered.
pub(super) const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
/// Bytes read per step of the backwards lookup.
pub(super) const SCAN_CHUNK_BYTES: usize = 64 * 1024;

/// Size at which `routing.jsonl` is moved to `routing.jsonl.1` before the next append.
pub const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
const ROTATE_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

/// The single rotated generation kept beside the log: `routing.jsonl.1`.
pub(super) fn backup_path(path: &Path) -> PathBuf {
    crate::with_suffix(path, ".1")
}

/// The lock file for the log and its backup: `routing.jsonl.lock`. It is never renamed or removed.
pub(super) fn lock_path(path: &Path) -> PathBuf {
    crate::with_suffix(path, ".lock")
}

/// The held log lock.
pub(super) type LogLock = FileUnlockGuard;

#[derive(Clone, Copy)]
pub(super) enum LockMode {
    Shared,
    Exclusive,
}

pub(super) fn lock_log(path: &Path, mode: LockMode) -> Result<LogLock> {
    let file = crate::state::open_lock_file(&lock_path(path))?;
    match mode {
        LockMode::Shared => file.lock_shared()?,
        LockMode::Exclusive => file.lock()?,
    }
    Ok(FileUnlockGuard(file))
}

/// Refuse links on both generations, then report whether either exists. Runs before the lock file is created,
/// so a lookup on a missing log leaves nothing behind.
pub(super) fn any_generation_exists(path: &Path) -> Result<bool> {
    let backup = backup_path(path);
    crate::no_links(path)?;
    crate::no_links(&backup)?;
    Ok(path.exists() || backup.exists())
}

/// Open one generation for reading, `None` when it does not exist. Call only while holding the log lock.
pub(super) fn open_generation(path: &Path) -> Result<Option<File>> {
    crate::no_links(path)?;
    match crate::state::open_regular_read(path) {
        Ok(file) => Ok(Some(file)),
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Move a full log to its backup, replacing the previous backup. Returns whether it rotated. `_held` is the
/// exclusive lock. The caller must have no handle open on `path` or its backup.
pub(super) fn rotate_if_full(path: &Path, max_bytes: u64, _held: &LogLock) -> Result<bool> {
    // The walk in `append_decision_capped` ran before the lock; re-check now that no one else can rotate or swap.
    crate::no_links(path)?;
    let len = match std::fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if len == 0 || len < max_bytes {
        return Ok(false);
    }
    let backup = backup_path(path);
    crate::no_links(&backup)?;
    match crate::state::rename_retrying(path, &backup, ROTATE_RETRY) {
        Ok(()) => Ok(true),
        // Windows only: a program outside Footnote holds one of the two files without delete sharing.
        Err(e) if crate::state::is_windows_sharing_or_lock_error(&e) => Ok(false),
        Err(e) => {
            Err(e).with_context(|| format!("rotate {} to {}", path.display(), backup.display()))
        }
    }
}

/// Rotate if the log is full, then append one record. The data file is opened after the rename and closed
/// on return, before the caller releases `lock`.
fn append_rotating<T: Serialize>(
    path: &Path,
    record: &T,
    max_bytes: u64,
    lock: &LogLock,
) -> Result<()> {
    rotate_if_full(path, max_bytes, lock)?;
    crate::state::append_record(path, record)
}

/// Append a decision to the routing log, rotating it first when it has reached [`MAX_LOG_BYTES`].
pub fn append_decision(path: &Path, record: &DecisionRecord) -> Result<()> {
    append_decision_capped(path, record, MAX_LOG_BYTES)
}

pub(super) fn append_decision_capped(
    path: &Path,
    record: &DecisionRecord,
    max_bytes: u64,
) -> Result<()> {
    crate::no_links(path)?;
    crate::state::ensure_parent(path)?;
    let lock = lock_log(path, LockMode::Exclusive)?;
    append_rotating(path, record, max_bytes, &lock)
}

/// Return `true` if the routing log at `path`, or its backup `path.1`, holds a `"decision"` record with `decision_id`.
pub fn decision_exists(path: &Path, decision_id: &str) -> Result<bool> {
    if !any_generation_exists(path)? {
        return Ok(false);
    }
    let _lock = lock_log(path, LockMode::Shared)?;
    decision_exists_locked(path, decision_id)
}

/// Newest generation first. The caller holds the log lock. Both files are closed before this returns.
fn decision_exists_locked(path: &Path, decision_id: &str) -> Result<bool> {
    let lookup = Lookup::new(decision_id);
    for generation in [path.to_path_buf(), backup_path(path)] {
        if let Some(mut file) = open_generation(&generation)?
            && scan_for_decision(&mut file, &lookup, SCAN_CHUNK_BYTES, MAX_LINE_BYTES)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// One id to look up. `finder` is set when the id is plain (non-empty ASCII graphic, no `"` or `\`): a record
/// carrying such an id has it verbatim in the line, because serde_json escapes none of those characters.
pub(super) struct Lookup<'a> {
    id: &'a str,
    pub(super) finder: Option<memmem::Finder<'a>>,
}

impl<'a> Lookup<'a> {
    pub(super) fn new(id: &'a str) -> Self {
        let plain = !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\');
        Self {
            id,
            finder: plain.then(|| memmem::Finder::new(id.as_bytes())),
        }
    }

    /// False only when `bytes` cannot hold a matching record. Always true for an id that is not plain.
    fn may_match(&self, bytes: &[u8]) -> bool {
        self.finder.as_ref().is_none_or(|f| f.find(bytes).is_some())
    }

    pub(super) fn matches(&self, line: &[u8]) -> bool {
        if !self.may_match(line) {
            return false;
        }
        let Ok(line) = std::str::from_utf8(line) else {
            return false;
        };
        serde_json::from_str::<DecisionLookup<'_>>(line)
            .ok()
            .is_some_and(|v| v.kind == "decision" && v.decision_id == self.id)
    }
}

fn read_at<R: Read + Seek>(src: &mut R, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    src.seek(SeekFrom::Start(offset))?;
    src.read_exact(buf)
}

/// Offset of the first byte of the line that ends at or after `before`, found by scanning back for the
/// previous `\n`. Keeps no line bytes, so an oversized line costs no memory.
fn line_start_before<R: Read + Seek>(
    src: &mut R,
    mut before: u64,
    window: &mut [u8],
) -> std::io::Result<u64> {
    while before > 0 {
        let start = before.saturating_sub(window.len() as u64);
        let len = (before - start) as usize;
        read_at(src, start, &mut window[..len])?;
        if let Some(nl) = memrchr(b'\n', &window[..len]) {
            return Ok(start + nl as u64 + 1);
        }
        before = start;
    }
    Ok(0)
}

/// Whether `src` holds a `"decision"` record with this id on a line of at most `max_line` bytes.
/// Scans newest line first in windows of `chunk` bytes.
pub(super) fn scan_for_decision<R: Read + Seek>(
    src: &mut R,
    lookup: &Lookup<'_>,
    chunk: usize,
    max_line: usize,
) -> Result<bool> {
    let fits = |line: &[u8]| line.len() <= max_line && lookup.matches(line);
    let mut window = vec![0_u8; chunk.max(1)];
    let mut long_line = Vec::new();
    // Everything from `end` on is examined. `end` is the end of the file or the offset of a `\n`,
    // so a line always ends exactly at `end` and no partial line is carried between windows.
    let mut end = src.seek(SeekFrom::End(0))?;
    loop {
        let start = end.saturating_sub(window.len() as u64);
        let len = (end - start) as usize;
        read_at(src, start, &mut window[..len])?;
        let buf = &window[..len];
        let mut cur = len;
        if lookup.may_match(buf) {
            while let Some(nl) = memrchr(b'\n', &buf[..cur]) {
                if fits(&buf[nl + 1..cur]) {
                    return Ok(true);
                }
                cur = nl;
            }
        } else if let Some(nl) = memchr(b'\n', buf) {
            // No id bytes in the window: skip every complete line in it with one search.
            cur = nl;
        }
        // `buf[..cur]` has no newline: it is the head of the line that ends at `start + cur`.
        if start == 0 {
            return Ok(fits(&buf[..cur]));
        }
        if cur < len {
            end = start + cur as u64; // re-read that line whole, as the tail of the next window
            continue;
        }
        // The whole window lies inside one line longer than the window.
        let line_start = line_start_before(src, start, &mut window)?;
        let line_len = end - line_start;
        if line_len <= max_line as u64 {
            long_line.resize(line_len as usize, 0);
            read_at(src, line_start, &mut long_line)?;
            if lookup.matches(&long_line) {
                return Ok(true);
            }
        }
        if line_start == 0 {
            return Ok(false);
        }
        end = line_start - 1;
    }
}

/// Append an [`OutcomeRecord`], failing closed if `decision_id` is in neither the log nor its backup.
pub fn append_outcome(path: &Path, record: &OutcomeRecord) -> Result<()> {
    append_outcome_capped(path, record, MAX_LOG_BYTES)
}

pub(super) fn append_outcome_capped(
    path: &Path,
    record: &OutcomeRecord,
    max_bytes: u64,
) -> Result<()> {
    ensure!(
        !record.decision_id.trim().is_empty(),
        "decision_id must not be empty"
    );
    ensure!(
        record.kind == "outcome",
        "outcome record kind must be 'outcome'"
    );
    ensure!(
        record.cost_source == "billed",
        "outcome record cost_source must be 'billed'"
    );
    record.billed.validate()?;
    if !any_generation_exists(path)? {
        bail!(
            "unknown decision_id `{}`; no matching decision in routing log",
            record.decision_id
        );
    }
    let lock = lock_log(path, LockMode::Exclusive)?;
    if !decision_exists_locked(path, &record.decision_id)? {
        bail!(
            "unknown decision_id `{}`; no matching decision in routing log",
            record.decision_id
        );
    }
    append_rotating(path, record, max_bytes, &lock)
}

/// Read the routing log, backup first, and join each [`DecisionRecord`] with its linked [`OutcomeRecord`]s.
pub fn read_linked_outcomes(path: &Path) -> Result<Vec<(DecisionRecord, Vec<OutcomeRecord>)>> {
    if !any_generation_exists(path)? {
        return Ok(Vec::new());
    }
    let _lock = lock_log(path, LockMode::Shared)?;
    let mut decisions: Vec<DecisionRecord> = Vec::new();
    let mut outcomes: HashMap<String, Vec<OutcomeRecord>> = HashMap::new();
    for generation in [backup_path(path), path.to_path_buf()] {
        if let Some(file) = open_generation(&generation)? {
            read_generation(file, &mut decisions, &mut outcomes)?;
        }
    }
    let mut joined = Vec::with_capacity(decisions.len());
    for d in decisions {
        let matched = outcomes.get(&d.decision_id).cloned().unwrap_or_default();
        joined.push((d, matched));
    }
    Ok(joined)
}

fn read_generation(
    file: File,
    decisions: &mut Vec<DecisionRecord>,
    outcomes: &mut HashMap<String, Vec<OutcomeRecord>>,
) -> Result<()> {
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    while crate::state::read_bounded_line(&mut reader, &mut buf, MAX_LINE_BYTES)?.is_some() {
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<RoutingRecord>(trimmed) else {
            continue;
        };
        match record {
            RoutingRecord::Decision(d) if d.kind == "decision" => decisions.push(d),
            RoutingRecord::Outcome(o) if o.kind == "outcome" => {
                outcomes.entry(o.decision_id.clone()).or_default().push(o);
            }
            _ => {}
        }
    }
    Ok(())
}
