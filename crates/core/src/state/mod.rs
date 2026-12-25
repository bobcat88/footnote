//! Zero-configuration security state.
//!
//! The audit log, its MAC key and the daemon token live in one per-user
//! directory and are created on first use. Nobody has to generate a secret, pass
//! a key file or remember a flag: security is the default and the plumbing is
//! automatic. `FOOTNOTE_STATE_DIR` overrides the location (used by tests).
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

mod lock;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod win_acl;

pub use lock::{
    FileUnlockGuard, is_windows_sharing_or_lock_error, open_lock_file, rename_retrying,
    retry_windows_sharing,
};
#[cfg(windows)]
use win_acl::{create_private_dir_win, restrict_to_current_user};
#[cfg(windows)]
pub use win_acl::{current_user_sid_string, process_user_sid_string};
#[cfg(windows)]
pub(crate) use win_acl::{dir_needs_acl_restriction, to_wide_os};

pub fn state_dir() -> Result<PathBuf> {
    state_dir_with(|k| std::env::var_os(k))
}

fn state_dir_with<F>(mut get_env: F) -> Result<PathBuf>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    if let Some(dir) = get_env("FOOTNOTE_STATE_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let base = if cfg!(windows) {
        get_env("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    } else {
        get_env("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                get_env("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|home| PathBuf::from(home).join(".local/state"))
            })
    };
    let base =
        base.context("cannot determine a per-user state directory; set FOOTNOTE_STATE_DIR")?;
    Ok(base.join("footnote"))
}

/// Append one line to a log shared by several processes (metrics, activity, hook errors). The whole line goes out in one write
/// to a file opened for appending, so lines from processes writing at the same moment never interleave; formatting straight
/// into the file wrote each line in many small pieces, and lines from the launcher's parallel reads came out shuffled.
pub fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    crate::no_links(path).map_err(std::io::Error::other)?;
    append_line_unchecked(path, line)
}

fn append_line_unchecked(path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line.trim_end_matches('\n'));
    buf.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(buf.as_bytes())
}

/// Size past which a capped log ([`append_line_capped`]) moves to `<name>.old` and starts over.
pub const LOG_CAP: u64 = 512 * 1024;

/// [`append_line`] to a log that keeps at most two generations: once the file is past `cap` bytes it is renamed to
/// `<path>.old` (replacing an older one) and the line starts a new file. Creates the parent folder. Refuses links, both
/// for the log and for the `.old` name, so a planted link cannot redirect the write or the rename.
pub fn append_line_capped(path: &Path, line: &str, cap: u64) -> std::io::Result<()> {
    reject_parent_dir(path).map_err(std::io::Error::other)?;
    crate::no_links(path).map_err(std::io::Error::other)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent).map_err(std::io::Error::other)?;
    }
    let lock_path = crate::with_suffix(path, ".lock");
    let lock_file = open_lock_file(&lock_path)
        .map_err(|e| e.downcast().unwrap_or_else(std::io::Error::other))?;
    lock_file.lock()?;
    let _guard = FileUnlockGuard(lock_file);

    let should_rotate = match crate::no_links_leaf_meta(path).map_err(std::io::Error::other)? {
        Ok(m) => {
            if crate::is_link_meta(&m) {
                return Err(std::io::Error::other(
                    "symlinks/reparse points are not allowed",
                ));
            }
            m.len() > cap
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    if should_rotate {
        let old = crate::with_suffix(path, ".old");
        crate::no_links(&old).map_err(std::io::Error::other)?;
        rename_retrying(path, &old, std::time::Duration::from_millis(250))?;
    }
    // `path` was checked under `lock_file.lock()` above (and `old` if rotated); append directly without re-walking.
    append_line_unchecked(path, line)
}

/// Discard bytes up to and including the next newline using only `reader`'s internal buffer,
/// returning `Ok(None)` if more than `max_bytes` are read without seeing `\n`.
pub fn discard_until_newline_bounded<R: std::io::BufRead>(
    reader: &mut R,
    max_bytes: u64,
) -> std::io::Result<Option<u64>> {
    let mut discarded = 0_u64;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(Some(discarded));
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            let step = pos + 1;
            if discarded.saturating_add(step as u64) > max_bytes {
                return Ok(None);
            }
            reader.consume(step);
            return Ok(Some(discarded + step as u64));
        }
        let len = chunk.len();
        if discarded.saturating_add(len as u64) > max_bytes {
            return Ok(None);
        }
        reader.consume(len);
        discarded += len as u64;
    }
}

