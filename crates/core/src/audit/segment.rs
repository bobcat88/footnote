//! Retention for the audit log (#1071). A full segment is sealed whole as `<log>.<last entry ms>-<head>.seg`, and the
//! log starts over at [`GENESIS`] with a boundary entry that names the sealed file and its head. Each segment is a
//! chain of its own, so nothing is ever cut mid-chain; `verify` follows the boundaries back.

use super::crypto::FULL_ENTRY_MAC_VERSION;
use super::{AuditHead, GENESIS, encode_entry, file_id, now_ms};
use crate::state::DAY_MS;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};

/// Age of a segment's first entry at which the next append seals it. A sealed entry can therefore outlive the
/// retention period by up to this much.
pub(super) const SEGMENT_MS: u64 = 7 * DAY_MS;
const TOOL: &str = "audit.segment";
const SUFFIX: &str = ".seg";

/// What a boundary entry says about the segment before it.
pub(super) struct Link {
    pub name: String,
    pub seq: u64,
    pub hash: String,
    pub last_ts_ms: u64,
}

/// The link of a segment's first entry, if it is a boundary. The caller verifies the entry itself.
pub(super) fn link_of(entry: &Value) -> Option<Link> {
    if entry["tool"].as_str() != Some(TOOL) {
        return None;
    }
    Some(Link {
        name: entry["previous_segment"].as_str()?.to_string(),
        seq: entry["previous_seq"].as_u64()?,
        hash: entry["previous_hash"].as_str()?.to_string(),
        last_ts_ms: entry["previous_last_ts_ms"].as_u64()?,
    })
}

impl Link {
    /// The sealed file, which must be a sibling of the log that names it.
    pub(super) fn path(&self, log: &Path) -> Result<std::path::PathBuf> {
        let plain = Path::new(&self.name).file_name() == Some(self.name.as_ref());
        if !plain || !self.name.ends_with(SUFFIX) {
            bail!("audit segment boundary names an invalid file");
        }
        Ok(log.with_file_name(&self.name))
    }
}

/// Time of the first entry in the log.
pub(super) fn start_ms(file: &mut File) -> Result<Option<u64>> {
    file.seek(SeekFrom::Start(0))?;
    let mut line = Vec::new();
    BufReader::new((&mut *file).take(super::MAX_LINE_BYTES as u64)).read_until(b'\n', &mut line)?;
    Ok(serde_json::from_slice::<Value>(&line)
        .ok()
        .and_then(|entry| entry["ts_ms"].as_u64()))
}

/// Seal the log at `path`, whose exclusive lock the caller holds on `file`. The sealed name is a hard link and the new
/// log replaces the old one in a single rename, so no other writer ever finds the log missing or empty.
pub(super) fn seal(
    file: &File,
    path: &Path,
    head: &AuditHead,
    key: Option<&ring::hmac::Key>,
) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("audit log file name")?;
    let head8 = head.hash.get(..8).context("audit head hash")?;
    let sealed_name = format!("{name}.{}-{head8}{SUFFIX}", head.ts_ms);
    let sealed = path.with_file_name(&sealed_name);
    let empty = crate::hash(b"{}");
    let mut entry = json!({
        "seq": 1,
        "ts_ms": now_ms(),
        "session": "rotation",
        "tool": TOOL,
        "args_sha256": empty,
        "ok": true,
        "result_sha256": empty,
        "elapsed_ms": 0,
        "engine_version": env!("CARGO_PKG_VERSION"),
        "prev": GENESIS,
        "previous_segment": sealed_name,
        "previous_seq": head.seq,
        "previous_hash": head.hash,
        "previous_last_ts_ms": head.ts_ms,
    });
    if key.is_some() {
        entry["mac_version"] = json!(FULL_ENTRY_MAC_VERSION);
    }
    let (line, _, _) = encode_entry(key, GENESIS, &entry)?;
    let next = crate::with_suffix(path, ".segment.tmp");
    crate::no_links(&next)?;
    match std::fs::remove_file(&next) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let mut out = crate::state::create_private_file_new(&next)?;
    out.write_all(&line)?;
    out.sync_all()?;
    drop(out);
    if let Err(e) = std::fs::hard_link(path, &sealed) {
        // A rotation that stopped before its rename leaves the link behind; it is this same file.
        let same = File::open(&sealed).is_ok_and(|f| file_id(&f) == file_id(file));
        if !same {
            return Err(e).with_context(|| format!("seal audit segment {}", sealed.display()));
        }
    }
    if let Err(e) = std::fs::rename(&next, path) {
        // lint-ignore: let-underscore-write - best-effort undo; the rename error wins
        let _ = std::fs::remove_file(&sealed);
        return Err(e).with_context(|| format!("start audit segment {}", path.display()));
    }
    Ok(())
}

/// Delete sealed segments of `path` whose newest entry is older than `retention_ms`. Best effort.
pub(super) fn prune_segments(path: &Path, now_ms: u64, retention_ms: u64) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let last_ts = file_name
            .to_str()
            .and_then(|n| {
                n.strip_prefix(name)?
                    .strip_prefix('.')?
                    .strip_suffix(SUFFIX)
            })
            .and_then(|n| n.split_once('-')?.0.parse::<u64>().ok());
        if last_ts.is_some_and(|t| now_ms.saturating_sub(t) > retention_ms) {
            // lint-ignore: let-underscore-write - best-effort retention; the next open tries again
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
