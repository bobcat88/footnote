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
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    fs::{File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

mod crypto;
mod segment;
#[cfg(test)]
mod tests;
mod verify;

pub use crypto::hmac_sha256;
use crypto::{
    FULL_ENTRY_MAC_VERSION, MacVersion, canonical_hash, chain_hash, hmac_key, insert_field,
    mac_of_encoded,
};
pub use verify::{VerifyReport, verify, verify_detailed};
use verify::{
    drop_torn_tail, ensure_trailing_newline, last_entry, torn_tail_offset, verify_prefix_locked,
};

/// Previous-hash value for the first entry in a log.
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

pub use crate::now_ms;

/// A per-server-run label, not a secret: it groups entries from one session.
#[must_use]
pub fn session_id() -> String {
    let seed = format!("{}|{}", std::process::id(), now_ms());
    hash(seed.as_bytes())[..16].to_string()
}

/// Load a MAC key. Accepts 64 hex characters or raw bytes of at least 32 bytes.
pub fn load_key(path: &Path) -> Result<Vec<u8>> {
    const MAX_KEY_BYTES: u64 = 1024;
    let leaf_meta = crate::no_links_leaf_meta(path)?
        .with_context(|| format!("stat MAC key {}", path.display()))?;
    if !leaf_meta.file_type().is_file() {
        bail!("MAC key {} must be a regular file", path.display());
    }
    let file = crate::state::open_regular_read(path)
        .with_context(|| format!("read MAC key {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("stat MAC key {}", path.display()))?;
    if !meta.is_file() {
        bail!("MAC key {} must be a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            eprintln!(
                "footnote: MAC key {} has overly permissive permissions ({:03o}); consider chmod 600",
                path.display(),
                mode & 0o777
            );
        }
    }
    let mut raw = zeroize::Zeroizing::new(Vec::new());
    if !crate::read_capped(file, MAX_KEY_BYTES, &mut raw)
        .with_context(|| format!("read MAC key {}", path.display()))?
    {
        bail!("MAC key {} exceeds {MAX_KEY_BYTES} bytes", path.display());
    }
    let trimmed = zeroize::Zeroizing::new(
        raw.iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace())
            .collect::<Vec<u8>>(),
    );
    let mut key = if trimmed.len() == 64 && trimmed.iter().all(u8::is_ascii_hexdigit) {
        let mut out = zeroize::Zeroizing::new(Vec::with_capacity(32));
        for pair in trimmed.chunks(2) {
            let s = std::str::from_utf8(pair).context("MAC key hex")?;
            out.push(u8::from_str_radix(s, 16).context("MAC key hex")?);
        }
        out
    } else {
        std::mem::take(&mut raw)
    };
    if key.len() < 32 {
        bail!(
            "MAC key must be at least 32 bytes (got {}); use 64 hex chars or raw bytes",
            key.len()
        );
    }
    Ok(std::mem::take(&mut *key))
}

/// The two payload hashes of one entry. Neither depends on the chain head, so a caller that serializes its appends
/// behind its own mutex computes them before taking it ([`Audit::prepare_entry_hashes`]).
pub struct PreparedHashes {
    args_sha256: String,
    result_sha256: String,
}

/// What the caller can quote back to a client to bind evidence to a log line.
pub struct Appended {
    pub seq: u64,
    pub result_sha256: String,
    pub mac: Option<String>,
}

/// Bounded classification of a failed MCP tool call for audit logging.
/// Contains no raw error text, arguments, paths, prompts, or secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    Validation,
    Configuration,
    Storage,
    Timeout,
    Internal,
    Unknown,
}

impl ErrorCategory {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Validation => "validation",
            Self::Configuration => "configuration",
            Self::Storage => "storage",
            Self::Timeout => "timeout",
            Self::Internal => "internal",
            Self::Unknown => "unknown",
        }
    }
}

impl Appended {
    #[must_use]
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
    /// Expanded once at `open`; `load_key` still decides how the raw bytes are read.
    /// Boxed: the expanded key is ~250 bytes and `Audit` sits in enums.
    key: Option<Box<ring::hmac::Key>>,
    head: AuditHead,
    file: Option<File>,
    known_len: Option<u64>,
    /// Age past which the next append seals the segment.
    rotate_after_ms: u64,
    /// Time of the open segment's first entry, read once per opened file.
    segment_start_ms: Option<u64>,
    #[cfg(unix)]
    known_id: Option<(u64, u64)>,
    #[cfg(windows)]
    known_id: Option<(u32, u32, u32)>,
    /// Test seam: the next append writes this many bytes, then fails.
    #[cfg(test)]
    fail_after: Option<usize>,
}