/// Discard bytes up to and including the next newline using only `reader`'s internal buffer.
pub(crate) fn discard_until_newline<R: std::io::BufRead>(reader: &mut R) -> std::io::Result<u64> {
    discard_until_newline_bounded(reader, u64::MAX).map(|n| n.unwrap_or(u64::MAX))
}

/// Read the next `\n`-terminated line from `reader` into `buf` (clearing `buf` first), skipping
/// any line longer than `max_bytes` without unbounded allocation.
///
/// Returns `Ok(Some(bytes_consumed))` for each retained line (including bytes from any skipped
/// overlong lines before it), or `Ok(None)` at EOF.
pub(crate) fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<u64>> {
    use std::io::{BufRead as _, Read as _};
    let mut consumed = 0_u64;
    loop {
        buf.clear();
        let n = reader.take((max_bytes + 1) as u64).read_until(b'\n', buf)?;
        if n == 0 {
            return Ok(None);
        }
        consumed += n as u64;
        if buf.len() <= max_bytes {
            return Ok(Some(consumed));
        }
        if !buf.ends_with(b"\n") {
            consumed += discard_until_newline(reader)?;
        }
    }
}

pub fn audit_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("audit.jsonl"))
}

pub fn routing_log_path_in(state: &Path) -> PathBuf {
    state.join("routing.jsonl")
}

pub fn routing_log_path() -> Result<PathBuf> {
    Ok(routing_log_path_in(&state_dir()?))
}

pub fn key_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("audit.key"))
}

pub fn token_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("daemon.token"))
}

pub(crate) fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent)?;
    }
    Ok(())
}

pub(crate) fn append_record<T: serde::Serialize>(path: &Path, record: &T) -> Result<()> {
    crate::no_links(path)?;
    ensure_parent(path)?;
    use std::fs::OpenOptions;
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    file.lock()?;
    append_record_locked(&mut file, record)?;
    Ok(())
}

pub(crate) fn append_record_locked<T: serde::Serialize>(
    file: &mut std::fs::File,
    record: &T,
) -> Result<()> {
    use std::io::Write;
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    file.write_all(&line)?;
    Ok(())
}

fn reject_parent_dir(path: &Path) -> Result<()> {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("path cannot contain `..`: {}", path.display());
    }
    Ok(())
}

/// Create the state directory and, when this call creates it, make it private to
/// the current user. On Windows the profile's inherited ACL is not enough: groups
/// such as the Codex sandbox users can read `%LOCALAPPDATA%`, which would expose
/// the token and the MAC key to sandboxed agents. Inheritance is removed and only
/// the user and SYSTEM keep access; files created inside inherit that.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    reject_parent_dir(dir)?;
    if crate::no_links_leaf_meta(dir)?.is_ok_and(|meta| meta.is_dir()) {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cur = dir;
    while !cur.as_os_str().is_empty() {
        match std::fs::symlink_metadata(cur) {
            Ok(meta) => {
                if crate::is_link_meta(&meta) {
                    bail!("symlinks/reparse points are not allowed: {}", cur.display());
                }
                if !meta.file_type().is_dir() {
                    bail!("expected directory, found non-directory: {}", cur.display());
                }
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cur);
                match cur.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
                    _ => break,
                }
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("inspect state directory {}", cur.display()));
            }
        }
    }
    for ancestor in missing.into_iter().rev() {
        #[cfg(windows)]
        create_private_dir_win(ancestor)?;
        #[cfg(not(windows))]
        create_private_dir_unix(ancestor)?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn create_private_dir_unix(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(dir)
                .with_context(|| format!("inspect state directory {}", dir.display()))?;
            if crate::is_link_meta(&meta) {
                bail!("symlinks/reparse points are not allowed: {}", dir.display());
            }
            if !meta.file_type().is_dir() {
                return Err(e).with_context(|| format!("create state directory {}", dir.display()));
            }
            if meta.permissions().mode() & 0o077 != 0 {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                    .open(dir)
                    .with_context(|| format!("open {}", dir.display()))?;
                file.set_permissions(std::fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("restrict permissions on {}", dir.display()))?;
            }
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("create state directory {}", dir.display())),
    }
}

