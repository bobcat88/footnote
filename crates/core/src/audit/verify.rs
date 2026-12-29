//! Chain verification and repair of a log tail cut short by a crash.
use super::crypto::{MacVersion, entry_hash, hmac_key, mac_version, verify_entry_mac};
use super::segment::{self, Link};
use super::{AuditHead, MAX_LINE_BYTES, UnlockGuard, now_ms};
use crate::state::{DAY_MS, MIN_RETENTION_DAYS};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};

/// Offset where an unterminated final line starts, if that line is not a complete JSON
/// value: the leftover of a write that a crash or a full disk cut short. A final line
/// that parses is kept, and a complete (newline-terminated) bad line is never reported
/// here, so tampering still fails `verify`.
pub(super) fn torn_tail_offset(file: &mut File) -> Result<Option<u64>> {
    let len = file.seek(SeekFrom::End(0))?;
    if len == 0 {
        return Ok(None);
    }
    let mut start = len;
    let mut scanned = 0_u64;
    let mut buf = [0_u8; 65_536];
    let found_offset = loop {
        if start == 0 {
            break None;
        }
        let remaining_cap = (MAX_LINE_BYTES as u64 + 1).saturating_sub(scanned);
        if remaining_cap == 0 {
            bail!("audit tail exceeds {MAX_LINE_BYTES} bytes without a newline");
        }
        let step = start.min(buf.len() as u64).min(remaining_cap) as usize;
        start -= step as u64;
        scanned += step as u64;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..step])?;
        if let Some(pos) = buf[..step].iter().rposition(|&b| b == b'\n') {
            break Some(start + pos as u64 + 1);
        }
    };
    let offset = found_offset.unwrap_or(0);
    let tail_len = usize::try_from(len - offset).context("audit tail window")?;
    if tail_len > MAX_LINE_BYTES {
        bail!("audit tail exceeds {MAX_LINE_BYTES} bytes");
    }
    let mut tail = vec![0_u8; tail_len];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut tail)?;
    Ok(unterminated_garbage(&tail).then_some(offset))
}

fn unterminated_garbage(tail: &[u8]) -> bool {
    !tail.iter().all(u8::is_ascii_whitespace) && serde_json::from_slice::<Value>(tail).is_err()
}

/// Cut a torn final line off a file we hold the exclusive lock on, and say so.
pub(super) fn drop_torn_tail(file: &mut File, offset: u64, path: &Path) -> Result<()> {
    let len = file.seek(SeekFrom::End(0))?;
    file.set_len(offset)
        .with_context(|| format!("truncate torn audit tail in {}", path.display()))?;
    eprintln!(
        "footnote: audit log {} ended in an unterminated line ({} bytes, from a write that was cut short); dropped it",
        path.display(),
        len - offset
    );
    Ok(())
}

/// Ensure a non-empty log ends with `\n` so a valid final line without a newline
/// does not glue the next append onto the same line.
pub(super) fn ensure_trailing_newline(file: &mut File) -> Result<()> {
    let len = file.seek(SeekFrom::End(0))?;
    if len == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0_u8; 1];
    file.read_exact(&mut last)?;
    if last[0] != b'\n' {
        file.seek(SeekFrom::End(0))?;
        file.write_all(b"\n")?;
        file.flush()?;
    }
    Ok(())
}

/// Shared hash + MAC verification for a single parsed audit entry (`last_entry` and `verify_inner_locked`).
fn verify_entry_body(
    mut entry: Value,
    prev: &str,
    declared_hash: String,
    version: MacVersion,
    key: Option<&ring::hmac::Key>,
    label: &dyn Fn() -> String,
) -> Result<String> {
    let Some(obj) = entry.as_object_mut() else {
        bail!("{}: not a JSON object", label());
    };
    obj.remove("hash");
    let expected = entry_hash(prev, &entry)?;
    if expected != declared_hash {
        bail!("{}: hash mismatch (line was modified)", label());
    }
    if let Some(key) = key
        && !verify_entry_mac(key, version, entry)
    {
        bail!("{}: MAC mismatch (wrong key or tampered entry)", label());
    }
    Ok(declared_hash)
}

