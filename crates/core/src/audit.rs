//! Append-only, hash-chained audit log for MCP tool calls.
//!
//! Each line names the previous line's hash. With a MAC key, new entries bind
//! the full entry body and previous link to the key. Legacy entries bind only
//! `seq | result_sha256 | prev` and can form a prefix of a versioned chain.
//! Keep the key private and pin a verified head separately to detect truncation.
//! Argument text is stored only as a hash because queries can be sensitive.
use crate::{Sha256, hash};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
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
    let file = File::open(path).with_context(|| format!("read MAC key {}", path.display()))?;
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
    file.take(MAX_KEY_BYTES + 1)
        .read_to_end(&mut raw)
        .with_context(|| format!("read MAC key {}", path.display()))?;
    if raw.len() as u64 > MAX_KEY_BYTES {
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

/// HMAC-SHA256 (RFC 2104) over `ring`, which hashes keys longer than the 64-byte block first.
#[must_use]
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    crate::hex_lower(ring::hmac::sign(&key, data).as_ref())
}

/// Compact JSON encoding. Maps are key-sorted by default in `serde_json`.
#[cfg(test)]
fn canonical(value: &Value) -> String {
    value.to_string()
}

/// SHA-256 of `canonical(value)`, streamed: same bytes, no intermediate `String`.
fn canonical_hash(value: &Value) -> Result<String> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(&mut hasher, value).context("serialize audit value")?;
    Ok(crate::hex_lower(&hasher.finalize()))
}

/// The chain link of an encoded entry: SHA-256 of `"{prev}|{encoded}"`.
fn chain_hash(prev: &str, encoded: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev);
    hasher.update(b"|");
    hasher.update(encoded);
    crate::hex_lower(&hasher.finalize())
}

/// The chain link: SHA-256 of `"{prev}|{canonical(entry)}"`.
fn entry_hash(prev: &str, entry: &Value) -> Result<String> {
    let buf = serde_json::to_vec(entry).context("serialize audit entry")?;
    Ok(chain_hash(prev, &buf))
}

fn hmac_key(key: &[u8]) -> ring::hmac::Key {
    ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key)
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

/// The v2 MAC of an encoded entry body.
fn mac_of_encoded(key: &ring::hmac::Key, encoded: &[u8]) -> String {
    let mut ctx = ring::hmac::Context::with_key(key);
    ctx.update(b"footnote.audit.v2\0");
    ctx.update(encoded);
    crate::hex_lower(ctx.sign().as_ref())
}

/// The entry body includes `prev` and `mac_version` and excludes `mac` and `hash`. Maps are key-sorted (`serde_json`
/// without `preserve_order`), so encoding is canonical.
fn full_entry_mac(key: &ring::hmac::Key, body: &Value) -> Result<String> {
    let buf = serde_json::to_vec(body).context("serialize audit entry for MAC")?;
    Ok(mac_of_encoded(key, &buf))
}

/// Add `"name":"<hex>"` to an encoded object, before the key `anchor` (given as `,"key":`) that sorts after `name`.
/// Quotes inside string values are escaped, so `anchor` can only match a key.
fn insert_field(encoded: &mut Vec<u8>, anchor: &str, name: &str, hex: &str) -> Result<()> {
    let at = encoded
        .windows(anchor.len())
        .position(|w| w == anchor.as_bytes())
        .context("audit entry layout")?;
    encoded.splice(at..at, format!(",\"{name}\":\"{hex}\"").into_bytes());
    Ok(())
}

/// `body` excludes `hash`, and its version and chain fields have been checked.
fn verify_entry_mac(key: &ring::hmac::Key, version: MacVersion, mut body: Value) -> bool {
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
            let tag = ring::hmac::sign(key, format!("{seq}|{result_sha}|{prev}").as_bytes());
            crate::hex_lower(tag.as_ref())
        }
        // Fails closed: an entry that cannot be serialized does not verify.
        MacVersion::FullEntry => match full_entry_mac(key, &body) {
            Ok(mac) => mac,
            Err(_) => return false,
        },
    };
    constant_time_eq::constant_time_eq(declared.as_bytes(), expected.as_bytes())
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
        bail!("audit log {} changed while opening", path.display());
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