/// Make a file readable and writable by the current user only (0600; on Windows an access list with no inherited entries),
/// for secrets written outside the private state folder, such as a `docs keygen` signing key.
pub fn make_file_private(path: &Path) -> Result<()> {
    reject_parent_dir(path)?;
    let meta =
        crate::no_links_leaf_meta(path)?.with_context(|| format!("inspect {}", path.display()))?;
    if crate::is_link_meta(&meta) {
        bail!(
            "symlinks/reparse points are not allowed: {}",
            path.display()
        );
    }
    if !meta.file_type().is_file() {
        bail!("expected regular file: {}", path.display());
    }
    #[cfg(windows)]
    restrict_to_current_user(path, false)?;
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        let handle_meta = file
            .metadata()
            .with_context(|| format!("inspect {}", path.display()))?;
        if !handle_meta.file_type().is_file() {
            bail!("expected regular file: {}", path.display());
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restrict permissions on {}", path.display()))?;
    }
    Ok(())
}

/// An existing state folder may predate the private rule or have been loosened since (#209): make it private again.
/// Called at session and daemon start, not on every write. Windows: a restricted folder keeps `SE_DACL_PROTECTED` and no
/// inherited ACEs (`INHERITED_ACE`).
pub fn fix_private_dir(dir: &Path) -> Result<()> {
    reject_parent_dir(dir)?;
    let meta = match crate::no_links_leaf_meta(dir)? {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("inspect {}", dir.display())),
    };
    if crate::is_link_meta(&meta) {
        bail!("symlinks/reparse points are not allowed: {}", dir.display());
    }
    if !meta.file_type().is_dir() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        if dir_needs_acl_restriction(dir)? {
            restrict_to_current_user(dir, true)?;
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        if meta.permissions().mode() & 0o077 != 0 {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(dir)
                .with_context(|| format!("open {}", dir.display()))?;
            file.set_permissions(std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("restrict permissions on {}", dir.display()))?;
        }
    }
    Ok(())
}

/// Create a new file at `path` (`create_new`) with owner-only permissions applied atomically.
/// Rejects any symlink or Windows junction along `path` before creation.
pub fn create_private_file_new(path: &Path) -> Result<std::fs::File> {
    crate::no_links(path)?;
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("create {}", path.display()))
    }
    #[cfg(windows)]
    {
        win_acl::create_private_file_win(path)
    }
}

/// Write `bytes` to a newly created unique temp file in `dir` (`create_new(true)`, 0600 on Unix).
/// Cleans up the temp file if writing or syncing fails.
pub(crate) fn write_unique_temp(
    dir: &Path,
    prefix: &str,
    bytes: &[u8],
    sync: bool,
) -> Result<PathBuf> {
    use std::io::Write;
    crate::no_links(dir)?;
    for _ in 0..16 {
        let temp = dir.join(format!("{prefix}.{}", random_hex(8)?));
        match create_private_file_new(&temp) {
            Ok(mut file) => {
                let write_res = (|| -> std::io::Result<()> {
                    file.write_all(bytes)?;
                    if sync {
                        file.sync_all()?;
                    }
                    Ok(())
                })();
                if let Err(e) = write_res {
                    drop(file);
                    let _ = std::fs::remove_file(&temp);
                    return Err(e).with_context(|| format!("write {}", temp.display()));
                }
                drop(file);
                return Ok(temp);
            }
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    bail!(
        "could not create unique temporary file in {}",
        dir.display()
    )
}

/// Atomically write `bytes` to `path` via a unique private sibling temp file (`create_new`,
/// owner-only ACL / mode 0600, `sync_all`, then rename). Rejects any symlink along `path`.
pub fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<()> {
    crate::no_links(path)?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .with_context(|| format!("path has no parent directory: {}", path.display()))?;
    let prefix = path
        .file_name()
        .map(|n| format!(".{}.tmp", n.to_string_lossy()))
        .unwrap_or_else(|| ".tmp".to_string());
    let temp = write_unique_temp(dir, &prefix, bytes, true)?;
    if let Err(e) = rename_retrying(&temp, path, std::time::Duration::from_millis(250)) {
        let _ = std::fs::remove_file(&temp);
        return Err(e).with_context(|| format!("atomically place {}", path.display()));
    }
    Ok(())
}

/// Create `path` with `make_bytes()` unless it already exists, and never expose a partial
/// file: when missing, content is written to a private temp file, then hard-linked into
/// place (the link fails if the target exists, so two first runs cannot overwrite
/// each other and a reader never sees an empty file). 0600 on Unix; on Windows the
/// per-user state directory carries a user-only ACL. Returns true when this call
/// created it.
fn write_private_lazy<'a>(
    path: &Path,
    make_bytes: impl FnOnce() -> Result<std::borrow::Cow<'a, [u8]>>,
) -> Result<bool> {
    match crate::no_links_leaf_meta(path)? {
        Ok(meta) if meta.is_file() => {
            #[cfg(windows)]
            {
                if dir_needs_acl_restriction(path)? {
                    restrict_to_current_user(path, false)?;
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o077 != 0 {
                    // Handle-based (`O_NOFOLLOW` + `fchmod`), so a swap after the check cannot redirect the chmod.
                    make_file_private(path)?;
                }
            }
            return Ok(false);
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("inspect {}", path.display())),
    }
    ensure_parent(path)?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("state");
    let mut bytes = make_bytes()?;
    let temp_res = write_unique_temp(parent, &format!(".{name}.tmp"), &bytes, true);
    if let std::borrow::Cow::Owned(ref mut owned) = bytes {
        zeroize::Zeroize::zeroize(owned);
    }
    let temp = temp_res?;
    let linked = std::fs::hard_link(&temp, path);
    let _ = std::fs::remove_file(&temp);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e).with_context(|| format!("create {}", path.display())),
    }
}

