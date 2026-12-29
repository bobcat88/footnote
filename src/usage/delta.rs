use super::activity::SessionMeta;
use super::parsers::Parse;
use super::pricing::Tokens;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// What is kept for one session file between runs.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct FileState {
    /// Bytes read so far (whole lines only), and a hash of the first bytes to notice a rewritten file.
    pub(super) offset: u64,
    pub(super) head: String,
    /// Last observed file modification timestamp (split into seconds and sub-second nanoseconds for JSON).
    #[serde(default)]
    pub(super) mtime_secs: Option<i64>,
    #[serde(default)]
    pub(super) mtime_ns: Option<u32>,
    /// True when the previous read stopped inside an oversized line without a newline, so the
    /// next read discards bytes up to and including the next `\n`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) discarding_line: bool,
    /// Codex: the model of the current turn. Claude Code: the last request ids, as one request is written several times.
    pub(super) model: String,
    pub(super) recent: VecDeque<String>,
    /// "date|agent|model" -> tokens.
    pub(super) rows: BTreeMap<String, Tokens>,
    /// "agent|window" -> the newest limit seen in this file.
    #[serde(default)]
    pub(super) limits: BTreeMap<String, Limit>,
    /// Structural session metadata for activity classification (never prompt or answer text).
    #[serde(default)]
    pub(super) meta: SessionMeta,
}

/// A usage limit as the agent wrote it: when it was seen, the share used (Claude Code writes a limit only once hit: 100) and
/// when the window resets, in Unix seconds.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
pub(super) struct Limit {
    pub(super) seen: i64,
    pub(super) used_percent: f64,
    pub(super) resets_at: i64,
}

impl FileState {
    pub(super) fn limit(&mut self, agent: &str, window: &str, l: Limit) {
        let e = self.limits.entry(format!("{agent}|{window}")).or_insert(l);
        if l.seen >= e.seen {
            *e = l;
        }
    }
}

/// Unix seconds of an RFC 3339 timestamp.
pub(super) fn unix(ts: &str) -> Option<i64> {
    time::OffsetDateTime::parse(ts, &time::format_description::well_known::Rfc3339)
        .ok()
        .map(|t| t.unix_timestamp())
}

/// Bumped when FileState gains what old indexes lack, so every file is read again once.
pub(super) const FORMAT: u32 = 4; // 4: session metadata for by_activity classification

/// Layout version of `state/usage/index.json`. 0/absent is the legacy monolithic `Index`; 2 is the small manifest
/// pointing to per-transcript shards under `state/usage/files/<sha256>.json`.
pub(super) const LAYOUT: u32 = 2;

/// Longest `--days` window the CLI accepts (`cli.rs`: `1..=365`).
pub(super) const MAX_DAYS: u64 = 365;
/// Extra days kept beyond `MAX_DAYS` (or a larger programmatic `days`) so transcripts near the boundary are never
/// evicted while still reachable.
pub(super) const RETENTION_SLACK_DAYS: u64 = 35;
/// Documented retention horizon (400 days): transcripts whose file mtime is older than this are evicted from the
/// manifest and their shard files deleted, keeping index disk size bounded.
pub(super) const RETENTION_DAYS: u64 = MAX_DAYS + RETENTION_SLACK_DAYS;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Index {
    pub(super) prices: String,
    #[serde(default)]
    pub(super) format: u32,
    pub(super) files: BTreeMap<String, FileState>,
}

/// Small manifest stored at `state/usage/index.json` (layout 2). Holds only paths, stamps, newest row date, and
/// rate-limit snapshots; per-transcript `FileState` (rows, `recent` dedup keys, session metadata) lives in
/// `state/usage/files/<sha256>.json`. Never stores prompt, reply, or tool text.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Manifest {
    #[serde(default)]
    pub(super) layout: u32,
    #[serde(default)]
    pub(super) prices: String,
    #[serde(default)]
    pub(super) format: u32,
    #[serde(default)]
    pub(super) entries: BTreeMap<String, Entry>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Entry {
    pub(super) offset: u64,
    #[serde(default)]
    pub(super) mtime_secs: Option<i64>,
    #[serde(default)]
    pub(super) mtime_ns: Option<u32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) newest_date: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) limits: BTreeMap<String, Limit>,
}