use crate::state::FileUnlockGuard as UnlockGuard;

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
        bail!("audit log {} changed while opening", path.display());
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
    /// Open (or create) the log, verifying any existing chain first. A broken
    /// chain refuses to serve: an unaccountable session must not start.
    pub fn open(path: &Path, key: Option<Vec<u8>>) -> Result<Self> {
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
                if meta.len() == 0 {
                    (file, AuditHead::default(), 0)
                } else {
                    let (head, verified_len) =
                        verify_and_prepare_existing(&mut file, path, key.as_deref(), &meta)?;
                    (file, head, verified_len)
                }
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
        let locked = loop {
            attempts += 1;
            if attempts > 8 {
                bail!(
                    "audit log {} changed repeatedly under lock",
                    self.path.display()
                );
            }
            if self.file.is_none() {
                crate::no_links(&self.path)?;
                let file = open_audit_file(&self.path)?;
                #[cfg(any(unix, windows))]
                {
                    self.known_id = file_id(&file);
                }
                self.known_len = None;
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
                self.file = None;
                self.known_len = None;
                #[cfg(any(unix, windows))]
                {
                    self.known_id = None;
                }
                continue;
            }
            break guard;
        };
        let cur_len = locked.0.seek(SeekFrom::End(0))?;
        if self.known_len != Some(cur_len) {
            self.known_len = None;
            // Another session may have been killed mid-write since this log was opened.
            if let Some(offset) = torn_tail_offset(locked.0)? {
                drop_torn_tail(locked.0, offset, &self.path)?;
            }
            ensure_trailing_newline(locked.0)?;
            self.head = last_entry(locked.0, self.key.as_deref())?.unwrap_or_default();
        }
        if self.head.mac_version == MacVersion::FullEntry && self.key.is_none() {
            bail!(
                "audit log {} requires a MAC key to append",
                self.path.display()
            );
        }
        // Everything below depends on the head read under the lock, so it stays inside it.
        let seq = self.head.seq + 1;
        let mut entry = json!({
            "seq": seq,
            "ts_ms": now_ms(),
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
        // Encoded once: the MAC and then the chain hash are spliced in where their keys sort.
        let mut payload = serde_json::to_vec(&entry).context("serialize audit entry")?;
        let mac = match &self.key {
            Some(key) => {
                let mac = mac_of_encoded(key, &payload);
                insert_field(&mut payload, ",\"mac_version\":", "mac", &mac)?;
                Some(mac)
            }
            None => None,
        };
        // Hash covers the previous link plus the entry body (mac included).
        let entry_hash = chain_hash(&self.head.hash, &payload);
        let anchor = if mac.is_some() {
            ",\"mac\":"
        } else {
            ",\"ok\":"
        };
        insert_field(&mut payload, anchor, "hash", &entry_hash)?;
        payload.push(b'\n');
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

/// Offset where an unterminated final line starts, if that line is not a complete JSON
/// value: the leftover of a write that a crash or a full disk cut short. A final line
/// that parses is kept, and a complete (newline-terminated) bad line is never reported
/// here, so tampering still fails `verify`.
fn torn_tail_offset(file: &mut File) -> Result<Option<u64>> {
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
        let remaining_cap = (MAX_LINE_BYTES as u64).saturating_sub(scanned);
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
fn drop_torn_tail(file: &mut File, offset: u64, path: &Path) -> Result<()> {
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
fn ensure_trailing_newline(file: &mut File) -> Result<()> {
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
fn last_entry(file: &mut File, key: Option<&ring::hmac::Key>) -> Result<Option<AuditHead>> {
    let len = file.seek(SeekFrom::End(0))?;
    if len == 0 {
        return Ok(None);
    }
    let cap = MAX_LINE_BYTES as u64 + 1;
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
    if seq == 0 {
        bail!("last audit line: seq must be at least 1");
    }
    let declared_hash = declared_hash.to_string();
    let prev = prev.to_string();
    let label = || "last audit line".to_string();
    let hash = verify_entry_body(entry, &prev, declared_hash, version, key, &label)?;
    Ok(Some(AuditHead {
        seq,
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

/// Recompute the chain like [`verify`], and count the entries whose MAC authenticates only part of the entry.
pub fn verify_detailed(path: &Path, key: Option<&[u8]>) -> Result<VerifyReport> {
    let (head, _, legacy_partial) = verify_inner(path, key)?;
    Ok(VerifyReport {
        entries: usize::try_from(head.seq).context("audit entry count")?,
        last_hash: head.hash,
        legacy_partial,
    })
}

fn verify_inner(path: &Path, key: Option<&[u8]>) -> Result<(AuditHead, u64, usize)> {
    crate::no_links(path)?;
    let mut file =
        File::open(path).with_context(|| format!("open audit log {}", path.display()))?;
    // Appends hold an exclusive lock; on Windows that lock is mandatory, so reading during another session's append failed and a
    // server starting at that moment refused to serve (#167). A shared lock waits for the append to finish, then reads whole lines.
    file.lock_shared()
        .with_context(|| format!("lock audit log {}", path.display()))?;
    let _guard = UnlockGuard(&mut file);
    verify_inner_locked(_guard.0, key)
}

fn verify_inner_locked(file: &mut File, key: Option<&[u8]>) -> Result<(AuditHead, u64, usize)> {
    file.seek(SeekFrom::Start(0))?;
    let (head, legacy_partial) = verify_reader_locked(&mut *file, key)?;
    let len = file.seek(SeekFrom::End(0))?;
    Ok((head, len, legacy_partial))
}

fn verify_prefix_locked(
    file: &mut File,
    prefix_len: u64,
    key: Option<&[u8]>,
) -> Result<(AuditHead, usize)> {
    file.seek(SeekFrom::Start(0))?;
    verify_reader_locked((&mut *file).take(prefix_len), key)
}

fn verify_reader_locked<R: Read>(input: R, key: Option<&[u8]>) -> Result<(AuditHead, usize)> {
    let key = key.map(hmac_key);
    let mut head = AuditHead::default();
    let mut reader = BufReader::new(input);
    // One buffer for every line. Reading raw bytes first avoids failing with UTF-8 errors when
    // a multi-byte code point straddles MAX_LINE_BYTES + 1.
    let mut buf = Vec::new();
    let mut number = 0_usize;
    let mut legacy_partial = 0_usize;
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
        if buf.len() > MAX_LINE_BYTES {
            bail!("audit line {number}: exceeds {MAX_LINE_BYTES} bytes");
        }
        let line = std::str::from_utf8(&buf)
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
        let label = || format!("audit line {number}");
        let hash = verify_entry_body(entry, &head.hash, declared, version, key.as_ref(), &label)?;
        if key.is_some() && version == MacVersion::Legacy {
            legacy_partial += 1;
        }
        head = AuditHead {
            seq,
            hash,
            mac_version: version,
        };
    }
    Ok((head, legacy_partial))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appended_lines_are_canonical_json() {
        let (_t, root) = clean_tempdir();
        for (name, key) in [("keyed", Some(vec![7_u8; 32])), ("plain", None)] {
            let path = root.join(name);
            let mut audit = Audit::open(&path, key.clone()).unwrap();
            let odd = ",\"ok\":,\"mac\":,\"mac_version\":";
            for ok in [true, false] {
                audit
                    .append(odd, odd, &json!({}), ok, &json!({}), 1)
                    .unwrap();
            }
            for line in std::fs::read_to_string(&path).unwrap().lines() {
                let parsed: Value = serde_json::from_str(line).unwrap();
                assert_eq!(parsed.to_string(), line);
            }
            assert_eq!(verify(&path, key.as_deref()).unwrap().0, 2);
        }
    }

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
        let mac = full_entry_mac(&hmac_key(&key), &body).unwrap();
        let mut signed = body.clone();
        signed["mac"] = json!(mac);
        assert!(verify_entry_mac(
            &hmac_key(&key),
            MacVersion::FullEntry,
            signed
        ));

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
            assert_ne!(
                full_entry_mac(&hmac_key(&key), &changed).unwrap(),
                mac,
                "{field}"
            );
            changed["mac"] = json!(mac);
            assert!(
                !verify_entry_mac(&hmac_key(&key), MacVersion::FullEntry, changed),
                "{field}"
            );
        }

        body.as_object_mut().unwrap().remove("mac_version");
        body["mac"] = json!(mac);
        assert!(!verify_entry_mac(&hmac_key(&key), MacVersion::Legacy, body));
    }

    /// RFC 4231 section 4 test cases 1-4, 6 and 7 (case 5 is a truncated tag); cases 6 and 7 use a 131-byte key, so
    /// the key is hashed first.
    #[test]
    fn hmac_sha256_matches_rfc_4231() {
        let cases: [(Vec<u8>, Vec<u8>, &str); 6] = [
            (
                vec![0x0b; 20],
                b"Hi There".to_vec(),
                "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
            ),
            (
                b"Jefe".to_vec(),
                b"what do ya want for nothing?".to_vec(),
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
            (
                vec![0xaa; 20],
                vec![0xdd; 50],
                "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe",
            ),
            (
                (1..=25).collect(),
                vec![0xcd; 50],
                "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b",
            ),
            (
                vec![0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First".to_vec(),
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
            ),
            (
                vec![0xaa; 131],
                b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.".to_vec(),
                "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2",
            ),
        ];
        for (i, (key, data, expected)) in cases.iter().enumerate() {
            assert_eq!(hmac_sha256(key, data), *expected, "case {i}");
        }
        // Case 5: the RFC only publishes the first 128 bits.
        let truncated = hmac_sha256(&[0x0c; 20], b"Test With Truncation");
        assert_eq!(&truncated[..32], "a3b6167473100ee06e0c796c2955552b");
    }

    /// Keys just under, at and just over the 64-byte block size take different paths in a hand-rolled HMAC.
    #[test]
    fn hmac_sha256_block_size_boundary_keys() {
        for (len, expected) in [
            (
                63,
                "171c259ec4b523e14ae60dbe1998ede82435a5c0797b99fb432194be784ae567",
            ),
            (
                64,
                "0311bd4b10365a43f7a6173c410c6652e7fd5c78c73f0ee5999803b665889953",
            ),
            (
                65,
                "64856a62ee8b2653143c2de156faf481fad82106b7e02c1d22fd1a77f4bcb076",
            ),
        ] {
            assert_eq!(
                hmac_sha256(&vec![0x07; len], b"boundary"),
                expected,
                "{len}"
            );
        }
        // The empty key is legal for HMAC and must not panic.
        assert_eq!(hmac_sha256(b"", b"").len(), 64);
    }

    /// Golden values computed with Python `hmac`/`hashlib`, for the exact bytes `append` MACs and chains.
    #[test]
    fn audit_chain_entry_golden_values() {
        let key = [0x42; 32];
        let mut body = json!({
            "mac_version": 2, "seq": 1, "prev": GENESIS, "ts_ms": 100,
            "session": "session", "tool": "tool", "args_sha256": hash(b"args"),
            "ok": true, "result_sha256": hash(b"result"), "elapsed_ms": 7,
        });
        let mac = full_entry_mac(&hmac_key(&key), &body).unwrap();
        assert_eq!(
            mac,
            "0a3d11da663dc54f8b7c970c5d0fa4eccc490fa1015cc9a83103d51733d7fe7e"
        );
        body["mac"] = json!(mac);
        body.sort_all_objects();
        assert_eq!(
            hash(format!("{GENESIS}|{}", canonical(&body)).as_bytes()),
            "91e62eebb81c0b9bf45a803da68da44cd0a540f44b3161597b44e2c1eb6acc7d"
        );

        let line = legacy_fixture(&key, 1, GENESIS);
        let legacy: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            legacy["mac"],
            "a32ebd2d3ad73abfc5665187dff4be32db34b2ab83a70089ef8714e5ae8c701a"
        );
        assert_eq!(
            legacy["hash"],
            "015fff6f928e86a7496e64eb4db77f7497ca666d4e8053e993f7049ad4d9b9f5"
        );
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

    /// #466: a legacy MAC does not cover `tool`, so an edit plus a recomputed hash chain still verifies. The report must
    /// say how many entries carry only that partial MAC.
    #[test]
    fn a_retooled_legacy_entry_is_reported_as_partial() {
        let (_t, root) = clean_tempdir();
        let path = root.join("legacy.jsonl");
        let key = [0x42; 32];
        let mut entry: Value = serde_json::from_str(&legacy_fixture(&key, 1, GENESIS)).unwrap();
        entry.as_object_mut().unwrap().remove("hash");
        entry["tool"] = json!("forged tool");
        entry["hash"] = json!(entry_hash(GENESIS, &entry).unwrap());
        std::fs::write(&path, format!("{entry}\n")).unwrap();

        let report = verify_detailed(&path, Some(&key)).unwrap();
        assert_eq!(report.entries, 1);
        assert_eq!(report.legacy_partial, 1);
        assert_eq!(verify_detailed(&path, None).unwrap().legacy_partial, 0);

        // A v2 entry edited and re-chained the same way still fails its MAC.
        let v2 = root.join("v2.jsonl");
        Audit::open(&v2, Some(key.to_vec()))
            .unwrap()
            .append("session", "tool", &json!({}), true, &json!({}), 1)
            .unwrap();
        assert_eq!(verify_detailed(&v2, Some(&key)).unwrap().legacy_partial, 0);
        let mut entry: Value =
            serde_json::from_str(std::fs::read_to_string(&v2).unwrap().trim()).unwrap();
        entry.as_object_mut().unwrap().remove("hash");
        entry["tool"] = json!("forged tool");
        entry.sort_all_objects();
        entry["hash"] = json!(entry_hash(GENESIS, &entry).unwrap());
        std::fs::write(&v2, format!("{entry}\n")).unwrap();
        let err = verify_detailed(&v2, Some(&key)).unwrap_err();
        assert!(err.to_string().contains("MAC mismatch"), "{err:#}");
    }

    #[test]
    fn audit_open_creates_private_file() {
        let (_t, root) = clean_tempdir();
        let parent = root.join("loose");
        std::fs::create_dir_all(&parent).unwrap();
        #[cfg(windows)]
        {
            let grant = std::process::Command::new("icacls")
                .arg(&parent)
                .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
                .output()
                .unwrap();
            assert!(grant.status.success(), "{grant:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = parent.join("audit.jsonl");
        let _audit = Audit::open(&path, None).unwrap();
        #[cfg(windows)]
        {
            let out = std::process::Command::new("icacls")
                .arg(&path)
                .output()
                .unwrap();
            let listing = String::from_utf8_lossy(&out.stdout).to_lowercase();
            assert!(
                !listing.contains("(i)"),
                "inherited ACE survived: {listing}"
            );
            assert!(
                !listing.contains("everyone"),
                "Everyone survived: {listing}"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn audit_append_verifies_last_entry_on_tamper() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        let key = vec![0x42; 32];
        let mut audit = Audit::open(&path, Some(key)).unwrap();
        audit
            .append("s1", "tool_ok", &json!({}), true, &json!({}), 1)
            .unwrap();

        let original = std::fs::read_to_string(&path).unwrap();
        let mut tampered: Value = serde_json::from_str(original.trim()).unwrap();
        tampered["tool"] = json!("tampered_tool_name");
        std::fs::write(&path, format!("{tampered}\n")).unwrap();

        let err = audit
            .append("s1", "next", &json!({}), true, &json!({}), 1)
            .err()
            .expect("append must reject tampered last entry when file length changed");
        assert!(
            format!("{err:#}").contains("mismatch"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn torn_tail_offset_rejects_line_exceeding_max_line_bytes() {
        let (_t, root) = clean_tempdir();
        let path = root.join("giant_torn.jsonl");
        let mut file = File::create(&path).unwrap();
        let chunk = vec![b'x'; 65_536];
        for _ in 0..65 {
            file.write_all(&chunk).unwrap();
        }
        file.flush().unwrap();
        drop(file);

        let mut file = File::open(&path).unwrap();
        let res = torn_tail_offset(&mut file);
        assert!(
            res.is_err(),
            "torn_tail_offset must fail when unterminated tail exceeds MAX_LINE_BYTES"
        );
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
    fn append_rejects_log_replaced_by_link_to_the_same_file() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        let moved = root.join("moved.jsonl");
        let mut audit = Audit::open(&path, None).unwrap();
        audit
            .append("s", "one", &json!({}), true, &json!({}), 1)
            .unwrap();
        // The link names the very file the cached handle holds, so identity alone would accept it.
        std::fs::rename(&path, &moved).unwrap();
        if !link_file(&moved, &path) {
            return; // no symlink right (Windows without elevation)
        }
        let err = audit
            .append("s", "two", &json!({}), true, &json!({}), 1)
            .err()
            .expect("append must refuse a log that is now a link");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );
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

    fn put(audit: &mut Audit) -> Result<Appended> {
        audit.append("s", "t", &json!({}), true, &json!({}), 1)
    }

    #[test]
    fn a_torn_append_is_truncated_and_the_next_one_succeeds() {
        let (_t, root) = clean_tempdir();
        let path = root.join("a.jsonl");
        let mut audit = Audit::open(&path, Some(b"k".to_vec())).unwrap();
        assert_eq!(put(&mut audit).unwrap().seq, 1);
        let good = std::fs::read(&path).unwrap();
        audit.fail_after = Some(40);
        assert!(put(&mut audit).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), good, "partial line removed");
        assert_eq!(put(&mut audit).unwrap().seq, 2);
        assert_eq!(verify(&path, Some(b"k")).unwrap().0, 2);
        // A fresh handle opens cleanly too.
        let mut again = Audit::open(&path, Some(b"k".to_vec())).unwrap();
        assert_eq!(put(&mut again).unwrap().seq, 3);
    }

    #[test]
    fn an_unterminated_final_line_is_dropped_on_open_but_a_bad_line_still_fails() {
        let (_t, root) = clean_tempdir();
        let path = root.join("a.jsonl");
        let mut audit = Audit::open(&path, None).unwrap();
        put(&mut audit).unwrap();
        let good = std::fs::read(&path).unwrap();
        // Killed mid-write: a partial line, no newline.
        let mut torn = good.clone();
        torn.extend_from_slice(b"{\"seq\":2,\"ts_ms\":1");
        std::fs::write(&path, &torn).unwrap();
        // The running handle recovers on its next append (another file length).
        assert_eq!(put(&mut audit).unwrap().seq, 2);
        assert_eq!(verify(&path, None).unwrap().0, 2);
        // A fresh open recovers it as well.
        std::fs::write(&path, &torn).unwrap();
        let mut fresh = Audit::open(&path, None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), good);
        assert_eq!(put(&mut fresh).unwrap().seq, 2);
        // A complete line that is not JSON is tampering: never dropped.
        let mut bad = good;
        bad.extend_from_slice(
            b"garbage
",
        );
        std::fs::write(&path, &bad).unwrap();
        assert!(Audit::open(&path, None).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bad);
    }

    #[test]
    fn append_refuses_an_ancestor_swap_that_keeps_the_leaf_identity() {
        let (_t, root) = clean_tempdir();
        let swap_dir = root.join("swap");
        std::fs::create_dir_all(&swap_dir).unwrap();
        let mut audit = Audit::open(&swap_dir.join("audit.jsonl"), None).unwrap();
        audit
            .append("s1", "ok", &json!({}), true, &json!({}), 1)
            .unwrap();
        // The same file stays reachable under another directory (a rename keeps inode / file index), and the
        // original directory becomes a link to it: the leaf identity matches, only an ancestor changed.
        let moved = root.join("moved");
        std::fs::create_dir_all(&moved).unwrap();
        std::fs::hard_link(swap_dir.join("audit.jsonl"), moved.join("audit.jsonl")).unwrap();
        std::fs::remove_dir_all(&swap_dir).unwrap();
        assert!(link_dir(&moved, &swap_dir));
        let err = audit
            .append("s1", "after_swap", &json!({}), true, &json!({}), 1)
            .err()
            .expect("append must refuse a swapped ancestor even when the leaf id still matches");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );
        remove_dir_link(&swap_dir);
        assert_eq!(
            verify(&moved.join("audit.jsonl"), None).unwrap().0,
            1,
            "nothing may be appended through the link"
        );
    }

    #[test]
    fn last_entry_caps_its_window_and_rejects_seq_zero() {
        let (_t, root) = clean_tempdir();
        let big = root.join("big.jsonl");
        let mut bytes = b"{\"seq\":1}\n".to_vec();
        bytes.extend(std::iter::repeat_n(b'a', MAX_LINE_BYTES + 1024));
        std::fs::write(&big, &bytes).unwrap();
        let mut f = File::open(&big).unwrap();
        let err = last_entry(&mut f, None).err().expect("oversized tail");
        assert!(
            format!("{err:#}").contains("exceeds"),
            "an oversized tail must stop at the line cap: {err:#}"
        );

        let body = json!({
            "seq": 0, "ts_ms": 1, "session": "s", "tool": "t", "args_sha256": "a",
            "ok": true, "result_sha256": "r", "elapsed_ms": 1, "prev": GENESIS,
        });
        let mut entry = body.clone();
        entry["hash"] = json!(entry_hash(GENESIS, &body).unwrap());
        let zero = root.join("zero.jsonl");
        std::fs::write(&zero, format!("{entry}\n")).unwrap();
        let mut f = File::open(&zero).unwrap();
        let err = last_entry(&mut f, None).err().expect("seq 0 tail");
        assert!(format!("{err:#}").contains("seq"), "{err:#}");
    }

    #[test]
    fn last_entry_returns_none_for_empty_or_whitespace_only_file() {
        let (_t, root) = clean_tempdir();
        let empty = root.join("empty.jsonl");
        std::fs::write(&empty, b"").unwrap();
        let mut f = File::open(&empty).unwrap();
        assert!(last_entry(&mut f, None).unwrap().is_none());

        let blanks = root.join("blanks.jsonl");
        std::fs::write(&blanks, b" \n\r\n\t\n").unwrap();
        let mut f = File::open(&blanks).unwrap();
        assert!(last_entry(&mut f, None).unwrap().is_none());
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

    #[test]
    fn load_key_preserves_raw_whitespace_and_trims_hex() {
        let (_t, root) = clean_tempdir();

        let raw_path = root.join("raw.key");
        let mut raw_key = vec![0xab; 28];
        raw_key.extend_from_slice(&[0x09, 0x0a, 0x0d, 0x20]);
        assert_eq!(raw_key.len(), 32);
        std::fs::write(&raw_path, &raw_key).unwrap();
        assert_eq!(load_key(&raw_path).unwrap(), raw_key);

        let hex_path = root.join("hex.key");
        let hex_with_ws = format!("  {}\n\t{}\r\n", "ab".repeat(16), "cd".repeat(16));
        std::fs::write(&hex_path, hex_with_ws).unwrap();
        let mut expected_hex = vec![0xab; 16];
        expected_hex.extend_from_slice(&[0xcd; 16]);
        assert_eq!(load_key(&hex_path).unwrap(), expected_hex);
    }

    #[cfg(windows)]
    #[test]
    fn cached_append_detects_windows_rotation() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        let rotated = root.join("audit.jsonl.1");
        let key = vec![0x5a; 32];

        let mut first = Audit::open(&path, Some(key.clone())).unwrap();
        let e1 = first
            .append("s1", "tool_1", &json!({}), true, &json!({}), 1)
            .unwrap();
        assert_eq!(e1.seq, 1);

        std::fs::rename(&path, &rotated).unwrap();

        let mut second = Audit::open(&path, Some(key.clone())).unwrap();
        let e_new = second
            .append("s2", "tool_2", &json!({}), true, &json!({}), 1)
            .unwrap();
        assert_eq!(e_new.seq, 1);

        let e2 = first
            .append("s1", "tool_3", &json!({}), true, &json!({}), 1)
            .unwrap();
        assert_eq!(e2.seq, 2);

        let (rotated_count, _) = verify(&rotated, Some(&key)).unwrap();
        assert_eq!(rotated_count, 1);
        let (current_count, current_head) = verify(&path, Some(&key)).unwrap();
        assert_eq!(current_count, 2);
        assert_eq!(current_head, first.head.hash);
    }

    /// The streamed hashes must produce the exact bytes the former `String`-based formulas did, so logs written before and
    /// after the change form one verifiable chain.
    #[test]
    fn streamed_hashes_match_the_string_formulas() {
        let (_t, root) = clean_tempdir();
        let path = root.join("compat.jsonl");
        let key = [0x42; 32];

        // A versioned entry built with the former formulas, as an older binary wrote it.
        let mut old = json!({
            "mac_version": 2, "seq": 1, "prev": GENESIS, "ts_ms": 100, "session": "old",
            "tool": "tool", "args_sha256": hash(canonical(&json!({"q": "é"})).as_bytes()),
            "ok": true, "result_sha256": hash(canonical(&json!({"r": [1, 2]})).as_bytes()),
            "elapsed_ms": 7,
        });
        old.sort_all_objects();
        let mac = hmac_sha256(
            &key,
            format!("footnote.audit.v2\0{}", canonical(&old)).as_bytes(),
        );
        old["mac"] = json!(mac);
        old.sort_all_objects();
        old["hash"] = json!(hash(format!("{GENESIS}|{}", canonical(&old)).as_bytes()));
        std::fs::write(&path, format!("{}\n", canonical(&old))).unwrap();
        assert_eq!(verify(&path, Some(&key)).unwrap().0, 1);

        // A new append continues that chain and matches the former formulas byte for byte.
        let args = json!({"query": "naïve \u{1F600}", "n": [1, 2.5, null]});
        let result = json!({"text": "x".repeat(100_000), "nested": {"b": 1, "a": 2}});
        let mut audit = Audit::open(&path, Some(key.to_vec())).unwrap();
        let appended = audit
            .append("new", "tool", &args, true, &result, 9)
            .unwrap();
        assert_eq!(appended.seq, 2);
        assert_eq!(appended.result_sha256, hash(canonical(&result).as_bytes()));

        let text = std::fs::read_to_string(&path).unwrap();
        let line = text.lines().nth(1).unwrap();
        let entry: Value = serde_json::from_str(line).unwrap();
        assert_eq!(line, canonical(&entry));
        assert_eq!(entry["args_sha256"], hash(canonical(&args).as_bytes()));
        assert_eq!(entry["prev"], old["hash"]);
        let mut body = entry.clone();
        let object = body.as_object_mut().unwrap();
        let declared_hash = object.remove("hash").unwrap();
        assert_eq!(
            declared_hash,
            hash(format!("{}|{}", old["hash"].as_str().unwrap(), canonical(&body)).as_bytes())
        );
        let declared_mac = body.as_object_mut().unwrap().remove("mac").unwrap();
        assert_eq!(
            declared_mac,
            hmac_sha256(
                &key,
                format!("footnote.audit.v2\0{}", canonical(&body)).as_bytes()
            )
        );
        assert_eq!(appended.mac.as_deref(), declared_mac.as_str());
        assert_eq!(verify(&path, Some(&key)).unwrap().0, 2);
    }

    const CHILD_PATH: &str = "FOOTNOTE_AUDIT_TEST_CHILD_PATH";
    const CHILD_SESSION: &str = "FOOTNOTE_AUDIT_TEST_CHILD_SESSION";
    const PER_WRITER: u64 = 40;
    const CONCURRENT_KEY: [u8; 32] = [0x3c; 32];

    /// Writer loop shared by the threads and the child processes. Large results keep each writer busy hashing outside the
    /// lock while others append, which is the window a stale head would fork the chain in.
    fn concurrent_writer(path: &Path, session: &str) {
        let mut audit = Audit::open(path, Some(CONCURRENT_KEY.to_vec())).unwrap();
        let result = json!({"blob": "r".repeat(32_768)});
        for i in 0..PER_WRITER {
            audit
                .append(session, "tool", &json!({"i": i}), true, &result, i)
                .unwrap();
        }
    }

    /// Body of the child processes `concurrent_writers_keep_one_chain` spawns; a no-op in a normal test run.
    #[test]
    fn concurrent_writer_child() {
        if let (Ok(path), Ok(session)) = (std::env::var(CHILD_PATH), std::env::var(CHILD_SESSION)) {
            concurrent_writer(Path::new(&path), &session);
        }
    }

    #[test]
    fn concurrent_writers_keep_one_chain() {
        let (_t, root) = clean_tempdir();
        let path = root.join("concurrent.jsonl");
        let exe = std::env::current_exe().unwrap();
        let children: Vec<_> = (0..2)
            .map(|n| {
                std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "audit::tests::concurrent_writer_child",
                        "--quiet",
                    ])
                    .env(CHILD_PATH, &path)
                    .env(CHILD_SESSION, format!("process-{n}"))
                    .spawn()
                    .unwrap()
            })
            .collect();
        let threads: Vec<_> = (0..4)
            .map(|n| {
                let path = path.clone();
                std::thread::spawn(move || concurrent_writer(&path, &format!("thread-{n}")))
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        for mut child in children {
            assert!(child.wait().unwrap().success());
        }

        let writers = 6;
        let (count, _) = verify(&path, Some(&CONCURRENT_KEY)).unwrap();
        assert_eq!(count, writers * PER_WRITER);
        let text = std::fs::read_to_string(&path).unwrap();
        let mut per_session = std::collections::BTreeMap::<String, u64>::new();
        for line in text.lines() {
            let entry: Value = serde_json::from_str(line).unwrap();
            *per_session
                .entry(entry["session"].as_str().unwrap().to_string())
                .or_default() += 1;
        }
        assert_eq!(per_session.len(), 6);
        assert!(
            per_session.values().all(|&n| n == PER_WRITER),
            "{per_session:?}"
        );
    }

    #[test]
    fn load_key_rejects_oversized_file_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.key");
        std::fs::write(&big, vec![b'a'; 1025]).unwrap();
        let err = load_key(&big).unwrap_err();
        assert!(
            err.to_string().contains("1024"),
            "expected size limit error, got: {err}"
        );
        assert!(load_key(dir.path()).is_err());
    }

    #[test]
    fn verify_rejects_overlong_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let mut big = vec![b'x'; 4 * 1024 * 1024 + 16];
        big.push(b'\n');
        std::fs::write(&path, &big).unwrap();
        let err = verify(&path, None).unwrap_err();
        assert!(
            err.to_string().contains("exceeds"),
            "expected overlong line error, got: {err}"
        );

        // Multi-byte UTF-8 char straddling MAX_LINE_BYTES + 1 must still report the size error.
        let utf8_path = dir.path().join("audit_utf8.jsonl");
        let mut straddle = vec![b'x'; 4 * 1024 * 1024];
        straddle.extend_from_slice("é".as_bytes());
        straddle.push(b'\n');
        std::fs::write(&utf8_path, &straddle).unwrap();
        let utf8_err = verify(&utf8_path, None).unwrap_err();
        assert!(
            utf8_err.to_string().contains("exceeds"),
            "expected overlong line error on UTF-8 straddle, got: {utf8_err}"
        );
    }

    #[test]
    fn append_normalizes_valid_final_line_missing_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");

        let mut log = Audit::open(&path, None).unwrap();
        log.append("s1", "t1", &json!({}), true, &json!({}), 1)
            .unwrap();
        drop(log);

        // Strip trailing newline from a valid final JSON line.
        let content = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, content.trim_end_matches('\n')).unwrap();

        // Re-opening and appending must not glue the next entry onto the same line.
        let mut log = Audit::open(&path, None).unwrap();
        log.append("s1", "t2", &json!({}), true, &json!({}), 2)
            .unwrap();
        let (count, _) = verify(&path, None).unwrap();
        assert_eq!(count, 2);

        // Also cover an already-open handle whose file lost its trailing newline externally.
        let content = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, content.trim_end_matches('\n')).unwrap();
        log.append("s1", "t3", &json!({}), true, &json!({}), 3)
            .unwrap();
        let (count, _) = verify(&path, None).unwrap();
        assert_eq!(count, 3);
    }

    #[test]
    fn audit_open_preserves_disk_bytes_on_tampered_chain_with_torn_tail() {
        let (_t, root) = clean_tempdir();
        let path = root.join("tampered.jsonl");
        let mut audit = Audit::open(&path, None).unwrap();
        put(&mut audit).unwrap();
        drop(audit);

        let original = std::fs::read_to_string(&path).unwrap();
        let mut tampered: Value = serde_json::from_str(original.trim()).unwrap();
        tampered["tool"] = json!("forged");
        let mut bytes = format!("{tampered}\n").into_bytes();
        bytes.extend_from_slice(b"{\"seq\":2,\"partial");
        std::fs::write(&path, &bytes).unwrap();

        let err = Audit::open(&path, None)
            .err()
            .expect("tampered prefix must fail Audit::open");
        assert!(
            format!("{err:#}").contains("does not verify"),
            "unexpected error: {err:#}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "Audit::open must not truncate torn tail when prefix chain is tampered"
        );

        // Also cover a tampered valid-JSON final line missing its trailing newline.
        let no_nl = format!("{tampered}").into_bytes();
        std::fs::write(&path, &no_nl).unwrap();
        assert!(Audit::open(&path, None).is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            no_nl,
            "Audit::open must not append trailing newline when chain is tampered"
        );
    }

    #[test]
    fn audit_open_preserves_disk_bytes_on_wrong_mac_key_with_torn_tail() {
        let (_t, root) = clean_tempdir();
        let path = root.join("wrong_key.jsonl");
        let good_key = vec![0x42_u8; 32];
        let wrong_key = vec![0x99_u8; 32];
        let mut audit = Audit::open(&path, Some(good_key)).unwrap();
        put(&mut audit).unwrap();
        drop(audit);

        let valid = std::fs::read(&path).unwrap();
        let mut with_torn = valid.clone();
        with_torn.extend_from_slice(b"{\"seq\":2,\"partial");
        std::fs::write(&path, &with_torn).unwrap();

        let err = Audit::open(&path, Some(wrong_key.clone()))
            .err()
            .expect("wrong MAC key must fail Audit::open");
        assert!(
            format!("{err:#}").contains("MAC mismatch"),
            "unexpected error: {err:#}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            with_torn,
            "Audit::open must not truncate torn tail when MAC key is wrong"
        );

        // Also cover a valid v2 entry missing its trailing newline opened with wrong key.
        let no_nl = valid
            .strip_suffix(b"\n")
            .expect("entry ends with newline")
            .to_vec();
        std::fs::write(&path, &no_nl).unwrap();
        assert!(Audit::open(&path, Some(wrong_key)).is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            no_nl,
            "Audit::open must not append trailing newline when MAC key is wrong"
        );
    }

    #[test]
    fn audit_open_preserves_disk_bytes_on_missing_mac_key_with_torn_tail() {
        let (_t, root) = clean_tempdir();
        let path = root.join("missing_key.jsonl");
        let key = vec![0x42_u8; 32];
        let mut audit = Audit::open(&path, Some(key)).unwrap();
        put(&mut audit).unwrap();
        drop(audit);

        let valid = std::fs::read(&path).unwrap();
        let mut with_torn = valid.clone();
        with_torn.extend_from_slice(b"{\"seq\":2,\"partial");
        std::fs::write(&path, &with_torn).unwrap();

        let err = Audit::open(&path, None)
            .err()
            .expect("missing MAC key on v2 log must fail Audit::open");
        assert!(
            format!("{err:#}").contains("requires a MAC key"),
            "unexpected error: {err:#}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            with_torn,
            "Audit::open must not truncate torn tail when MAC key is missing on v2 log"
        );

        // Also cover a valid v2 entry missing its trailing newline opened without key.
        let no_nl = valid
            .strip_suffix(b"\n")
            .expect("entry ends with newline")
            .to_vec();
        std::fs::write(&path, &no_nl).unwrap();
        assert!(Audit::open(&path, None).is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            no_nl,
            "Audit::open must not append trailing newline when MAC key is missing on v2 log"
        );
    }

    #[test]
    fn audit_open_tightens_permissions_on_existing_loose_file() {
        let (_t, root) = clean_tempdir();
        let seed_path = root.join("seed.jsonl");
        let key = vec![0x42_u8; 32];
        let mut seed = Audit::open(&seed_path, Some(key.clone())).unwrap();
        put(&mut seed).unwrap();
        drop(seed);
        let valid_bytes = std::fs::read(&seed_path).unwrap();

        let parent = root.join("loose_existing");
        std::fs::create_dir_all(&parent).unwrap();
        #[cfg(windows)]
        {
            let grant = std::process::Command::new("icacls")
                .arg(&parent)
                .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
                .output()
                .unwrap();
            assert!(grant.status.success(), "{grant:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let path = parent.join("audit.jsonl");
        std::fs::write(&path, &valid_bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let before = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_ne!(before & 0o077, 0, "fixture must start loose");
        }
        #[cfg(windows)]
        {
            assert!(
                crate::state::dir_needs_acl_restriction(&path).unwrap(),
                "fixture must start with loose/inherited ACL"
            );
        }

        let mut reopened = Audit::open(&path, Some(key.clone())).unwrap();
        #[cfg(windows)]
        {
            assert!(
                !crate::state::dir_needs_acl_restriction(&path).unwrap(),
                "Audit::open must tighten ACL on pre-existing loose audit.jsonl"
            );
            let out = std::process::Command::new("icacls")
                .arg(&path)
                .output()
                .unwrap();
            let listing = String::from_utf8_lossy(&out.stdout).to_lowercase();
            assert!(
                !listing.contains("(i)"),
                "inherited ACE survived: {listing}"
            );
            assert!(
                !listing.contains("everyone"),
                "Everyone survived: {listing}"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(put(&mut reopened).unwrap().seq, 2);
        assert_eq!(verify(&path, Some(&key)).unwrap().0, 2);
    }

    #[test]
    fn open_audit_file_and_audit_open_reject_links_and_non_regular_targets() {
        let (_t, root) = clean_tempdir();
        let dir = root.join("subdir");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(
            open_audit_file(&dir).is_err(),
            "open_audit_file must reject a directory"
        );
        assert!(
            Audit::open(&dir, None).is_err(),
            "Audit::open must reject a directory"
        );

        // Directory junction / symlink ancestor must be rejected by open_audit_file directly.
        let real_dir = root.join("real_dir");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real_file = real_dir.join("audit.jsonl");
        std::fs::write(&real_file, b"").unwrap();
        let junc_dir = root.join("junc_dir");
        assert!(link_dir(&real_dir, &junc_dir));
        let err = open_audit_file(&junc_dir.join("audit.jsonl"))
            .expect_err("open_audit_file must reject file behind directory link/junction");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "unexpected error: {err:#}"
        );
        remove_dir_link(&junc_dir);

        // Direct file symlink (existing and dangling) must be rejected by open_audit_file directly.
        let sym_existing = root.join("sym_existing.jsonl");
        let missing_target = root.join("never_created.jsonl");
        let sym_dangling = root.join("sym_dangling.jsonl");
        let existing_ok = link_file(&real_file, &sym_existing);
        let dangling_ok = link_file(&missing_target, &sym_dangling);
        #[cfg(unix)]
        assert!(
            existing_ok && dangling_ok,
            "Unix must support creating file symlinks"
        );
        if existing_ok {
            let err = open_audit_file(&sym_existing)
                .expect_err("open_audit_file must reject file symlink");
            assert!(
                format!("{err:#}").contains("symlinks/reparse points"),
                "unexpected error: {err:#}"
            );
        }
        if dangling_ok {
            let err = open_audit_file(&sym_dangling)
                .expect_err("open_audit_file must reject dangling file symlink");
            assert!(
                format!("{err:#}").contains("symlinks/reparse points"),
                "unexpected error: {err:#}"
            );
            assert!(
                !missing_target.exists(),
                "dangling symlink target must never be created"
            );
        }
    }
}

#[cfg(test)]
mod single_pass_tests {
    use super::*;

    #[test]
    fn audit_open_recovers_torn_tail_and_appends_with_reused_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let key = b"0123456789abcdef0123456789abcdef".to_vec();
        let mut audit = Audit::open(&path, Some(key.clone())).unwrap();
        let first = audit
            .append(
                "s1",
                "footnote_recall",
                &json!({"q": "a"}),
                true,
                &json!({"ok": 1}),
                3,
            )
            .unwrap();
        assert_eq!(first.seq, 1);
        assert!(first.mac.is_some());
        drop(audit);

        // Append a torn partial line simulating a killed writer.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"seq\":2,\"partial").unwrap();
        }

        // Single-pass open recovers the torn tail, verifies seq 1, and lets seq 2 append cleanly.
        let mut reopened = Audit::open(&path, Some(key.clone())).unwrap();
        let second = reopened
            .append(
                "s1",
                "footnote_code",
                &json!({"op": "map"}),
                true,
                &json!({"ok": 2}),
                5,
            )
            .unwrap();
        assert_eq!(second.seq, 2);
        drop(reopened);

        let report = verify_detailed(&path, Some(&key)).unwrap();
        assert_eq!(report.entries, 2);
        assert_eq!(report.legacy_partial, 0);
    }

    #[test]
    fn append_with_meta_logs_engine_version_and_bounded_error_category() {
        let t = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let root = std::fs::canonicalize(t.path()).unwrap();
        #[cfg(windows)]
        let root = t.path().to_path_buf();
        let path = root.join("audit.jsonl");
        let key = vec![0x42_u8; 32];
        let mut audit = Audit::open(&path, Some(key.clone())).unwrap();

        audit
            .append_with_meta(
                "s1",
                "footnote_recall",
                &json!({"query": "super-secret-prompt"}),
                true,
                &json!({"ok": true}),
                10,
                "1.2.3",
                None,
            )
            .unwrap();

        let categories = [
            (Some(ErrorCategory::Validation), "validation"),
            (Some(ErrorCategory::Configuration), "configuration"),
            (Some(ErrorCategory::Storage), "storage"),
            (Some(ErrorCategory::Timeout), "timeout"),
            (Some(ErrorCategory::Internal), "internal"),
            (Some(ErrorCategory::Unknown), "unknown"),
            (None, "unknown"),
        ];
        for (cat, expected) in categories {
            audit
                .append_with_meta(
                    "s1",
                    "footnote_recall",
                    &json!({"path": "/secret/path"}),
                    false,
                    &json!({"error": "raw-secret-error-message"}),
                    5,
                    "1.2.3",
                    cat,
                )
                .unwrap();
            let raw = std::fs::read_to_string(&path).unwrap();
            let last: Value = serde_json::from_str(raw.lines().last().unwrap()).unwrap();
            assert_eq!(last["engine_version"], "1.2.3");
            assert_eq!(last["error_category"], expected);
            assert!(!raw.contains("raw-secret-error-message"));
            assert!(!raw.contains("/secret/path"));
            assert!(!raw.contains("super-secret-prompt"));
        }

        let raw = std::fs::read_to_string(&path).unwrap();
        let first: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        assert_eq!(first["engine_version"], "1.2.3");
        assert!(first.get("error_category").is_none());

        let report = verify_detailed(&path, Some(&key)).unwrap();
        assert_eq!(report.entries, 8);
    }

    #[test]
    fn historical_entries_without_version_or_category_verify_and_allow_append() {
        let t = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let root = std::fs::canonicalize(t.path()).unwrap();
        #[cfg(windows)]
        let root = t.path().to_path_buf();
        let path = root.join("audit.jsonl");
        let key = vec![0x77_u8; 32];
        let mut entry = json!({
            "seq": 1,
            "ts_ms": 1_700_000_000_000_u64,
            "session": "old-session",
            "tool": "footnote_recall",
            "args_sha256": canonical_hash(&json!({"q": "x"})).unwrap(),
            "ok": false,
            "result_sha256": canonical_hash(&json!({"error": "old"})).unwrap(),
            "elapsed_ms": 3,
            "prev": GENESIS,
            "mac_version": FULL_ENTRY_MAC_VERSION,
        });
        let mac = full_entry_mac(&hmac_key(&key), &entry).unwrap();
        entry["mac"] = json!(mac);
        entry.sort_all_objects();
        let h = entry_hash(GENESIS, &entry).unwrap();
        entry["hash"] = json!(h);
        std::fs::write(&path, format!("{entry}\n")).unwrap();

        let mut audit = Audit::open(&path, Some(key.clone())).unwrap();
        let appended = audit
            .append(
                "new-session",
                "footnote_recall",
                &json!({"q": "y"}),
                true,
                &json!({"ok": true}),
                4,
            )
            .unwrap();
        assert_eq!(appended.seq, 2);
        drop(audit);

        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].get("engine_version").is_none());
        assert!(lines[0].get("error_category").is_none());
        assert_eq!(lines[1]["engine_version"], env!("CARGO_PKG_VERSION"));
        assert!(lines[1].get("error_category").is_none());

        let report = verify_detailed(&path, Some(&key)).unwrap();
        assert_eq!(report.entries, 2);
    }

    #[test]
    fn append_prepared_chains_the_same_hashes_as_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let args = json!({"q": "x"});
        let result = json!({"rows": [1, 2, 3]});
        let mut audit = Audit::open(&path, None).unwrap();
        let prepared = Audit::prepare_entry_hashes(&args, &result).unwrap();
        // An entry appended between hashing and chaining: the link comes from the head at append time.
        let first = audit.append("s", "one", &args, true, &result, 1).unwrap();
        let second = audit
            .append_prepared("s", "two", prepared, true, 1, "v", None)
            .unwrap();
        assert_eq!(second.seq, first.seq + 1);
        assert_eq!(second.result_sha256, first.result_sha256);
        assert_eq!(verify(&path, None).unwrap().0, 2);
    }
}