#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(windows)]
type FileId = (u32, u32, u32);

#[cfg(unix)]
fn file_id(file: &File) -> Option<FileId> {
    file.metadata().ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(windows)]
fn file_id(file: &File) -> Option<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is a plain Win32 struct of integers/timestamps
    // and `GetFileInformationByHandle` initializes it when it returns non-zero.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is an open `File` handle and `info` is a valid, aligned out-pointer.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    (ok != 0).then_some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

fn open_audit_options(create: bool) -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(create).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        if create {
            opts.mode(0o600);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts
}

fn verify_regular_handle(file: &File, path: &Path) -> Result<std::fs::Metadata> {
    let meta = file
        .metadata()
        .with_context(|| format!("stat audit log {}", path.display()))?;
    if crate::is_link_meta(&meta) {
        bail!(
            "symlinks/reparse points are not allowed: {}",
            path.display()
        );
    }
    if !meta.is_file() {
        bail!("audit log {} must be a regular file", path.display());
    }
    Ok(meta)
}

fn tighten_audit_permissions(path: &Path, meta: &std::fs::Metadata) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            crate::state::make_file_private(path)?;
        }
    }
    #[cfg(windows)]
    {
        let _ = meta;
        if crate::state::dir_needs_acl_restriction(path)? {
            crate::state::make_file_private(path)?;
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (path, meta);
    Ok(())
}

/// The log was replaced (a rotation by another process) between opening it and checking it.
#[derive(Debug)]
struct Swapped(PathBuf);

impl std::fmt::Display for Swapped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "audit log {} changed while opening", self.0.display())
    }
}

impl std::error::Error for Swapped {}

const MAX_OPEN_ATTEMPTS: u8 = 8;

fn open_audit_file(path: &Path) -> Result<File> {
    let file = match open_audit_options(true).open(path) {
        Ok(file) => file,
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            bail!(
                "symlinks/reparse points are not allowed: {}",
                path.display()
            );
        }
        Err(e) => return Err(e).with_context(|| format!("open audit log {}", path.display())),
    };
    let meta = verify_regular_handle(&file, path)?;
    #[cfg(any(unix, windows))]
    let id = file_id(&file);
    #[cfg(not(any(unix, windows)))]
    let id = None;
    if !path_matches_open_file(path, id)? {
        return Err(Swapped(path.to_path_buf()).into());
    }
    tighten_audit_permissions(path, &meta)?;
    Ok(file)
}

#[cfg(any(unix, windows))]
fn path_matches_open_file(path: &Path, known_id: Option<FileId>) -> Result<bool> {
    // The leaf id survives a swapped ancestor (a rename plus a link keeps the same inode / file index), so the full
    // `no_links` walk always runs, whatever the id comparison says.
    let meta = match crate::no_links_leaf_meta(path)? {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if crate::is_link_meta(&meta) {
        bail!(
            "symlinks/reparse points are not allowed: {}",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        Ok(known_id == Some((meta.dev(), meta.ino())))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Open the leaf itself (`FILE_FLAG_OPEN_REPARSE_POINT`) so a link is seen as a link, not followed.
        let probe = match OpenOptions::new()
            .read(true)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(probe) => probe,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(e).with_context(|| format!("probe audit log {}", path.display()));
            }
        };
        let probe_meta = probe
            .metadata()
            .with_context(|| format!("stat audit log {}", path.display()))?;
        if crate::is_link_meta(&probe_meta) {
            bail!(
                "symlinks/reparse points are not allowed: {}",
                path.display()
            );
        }
        Ok(known_id.is_some() && file_id(&probe) == known_id)
    }
}