impl Entry {
    pub(super) fn of(st: &FileState) -> Self {
        let newest_date = st
            .rows
            .keys()
            .filter_map(|k| k.split('|').next())
            .max()
            .unwrap_or("")
            .to_string();
        Self {
            offset: st.offset,
            mtime_secs: st.mtime_secs,
            mtime_ns: st.mtime_ns,
            newest_date,
            limits: st.limits.clone(),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Shard {
    pub(super) key: String,
    pub(super) prices: String,
    pub(super) format: u32,
    pub(super) state: FileState,
}

#[derive(Serialize)]
pub(super) struct ShardRef<'a> {
    pub(super) key: &'a str,
    pub(super) prices: &'a str,
    pub(super) format: u32,
    pub(super) state: &'a FileState,
}

pub(super) fn shard_filename(key: &str) -> String {
    format!("{}.json", footnote_core::hash(key.as_bytes()))
}

pub(super) fn shard_path(files_dir: &Path, key: &str) -> PathBuf {
    files_dir.join(shard_filename(key))
}

pub(super) fn is_shard_filename(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    stem.len() == 64 && stem.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Largest per-transcript shard read back; a bigger file is ignored and rebuilt from its transcript.
pub(super) const MAX_SHARD_BYTES: u64 = 16 * 1024 * 1024;

fn is_link_error(err: &anyhow::Error) -> bool {
    #[cfg(unix)]
    if err
        .chain()
        .filter_map(|e| e.downcast_ref::<std::io::Error>())
        .any(|io| io.raw_os_error() == Some(libc::ELOOP))
    {
        return true;
    }
    format!("{err:#}").contains("symlinks/reparse points")
}

/// Read a per-transcript shard, refusing symlinks/reparse points (`no_links` and link errors from
/// `open_regular_read` propagate `Err`). Missing, unreadable, non-regular, oversized, corrupt, or
/// mismatched (`key`/`prices`/`format`) shards return `Ok(None)` so the caller re-reads only that
/// transcript.
pub(super) fn read_shard(
    path: &Path,
    expected_key: &str,
    price_version: &str,
) -> Result<Option<(FileState, Vec<u8>)>> {
    footnote_core::no_links(path)?;
    let file = match footnote_core::state::open_regular_read(path) {
        Ok(f) => f,
        Err(e) if is_link_error(&e) => return Err(e),
        Err(_) => return Ok(None),
    };
    let Ok(meta) = file.metadata() else {
        return Ok(None);
    };
    if !meta.is_file() || meta.len() > MAX_SHARD_BYTES {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_SHARD_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_SHARD_BYTES
    {
        return Ok(None);
    }
    let Ok(shard) = serde_json::from_slice::<Shard>(&bytes) else {
        return Ok(None);
    };
    if shard.key != expected_key || shard.prices != price_version || shard.format != FORMAT {
        return Ok(None);
    }
    Ok(Some((shard.state, bytes)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShardWrite {
    Written,
    Unchanged,
    Oversized,
}

/// Serialize and atomically write a per-transcript shard only when it fits within `max_bytes`.
/// Returns `ShardWrite::Oversized` without writing when the serialized shard would be unreadable
/// by `read_shard`.
pub(super) fn write_shard_capped(
    path: &Path,
    key: &str,
    price_version: &str,
    state: &FileState,
    prev_hash: Option<&str>,
    max_bytes: u64,
) -> Result<ShardWrite> {
    let shard_ref = ShardRef {
        key,
        prices: price_version,
        format: FORMAT,
        state,
    };
    let serialized = serde_json::to_vec(&shard_ref)?;
    if serialized.len() as u64 > max_bytes {
        // shortcut: skips caching oversized shards instead of splitting them; report.rs drains remaining bytes in memory
        return Ok(ShardWrite::Oversized);
    }
    if prev_hash == Some(footnote_core::hash(&serialized).as_str()) {
        return Ok(ShardWrite::Unchanged);
    }
    crate::atomic::write_bytes_atomic(path, &serialized)?;
    Ok(ShardWrite::Written)
}

pub(super) fn write_shard(
    path: &Path,
    key: &str,
    price_version: &str,
    state: &FileState,
    prev_hash: Option<&str>,
) -> Result<ShardWrite> {
    write_shard_capped(path, key, price_version, state, prev_hash, MAX_SHARD_BYTES)
}

/// Best-effort sweep of orphan `[0-9a-f]{64}.json` regular files in `files_dir` that are not in `live_names`.
/// Uses `DirEntry::file_type()` so symlinks are never followed, and leaves non-shard names (such as concurrent
/// temp files) untouched.
pub(super) fn sweep_orphan_shards(
    files_dir: &Path,
    live_names: &std::collections::HashSet<String>,
) {
    let Ok(rd) = std::fs::read_dir(files_dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_shard_filename(name_str) && !live_names.contains(name_str) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub(super) const HEAD: u64 = 4096;
pub(super) const RECENT: usize = 256;

pub(super) fn head_hash(f: &mut std::fs::File, upto: u64) -> Result<String> {
    let mut buf = vec![0; HEAD.min(upto) as usize];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut buf)?;
    Ok(footnote_core::hash(&buf))
}

pub(super) fn file_mtime(meta: &std::fs::Metadata) -> Option<(i64, u32)> {
    let t = meta.modified().ok()?;
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs())
            .ok()
            .map(|s| (s, d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            let secs = i64::try_from(d.as_secs()).ok()?;
            if d.subsec_nanos() == 0 {
                Some((-secs, 0))
            } else {
                Some((-secs - 1, 1_000_000_000 - d.subsec_nanos()))
            }
        }
    }
}

#[cfg(test)]
pub(super) use super::transcript::read_zstd_session;
pub(super) use super::transcript::{MAX_LINE_BYTES, MAX_ZSTD_SESSION_BYTES, stream_zstd_lines};
/// Most new bytes one read of an uncompressed file loads; the rest waits for the next run.
pub(super) const MAX_DELTA_BYTES: u64 = 256 << 20;

pub(super) fn record_path_meta(path: &Path, st: &mut FileState) {
    if let Some(parent) = path.parent()
        && parent.components().any(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("subagents"))
        })
    {
        st.meta.add_label("subagent");
    }
}

/// Where the last read of one file stopped: bytes read (whole lines only), a hash of the first bytes to notice a rewritten
/// file, and the file's modification time. The token index and the `--missed` cache (#550) both keep one per file.
pub(super) struct Mark<'a> {
    pub(super) offset: &'a mut u64,
    pub(super) head: &'a mut String,
    pub(super) mtime_secs: &'a mut Option<i64>,
    pub(super) mtime_ns: &'a mut Option<u32>,
}

impl Mark<'_> {
    pub(super) fn set_mtime(self, mtime: Option<(i64, u32)>) {
        *self.mtime_secs = mtime.map(|m| m.0);
        *self.mtime_ns = mtime.map(|m| m.1);
    }
}

/// Per-file state that `read_delta` resumes from.
pub(super) trait DeltaState: Default {
    fn mark(&mut self) -> Mark<'_>;
    /// Called once before the lines of a read, after any reset.
    fn begin(&mut self, _path: &Path) {}
    /// Whether this state persists a mid-line discard marker across calls.
    fn supports_discard(&self) -> bool {
        false
    }
    /// Whether the previous read stopped inside an oversized unterminated line whose remainder
    /// must be discarded up to and including the next `\n`.
    fn discarding_line(&self) -> bool {
        false
    }
    fn set_discarding_line(&mut self, _discarding: bool) {}
    /// Clone this state for staging large incremental reads when supported.
    fn stage(&self) -> Option<Self> {
        None
    }
}

impl DeltaState for FileState {
    fn mark(&mut self) -> Mark<'_> {
        Mark {
            offset: &mut self.offset,
            head: &mut self.head,
            mtime_secs: &mut self.mtime_secs,
            mtime_ns: &mut self.mtime_ns,
        }
    }
    fn begin(&mut self, path: &Path) {
        record_path_meta(path, self);
    }
    fn supports_discard(&self) -> bool {
        true
    }
    fn discarding_line(&self) -> bool {
        self.discarding_line
    }
    fn set_discarding_line(&mut self, discarding: bool) {
        self.discarding_line = discarding;
    }
    fn stage(&self) -> Option<Self> {
        Some(self.clone())
    }
}

/// Window bounds and discard state for scanning one plain delta read.
struct DeltaWindow {
    want: u64,
    has_more: bool,
    max_delta: u64,
    max_line: usize,
    discarding: bool,
    supports_discard: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct DeltaRead {
    consumed: u64,
    discarding: bool,
}

/// Buffer cap below which incremental reads replay lines into `st` instead of cloning `S`.
const STAGE_BUFFER_BYTES: u64 = 4 << 20;

fn scan_plain_window(
    mut reader: impl BufRead,
    win: DeltaWindow,
    mut on_line: impl FnMut(&[u8]),
) -> std::io::Result<DeltaRead> {
    let mut discarding = win.discarding;
    let mut skipped = 0u64;
    if discarding {
        let mut found_nl = false;
        loop {
            let avail = reader.fill_buf()?;
            if avail.is_empty() {
                break;
            }
            if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                let step = pos + 1;
                reader.consume(step);
                skipped += step as u64;
                found_nl = true;
                break;
            }
            let n = avail.len();
            reader.consume(n);
            skipped += n as u64;
        }
        if !found_nl {
            return Ok(DeltaRead {
                consumed: skipped,
                discarding: true,
            });
        }
        discarding = false;
    }

    let mut line = Vec::with_capacity(4096.min(win.max_line));
    let mut total_read = skipped;
    let mut last_nl = skipped;
    let mut saw_partial_oversized = false;
    loop {
        match super::transcript::read_capped_line_part(&mut reader, &mut line, win.max_line)? {
            super::transcript::CappedLine::Eof => break,
            super::transcript::CappedLine::Line {
                consumed,
                oversized,
            } => {
                total_read += consumed;
                last_nl = total_read;
                if !oversized {
                    on_line(&line);
                }
            }
            super::transcript::CappedLine::Partial {
                consumed,
                oversized,
            } => {
                total_read += consumed;
                saw_partial_oversized = oversized;
                break;
            }
        }
    }
    if last_nl == 0
        && (saw_partial_oversized
            || (win.want == win.max_delta && total_read == win.want && win.has_more))
    {
        if win.supports_discard {
            return Ok(DeltaRead {
                consumed: total_read,
                discarding: true,
            });
        }
        // shortcut: caller state cannot persist `discarding_line`; stall at the line start
        // instead of scanning past `max_delta` or treating an unterminated suffix as a record.
        return Ok(DeltaRead {
            consumed: 0,
            discarding: false,
        });
    }
    Ok(DeltaRead {
        consumed: last_nl,
        discarding,
    })
}

fn try_replay_plain_window<S: DeltaState>(
    reader: impl BufRead,
    win: DeltaWindow,
    path: &Path,
    st: &mut S,
    mut each: impl FnMut(&[u8], &mut S),
) -> std::io::Result<Option<DeltaRead>> {
    let limit = STAGE_BUFFER_BYTES as usize;
    let mut buf = Vec::new();
    let mut ends = Vec::new();
    let mut overflow = false;
    let res = scan_plain_window(reader, win, |line| {
        if overflow {
            return;
        }
        let next_buf = buf.len().saturating_add(line.len());
        let next_ends = ends
            .len()
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<usize>());
        if next_buf.saturating_add(next_ends) > limit {
            overflow = true;
            buf.clear();
            ends.clear();
            return;
        }
        buf.extend_from_slice(line);
        ends.push(buf.len());
    })?;
    if overflow {
        return Ok(None);
    }
    if !ends.is_empty() {
        st.begin(path);
        let mut start = 0;
        for end in ends {
            each(&buf[start..end], st);
            start = end;
        }
    }
    Ok(Some(res))
}

#[cfg(test)]
fn replay_plain_window<S: DeltaState>(
    reader: impl BufRead,
    win: DeltaWindow,
    path: &Path,
    st: &mut S,
    each: impl FnMut(&[u8], &mut S),
) -> std::io::Result<DeltaRead> {
    try_replay_plain_window(reader, win, path, st, each)?
        .ok_or_else(|| std::io::Error::other("delta replay buffer exceeded STAGE_BUFFER_BYTES"))
}

fn stream_plain_delta<S: DeltaState>(
    f: &mut std::fs::File,
    path: &Path,
    span: std::ops::Range<u64>,
    max_delta: u64,
    max_line: usize,
    st: &mut S,
    mut each: impl FnMut(&[u8], &mut S),
) -> Result<DeltaRead> {
    let (offset, len) = (span.start, span.end);
    f.seek(SeekFrom::Start(offset))?;
    let want = (len - offset).min(max_delta);
    let win = DeltaWindow {
        want,
        has_more: offset + want < len,
        max_delta,
        max_line,
        discarding: st.discarding_line(),
        supports_discard: st.supports_discard(),
    };
    let reader = std::io::BufReader::new((&mut *f).take(want));
    let mut begun = false;
    scan_plain_window(reader, win, |line| {
        if !begun {
            st.begin(path);
            begun = true;
        }
        each(line, st);
    })
    .map_err(Into::into)
}

fn stream_plain_delta_staged<S: DeltaState>(
    f: &mut std::fs::File,
    path: &Path,
    span: std::ops::Range<u64>,
    max_delta: u64,
    max_line: usize,
    st: &mut S,
    mut each: impl FnMut(&[u8], &mut S),
) -> Result<DeltaRead> {
    let (offset, len) = (span.start, span.end);
    let want = (len - offset).min(max_delta);
    let win = DeltaWindow {
        want,
        has_more: offset + want < len,
        max_delta,
        max_line,
        discarding: st.discarding_line(),
        supports_discard: st.supports_discard(),
    };
    // Avoid cloning a large state on small appends; clone instead when the window is large
    // or when buffered line bytes plus offset entries would exceed STAGE_BUFFER_BYTES.
    if want <= STAGE_BUFFER_BYTES {
        f.seek(SeekFrom::Start(offset))?;
        let reader = std::io::BufReader::new((&mut *f).take(want));
        if let Some(res) = try_replay_plain_window(reader, win, path, st, &mut each)? {
            return Ok(res);
        }
    }
    let Some(mut next) = st.stage() else {
        anyhow::bail!(
            "delta window ({want} bytes) exceeds stage buffer ({STAGE_BUFFER_BYTES} bytes) and state does not support staging"
        );
    };
    let res = stream_plain_delta(f, path, span, max_delta, max_line, &mut next, each)?;
    if res.consumed > 0 {
        *st = next;
    }
    Ok(res)
}

/// Read what is new in one file, handing each whole line to `each`. Returns `(bytes_read, state_changed)`, skipping
/// `open_regular_read` and `head_hash` when `len == offset` and `mtime` matches the cached stamp.
pub(super) fn read_delta<S: DeltaState>(
    path: &Path,
    st: &mut S,
    each: impl FnMut(&[u8], &mut S),
) -> Result<(u64, bool)> {
    read_delta_with_limit(path, st, MAX_DELTA_BYTES, MAX_LINE_BYTES, each)
}

pub(super) fn read_delta_with_limit<S: DeltaState>(
    path: &Path,
    st: &mut S,
    max_delta: u64,
    max_line: usize,
    mut each: impl FnMut(&[u8], &mut S),
) -> Result<(u64, bool)> {
    footnote_core::no_links(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() {
        anyhow::bail!("expected regular file: {}", path.display());
    }
    let len = meta.len();
    let mtime = file_mtime(&meta);
    let m = st.mark();
    let (offset, stored_mtime) = (*m.offset, m.mtime_secs.zip(*m.mtime_ns));
    let head = m.head.clone();
    if len == offset && mtime.is_some() && mtime == stored_mtime {
        return Ok((0, false));
    }
    let mut f = footnote_core::state::open_regular_read(path)?;
    let open_meta = f.metadata()?;
    let len = open_meta.len();
    let mtime = file_mtime(&open_meta);
    if path.extension().is_some_and(|x| x == "zstd") {
        // Compressed sessions cannot be read from where the last run stopped: a changed file is counted again in full.
        if len == offset && offset > 0 && head_hash(&mut f, offset)? == head {
            if stored_mtime != mtime {
                st.mark().set_mtime(mtime);
                return Ok((0, true));
            }
            return Ok((0, false));
        }
        f.seek(SeekFrom::Start(0))?;
        let mut next = S::default();
        next.begin(path);
        stream_zstd_lines((&mut f).take(len), MAX_ZSTD_SESSION_BYTES, |line| {
            each(line, &mut next);
        })?;
        let hash = head_hash(&mut f, len)?;
        let m = next.mark();
        (*m.offset, *m.head) = (len, hash);
        m.set_mtime(mtime);
        *st = next;
        return Ok((len, true));
    }
    let mut head_buf: Option<Vec<u8>> = None;
    let mut verified_head: Option<String> = None;
    let mut offset = offset;
    let mut reset = false;
    if len < offset {
        offset = 0; // cut: start over in a fresh state
        reset = true;
    } else if offset > 0 {
        let prefix_len = HEAD.min(len) as usize;
        let mut buf = vec![0u8; prefix_len];
        f.seek(SeekFrom::Start(0))?;
        f.read_exact(&mut buf)?;
        let cmp_len = HEAD.min(offset) as usize;
        let existing_head = footnote_core::hash(&buf[..cmp_len]);
        if existing_head != head {
            offset = 0; // rewritten: start over in a fresh state
            reset = true;
        } else if offset >= HEAD {
            verified_head = Some(existing_head);
        } else {
            head_buf = Some(buf);
        }
    }
    if len == offset {
        if reset {
            let mut next = S::default();
            next.mark().set_mtime(mtime);
            *st = next;
            return Ok((0, true));
        }
        if stored_mtime != mtime {
            st.mark().set_mtime(mtime);
            return Ok((0, true));
        }
        return Ok((0, false));
    }
    if reset || offset == 0 {
        let mut next = S::default();
        let res = stream_plain_delta(
            &mut f,
            path,
            offset..len,
            max_delta,
            max_line,
            &mut next,
            each,
        )?;
        if res.consumed == 0 && !reset {
            return Ok((0, false));
        }
        let new_offset = offset + res.consumed;
        let new_head = if new_offset > 0 {
            head_hash(&mut f, new_offset)?
        } else {
            String::new()
        };
        next.set_discarding_line(res.discarding);
        let m = next.mark();
        (*m.offset, *m.head) = (new_offset, new_head);
        m.set_mtime(mtime);
        *st = next;
        return Ok((res.consumed, true));
    }
    let res = stream_plain_delta_staged(&mut f, path, offset..len, max_delta, max_line, st, each)?;
    if res.consumed == 0 {
        return Ok((0, false));
    }
    let new_offset = offset + res.consumed;
    let new_head = match verified_head {
        Some(h) => h,
        None => match head_buf {
            Some(buf) => {
                let cmp = HEAD.min(new_offset).min(buf.len() as u64) as usize;
                footnote_core::hash(&buf[..cmp])
            }
            None => head_hash(&mut f, new_offset)?,
        },
    };
    st.set_discarding_line(res.discarding);
    let m = st.mark();
    (*m.offset, *m.head) = (new_offset, new_head);
    m.set_mtime(mtime);
    Ok((res.consumed, true))
}

/// Read the new token rows of one file (see `read_delta`).
pub(super) fn read_file_delta(
    path: &Path,
    agent: &str,
    parse: Parse,
    st: &mut FileState,
) -> Result<(u64, bool)> {
    read_file_delta_with_limit(path, agent, parse, st, MAX_DELTA_BYTES, MAX_LINE_BYTES)
}

pub(super) fn read_file_delta_with_limit(
    path: &Path,
    agent: &str,
    parse: Parse,
    st: &mut FileState,
    max_delta: u64,
    max_line: usize,
) -> Result<(u64, bool)> {
    read_delta_with_limit(path, st, max_delta, max_line, |line, st| {
        if let Some((date, model, t)) = parse(line, st) {
            st.rows
                .entry(format!("{date}|{agent}|{model}"))
                .or_default()
                .add(&t);
        }
    })
}

#[cfg(test)]
pub(super) fn read_file(path: &Path, agent: &str, parse: Parse, st: &mut FileState) -> Result<u64> {
    read_file_delta(path, agent, parse, st).map(|(bytes, _)| bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_trailing_line_skips_state_change_and_rehash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, b"{\"ok\":1}\n").unwrap();
        let mut st = FileState::default();
        let (bytes, changed) = read_delta(&path, &mut st, |_, _| {}).unwrap();
        assert_eq!(bytes, 9);
        assert!(changed);
        let prev_offset = st.offset;
        let prev_head = st.head.clone();
        let prev_mtime = (st.mtime_secs, st.mtime_ns);

        // Append an incomplete trailing line without a newline.
        std::fs::write(&path, b"{\"ok\":1}\n{\"partial\"").unwrap();
        let (bytes2, changed2) = read_delta(&path, &mut st, |_, _| {}).unwrap();
        assert_eq!(bytes2, 0);
        assert!(
            !changed2,
            "partial trailing line must not report state changed"
        );
        assert_eq!(st.offset, prev_offset);
        assert_eq!(st.head, prev_head);
        assert_eq!((st.mtime_secs, st.mtime_ns), prev_mtime);
    }

    #[test]
    fn read_shard_rejects_oversized_and_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.json");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_SHARD_BYTES + 1).unwrap();
        drop(f);
        assert!(read_shard(&big, "k", "v1").unwrap().is_none());

        let subdir = dir.path().join("dir.json");
        std::fs::create_dir(&subdir).unwrap();
        assert!(read_shard(&subdir, "k", "v1").unwrap().is_none());

        let ok = dir.path().join("ok.json");
        let st = FileState::default();
        let body = serde_json::to_vec(&ShardRef {
            key: "k",
            prices: "v1",
            format: FORMAT,
            state: &st,
        })
        .unwrap();
        std::fs::write(&ok, &body).unwrap();
        let got = read_shard(&ok, "k", "v1").unwrap();
        assert!(got.is_some());
    }