#[cfg(test)]
fn write_private(path: &Path, bytes: &[u8]) -> Result<bool> {
    write_private_lazy(path, || Ok(std::borrow::Cow::Borrowed(bytes)))
}

pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = zeroize::Zeroizing::new(vec![0_u8; bytes]);
    getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("OS entropy unavailable: {e}"))?;
    Ok(crate::hex_lower(&buf))
}

/// The audit MAC key, generated on first use.
pub fn load_or_create_key() -> Result<PathBuf> {
    load_or_create_key_at(&key_path()?)
}

fn load_or_create_key_at(path: &Path) -> Result<PathBuf> {
    write_private_lazy(path, || {
        let mut hex = zeroize::Zeroizing::new(random_hex(32)?);
        Ok(std::borrow::Cow::Owned(
            std::mem::take(&mut *hex).into_bytes(),
        ))
    })?;
    let _key = zeroize::Zeroizing::new(crate::audit::load_key(path).with_context(|| {
        // Never overwrite: replacing a key silently invalidates the whole audit chain.
        format!(
            "MAC key {} is malformed; restore it from backup (or delete it together with the audit log to start over)",
            path.display()
        )
    })?);
    Ok(path.to_path_buf())
}

/// Largest daemon token file read (a real token is 64 hex characters).
const MAX_TOKEN_BYTES: u64 = 4096;

/// Open `path` read-only without following a final link and require the opened handle to be a regular file. `O_NONBLOCK`
/// keeps a FIFO from blocking the open; on Windows `FILE_FLAG_OPEN_REPARSE_POINT` opens a link itself, which is refused.
pub fn open_regular_read(path: &Path) -> Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("inspect {}", path.display()))?;
    if crate::is_link_meta(&meta) {
        bail!(
            "symlinks/reparse points are not allowed: {}",
            path.display()
        );
    }
    if !meta.is_file() {
        bail!("expected regular file: {}", path.display());
    }
    Ok(file)
}

/// The daemon token, generated on first use. Both the daemon and its local proxy
/// read this same file, so the handshake needs no user action.
pub fn load_or_create_token() -> Result<String> {
    let path = token_path()?;
    ensure_parent(&path)?;
    fix_private_dir(path.parent().context("missing daemon token directory")?)?;
    write_private_lazy(&path, || {
        Ok(std::borrow::Cow::Owned(random_hex(32)?.into_bytes()))
    })?;
    read_token_file(&path)
}

/// Read the daemon token: no links on the path, a regular file on the opened handle, at most [`MAX_TOKEN_BYTES`].
fn read_token_file(path: &Path) -> Result<String> {
    crate::no_links(path)?;
    let mut raw = Vec::new();
    if !crate::read_capped(open_regular_read(path)?, MAX_TOKEN_BYTES, &mut raw)
        .with_context(|| format!("read daemon token {}", path.display()))?
    {
        bail!(
            "daemon token {} is larger than {MAX_TOKEN_BYTES} bytes; delete it and restart the daemon to issue a new one",
            path.display()
        );
    }
    let raw =
        String::from_utf8(raw).with_context(|| format!("read daemon token {}", path.display()))?;
    let token = raw.trim().to_string();
    if token.len() < 32 {
        bail!(
            "daemon token {} is malformed; delete it and restart the daemon to issue a new one",
            path.display()
        );
    }
    Ok(token)
}
