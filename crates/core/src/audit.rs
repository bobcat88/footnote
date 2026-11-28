//! Append-only, hash-chained audit log for MCP tool calls.
//!
//! Each line names the previous line's hash. With a MAC key, new entries bind
//! the full entry body and previous link to the key. Legacy entries bind only
//! `seq | result_sha256 | prev` and can form a prefix of a versioned chain.
//! Keep the key private and pin a verified head separately to detect truncation.
//! Argument text is stored only as a hash because queries can be sensitive.
use crate::hash;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Previous-hash value for the first entry in a log.
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A per-server-run label, not a secret: it groups entries from one session.
pub fn session_id() -> String {
    let seed = format!("{}|{}", std::process::id(), now_ms());
    hash(seed.as_bytes())[..16].to_string()
}

/// Load a MAC key. Accepts 64 hex characters or raw bytes of at least 32 bytes.
pub fn load_key(path: &Path) -> Result<Vec<u8>> {
    crate::no_links(path)?;
    let raw = std::fs::read(path).with_context(|| format!("read MAC key {}", path.display()))?;
    let trimmed: Vec<u8> = raw
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let key = if trimmed.len() == 64 && trimmed.iter().all(u8::is_ascii_hexdigit) {
        let mut out = Vec::with_capacity(32);
        for pair in trimmed.chunks(2) {
            let s = std::str::from_utf8(pair).context("MAC key hex")?;
            out.push(u8::from_str_radix(s, 16).context("MAC key hex")?);
        }
        out
    } else {
        trimmed
    };
    if key.len() < 32 {
        bail!(
            "MAC key must be at least 32 bytes (got {}); use 64 hex chars or raw bytes",
            key.len()
        );
    }
    Ok(key)
}

/// HMAC-SHA256 (RFC 2104), so keyed integrity needs no extra dependency.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut k = if key.len() > BLOCK {
        Sha256::digest(key).to_vec()
    } else {
        key.to_vec()
    };
    k.resize(BLOCK, 0);
    let mut inner = vec![0x36_u8; BLOCK];
    let mut outer = vec![0x5c_u8; BLOCK];
    for (i, byte) in k.iter().enumerate() {
        inner[i] ^= byte;
        outer[i] ^= byte;
    }
    let mut first = Sha256::new();
    first.update(&inner);
    first.update(data);
    let mut second = Sha256::new();
    second.update(&outer);
    second.update(first.finalize());
    crate::hex_lower(&second.finalize())
}

/// Compact JSON encoding. Maps are key-sorted by default in `serde_json`.
fn canonical(value: &Value) -> String {
    value.to_string()
}

const FULL_ENTRY_MAC_VERSION: u64 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MacVersion {
    Legacy,
    FullEntry,
}

fn mac_version(entry: &Value) -> Result<MacVersion> {
    match entry.get("mac_version") {
        None => Ok(MacVersion::Legacy),
        Some(version) if version.as_u64() == Some(FULL_ENTRY_MAC_VERSION) => {
            Ok(MacVersion::FullEntry)
        }
        Some(_) => bail!("unsupported audit MAC version"),
    }
}

/// The entry body includes `prev` and `mac_version` and excludes `mac` and `hash`.
fn full_entry_mac(key: &[u8], body: &mut Value) -> String {
    body.sort_all_objects();
    hmac_sha256(
        key,
        format!("footnote.audit.v2\0{}", canonical(body)).as_bytes(),
    )
}

/// `body` excludes `hash`, and its version and chain fields have been checked.
fn verify_entry_mac(key: &[u8], version: MacVersion, mut body: Value) -> bool {
    let Some(declared) = body.as_object_mut().and_then(|entry| entry.remove("mac")) else {
        return false;
    };
    let Some(declared) = declared.as_str() else {
        return false;
    };
    let expected = match version {
        MacVersion::Legacy => {
            let seq = &body["seq"];
            let result_sha = body["result_sha256"].as_str().unwrap_or("");
            let prev = body["prev"].as_str().unwrap_or("");
            hmac_sha256(key, format!("{seq}|{result_sha}|{prev}").as_bytes())
        }
        MacVersion::FullEntry => full_entry_mac(key, &mut body),
    };
    constant_time_eq::constant_time_eq(declared.as_bytes(), expected.as_bytes())
}