    #[test]
    fn write_shard_capped_skips_oversized_and_preserves_existing() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("shard.json");
        let mut st = FileState {
            model: "x".repeat(256),
            ..FileState::default()
        };
        assert_eq!(
            write_shard_capped(&target, "k", "v1", &st, None, 128).unwrap(),
            ShardWrite::Oversized
        );
        assert!(!target.exists(), "oversized shard must not be created");

        st.model = "ok".into();
        assert_eq!(
            write_shard_capped(&target, "k", "v1", &st, None, MAX_SHARD_BYTES).unwrap(),
            ShardWrite::Written
        );
        let original = std::fs::read(&target).unwrap();
        st.model = "y".repeat(256);
        assert_eq!(
            write_shard_capped(&target, "k", "v1", &st, None, 128).unwrap(),
            ShardWrite::Oversized
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            original,
            "oversized write must not overwrite a readable shard"
        );
    }

    #[test]
    fn streaming_read_delta_stops_at_max_delta_line_boundary_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunked.jsonl");
        let content = b"{\"a\":1}\n{\"b\":234567890}\n{\"c\":3}\n";
        std::fs::write(&path, content).unwrap();

        let mut st = FileState::default();
        let mut lines = Vec::new();
        let (bytes1, changed1) = read_delta_with_limit(&path, &mut st, 16, 64, |line, _| {
            lines.push(String::from_utf8_lossy(line).into_owned());
        })
        .unwrap();
        assert_eq!(bytes1, 8);
        assert!(changed1);
        assert_eq!(st.offset, 8);
        assert_eq!(lines, vec![r#"{"a":1}"#]);

        let (bytes2, changed2) = read_delta_with_limit(&path, &mut st, 16, 64, |line, _| {
            lines.push(String::from_utf8_lossy(line).into_owned());
        })
        .unwrap();
        assert_eq!(bytes2, 16);
        assert!(changed2);
        assert_eq!(st.offset, 24);
        assert_eq!(lines, vec![r#"{"a":1}"#, r#"{"b":234567890}"#]);

        let (bytes3, changed3) = read_delta_with_limit(&path, &mut st, 16, 64, |line, _| {
            lines.push(String::from_utf8_lossy(line).into_owned());
        })
        .unwrap();
        assert_eq!(bytes3, 8);
        assert!(changed3);
        assert_eq!(st.offset, content.len() as u64);
        assert_eq!(
            lines,
            vec![r#"{"a":1}"#, r#"{"b":234567890}"#, r#"{"c":3}"#]
        );
    }

    #[test]
    fn oversized_single_line_advances_to_next_newline_or_eof() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("longline.jsonl");
        let long = "x".repeat(40);
        let with_next = format!("{long}\n{{\"ok\":1}}\n");
        std::fs::write(&path, &with_next).unwrap();

        let mut st = FileState::default();
        let mut lines = Vec::new();
        // Each scan is bounded to max_delta (16 bytes) and persists `discarding_line` until `\n`.
        let (bytes1, changed1) = read_delta_with_limit(&path, &mut st, 16, 8, |line, _| {
            lines.push(String::from_utf8_lossy(line).into_owned());
        })
        .unwrap();
        assert_eq!(bytes1, 16);
        assert!(changed1);
        assert_eq!(st.offset, 16);
        assert!(st.discarding_line);
        assert!(lines.is_empty());

        let (bytes2, changed2) = read_delta_with_limit(&path, &mut st, 16, 8, |line, _| {
            lines.push(String::from_utf8_lossy(line).into_owned());
        })
        .unwrap();
        assert_eq!(bytes2, 16);
        assert!(changed2);
        assert_eq!(st.offset, 32);
        assert!(st.discarding_line);
        assert!(lines.is_empty());

        let (bytes3, changed3) = read_delta_with_limit(&path, &mut st, 16, 8, |line, _| {
            lines.push(String::from_utf8_lossy(line).into_owned());
        })
        .unwrap();
        assert_eq!(bytes3, 9);
        assert!(changed3);
        assert_eq!(st.offset, 41);
        assert!(!st.discarding_line);
        assert!(lines.is_empty());

        let (bytes4, changed4) = read_delta_with_limit(&path, &mut st, 16, 8, |line, _| {
            lines.push(String::from_utf8_lossy(line).into_owned());
        })
        .unwrap();
        assert_eq!(bytes4, 9);
        assert!(changed4);
        assert_eq!(st.offset, with_next.len() as u64);
        assert!(!st.discarding_line);
        assert_eq!(lines, vec![r#"{"ok":1}"#]);

        // Oversized unterminated line at EOF stays in `discarding_line` mode so a later suffix + `\n`
        // is discarded rather than emitted as a standalone record.
        let eof_path = dir.path().join("longline_eof.jsonl");
        std::fs::write(&eof_path, &long).unwrap();
        let mut st_eof = FileState::default();
        let (b1, c1) = read_delta_with_limit(&eof_path, &mut st_eof, 16, 8, |_, _| {
            panic!("oversized line must not be emitted");
        })
        .unwrap();
        let (b2, c2) = read_delta_with_limit(&eof_path, &mut st_eof, 16, 8, |_, _| {
            panic!("oversized line must not be emitted");
        })
        .unwrap();
        let (b3, c3) = read_delta_with_limit(&eof_path, &mut st_eof, 16, 8, |_, _| {
            panic!("oversized line must not be emitted");
        })
        .unwrap();
        assert_eq!((b1, b2, b3), (16, 16, 8));
        assert!(c1 && c2 && c3);
        assert_eq!(st_eof.offset, 40);
        assert!(st_eof.discarding_line);

        // Persisted shards retain `discarding_line`; legacy shards without it default to false.
        let encoded = serde_json::to_vec(&st_eof).unwrap();
        let mut st_reloaded: FileState = serde_json::from_slice(&encoded).unwrap();
        assert!(st_reloaded.discarding_line);
        let legacy: FileState =
            serde_json::from_str(r#"{"offset":0,"head":"","model":"","recent":[],"rows":{}}"#)
                .unwrap();
        assert!(!legacy.discarding_line);

        let appended = format!("{long}suffix\n{{\"ok\":1}}\n");
        std::fs::write(&eof_path, &appended).unwrap();
        let mut resumed_lines = Vec::new();
        let (b4, c4) = read_delta_with_limit(&eof_path, &mut st_reloaded, 16, 8, |line, _| {
            resumed_lines.push(String::from_utf8_lossy(line).into_owned());
        })
        .unwrap();
        assert_eq!(b4, 16);
        assert!(c4);
        assert_eq!(st_reloaded.offset, appended.len() as u64);
        assert!(!st_reloaded.discarding_line);
        assert_eq!(resumed_lines, vec![r#"{"ok":1}"#]);

        // Callers whose DeltaState cannot persist `discarding_line` stall at the line start instead
        // of scanning past `max_delta` or exposing an unterminated suffix.
        #[derive(Default)]
        struct NoDiscardState {
            offset: u64,
            head: String,
            mtime_secs: Option<i64>,
            mtime_ns: Option<u32>,
        }
        impl DeltaState for NoDiscardState {
            fn mark(&mut self) -> Mark<'_> {
                Mark {
                    offset: &mut self.offset,
                    head: &mut self.head,
                    mtime_secs: &mut self.mtime_secs,
                    mtime_ns: &mut self.mtime_ns,
                }
            }
        }
        let mut nd = NoDiscardState::default();
        let (nb, nc) = read_delta_with_limit(&eof_path, &mut nd, 16, 8, |_, _| {
            panic!("oversized line must not be emitted");
        })
        .unwrap();
        assert_eq!((nb, nc, nd.offset), (0, false, 0));
    }

    #[test]
    fn incremental_stream_error_leaves_caller_state_unchanged() {
        struct FailAfterChunk {
            first: &'static [u8],
        }
        impl Read for FailAfterChunk {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let mut src = self.fill_buf()?;
                let n = src.read(buf)?;
                self.consume(n);
                Ok(n)
            }
        }
        impl BufRead for FailAfterChunk {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                if !self.first.is_empty() {
                    return Ok(self.first);
                }
                Err(std::io::Error::other("injected read failure"))
            }
            fn consume(&mut self, amt: usize) {
                let n = amt.min(self.first.len());
                self.first = &self.first[n..];
            }
        }

        let path = Path::new("subagents/session.jsonl");
        let mut st = FileState {
            offset: 9,
            head: "orig-head".into(),
            mtime_secs: Some(100),
            mtime_ns: Some(200),
            model: "kept-model".into(),
            ..FileState::default()
        };
        let win = DeltaWindow {
            want: 64,
            has_more: false,
            max_delta: 64,
            max_line: 64,
            discarding: false,
            supports_discard: true,
        };
        let mut called = false;
        let err = replay_plain_window(
            FailAfterChunk {
                first: b"{\"ok\":1}\n",
            },
            win,
            path,
            &mut st,
            |_, s| {
                called = true;
                s.model = "clobbered".into();
                s.rows.entry("2026-01-01|a|m".into()).or_default();
            },
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "injected read failure");
        assert!(!called, "each must not run before the delta read succeeds");
        assert_eq!(st.offset, 9);
        assert_eq!(st.head, "orig-head");
        assert_eq!((st.mtime_secs, st.mtime_ns), (Some(100), Some(200)));
        assert_eq!(st.model, "kept-model");
        assert!(st.rows.is_empty());
        assert!(st.meta.labels.is_empty());
        assert!(!st.discarding_line);

        // Same invariant when a read fails after consuming the newline of a discarded line
        // and parsing a subsequent complete line.
        st.discarding_line = true;
        let win_discard = DeltaWindow {
            want: 64,
            has_more: false,
            max_delta: 64,
            max_line: 64,
            discarding: true,
            supports_discard: true,
        };
        assert!(
            replay_plain_window(
                FailAfterChunk {
                    first: b"tail\n{\"ok\":1}\n",
                },
                win_discard,
                path,
                &mut st,
                |_, s| {
                    s.model = "clobbered".into();
                },
            )
            .is_err()
        );
        assert!(st.discarding_line);
        assert_eq!(st.offset, 9);
        assert_eq!(st.model, "kept-model");
        assert!(st.meta.labels.is_empty());
    }

    #[test]
    fn failed_zstd_decode_and_plain_reset_preserve_and_stage_state() {
        let dir = tempfile::tempdir().unwrap();
        let zpath = dir.path().join("sess.jsonl.zstd");
        let good = zstd::encode_all(b"{\"ok\":1}\n".as_slice(), 0).unwrap();
        std::fs::write(&zpath, &good).unwrap();

        let mut st = FileState::default();
        let (_, changed) = read_delta(&zpath, &mut st, |_, s| {
            s.model = "kept-model".into();
        })
        .unwrap();
        assert!(changed);
        let prev_offset = st.offset;
        let prev_head = st.head.clone();
        let prev_mtime = (st.mtime_secs, st.mtime_ns);
        assert_eq!(st.model, "kept-model");

        // Replace with corrupt zstd bytes of a different length so decoding runs and fails.
        std::fs::write(&zpath, b"not-valid-zstd-payload-at-all").unwrap();
        assert!(
            read_delta(&zpath, &mut st, |_, s| {
                s.model = "clobbered".into();
            })
            .is_err()
        );
        assert_eq!(st.offset, prev_offset);
        assert_eq!(st.head, prev_head);
        assert_eq!((st.mtime_secs, st.mtime_ns), prev_mtime);
        assert_eq!(st.model, "kept-model");

        // Plain rewrite stages into a fresh state before replacing caller state.
        let ppath = dir.path().join("sess.jsonl");
        std::fs::write(&ppath, b"{\"first\":1}\n").unwrap();
        let mut pst = FileState::default();
        read_delta(&ppath, &mut pst, |_, s| {
            s.model = "stale".into();
        })
        .unwrap();
        std::fs::write(&ppath, b"{\"rewritten\":2}\n").unwrap();
        read_delta(&ppath, &mut pst, |line, s| {
            assert_eq!(s.model, "");
            s.model = String::from_utf8_lossy(line).into_owned();
        })
        .unwrap();
        assert_eq!(pst.model, r#"{"rewritten":2}"#);
    }

    #[test]
    fn replay_buffer_caps_line_offsets_and_rejects_large_unstaged_window() {
        let count = (STAGE_BUFFER_BYTES as usize) / std::mem::size_of::<usize>() + 1;
        let data = vec![b'\n'; count];
        let mut st = FileState {
            offset: 1,
            model: "kept".into(),
            ..FileState::default()
        };
        let win = DeltaWindow {
            want: data.len() as u64,
            has_more: false,
            max_delta: MAX_DELTA_BYTES,
            max_line: MAX_LINE_BYTES,
            discarding: false,
            supports_discard: true,
        };
        let mut called = false;
        let res = try_replay_plain_window(
            std::io::Cursor::new(&data),
            win,
            Path::new("many_empty_lines.jsonl"),
            &mut st,
            |_, _| called = true,
        )
        .unwrap();
        assert!(res.is_none());
        assert!(!called);
        assert_eq!(st.offset, 1);
        assert_eq!(st.model, "kept");

        #[derive(Default)]
        struct NoStageState {
            offset: u64,
            head: String,
            mtime_secs: Option<i64>,
            mtime_ns: Option<u32>,
        }
        impl DeltaState for NoStageState {
            fn mark(&mut self) -> Mark<'_> {
                Mark {
                    offset: &mut self.offset,
                    head: &mut self.head,
                    mtime_secs: &mut self.mtime_secs,
                    mtime_ns: &mut self.mtime_ns,
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.jsonl");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.set_len(STAGE_BUFFER_BYTES + 2).unwrap();
        let mut ns = NoStageState {
            offset: 1,
            ..Default::default()
        };
        let err = stream_plain_delta_staged(
            &mut f,
            &path,
            1..(STAGE_BUFFER_BYTES + 2),
            MAX_DELTA_BYTES,
            MAX_LINE_BYTES,
            &mut ns,
            |_, _| panic!("must not parse unstaged oversized window"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not support staging"));
        assert_eq!(ns.offset, 1);
    }

    #[test]
    fn is_link_error_matches_reparse_message_and_eloop() {
        let reparse = anyhow::anyhow!("symlinks/reparse points are not allowed: foo");
        assert!(is_link_error(&reparse));
        let not_found = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(!is_link_error(&not_found));
        #[cfg(unix)]
        {
            let eloop = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::ELOOP))
                .context("open shard");
            assert!(is_link_error(&eloop));
        }
    }
}