/// Head of the last line, or `None` for an empty log. Reads a 64 KiB byte window from the
/// end (growing if a single entry or trailing blank span exceeds it) so a seek into a multi-byte
/// UTF-8 character on an earlier line is skipped at the next `\n`.
pub(super) fn last_entry(
    file: &mut File,
    key: Option<&ring::hmac::Key>,
) -> Result<Option<AuditHead>> {
    let len = file.seek(SeekFrom::End(0))?;
    if len == 0 {
        return Ok(None);
    }
    let cap = MAX_LINE_BYTES as u64 + 2;
    let mut window = 65_536_u64;
    let last_line = loop {
        let start = len.saturating_sub(window);
        file.seek(SeekFrom::Start(start))?;
        let mut buf = Vec::with_capacity(usize::try_from(len - start).unwrap_or(0));
        // Bounded to the window, so a log that grows meanwhile cannot push more than `cap` bytes into memory.
        (&mut *file).take(len - start).read_to_end(&mut buf)?;
        let complete = if start > 0 {
            match buf.iter().position(|&b| b == b'\n') {
                Some(pos) => &buf[pos + 1..],
                None => &[],
            }
        } else {
            &buf[..]
        };
        if let Some(line) = complete
            .split(|&b| b == b'\n')
            .rev()
            .find(|l| l.iter().any(|b| !b.is_ascii_whitespace()))
        {
            break line.to_vec();
        }
        if start == 0 {
            return Ok(None);
        }
        if window >= cap {
            bail!("last audit line exceeds {MAX_LINE_BYTES} bytes");
        }
        window = window.saturating_mul(2).min(cap);
    };
    if last_line.len() > MAX_LINE_BYTES {
        bail!("last audit line exceeds {MAX_LINE_BYTES} bytes");
    }
    let line = std::str::from_utf8(&last_line).context("last audit line: invalid UTF-8")?;
    let entry: Value = serde_json::from_str(line).context("last audit line: not JSON")?;
    let (Some(seq), Some(declared_hash), Some(prev)) = (
        entry["seq"].as_u64(),
        entry["hash"].as_str(),
        entry["prev"].as_str(),
    ) else {
        bail!("last audit line: no seq, hash, or prev");
    };
    let version = mac_version(&entry).context("last audit line")?;
    let ts_ms = entry["ts_ms"].as_u64().unwrap_or(0);
    if seq == 0 {
        bail!("last audit line: seq must be at least 1");
    }
    let declared_hash = declared_hash.to_string();
    let prev = prev.to_string();
    let label = || "last audit line".to_string();
    let hash = verify_entry_body(entry, &prev, declared_hash, version, key, &label)?;
    Ok(Some(AuditHead {
        seq,
        ts_ms,
        hash,
        mac_version: version,
    }))
}

/// Recompute the chain. Returns `(entry_count, last_hash)` or the first break.
pub fn verify(path: &Path, key: Option<&[u8]>) -> Result<(u64, String)> {
    let report = verify_detailed(path, key)?;
    Ok((report.entries as u64, report.last_hash))
}

/// What a successful [`verify_detailed`] checked.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct VerifyReport {
    pub entries: usize,
    pub last_hash: String,
    /// Entries whose MAC is the pre-v2 legacy form, which covers only `seq|result_sha256|prev`: their `tool`, `args_sha256`
    /// and `ok` are chained by the unkeyed hash only, so anyone who can edit the file can change them (#466). Always 0
    /// without a key.
    pub legacy_partial: usize,
}

/// Recompute the chain like [`verify`], and count the entries whose MAC authenticates only part of the entry. Sealed
/// segments named by the log's boundary entry are verified too, back to the oldest one that retention kept.
pub fn verify_detailed(path: &Path, key: Option<&[u8]>) -> Result<VerifyReport> {
    verify_detailed_at(path, key, now_ms())
}

pub(super) fn verify_detailed_at(
    path: &Path,
    key: Option<&[u8]>,
    now_ms: u64,
) -> Result<VerifyReport> {
    let (head, mut legacy_partial, mut link) = verify_inner(path, key)?;
    let mut seen = std::collections::HashSet::new();
    while let Some(previous) = link.take() {
        let sealed = previous.path(path)?;
        if !seen.insert(previous.name) {
            bail!("audit segment boundaries form a loop");
        }
        match crate::no_links_leaf_meta(&sealed)? {
            Ok(meta) if crate::is_link_meta(&meta) => {
                bail!(
                    "symlinks/reparse points are not allowed: {}",
                    sealed.display()
                );
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Only retention removes a segment, and never one this young.
                if now_ms.saturating_sub(previous.last_ts_ms) > MIN_RETENTION_DAYS * DAY_MS {
                    break;
                }
                bail!("audit segment {} is missing", sealed.display());
            }
            Err(e) => return Err(e.into()),
        }
        let (before, legacy, earlier) = verify_inner(&sealed, key)
            .with_context(|| format!("audit segment {}", sealed.display()))?;
        if before.seq != previous.seq || before.hash != previous.hash {
            bail!(
                "audit segment {} does not end where the next one says it did",
                sealed.display()
            );
        }
        legacy_partial += legacy;
        link = earlier;
    }
    Ok(VerifyReport {
        entries: usize::try_from(head.seq).context("audit entry count")?,
        last_hash: head.hash,
        legacy_partial,
    })
}