/// What the caller can quote back to a client to bind evidence to a log line.
pub struct Appended {
    pub seq: u64,
    pub result_sha256: String,
    pub mac: Option<String>,
}

impl Appended {
    pub fn to_meta(&self, session: &str) -> Value {
        json!({
            "session": session,
            "seq": self.seq,
            "result_sha256": self.result_sha256,
            "mac": self.mac,
        })
    }
}

pub struct Audit {
    path: PathBuf,
    key: Option<Vec<u8>>,
    head: AuditHead,
    file: Option<File>,
    known_len: Option<u64>,
    #[cfg(unix)]
    known_id: Option<(u64, u64)>,
}

struct AuditHead {
    seq: u64,
    hash: String,
    mac_version: MacVersion,
}

impl Default for AuditHead {
    fn default() -> Self {
        Self {
            seq: 0,
            hash: GENESIS.to_string(),
            mac_version: MacVersion::Legacy,
        }
    }
}

struct UnlockGuard<'a>(&'a mut File);

impl Drop for UnlockGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Audit {
    /// Open (or create) the log, verifying any existing chain first. A broken
    /// chain refuses to serve: an unaccountable session must not start.
    pub fn open(path: &Path, key: Option<Vec<u8>>) -> Result<Self> {
        crate::no_links(path)?;
        let (head, verified_len) = if path.exists() {
            verify_with_len(path, key.as_deref()).with_context(|| {
                format!(
                    "audit log {} does not verify; refusing to serve",
                    path.display()
                )
            })?
        } else {
            (AuditHead::default(), 0)
        };
        if head.mac_version == MacVersion::FullEntry && key.is_none() {
            bail!("audit log {} requires a MAC key to append", path.display());
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create audit directory {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)
            .with_context(|| format!("open audit log {}", path.display()))?;
        let meta = file
            .metadata()
            .with_context(|| format!("stat audit log {}", path.display()))?;
        let file_len = meta.len();
        let known_len = (file_len == verified_len).then_some(file_len);
        #[cfg(unix)]
        let known_id = Some((meta.dev(), meta.ino()));
        Ok(Self {
            path: path.to_path_buf(),
            key,
            head,
            file: Some(file),
            known_len,
            #[cfg(unix)]
            known_id,
        })
    }

    pub fn append(
        &mut self,
        session: &str,
        tool: &str,
        args: &Value,
        ok: bool,
        result: &Value,
        elapsed_ms: u64,
    ) -> Result<Appended> {
        // Several processes share one log (an MCP server per agent session). Under an exclusive lock, continue from the line that is
        // really last, not from the one this process saw: otherwise two sessions both write the next number and the chain forks.
        crate::no_links(&self.path)?;
        if self.file.is_some() {
            let reusable = match std::fs::symlink_metadata(&self.path) {
                #[cfg(unix)]
                Ok(meta) => self.known_id == Some((meta.dev(), meta.ino())),
                #[cfg(not(unix))]
                Ok(_) => true,
                Err(_) => false,
            };
            if !reusable {
                self.file = None;
                self.known_len = None;
                #[cfg(unix)]
                {
                    self.known_id = None;
                }
            }
        }
        if self.file.is_none() {
            let file = OpenOptions::new()
                .read(true)
                .append(true)
                .create(true)
                .open(&self.path)
                .with_context(|| format!("append audit log {}", self.path.display()))?;
            #[cfg(unix)]
            {
                let meta = file
                    .metadata()
                    .with_context(|| format!("stat audit log {}", self.path.display()))?;
                self.known_id = Some((meta.dev(), meta.ino()));
            }
            self.known_len = None;
            self.file = Some(file);
        }
        let file = self.file.as_mut().expect("cached audit file handle");
        file.lock()
            .with_context(|| format!("lock audit log {}", self.path.display()))?;
        let locked = UnlockGuard(file);
        let cur_len = locked.0.seek(SeekFrom::End(0))?;
        if self.known_len != Some(cur_len) {
            self.known_len = None;
            self.head = last_entry(locked.0)?.unwrap_or_default();
        }
        if self.head.mac_version == MacVersion::FullEntry && self.key.is_none() {
            bail!(
                "audit log {} requires a MAC key to append",
                self.path.display()
            );
        }
        let seq = self.head.seq + 1;
        let result_sha256 = hash(canonical(result).as_bytes());
        let mut entry = json!({
            "seq": seq,
            "ts_ms": now_ms(),
            "session": session,
            "tool": tool,
            "args_sha256": hash(canonical(args).as_bytes()),
            "ok": ok,
            "result_sha256": result_sha256,
            "elapsed_ms": elapsed_ms,
            "prev": self.head.hash,
        });
        let mac = self.key.as_deref().map(|key| {
            entry["mac_version"] = json!(FULL_ENTRY_MAC_VERSION);
            let mac = full_entry_mac(key, &mut entry);
            entry["mac"] = json!(mac);
            entry.sort_all_objects();
            mac
        });
        // Hash covers the previous link plus the entry body (mac included).
        let entry_hash = hash(format!("{}|{}", self.head.hash, canonical(&entry)).as_bytes());
        entry["hash"] = json!(entry_hash);
        let line = canonical(&entry);
        let payload = format!("{line}\n");
        self.known_len = None;
        locked.0.write_all(payload.as_bytes())?;
        locked.0.flush()?;

        self.head = AuditHead {
            seq,
            hash: entry_hash,
            mac_version: if mac.is_some() {
                MacVersion::FullEntry
            } else {
                MacVersion::Legacy
            },
        };
        self.known_len = Some(cur_len + payload.len() as u64);
        Ok(Appended {
            seq,
            result_sha256,
            mac,
        })
    }
}

/// Head of the last line, or `None` for an empty log. Reads a 64 KiB byte window from the
/// end (growing if a single entry or trailing blank span exceeds it) so a seek into a multi-byte
/// UTF-8 character on an earlier line is skipped at the next `\n`.
fn last_entry(file: &mut File) -> Result<Option<AuditHead>> {
    let len = file.seek(SeekFrom::End(0))?;
    if len == 0 {
        return Ok(None);
    }
    let mut window = 65_536_u64;
    let last_line = loop {
        let start = len.saturating_sub(window);
        file.seek(SeekFrom::Start(start))?;
        let mut buf = Vec::with_capacity(usize::try_from(len - start).unwrap_or(0));
        file.read_to_end(&mut buf)?;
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
        window = window.saturating_mul(2);
    };
    let line = std::str::from_utf8(&last_line).context("last audit line: invalid UTF-8")?;
    let entry: Value = serde_json::from_str(line).context("last audit line: not JSON")?;
    match (entry["seq"].as_u64(), entry["hash"].as_str()) {
        (Some(seq), Some(h)) => Ok(Some(AuditHead {
            seq,
            hash: h.to_string(),
            mac_version: mac_version(&entry).context("last audit line")?,
        })),
        _ => bail!("last audit line: no seq or hash"),
    }
}

/// Recompute the chain. Returns `(entry_count, last_hash)` or the first break.
pub fn verify(path: &Path, key: Option<&[u8]>) -> Result<(u64, String)> {
    let (head, _) = verify_with_len(path, key)?;
    Ok((head.seq, head.hash))
}

fn verify_with_len(path: &Path, key: Option<&[u8]>) -> Result<(AuditHead, u64)> {
    crate::no_links(path)?;
    let file = File::open(path).with_context(|| format!("open audit log {}", path.display()))?;
    // Appends hold an exclusive lock; on Windows that lock is mandatory, so reading during another session's append failed and a
    // server starting at that moment refused to serve (#167). A shared lock waits for the append to finish, then reads whole lines.
    file.lock_shared()
        .with_context(|| format!("lock audit log {}", path.display()))?;
    let mut head = AuditHead::default();
    let mut reader = BufReader::new(file);
    for (index, line) in reader.by_ref().lines().enumerate() {
        let number = index + 1;
        let line = line.with_context(|| format!("read audit line {number}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: Value = serde_json::from_str(&line)
            .with_context(|| format!("audit line {number}: not JSON"))?;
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
        let mut body = entry;
        let declared = body
            .as_object_mut()
            .and_then(|o| o.remove("hash"))
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        if version == MacVersion::FullEntry {
            body.sort_all_objects();
        }
        let expected = hash(format!("{}|{}", head.hash, canonical(&body)).as_bytes());
        if expected != declared {
            bail!("audit line {number}: hash mismatch (line was modified)");
        }
        if let Some(key) = key
            && !verify_entry_mac(key, version, body)
        {
            bail!("audit line {number}: MAC mismatch (wrong key or tampered entry)");
        }
        head = AuditHead {
            seq,
            hash: declared,
            mac_version: version,
        };
    }
    let len = reader.into_inner().seek(SeekFrom::End(0))?;
    Ok((head, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean_tempdir() -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let root = std::fs::canonicalize(t.path()).unwrap();
        #[cfg(windows)]
        let root = t.path().to_path_buf();
        (t, root)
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
    fn append_authenticates_the_versioned_entry_body() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        let key = [0x42; 32];
        let mut audit = Audit::open(&path, Some(key.to_vec())).unwrap();
        let appended = audit
            .append("session", "tool", &json!({"n": 1}), true, &json!({}), 7)
            .unwrap();

        let mut body: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(body["mac_version"], 2);
        let fields = body.as_object_mut().unwrap();
        fields.remove("hash").unwrap();
        let declared_mac = fields.remove("mac").unwrap();
        body.sort_all_objects();
        let expected_mac = hmac_sha256(&key, format!("footnote.audit.v2\0{body}").as_bytes());
        assert_eq!(appended.mac.as_deref(), declared_mac.as_str());
        assert_eq!(declared_mac, expected_mac);
        assert_eq!(verify(&path, Some(&key)).unwrap().0, 1);
    }

    #[test]
    fn full_entry_mac_binds_every_field() {
        let key = [0x42; 32];
        let mut body = json!({
            "mac_version": 2, "seq": 1, "prev": GENESIS, "ts_ms": 100,
            "session": "session", "tool": "tool", "args_sha256": hash(b"args"),
            "ok": true, "result_sha256": hash(b"result"), "elapsed_ms": 7,
        });
        let mac = full_entry_mac(&key, &mut body);
        let mut signed = body.clone();
        signed["mac"] = json!(mac);
        assert!(verify_entry_mac(&key, MacVersion::FullEntry, signed));

        for (field, value) in [
            ("seq", json!(2)),
            ("prev", json!(hash(b"previous"))),
            ("ts_ms", json!(200)),
            ("session", json!("other session")),
            ("tool", json!("other tool")),
            ("args_sha256", json!(hash(b"other args"))),
            ("ok", json!(false)),
            ("result_sha256", json!(hash(b"other result"))),
            ("elapsed_ms", json!(8)),
            ("mac_version", json!(3)),
        ] {
            let mut changed = body.clone();
            changed[field] = value;
            assert_ne!(full_entry_mac(&key, &mut changed), mac, "{field}");
            changed["mac"] = json!(mac);
            assert!(
                !verify_entry_mac(&key, MacVersion::FullEntry, changed),
                "{field}"
            );
        }

        body.as_object_mut().unwrap().remove("mac_version");
        body["mac"] = json!(mac);
        assert!(!verify_entry_mac(&key, MacVersion::Legacy, body));
    }

    fn legacy_fixture(key: &[u8], seq: u64, prev: &str) -> String {
        let result_sha = hash(b"legacy result");
        let mut entry = json!({
            "seq": seq, "prev": prev, "ts_ms": 100, "session": "legacy session",
            "tool": "legacy tool", "args_sha256": hash(b"legacy args"), "ok": true,
            "result_sha256": result_sha, "elapsed_ms": 7,
            "mac": hmac_sha256(key, format!("{seq}|{result_sha}|{prev}").as_bytes()),
        });
        entry["hash"] = json!(hash(format!("{prev}|{entry}").as_bytes()));
        format!("{entry}\n")
    }

    #[test]
    fn versioned_chain_accepts_only_a_legacy_prefix() {
        let (_t, root) = clean_tempdir();
        let path = root.join("mixed.jsonl");
        let key = [0x42; 32];
        let legacy = legacy_fixture(&key, 1, GENESIS);
        std::fs::write(&path, &legacy).unwrap();
        assert_eq!(verify(&path, Some(&key)).unwrap().0, 1);
        let mut unkeyed = Audit::open(&path, None).unwrap();
        let mut audit = Audit::open(&path, Some(key.to_vec())).unwrap();
        let appended = audit
            .append("session", "tool", &json!({}), true, &json!({}), 1)
            .unwrap();
        assert_eq!(appended.seq, 2);

        let mixed = std::fs::read_to_string(&path).unwrap();
        assert!(mixed.starts_with(&legacy));
        let (count, head) = verify(&path, Some(&key)).unwrap();
        assert_eq!(count, 2);
        assert_eq!(verify(&path, None).unwrap(), (count, head.clone()));
        assert!(Audit::open(&path, None).is_err());
        assert!(
            unkeyed
                .append("session", "tool", &json!({}), true, &json!({}), 1)
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), mixed);
        drop((audit, unkeyed));

        std::fs::write(&path, format!("{mixed}{}", legacy_fixture(&key, 3, &head))).unwrap();
        for key in [Some(key.as_slice()), None] {
            let err = verify(&path, key).unwrap_err();
            assert!(
                err.to_string().contains("legacy entry after versioned MAC"),
                "{err:#}"
            );
        }
    }

    #[test]
    fn explicit_unknown_mac_versions_are_rejected() {
        let (_t, root) = clean_tempdir();
        let path = root.join("unknown.jsonl");
        for version in [json!(null), json!(1), json!(3), json!("2")] {
            // Version validation precedes hash and MAC validation.
            let entry = json!({"seq": 1, "prev": GENESIS, "mac_version": version});
            std::fs::write(&path, format!("{entry}\n")).unwrap();
            let err = verify(&path, None).unwrap_err();
            assert!(
                format!("{err:#}").contains("unsupported audit MAC version"),
                "{err:#}"
            );
        }
    }

    #[test]
    fn append_recovers_when_64k_tail_seek_lands_mid_utf8() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        let mut audit = Audit::open(&path, None).unwrap();

        // Start with ~8 KiB of 4-byte UTF-8 emojis so bytes ~370..8500 are multi-byte sequences.
        let emojis = "🚀".repeat(2048);
        let mut count = 1_u64;
        audit
            .append("s1", &emojis, &json!({}), true, &json!({}), 1)
            .unwrap();

        let filler = "x".repeat(4000);
        while std::fs::metadata(&path).unwrap().len() <= 65_536 {
            count += 1;
            audit
                .append("s1", &filler, &json!({}), true, &json!({}), 1)
                .unwrap();
        }

        // Adjust until `len - 65_536` falls on a UTF-8 continuation byte (0b10xx_xxxx).
        let mut pad = 1_usize;
        loop {
            let raw = std::fs::read(&path).unwrap();
            let cut = raw.len() - 65_536;
            if (raw[cut] & 0xC0) == 0x80 {
                break;
            }
            assert!(
                pad < 16,
                "failed to land cut offset {cut} inside UTF-8 continuation byte"
            );
            let tool = if cut < 512 {
                "x".repeat(1000)
            } else {
                let s = "a".repeat(pad);
                pad += 1;
                s
            };
            count += 1;
            audit
                .append("s1", &tool, &json!({}), true, &json!({}), 1)
                .unwrap();
        }

        let raw = std::fs::read(&path).unwrap();
        assert!(raw.len() > 65_536);
        assert_eq!(raw[raw.len() - 65_536] & 0xC0, 0x80);

        let appended = audit
            .append(
                "s1",
                "café_after_boundary",
                &json!({}),
                true,
                &json!({"ok": true}),
                2,
            )
            .unwrap();
        assert_eq!(appended.seq, count + 1);
        let (verified_count, verified_head) = verify(&path, None).unwrap();
        assert_eq!(verified_count, appended.seq);
        assert_eq!(verified_head, audit.head.hash);
    }

    #[test]
    fn append_handles_single_entry_larger_than_64kib() {
        let (_t, root) = clean_tempdir();
        let path = root.join("huge.jsonl");
        let mut audit = Audit::open(&path, None).unwrap();

        audit
            .append("s1", "small", &json!({}), true, &json!({}), 1)
            .unwrap();
        let huge = "é".repeat(40_000);
        audit
            .append("s1", &huge, &json!({}), true, &json!({}), 1)
            .unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > 65_536);

        let appended = audit
            .append("s1", "after_huge", &json!({}), true, &json!({}), 1)
            .unwrap();
        assert_eq!(appended.seq, 3);
        let (verified_count, verified_head) = verify(&path, None).unwrap();
        assert_eq!(verified_count, 3);
        assert_eq!(verified_head, audit.head.hash);
    }

    #[test]
    fn audit_paths_reject_symlinks_and_junctions() {
        let (_t, root) = clean_tempdir();
        let real_dir = root.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::write(real_dir.join("key.hex"), "a1".repeat(32)).unwrap();
        std::fs::write(real_dir.join("audit.jsonl"), "").unwrap();

        let link_dir_path = root.join("linked");
        assert!(link_dir(&real_dir, &link_dir_path));

        let err = verify(&link_dir_path.join("audit.jsonl"), None)
            .expect_err("verify must reject symlinked/junction parent");
        assert!(
            err.to_string().contains("symlinks/reparse points"),
            "{err:#}"
        );

        let err = Audit::open(&link_dir_path.join("audit.jsonl"), None)
            .err()
            .expect("Audit::open must reject symlinked/junction parent");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );

        let err = load_key(&link_dir_path.join("key.hex"))
            .expect_err("load_key must reject symlinked/junction parent");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );

        // Post-open swap for Audit::append.
        let swap_dir = root.join("swap");
        std::fs::create_dir_all(&swap_dir).unwrap();
        let mut audit = Audit::open(&swap_dir.join("audit.jsonl"), None).unwrap();
        audit
            .append("s1", "ok", &json!({}), true, &json!({}), 1)
            .unwrap();
        std::fs::remove_dir_all(&swap_dir).unwrap();
        assert!(link_dir(&real_dir, &swap_dir));
        let err = audit
            .append("s1", "after_swap", &json!({}), true, &json!({}), 1)
            .err()
            .expect("Audit::append must reject symlinked/junction path");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );
        remove_dir_link(&swap_dir);

        // Direct file symlinks (always created on Unix; best-effort without elevation on Windows).
        let file_dir = root.join("files");
        std::fs::create_dir_all(&file_dir).unwrap();
        let real_key = file_dir.join("real.key");
        std::fs::write(&real_key, "a1".repeat(32)).unwrap();
        let sym_key = file_dir.join("sym.key");
        let real_log = file_dir.join("real.jsonl");
        std::fs::write(&real_log, "").unwrap();
        let sym_log = file_dir.join("sym.jsonl");
        let file_links_ok = link_file(&real_key, &sym_key) && link_file(&real_log, &sym_log);
        #[cfg(unix)]
        assert!(file_links_ok, "Unix must support creating file symlinks");
        if file_links_ok {
            let err = verify(&sym_log, None).expect_err("verify must reject symlinked file");
            assert!(
                err.to_string().contains("symlinks/reparse points"),
                "{err:#}"
            );

            let err = load_key(&sym_key).expect_err("load_key must reject symlinked file");
            assert!(
                format!("{err:#}").contains("symlinks/reparse points"),
                "{err:#}"
            );
            let err = Audit::open(&sym_log, None)
                .err()
                .expect("Audit::open must reject symlinked file");
            assert!(
                format!("{err:#}").contains("symlinks/reparse points"),
                "{err:#}"
            );

            let swap_log = file_dir.join("swap.jsonl");
            let mut swap_audit = Audit::open(&swap_log, None).unwrap();
            swap_audit
                .append("s1", "ok", &json!({}), true, &json!({}), 1)
                .unwrap();
            std::fs::remove_file(&swap_log).unwrap();
            assert!(link_file(&real_log, &swap_log));
            let err = swap_audit
                .append("s1", "after_swap", &json!({}), true, &json!({}), 1)
                .err()
                .expect("Audit::append must reject symlinked file");
            assert!(
                format!("{err:#}").contains("symlinks/reparse points"),
                "{err:#}"
            );
        }

        remove_dir_link(&link_dir_path);
    }

    #[test]
    fn last_entry_returns_none_for_empty_or_whitespace_only_file() {
        let (_t, root) = clean_tempdir();
        let empty = root.join("empty.jsonl");
        std::fs::write(&empty, b"").unwrap();
        let mut f = File::open(&empty).unwrap();
        assert!(last_entry(&mut f).unwrap().is_none());

        let blanks = root.join("blanks.jsonl");
        std::fs::write(&blanks, b" \n\r\n\t\n").unwrap();
        let mut f = File::open(&blanks).unwrap();
        assert!(last_entry(&mut f).unwrap().is_none());
    }

    #[test]
    fn two_handles_interleaved_appends_stay_verified() {
        let (_t, root) = clean_tempdir();
        let plain_path = root.join("plain.jsonl");
        let mut a1 = Audit::open(&plain_path, None).unwrap();
        let mut a2 = Audit::open(&plain_path, None).unwrap();

        let e1 = a1
            .append("s1", "t1", &json!({"n": 1}), true, &json!({"ok": 1}), 1)
            .unwrap();
        let e2 = a2
            .append("s2", "t2", &json!({"n": 2}), true, &json!({"ok": 2}), 2)
            .unwrap();
        let e3 = a1
            .append("s1", "t3", &json!({"n": 3}), false, &json!({"err": 3}), 3)
            .unwrap();
        let e4 = a2
            .append("s2", "t4", &json!({"n": 4}), true, &json!({"ok": 4}), 4)
            .unwrap();
        assert_eq!([e1.seq, e2.seq, e3.seq, e4.seq], [1, 2, 3, 4]);
        let (count, head) = verify(&plain_path, None).unwrap();
        assert_eq!(count, 4);
        assert_eq!(head, a2.head.hash);

        // Interleaved appends with MAC key, including external append while handle is still on len 0.
        let mac_path = root.join("mac.jsonl");
        let key = vec![0x4b; 32];
        let mut b1 = Audit::open(&mac_path, Some(key.clone())).unwrap();
        let mut b2 = Audit::open(&mac_path, Some(key.clone())).unwrap();
        for round in 0..3_u64 {
            let first = b2
                .append(
                    "sb",
                    "tool_b",
                    &json!({"r": round}),
                    true,
                    &json!({"step": "b"}),
                    1,
                )
                .unwrap();
            let second = b1
                .append(
                    "sa",
                    "tool_a",
                    &json!({"r": round}),
                    true,
                    &json!({"step": "a"}),
                    1,
                )
                .unwrap();
            assert_eq!(first.seq, round * 2 + 1);
            assert_eq!(second.seq, round * 2 + 2);
            assert!(first.mac.is_some() && second.mac.is_some());
        }
        let (count, head) = verify(&mac_path, Some(&key)).unwrap();
        assert_eq!(count, 6);
        assert_eq!(head, b1.head.hash);
    }

    #[test]
    fn cached_append_releases_lock_between_calls_and_verifies() {
        let (_t, root) = clean_tempdir();
        let path = root.join("cached.jsonl");
        let key = vec![0x7c; 32];
        let mut audit = Audit::open(&path, Some(key.clone())).unwrap();
        assert_eq!(audit.known_len, Some(0));

        // Consecutive appends must release the exclusive OS lock so `verify` (`lock_shared`) succeeds between them,
        // and must keep tracking exact file length past 64 KiB without re-seeking.
        let payload = "x".repeat(16_384);
        for expected_seq in 1..=6_u64 {
            let res = audit
                .append(
                    "s1",
                    &payload,
                    &json!({"i": expected_seq}),
                    true,
                    &json!({"ok": expected_seq}),
                    1,
                )
                .unwrap();
            assert_eq!(res.seq, expected_seq);
            let disk_len = std::fs::metadata(&path).unwrap().len();
            assert_eq!(audit.known_len, Some(disk_len));
            let (count, head) = verify(&path, Some(&key)).unwrap();
            assert_eq!(count, expected_seq);
            assert_eq!(head, audit.head.hash);
        }
        assert!(std::fs::metadata(&path).unwrap().len() > 65_536);

        // External file removal resets cached handle + length and starts a clean fresh chain.
        std::fs::remove_file(&path).unwrap();
        let reset = audit
            .append("s1", "reopened", &json!({}), true, &json!({}), 1)
            .unwrap();
        assert_eq!(reset.seq, 1);
        let (count, head) = verify(&path, Some(&key)).unwrap();
        assert_eq!(count, 1);
        assert_eq!(head, audit.head.hash);
    }
}