#[cfg(not(any(unix, windows)))]
fn path_matches_open_file(path: &Path, _known_id: Option<()>) -> Result<bool> {
    let meta = match crate::no_links_leaf_meta(path)? {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if crate::is_link_meta(&meta) {
        bail!(
            "symlinks/reparse points are not allowed: {}",
            path.display()
        );
    }
    Ok(true)
}

struct AuditHead {
    seq: u64,
    /// `ts_ms` of the head entry.
    ts_ms: u64,
    hash: String,
    mac_version: MacVersion,
}

impl Default for AuditHead {
    fn default() -> Self {
        Self {
            seq: 0,
            ts_ms: 0,
            hash: GENESIS.to_string(),
            mac_version: MacVersion::Legacy,
        }
    }
}

use crate::state::FileUnlockGuard as UnlockGuard;

/// One log line, newline included, with its MAC and chain hash.
fn encode_entry(
    key: Option<&ring::hmac::Key>,
    prev: &str,
    entry: &Value,
) -> Result<(Vec<u8>, Option<String>, String)> {
    // Encoded once: the MAC and then the chain hash are spliced in where their keys sort.
    let mut payload = serde_json::to_vec(entry).context("serialize audit entry")?;
    let mac = match key {
        Some(key) => {
            let mac = mac_of_encoded(key, &payload);
            insert_field(&mut payload, ",\"mac_version\":", "mac", &mac)?;
            Some(mac)
        }
        None => None,
    };
    // Hash covers the previous link plus the entry body (mac included).
    let entry_hash = chain_hash(prev, &payload);
    let anchor = if mac.is_some() {
        ",\"mac\":"
    } else {
        ",\"ok\":"
    };
    insert_field(&mut payload, anchor, "hash", &entry_hash)?;
    payload.push(b'\n');
    Ok((payload, mac, entry_hash))
}

fn verify_and_prepare_existing(
    file: &mut File,
    path: &Path,
    key: Option<&[u8]>,
    meta: &std::fs::Metadata,
) -> Result<(AuditHead, u64)> {
    #[cfg(any(unix, windows))]
    let id = file_id(file);
    #[cfg(not(any(unix, windows)))]
    let id = None;
    // Single exclusive lock covering path identity check, read-only prefix
    // verification, MAC key enforcement, and only then torn-tail / newline
    // repair and permission tightening.
    file.lock()
        .with_context(|| format!("lock audit log {}", path.display()))?;
    let locked = UnlockGuard(file);
    if !path_matches_open_file(path, id)? {
        return Err(Swapped(path.to_path_buf()).into());
    }
    let torn_offset = torn_tail_offset(locked.0)?;
    let prefix_len = match torn_offset {
        Some(offset) => offset,
        None => locked.0.seek(SeekFrom::End(0))?,
    };
    let (head, _) = verify_prefix_locked(locked.0, prefix_len, key).with_context(|| {
        format!(
            "audit log {} does not verify; refusing to serve",
            path.display()
        )
    })?;
    if head.mac_version == MacVersion::FullEntry && key.is_none() {
        bail!("audit log {} requires a MAC key to append", path.display());
    }
    if let Some(offset) = torn_offset {
        drop_torn_tail(locked.0, offset, path)?;
    }
    ensure_trailing_newline(locked.0)?;
    tighten_audit_permissions(path, meta)?;
    let len = locked.0.seek(SeekFrom::End(0))?;
    Ok((head, len))
}

impl Audit {
    /// Drop the cached handle, so the next use reopens the path.
    fn forget_file(&mut self) {
        self.file = None;
        self.known_len = None;
        #[cfg(any(unix, windows))]
        {
            self.known_id = None;
        }
    }

    /// Open (or create) the log, verifying any existing chain first. A broken
    /// chain refuses to serve: an unaccountable session must not start.
    pub fn open(path: &Path, key: Option<Vec<u8>>) -> Result<Self> {
        let mut attempts = 1;
        loop {
            match Self::open_once(path, key.clone()) {
                Err(e) if e.is::<Swapped>() && attempts < MAX_OPEN_ATTEMPTS => attempts += 1,
                opened => {
                    if opened.is_ok() {
                        segment::prune_segments(path, now_ms(), crate::state::retention_ms());
                    }
                    return opened;
                }
            }
        }
    }

    fn open_once(path: &Path, key: Option<Vec<u8>>) -> Result<Self> {
        crate::no_links(path)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            crate::state::ensure_private_dir(parent)
                .with_context(|| format!("create audit directory {}", parent.display()))?;
        }
        let existing = match open_audit_options(false).open(path) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                bail!(
                    "symlinks/reparse points are not allowed: {}",
                    path.display()
                );
            }
            Err(e) => return Err(e).with_context(|| format!("open audit log {}", path.display())),
        };
        let (file, head, verified_len) = match existing {
            Some(mut file) => {
                let meta = verify_regular_handle(&file, path)?;
                let (head, verified_len) =
                    verify_and_prepare_existing(&mut file, path, key.as_deref(), &meta)?;
                (file, head, verified_len)
            }
            None => {
                let mut file = open_audit_file(path)?;
                let meta = file
                    .metadata()
                    .with_context(|| format!("stat audit log {}", path.display()))?;
                let (head, verified_len) =
                    verify_and_prepare_existing(&mut file, path, key.as_deref(), &meta)?;
                (file, head, verified_len)
            }
        };
        let meta = file
            .metadata()
            .with_context(|| format!("stat audit log {}", path.display()))?;
        let file_len = meta.len();
        let known_len = (file_len == verified_len).then_some(file_len);
        #[cfg(any(unix, windows))]
        let known_id = file_id(&file);
        Ok(Self {
            path: path.to_path_buf(),
            key: key.as_deref().map(|key| Box::new(hmac_key(key))),
            head,
            file: Some(file),
            known_len,
            rotate_after_ms: segment::SEGMENT_MS,
            segment_start_ms: None,
            #[cfg(any(unix, windows))]
            known_id,
            #[cfg(test)]
            fail_after: None,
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
        self.append_with_meta(
            session,
            tool,
            args,
            ok,
            result,
            elapsed_ms,
            env!("CARGO_PKG_VERSION"),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_with_meta(
        &mut self,
        session: &str,
        tool: &str,
        args: &Value,
        ok: bool,
        result: &Value,
        elapsed_ms: u64,
        engine_version: &str,
        error_category: Option<ErrorCategory>,
    ) -> Result<Appended> {
        // Neither hash depends on the chain head, so both run before the lock: large tool results no longer hold it.
        let hashes = Self::prepare_entry_hashes(args, result)?;
        self.append_prepared(
            session,
            tool,
            hashes,
            ok,
            elapsed_ms,
            engine_version,
            error_category,
        )
    }

    /// Hash one call's arguments and result, without the log.
    pub fn prepare_entry_hashes(args: &Value, result: &Value) -> Result<PreparedHashes> {
        Ok(PreparedHashes {
            args_sha256: canonical_hash(args)?,
            result_sha256: canonical_hash(result)?,
        })
    }

    /// Chain and write an entry from hashes made by [`Self::prepare_entry_hashes`]. The head is read, linked and
    /// appended under one exclusive file lock.
    #[allow(clippy::too_many_arguments)]
    pub fn append_prepared(
        &mut self,
        session: &str,
        tool: &str,
        hashes: PreparedHashes,
        ok: bool,
        elapsed_ms: u64,
        engine_version: &str,
        error_category: Option<ErrorCategory>,
    ) -> Result<Appended> {
        let PreparedHashes {
            args_sha256,
            result_sha256,
        } = hashes;
        // Several processes share one log (an MCP server per agent session). Under an exclusive lock, continue from the line that is
        // really last, not from the one this process saw: otherwise two sessions both write the next number and the chain forks.
        // The `no_links` walk runs when the log is (re)opened below, and `path_matches_open_file` verifies under `file.lock()`
        // so a rotation or swap before or while waiting for the lock is detected before appending.
        let mut attempts = 0_u8;
        let mut sealed = false;
        let locked = loop {
            attempts += 1;
            if attempts > MAX_OPEN_ATTEMPTS {
                bail!(
                    "audit log {} changed repeatedly under lock",
                    self.path.display()
                );
            }
            if self.file.is_none() {
                crate::no_links(&self.path)?;
                let file = match open_audit_file(&self.path) {
                    Err(e) if e.is::<Swapped>() => continue,
                    file => file?,
                };
                #[cfg(any(unix, windows))]
                {
                    self.known_id = file_id(&file);
                }
                self.known_len = None;
                self.segment_start_ms = None;
                self.file = Some(file);
            }
            let file = self
                .file
                .as_mut()
                .context("cached audit file handle missing")?;
            file.lock()
                .with_context(|| format!("lock audit log {}", self.path.display()))?;
            let guard = UnlockGuard(file);
            if !path_matches_open_file(&self.path, self.known_id)? {
                drop(guard);
                self.forget_file();
                continue;
            }
            let cur_len = guard.0.seek(SeekFrom::End(0))?;
            if self.known_len != Some(cur_len) {
                self.known_len = None;
                // Another session may have been killed mid-write since this log was opened.
                if let Some(offset) = torn_tail_offset(guard.0)? {
                    drop_torn_tail(guard.0, offset, &self.path)?;
                }
                ensure_trailing_newline(guard.0)?;
                self.head = last_entry(guard.0, self.key.as_deref())?.unwrap_or_default();
            }
            if self.head.mac_version == MacVersion::FullEntry && self.key.is_none() {
                bail!(
                    "audit log {} requires a MAC key to append",
                    self.path.display()
                );
            }
            if self.head.seq > 1 && !sealed {
                if self.segment_start_ms.is_none() {
                    self.segment_start_ms = segment::start_ms(guard.0)?;
                }
                let due = self
                    .segment_start_ms
                    .is_some_and(|start| now_ms().saturating_sub(start) >= self.rotate_after_ms);
                if due {
                    match segment::seal(guard.0, &self.path, &self.head, self.key.as_deref()) {
                        Ok(()) => {
                            sealed = true;
                            drop(guard);
                            self.forget_file();
                            segment::prune_segments(
                                &self.path,
                                now_ms(),
                                crate::state::retention_ms(),
                            );
                            continue;
                        }
                        // Retention is housekeeping: the call is still logged, in the old segment.
                        Err(e) => {
                            eprintln!("footnote: audit log not rotated: {e:#}");
                            self.rotate_after_ms = u64::MAX;
                        }
                    }
                }
            }
            break guard;
        };
        // Everything below depends on the head read under the lock, so it stays inside it.
        let seq = self.head.seq + 1;
        let ts_ms = now_ms();
        let mut entry = json!({
            "seq": seq,
            "ts_ms": ts_ms,
            "session": session,
            "tool": tool,
            "args_sha256": args_sha256,
            "ok": ok,
            "result_sha256": result_sha256,
            "elapsed_ms": elapsed_ms,
            "engine_version": engine_version,
            "prev": self.head.hash,
        });
        if !ok {
            entry["error_category"] =
                json!(error_category.unwrap_or(ErrorCategory::Unknown).as_str());
        }
        if self.key.is_some() {
            entry["mac_version"] = json!(FULL_ENTRY_MAC_VERSION);
        }
        let (payload, mac, entry_hash) =
            encode_entry(self.key.as_deref(), &self.head.hash, &entry)?;
        self.known_len = None;
        // Not opened for append (Windows refuses `set_len` on such a handle), so land at the end explicitly.
        let cur_len = locked.0.seek(SeekFrom::End(0))?;
        #[cfg(test)]
        let cut = self.fail_after.take();
        let written = (|| {
            #[cfg(test)]
            if let Some(n) = cut {
                locked.0.write_all(&payload[..n.min(payload.len())])?;
                return Err(std::io::Error::other("injected write failure"));
            }
            locked.0.write_all(&payload)?;
            locked.0.flush()
        })();
        if let Err(err) = written {
            // A partial line would make the next append and every `open` fail. Cut it
            // back while the lock is still held; best effort, the original error wins.
            // lint-ignore: let-underscore-write - best-effort rollback after write failure; original error wins
            let _ = locked.0.set_len(cur_len);
            return Err(err.into());
        }

        self.head = AuditHead {
            seq,
            ts_ms,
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

#[cfg(test)]
mod open_once_regression_tests {
    use super::*;

    #[test]
    fn concurrent_open_on_missing_log_verifies_and_chains_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.jsonl");
        let key = vec![0x61; 32];
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                let key = key.clone();
                std::thread::spawn(move || {
                    let mut audit = Audit::open(&path, Some(key)).unwrap();
                    audit
                        .append(
                            &format!("s{i}"),
                            "tool",
                            &json!({"i": i}),
                            true,
                            &json!({}),
                            1,
                        )
                        .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(verify(&path, Some(&key)).unwrap().0, 8);
    }
}