type Verified = (AuditHead, usize, Option<Link>);

fn verify_inner(path: &Path, key: Option<&[u8]>) -> Result<Verified> {
    crate::no_links(path)?;
    let mut file = crate::state::open_regular_read(path)
        .with_context(|| format!("open audit log {}", path.display()))?;
    // Appends hold an exclusive lock; on Windows that lock is mandatory, so reading during another session's append failed and a
    // server starting at that moment refused to serve (#167). A shared lock waits for the append to finish, then reads whole lines.
    file.lock_shared()
        .with_context(|| format!("lock audit log {}", path.display()))?;
    let _guard = UnlockGuard(&mut file);
    _guard.0.seek(SeekFrom::Start(0))?;
    verify_reader_locked(&mut *_guard.0, key)
}

pub(super) fn verify_prefix_locked(
    file: &mut File,
    prefix_len: u64,
    key: Option<&[u8]>,
) -> Result<(AuditHead, usize)> {
    file.seek(SeekFrom::Start(0))?;
    let (head, legacy_partial, _) = verify_reader_locked((&mut *file).take(prefix_len), key)?;
    Ok((head, legacy_partial))
}

fn verify_reader_locked<R: Read>(input: R, key: Option<&[u8]>) -> Result<Verified> {
    let key = key.map(hmac_key);
    let mut head = AuditHead::default();
    let mut reader = BufReader::new(input);
    // One buffer for every line. Reading raw bytes first avoids failing with UTF-8 errors when
    // a multi-byte code point straddles MAX_LINE_BYTES + 1.
    let mut buf = Vec::new();
    let mut number = 0_usize;
    let mut legacy_partial = 0_usize;
    let mut link = None;
    loop {
        buf.clear();
        number += 1;
        let read = (&mut reader)
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut buf)
            .with_context(|| format!("read audit line {number}"))?;
        if read == 0 {
            break;
        }
        let payload = buf.strip_suffix(b"\n").unwrap_or(&buf);
        if payload.len() > MAX_LINE_BYTES {
            bail!("audit line {number}: exceeds {MAX_LINE_BYTES} bytes");
        }
        let line = std::str::from_utf8(payload)
            .with_context(|| format!("audit line {number}: invalid UTF-8"))?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: Value =
            serde_json::from_str(line).with_context(|| format!("audit line {number}: not JSON"))?;
        let seq = entry["seq"].as_u64().unwrap_or(0);
        if seq != head.seq + 1 {
            bail!(
                "audit line {number}: sequence gap (expected seq {}, found {seq})",
                head.seq + 1
            );
        }
        if entry["prev"].as_str() != Some(head.hash.as_str()) {
            bail!("audit line {number}: chain break (prev does not match previous hash)");
        }
        let version = mac_version(&entry).with_context(|| format!("audit line {number}"))?;
        if head.mac_version == MacVersion::FullEntry && version == MacVersion::Legacy {
            bail!("audit line {number}: legacy entry after versioned MAC");
        }
        let declared = entry["hash"].as_str().unwrap_or("").to_string();
        let ts_ms = entry["ts_ms"].as_u64().unwrap_or(0);
        if seq == 1 {
            link = segment::link_of(&entry);
        }
        let label = || format!("audit line {number}");
        let hash = verify_entry_body(entry, &head.hash, declared, version, key.as_ref(), &label)?;
        if key.is_some() && version == MacVersion::Legacy {
            legacy_partial += 1;
        }
        head = AuditHead {
            seq,
            ts_ms,
            hash,
            mac_version: version,
        };
    }
    Ok((head, legacy_partial, link))
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use crate::audit::{Audit, GENESIS};
    use serde_json::json;

    #[test]
    fn last_entry_handles_max_line_bytes_boundary() {
        let dir = tempfile::tempdir().unwrap();

        // 2-line file where line 2 is exactly MAX_LINE_BYTES followed by '\n'.
        let base = json!({
            "seq": 2, "ts_ms": 1, "session": "", "tool": "t", "args_sha256": "a",
            "ok": true, "result_sha256": "r", "elapsed_ms": 1, "prev": GENESIS,
        });
        let base_hash = entry_hash(GENESIS, &base).unwrap();
        let mut template = base.clone();
        template["hash"] = json!(base_hash);
        let pad_len = MAX_LINE_BYTES - serde_json::to_vec(&template).unwrap().len();
        let mut padded = base;
        padded["session"] = json!("s".repeat(pad_len));
        padded["hash"] = json!(entry_hash(GENESIS, &padded).unwrap());
        let line2 = serde_json::to_vec(&padded).unwrap();
        assert_eq!(line2.len(), MAX_LINE_BYTES);

        let exact = dir.path().join("exact.jsonl");
        let mut exact_bytes = b"{\"seq\":1}\n".to_vec();
        exact_bytes.extend_from_slice(&line2);
        exact_bytes.push(b'\n');
        std::fs::write(&exact, exact_bytes).unwrap();
        let mut f = File::open(&exact).unwrap();
        let head = last_entry(&mut f, None).unwrap().expect("exact-cap line 2");
        assert_eq!(head.seq, 2);

        // Single-line file of MAX_LINE_BYTES + 1 with no '\n' must fail with size error before JSON parsing.
        let over = dir.path().join("over.jsonl");
        std::fs::write(&over, vec![b'a'; MAX_LINE_BYTES + 1]).unwrap();
        let mut f = File::open(&over).unwrap();
        let err = last_entry(&mut f, None)
            .err()
            .expect("over-cap single line");
        assert!(format!("{err:#}").contains("exceeds"), "{err:#}");
    }

    #[test]
    fn exact_max_line_bytes_payload_chain_passes_all_readers_with_and_without_newline() {
        let dir = tempfile::tempdir().unwrap();
        let entry1 = json!({
            "seq": 1, "ts_ms": 1, "session": "s", "tool": "t", "args_sha256": "a",
            "ok": true, "result_sha256": "r", "elapsed_ms": 1, "prev": GENESIS,
        });
        let hash1 = entry_hash(GENESIS, &entry1).unwrap();
        let mut entry1_full = entry1;
        entry1_full["hash"] = json!(hash1);
        let line1 = serde_json::to_vec(&entry1_full).unwrap();

        let base2 = json!({
            "seq": 2, "ts_ms": 2, "session": "", "tool": "t", "args_sha256": "a",
            "ok": true, "result_sha256": "r", "elapsed_ms": 1, "prev": hash1,
        });
        let mut template2 = base2.clone();
        template2["hash"] = json!(entry_hash(&hash1, &base2).unwrap());
        let pad_len = MAX_LINE_BYTES - serde_json::to_vec(&template2).unwrap().len();
        let mut entry2 = base2;
        entry2["session"] = json!("s".repeat(pad_len));
        let hash2 = entry_hash(&hash1, &entry2).unwrap();
        entry2["hash"] = json!(hash2);
        let line2 = serde_json::to_vec(&entry2).unwrap();
        assert_eq!(line2.len(), MAX_LINE_BYTES);

        for (name, trailing_nl) in [("with_nl.jsonl", true), ("without_nl.jsonl", false)] {
            let path = dir.path().join(name);
            let mut bytes =
                Vec::with_capacity(line1.len() + 1 + line2.len() + usize::from(trailing_nl));
            bytes.extend_from_slice(&line1);
            bytes.push(b'\n');
            bytes.extend_from_slice(&line2);
            if trailing_nl {
                bytes.push(b'\n');
            }
            std::fs::write(&path, &bytes).unwrap();

            let mut f = File::open(&path).unwrap();
            let head = last_entry(&mut f, None).unwrap().expect(name);
            assert_eq!(
                (head.seq, head.hash.as_str()),
                (2, hash2.as_str()),
                "{name}"
            );

            let report = verify_detailed_at(&path, None, 2).unwrap();
            assert_eq!(
                (report.entries, report.last_hash.as_str()),
                (2, hash2.as_str()),
                "{name}"
            );

            let opened = Audit::open(&path, None).unwrap();
            drop(opened);
            let report_after = verify_detailed_at(&path, None, 2).unwrap();
            assert_eq!(report_after.entries, 2, "{name}");
        }
    }

    #[test]
    fn verify_detailed_at_rejects_dangling_symlink_past_retention() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let mut audit = Audit::open(&path, None).unwrap();
        audit
            .append("s", "tool", &json!({}), true, &json!({}), 1)
            .unwrap();
        audit
            .append("s", "tool", &json!({}), true, &json!({}), 1)
            .unwrap();
        audit.rotate_after_ms = 0;
        audit
            .append("s", "tool", &json!({}), true, &json!({}), 1)
            .unwrap();
        drop(audit);

        let sealed = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "seg"))
            .expect("sealed segment");
        let active: Value = serde_json::from_str(
            std::fs::read_to_string(&path)
                .unwrap()
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        let sealed_at = active["previous_last_ts_ms"].as_u64().unwrap();
        std::fs::remove_file(&sealed).unwrap();

        let missing = dir.path().join("does-not-exist.seg");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&missing, &sealed).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&missing, &sealed).is_ok();
        if !linked {
            return; // no symlink right (Windows without elevation)
        }

        let err = verify_detailed_at(&path, None, sealed_at + MIN_RETENTION_DAYS * DAY_MS + 1)
            .expect_err("dangling symlink segment must be rejected even past retention");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );
    }
}
