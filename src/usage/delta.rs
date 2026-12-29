use super::activity::SessionMeta;
use super::parsers::Parse;
use super::pricing::Tokens;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// What is kept for one session file between runs.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct FileState {
    /// Bytes read so far (whole lines only), and a hash of the first bytes to notice a rewritten file.
    pub(super) offset: u64,
    pub(super) head: String,
    /// Last observed file modification timestamp (split into seconds and sub-second nanoseconds for JSON).
    #[serde(default)]
    pub(super) mtime_secs: Option<i64>,
    #[serde(default)]
    pub(super) mtime_ns: Option<u32>,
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

/// Read a per-transcript shard, refusing symlinks (`no_links` propagates `Err`). Missing, unreadable, non-regular,
/// oversized, corrupt, or mismatched (`key`/`prices`/`format`) shards return `Ok(None)` so the caller re-reads only
/// that transcript.
pub(super) fn read_shard(
    path: &Path,
    expected_key: &str,
    price_version: &str,
) -> Result<Option<(FileState, Vec<u8>)>> {
    footnote_core::no_links(path)?;
    let file = match footnote_core::state::open_regular_read(path) {
        Ok(f) => f,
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
        // shortcut: skips caching oversized shards instead of splitting them; upgrade if real transcripts exceed 16 MiB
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
}

/// Read what is new in one file, handing each whole line to `each`. Returns `(bytes_read, state_changed)`, skipping
/// `open_regular_read` and `head_hash` when `len == offset` and `mtime` matches the cached stamp.
pub(super) fn read_delta<S: DeltaState>(
    path: &Path,
    st: &mut S,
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
    let mut changed = false;
    if path.extension().is_some_and(|x| x == "zstd") {
        // Compressed sessions cannot be read from where the last run stopped: a changed file is counted again in full.
        if len == offset && offset > 0 && head_hash(&mut f, offset)? == head {
            if stored_mtime != mtime {
                st.mark().set_mtime(mtime);
                changed = true;
            }
            return Ok((0, changed));
        }
        f.seek(SeekFrom::Start(0))?;
        *st = S::default();
        st.begin(path);
        stream_zstd_lines((&mut f).take(len), MAX_ZSTD_SESSION_BYTES, |line| {
            each(line, st);
        })?;
        let hash = head_hash(&mut f, len)?;
        let m = st.mark();
        (*m.offset, *m.head) = (len, hash);
        m.set_mtime(mtime);
        return Ok((len, true));
    }
    let mut offset = offset;
    if len < offset || (offset > 0 && head_hash(&mut f, offset)? != head) {
        *st = S::default(); // rewritten or cut: start over
        offset = 0;
        changed = true;
    }
    if len == offset {
        if stored_mtime != mtime {
            st.mark().set_mtime(mtime);
            changed = true;
        }
        return Ok((0, changed));
    }
    f.seek(SeekFrom::Start(offset))?;
    let want = (len - offset).min(MAX_DELTA_BYTES);
    let mut buf = Vec::with_capacity(want as usize);
    (&mut f).take(want).read_to_end(&mut buf)?;
    let mut whole = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1); // a line still being written waits
    if whole == 0 && want == MAX_DELTA_BYTES {
        whole = buf.len(); // one line longer than the cap: skip it, or the read would never advance
        buf.clear();
    }
    if whole == 0 && !changed {
        return Ok((0, false));
    }
    st.begin(path);
    for line in buf[..whole.min(buf.len())].split(|&b| b == b'\n') {
        if line.len() <= MAX_LINE_BYTES {
            each(line, st);
        }
    }
    let offset = offset + whole as u64;
    *st.mark().offset = offset;
    if offset > 0 {
        *st.mark().head = head_hash(&mut f, offset)?; // over the same first bytes the next run compares
    }
    st.mark().set_mtime(mtime);
    Ok((whole as u64, true))
}

/// Read the new token rows of one file (see `read_delta`).
pub(super) fn read_file_delta(
    path: &Path,
    agent: &str,
    parse: Parse,
    st: &mut FileState,
) -> Result<(u64, bool)> {
    read_delta(path, st, |line, st| {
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
}
