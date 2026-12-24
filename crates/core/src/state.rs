//! Zero-configuration security state.
//!
//! The audit log, its MAC key and the daemon token live in one per-user
//! directory and are created on first use. Nobody has to generate a secret, pass
//! a key file or remember a flag: security is the default and the plumbing is
//! automatic. `FOOTNOTE_STATE_DIR` overrides the location (used by tests).
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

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

/// Releases an advisory/mandatory file lock on drop.
pub(crate) struct FileUnlockGuard<F: std::borrow::Borrow<std::fs::File>>(pub(crate) F);

impl<F: std::borrow::Borrow<std::fs::File>> Drop for FileUnlockGuard<F> {
    fn drop(&mut self) {
        let _ = self.0.borrow().unlock();
    }
}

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
    crate::no_links(&lock_path).map_err(std::io::Error::other)?;
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock_file.lock()?;
    let _guard = FileUnlockGuard(lock_file);

    crate::no_links(path).map_err(std::io::Error::other)?;
    let should_rotate = match std::fs::symlink_metadata(path) {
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
    crate::no_links(dir)?;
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
    crate::no_links(path)?;
    let meta =
        std::fs::symlink_metadata(path).with_context(|| format!("inspect {}", path.display()))?;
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
    crate::no_links(dir)?;
    let meta = match std::fs::symlink_metadata(dir) {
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

#[cfg(windows)]
struct OwnedHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned Win32 handle opened by `OpenProcessToken`.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

#[cfg(windows)]
struct OwnedLocalAlloc(*mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for OwnedLocalAlloc {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `LocalAlloc` via Win32 Security/SDDL APIs
            // and has not yet been freed.
            unsafe { windows_sys::Win32::Foundation::LocalFree(self.0) };
        }
    }
}

#[cfg(windows)]
fn to_wide_os(s: &std::ffi::OsStr) -> Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = s.encode_wide().collect();
    if wide.contains(&0) {
        bail!("path contains an interior NUL byte");
    }
    wide.push(0);
    Ok(wide)
}

#[cfg(windows)]
pub fn current_user_sid_string() -> Result<String> {
    static SID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(sid) = SID.get() {
        return Ok(sid.clone());
    }
    // SAFETY: this pseudo-handle is always valid for our own process.
    let sid =
        process_user_sid(unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() })?;
    Ok(SID.get_or_init(|| sid).clone())
}

/// Resolve the owner of the process identified by the OS on a local pipe.
#[cfg(windows)]
pub fn process_user_sid_string(pid: u32) -> Result<String> {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: OpenProcess accepts any PID. Only a successful handle is owned.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(std::io::Error::last_os_error()).context("open pipe peer process");
    }
    let process = OwnedHandle(process);
    process_user_sid(process.0)
}

#[cfg(windows)]
fn process_user_sid(process: windows_sys::Win32::Foundation::HANDLE) -> Result<String> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::OpenProcessToken;
    use windows_sys::core::PWSTR;

    let mut token_raw: HANDLE = std::ptr::null_mut();
    // SAFETY: the caller keeps the process handle live and token_raw is a valid out-pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token_raw) } == 0 {
        return Err(std::io::Error::last_os_error()).context("open process token");
    }
    let token = OwnedHandle(token_raw);

    let mut needed: u32 = 0;
    // SAFETY: Querying required buffer length with a null buffer and zero length is documented.
    let ok = unsafe {
        GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &raw mut needed)
    };
    if ok == 0 {
        // SAFETY: `GetLastError` reads thread-local error immediately after `GetTokenInformation`.
        let err = unsafe { GetLastError() };
        if err != ERROR_INSUFFICIENT_BUFFER {
            return Err(std::io::Error::from_raw_os_error(err as i32))
                .context("measure current user token buffer");
        }
    }
    if (needed as usize) < std::mem::size_of::<TOKEN_USER>() {
        bail!("unexpected TOKEN_USER buffer size: {needed}");
    }
    const {
        assert!(std::mem::align_of::<u64>() >= std::mem::align_of::<TOKEN_USER>());
    }
    let words = (needed as usize).div_ceil(std::mem::size_of::<u64>());
    let mut buf = vec![0_u64; words];
    let buf_bytes = (buf.len() * std::mem::size_of::<u64>()) as u32;
    // SAFETY: `buf` is `u64`-aligned (>= `align_of::<TOKEN_USER>()`) and `buf_bytes` bytes long.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            buf_bytes,
            &raw mut needed,
        )
    } == 0
        || (needed as usize) < std::mem::size_of::<TOKEN_USER>()
    {
        return Err(std::io::Error::last_os_error()).context("read current user token SID");
    }
    // SAFETY: `GetTokenInformation` initialized at least `size_of::<TOKEN_USER>()` aligned bytes.
    let token_user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    if token_user.User.Sid.is_null() {
        bail!("process token returned a null user SID");
    }

    let mut sid_ptr: PWSTR = std::ptr::null_mut();
    // SAFETY: `token_user.User.Sid` points into `buf` (alive across this call) and `sid_ptr` is a
    // valid out-pointer freed on drop by `_sid_guard`.
    let sid_ok = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &raw mut sid_ptr) };
    let _sid_guard = OwnedLocalAlloc(sid_ptr.cast());
    if sid_ok == 0 || sid_ptr.is_null() {
        return Err(std::io::Error::last_os_error()).context("format current user SID");
    }
    // SAFETY: `ConvertSidToStringSidW` succeeded and promises a NUL-terminated UTF-16 string
    // valid until `_sid_guard` drops.
    let slice = unsafe { crate::pwstr_as_u16_slice(sid_ptr) };
    String::from_utf16(slice).context("decode current user SID as UTF-16")
}

#[cfg(windows)]
fn private_security_descriptor(is_dir: bool) -> Result<OwnedLocalAlloc> {
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::PSECURITY_DESCRIPTOR;

    let sid = current_user_sid_string()?;
    let sddl = if is_dir {
        format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;{sid})")
    } else {
        format!("D:P(A;;FA;;;SY)(A;;FA;;;{sid})")
    };
    let sddl_w: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl_w` is NUL-terminated UTF-16 and `sd` is an out-pointer freed by `OwnedLocalAlloc`.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            SDDL_REVISION_1,
            &raw mut sd,
            std::ptr::null_mut(),
        )
    };
    let owned = OwnedLocalAlloc(sd);
    if ok == 0 || sd.is_null() {
        return Err(std::io::Error::last_os_error())
            .context("build private Windows security descriptor");
    }
    Ok(owned)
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
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        use windows_sys::Win32::Storage::FileSystem::{
            CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
        };

        let sd = private_security_descriptor(false)?;
        let wide = to_wide_os(path.as_os_str())?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: 0,
        };
        // SAFETY: `wide` is NUL-terminated UTF-16 and `sa` points to `sd.0`, which stays alive
        // for the entire `CreateFileW` call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                &raw const sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = std::io::Error::last_os_error();
            drop(sd);
            return Err(err).with_context(|| format!("create {}", path.display()));
        }
        drop(sd);
        // SAFETY: `handle` is a valid, newly created file handle owned exclusively by this caller.
        let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
        Ok(file)
    }
}

#[cfg(windows)]
fn open_handle_no_follow(
    path: &Path,
    expect_dir: Option<bool>,
    access: u32,
) -> Result<(OwnedHandle, bool)> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
        OPEN_EXISTING,
    };

    let wide = to_wide_os(path.as_os_str())?;
    let flags = FILE_FLAG_OPEN_REPARSE_POINT
        | if expect_dir != Some(false) {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            0
        };
    // SAFETY: `wide` is NUL-terminated UTF-16; `CreateFileW` opens the leaf without following
    // reparse points (`FILE_FLAG_OPEN_REPARSE_POINT`).
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("open {}", path.display()));
    }
    let owned = OwnedHandle(handle);
    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is a plain Win32 struct of integers/timestamps.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `owned.0` is a valid open handle and `info` is a writable `BY_HANDLE_FILE_INFORMATION`.
    if unsafe { GetFileInformationByHandle(owned.0, &raw mut info) } == 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("inspect {}", path.display()));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        bail!(
            "symlinks/reparse points are not allowed: {}",
            path.display()
        );
    }
    let is_handle_dir = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    if expect_dir == Some(true) && !is_handle_dir {
        bail!("expected directory: {}", path.display());
    }
    if expect_dir == Some(false) && is_handle_dir {
        bail!("expected regular file: {}", path.display());
    }
    Ok((owned, is_handle_dir))
}

#[cfg(windows)]
fn create_private_dir_win(dir: &Path) -> Result<()> {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

    // Caller contract: `ensure_private_dir` already validated `reject_parent_dir` and `no_links` on the
    // full target path and verified every existing ancestor is not a link, avoiding O(depth^2) re-walks.
    let sd = private_security_descriptor(true)?;
    let wide_dir = to_wide_os(dir.as_os_str())?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    // SAFETY: `wide_dir` is NUL-terminated UTF-16 and `sa` points to `sd.0`, which stays alive
    // for the entire `CreateDirectoryW` call.
    if unsafe { CreateDirectoryW(wide_dir.as_ptr(), &raw const sa) } == 0 {
        // SAFETY: `GetLastError` reads the error from the immediately preceding `CreateDirectoryW`.
        let err = unsafe { GetLastError() };
        if err == ERROR_ALREADY_EXISTS {
            let meta = std::fs::symlink_metadata(dir)
                .with_context(|| format!("inspect state directory {}", dir.display()))?;
            if crate::is_link_meta(&meta) {
                bail!("symlinks/reparse points are not allowed: {}", dir.display());
            }
            if meta.file_type().is_dir() {
                if dir_needs_acl_restriction(dir)? {
                    restrict_to_current_user(dir, true)?;
                }
                return Ok(());
            }
        }
        return Err(std::io::Error::from_raw_os_error(err as i32))
            .with_context(|| format!("create state directory {}", dir.display()));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn dir_needs_acl_restriction(dir: &Path) -> Result<bool> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION,
        AclSizeInformation, DACL_SECURITY_INFORMATION, GetAce, GetAclInformation,
        GetSecurityDescriptorControl, INHERITED_ACE, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    };
    use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
    const ACCESS_ALLOWED_ACE_TYPE: u32 = 0;
    const ACCESS_DENIED_ACE_TYPE: u32 = 1;

    let (handle, is_dir) = open_handle_no_follow(dir, None, READ_CONTROL)?;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd_raw: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `handle.0` is an open file/directory handle and `dacl`/`sd_raw` are valid out-pointers;
    // `sd_raw` is unconditionally managed and freed by `_sd`.
    let err = unsafe {
        GetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut dacl,
            std::ptr::null_mut(),
            &raw mut sd_raw,
        )
    };
    let _sd = OwnedLocalAlloc(sd_raw);
    if err != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(err as i32))
            .with_context(|| format!("inspect permissions on {}", dir.display()));
    }
    if sd_raw.is_null() || dacl.is_null() {
        return Ok(true);
    }

    let mut control: u16 = 0;
    let mut rev: u32 = 0;
    // SAFETY: `sd_raw` is non-null and kept alive by `_sd`.
    if unsafe { GetSecurityDescriptorControl(sd_raw, &raw mut control, &raw mut rev) } == 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("inspect security descriptor control on {}", dir.display()));
    }
    if (control & SE_DACL_PROTECTED) == 0 {
        return Ok(true);
    }

    let mut size_info = ACL_SIZE_INFORMATION {
        AceCount: 0,
        AclBytesInUse: 0,
        AclBytesFree: 0,
    };
    // SAFETY: `dacl` points inside `_sd` and `size_info` matches `ACL_SIZE_INFORMATION`.
    if unsafe {
        GetAclInformation(
            dacl,
            (&raw mut size_info).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("inspect ACL size on {}", dir.display()));
    }
    // An empty protected DACL grants nobody access: repair it rather than trust it.
    if size_info.AceCount == 0 {
        return Ok(true);
    }
    let owner_sid = current_user_sid_string()?;
    for idx in 0..size_info.AceCount {
        let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `idx < size_info.AceCount` and `dacl` remains valid through `_sd`.
        if unsafe { GetAce(dacl, idx, &raw mut ace_ptr) } == 0 || ace_ptr.is_null() {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("read ACL entry {idx} on {}", dir.display()));
        }
        // SAFETY: Every ACE in a Win32 ACL is DWORD-aligned and begins with `ACE_HEADER`.
        let header = unsafe { &*ace_ptr.cast::<ACE_HEADER>() };
        if u32::from(header.AceFlags) & INHERITED_ACE != 0 {
            return Ok(true);
        }
        // Directory entries must pass on to children, as `private_security_descriptor(true)` writes them.
        const OBJECT_INHERIT_ACE: u32 = 0x1;
        const CONTAINER_INHERIT_ACE: u32 = 0x2;
        let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
        if is_dir && u32::from(header.AceFlags) & inherit != inherit {
            return Ok(true);
        }
        let sid_ptr: PSID = match u32::from(header.AceType) {
            ACCESS_ALLOWED_ACE_TYPE => {
                // SAFETY: `AceType == ACCESS_ALLOWED_ACE_TYPE` means `ace_ptr` is an `ACCESS_ALLOWED_ACE`
                // whose `SidStart` field is the start of the inline `SID`.
                unsafe {
                    (&raw const (*ace_ptr.cast::<ACCESS_ALLOWED_ACE>()).SidStart)
                        .cast::<core::ffi::c_void>()
                        .cast_mut()
                }
            }
            ACCESS_DENIED_ACE_TYPE => {
                // SAFETY: `AceType == ACCESS_DENIED_ACE_TYPE` means `ace_ptr` is an `ACCESS_DENIED_ACE`
                // whose `SidStart` field is the start of the inline `SID`.
                unsafe {
                    (&raw const (*ace_ptr.cast::<ACCESS_DENIED_ACE>()).SidStart)
                        .cast::<core::ffi::c_void>()
                        .cast_mut()
                }
            }
            _ => return Ok(true),
        };
        let mut sid_wstr: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid_ptr` points to the inline SID inside `_sd` and `sid_wstr` is freed by `OwnedLocalAlloc`.
        let sid_ok = unsafe { ConvertSidToStringSidW(sid_ptr, &raw mut sid_wstr) };
        let _sid_guard = OwnedLocalAlloc(sid_wstr.cast());
        if sid_ok == 0 || sid_wstr.is_null() {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("format ACL entry {idx} SID on {}", dir.display()));
        }
        // SAFETY: `ConvertSidToStringSidW` succeeded and promises a NUL-terminated UTF-16 string
        // valid until `_sid_guard` drops.
        let sid_str = String::from_utf16_lossy(unsafe { crate::pwstr_as_u16_slice(sid_wstr) });
        if sid_str != owner_sid && sid_str != "S-1-5-18" {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(windows)]
fn restrict_to_current_user(path: &Path, is_dir: bool) -> Result<()> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetSecurityInfo};
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
        PROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::Storage::FileSystem::{READ_CONTROL, WRITE_DAC};

    let (handle, _) = open_handle_no_follow(path, Some(is_dir), READ_CONTROL | WRITE_DAC)?;
    let sd = private_security_descriptor(is_dir)?;
    let mut present = 0;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut defaulted = 0;
    // SAFETY: `sd.0` is a valid security descriptor converted from SDDL; `dacl` points into `sd.0`
    // and remains valid until `sd` drops at the end of this function.
    let ok = unsafe {
        GetSecurityDescriptorDacl(sd.0, &raw mut present, &raw mut dacl, &raw mut defaulted)
    };
    if ok == 0 || present == 0 || dacl.is_null() {
        return Err(std::io::Error::last_os_error())
            .context("extract DACL from security descriptor");
    }
    // SAFETY: `handle.0` is a non-reparse leaf handle and `dacl` points into `sd`.
    let err = unsafe {
        SetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
        )
    };
    if err != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(err as i32))
            .with_context(|| format!("could not restrict {} to the current user", path.display()));
    }
    Ok(())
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

/// Whether `err` is a Windows sharing violation / lock conflict / transient permission error.
#[must_use]
pub fn is_windows_sharing_or_lock_error(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        err.kind() == std::io::ErrorKind::PermissionDenied
            || matches!(err.raw_os_error(), Some(32 | 33))
    }
    #[cfg(not(windows))]
    {
        let _ = err;
        false
    }
}

/// Run `op`, retrying transient Windows sharing/lock violations with exponential backoff up to `budget`.
pub fn retry_windows_sharing<T, E>(
    budget: std::time::Duration,
    mut op: impl FnMut() -> std::result::Result<T, E>,
    is_sharing: impl Fn(&E) -> bool,
) -> std::result::Result<T, E> {
    #[cfg(windows)]
    {
        let mut delay = std::time::Duration::from_millis(5);
        let mut waited = std::time::Duration::ZERO;
        loop {
            match op() {
                Err(e) if is_sharing(&e) && waited < budget => {
                    let pause = delay.min(budget - waited);
                    std::thread::sleep(pause);
                    waited += pause;
                    delay = (delay * 2).min(std::time::Duration::from_millis(100));
                }
                result => return result,
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = budget;
        let _ = is_sharing;
        op()
    }
}

/// Rename a state temp file into place, retrying Windows sharing violations for a bounded time.
pub fn rename_retrying(from: &Path, to: &Path, budget: std::time::Duration) -> std::io::Result<()> {
    retry_windows_sharing(
        budget,
        || std::fs::rename(from, to),
        is_windows_sharing_or_lock_error,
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
    crate::no_links(path)?;
    match std::fs::symlink_metadata(path) {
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
    use std::io::Read as _;
    crate::no_links(path)?;
    let mut raw = String::new();
    open_regular_read(path)?
        .take(MAX_TOKEN_BYTES + 1)
        .read_to_string(&mut raw)
        .with_context(|| format!("read daemon token {}", path.display()))?;
    if raw.len() as u64 > MAX_TOKEN_BYTES {
        bail!(
            "daemon token {} is larger than {MAX_TOKEN_BYTES} bytes; delete it and restart the daemon to issue a new one",
            path.display()
        );
    }
    let token = raw.trim().to_string();
    if token.len() < 32 {
        bail!(
            "daemon token {} is malformed; delete it and restart the daemon to issue a new one",
            path.display()
        );
    }
    Ok(token)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// The state directory and the secrets in it must be readable by the current
    /// user and SYSTEM only, whatever the parent directory's ACL grants.
    #[test]
    fn state_files_are_private_to_the_current_user() {
        let parent = std::env::temp_dir().join(format!("footnote-acl-{}", std::process::id()));
        let dir = parent.join("state");
        std::fs::create_dir_all(&parent).unwrap();
        ensure_private_dir(&dir).unwrap();
        let secret = dir.join("daemon.token");
        assert!(write_private(&secret, b"s".repeat(64).as_slice()).unwrap());
        let listing = std::process::Command::new("icacls")
            .arg(&secret)
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&listing.stdout).to_string();
        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        let listing = listing.to_lowercase();
        // Only the current user and SYSTEM may appear; no inherited group survives.
        assert!(
            listing.contains(&format!("\\{user}:")),
            "user missing: {listing}"
        );
        assert!(listing.contains("system:"), "SYSTEM missing: {listing}");
        // An elevated administrator (the CI runner) can take ownership of any file anyway, and Windows Server lists the
        // Administrators group on what it creates; for a normal user, administrators must not appear either.
        let elevated = std::process::Command::new("net")
            .arg("session")
            .output()
            .is_ok_and(|o| o.status.success());
        let mut broad = vec!["codexsandbox", "everyone", "users:", "authenticated"];
        if !elevated {
            broad.push("administrators");
        }
        for broad in broad {
            assert!(
                !listing.contains(broad),
                "{broad} can reach the secret: {listing}"
            );
        }
        std::fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn an_existing_folder_with_inherited_access_is_made_private() {
        let parent =
            std::env::temp_dir().join(format!("footnote-fix-parent-{}", std::process::id()));
        let dir = parent.join("child");
        std::fs::create_dir_all(&parent).unwrap();
        // Guarantee an inheritable ACE on the parent regardless of the runner's %TEMP% ACL.
        let grant = std::process::Command::new("icacls")
            .arg(&parent)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(grant.status.success(), "{grant:?}");
        std::fs::create_dir_all(&dir).unwrap(); // made outside Footnote: inherits the parent's access list
        let acl = |d: &Path| {
            let o = std::process::Command::new("icacls")
                .arg(d)
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).to_string()
        };
        assert!(acl(&dir).contains("(I)"), "{}", acl(&dir));
        fix_private_dir(&dir).unwrap();
        assert!(!acl(&dir).contains("(I)"), "{}", acl(&dir));
        assert!(!dir_needs_acl_restriction(&dir).unwrap());
        fix_private_dir(&dir).unwrap();
        std::fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn make_file_private_strips_inherited_aces_and_restricts_to_user_and_system() {
        let t = tempfile::tempdir().unwrap();
        let parent = t.path().join("loose-parent");
        std::fs::create_dir_all(&parent).unwrap();
        let grant = std::process::Command::new("icacls")
            .arg(&parent)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(grant.status.success(), "{grant:?}");
        let secret = parent.join("signing.key");
        std::fs::write(&secret, b"secret-key-material").unwrap();

        let acl = |p: &Path| {
            let o = std::process::Command::new("icacls")
                .arg(p)
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).to_lowercase()
        };
        let before = acl(&secret);
        assert!(before.contains("(i)"), "expected inherited ACEs: {before}");
        assert!(
            before.contains("everyone"),
            "expected Everyone ACE: {before}"
        );

        make_file_private(&secret).unwrap();
        let after = acl(&secret);
        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        assert!(!after.contains("(i)"), "inherited ACE survived: {after}");
        assert!(!after.contains("everyone"), "Everyone survived: {after}");
        assert!(
            after.contains(&format!("\\{user}:")),
            "user missing: {after}"
        );
        assert!(after.contains("system:"), "SYSTEM missing: {after}");
    }

    #[test]
    fn create_private_file_new_sets_owner_only_acl_and_rejects_existing_or_links() {
        let t = tempfile::tempdir().unwrap();
        let parent = t.path().join("loose-parent");
        std::fs::create_dir_all(&parent).unwrap();
        let grant = std::process::Command::new("icacls")
            .arg(&parent)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(grant.status.success(), "{grant:?}");

        let secret = parent.join("atomic.key");
        let file = create_private_file_new(&secret).unwrap();
        drop(file);
        assert!(
            !dir_needs_acl_restriction(&secret).unwrap(),
            "expected atomic owner-only DACL without inherited ACEs"
        );

        let existing = create_private_file_new(&secret).unwrap_err();
        assert_eq!(
            existing
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::AlreadyExists)
        );

        let target = t.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = t.path().join("link");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
        assert!(create_private_file_new(&link.join("bad.key")).is_err());
    }

    #[test]
    fn ensure_private_dir_creates_nested_missing_ancestors_privately() {
        let t = tempfile::tempdir().unwrap();
        let nested = t.path().join("a").join("b").join("state");
        ensure_private_dir(&nested).unwrap();
        assert!(nested.is_dir());
        // Already-existing private directory fast-path succeeds.
        ensure_private_dir(&nested).unwrap();

        let out = std::process::Command::new("icacls")
            .arg(&nested)
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&out.stdout).to_lowercase();
        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        assert!(!listing.contains("(i)"), "inherited ACE present: {listing}");
        assert!(
            listing.contains(&format!("\\{user}:")),
            "user missing: {listing}"
        );
        assert!(listing.contains("system:"), "SYSTEM missing: {listing}");
    }

    #[test]
    fn creating_the_same_secret_twice_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("footnote-once-{}", std::process::id()));
        ensure_private_dir(&dir).unwrap();
        let path = dir.join("k");
        assert!(write_private(&path, b"first").unwrap());
        assert!(!write_private(&path, b"second").unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn icacls(path: &Path, args: &[&str]) {
        let out = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .output();
        assert!(
            out.as_ref().is_ok_and(|o| o.status.success()),
            "icacls {args:?}: {out:?}"
        );
    }

    #[test]
    fn dir_needs_acl_restriction_flags_non_inheriting_dir_aces() {
        let t = tempfile::tempdir().unwrap();
        let user = std::env::var("USERNAME").unwrap();

        // Directory entries that do not pass on to children (no OI/CI) leave new files unprotected.
        let flat = t.path().join("flat");
        ensure_private_dir(&flat).unwrap();
        icacls(&flat, &["/grant:r", &format!("{user}:F")]);
        assert!(
            dir_needs_acl_restriction(&flat).unwrap(),
            "directory ACE without OBJECT_INHERIT|CONTAINER_INHERIT must need repair"
        );
        fix_private_dir(&flat).unwrap();
        assert!(!dir_needs_acl_restriction(&flat).unwrap());
    }

    #[test]
    fn open_handle_no_follow_reports_kind_and_rejects_reparse_point() {
        use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;

        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("dir");
        std::fs::create_dir_all(&dir).unwrap();
        let file = t.path().join("file.txt");
        std::fs::write(&file, b"hello").unwrap();

        let (_dir_handle, is_dir) = open_handle_no_follow(&dir, None, READ_CONTROL).unwrap();
        assert!(is_dir);
        let (_file_handle, is_file_dir) = open_handle_no_follow(&file, None, READ_CONTROL).unwrap();
        assert!(!is_file_dir);

        assert!(open_handle_no_follow(&dir, Some(false), READ_CONTROL).is_err());
        assert!(open_handle_no_follow(&file, Some(true), READ_CONTROL).is_err());

        let link = t.path().join("link");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&dir)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
        let err = match open_handle_no_follow(&link, None, READ_CONTROL) {
            Ok(_) => panic!("expected junction to be rejected"),
            Err(e) => e,
        };
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "unexpected error: {err:#}"
        );
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    #[test]
    fn an_existing_loose_folder_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        std::fs::set_permissions(t.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        super::fix_private_dir(t.path()).unwrap();
        let mode = std::fs::metadata(t.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn create_private_dir_unix_tightens_existing_loose_dir_and_rejects_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let loose = t.path().join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        super::create_private_dir_unix(&loose).unwrap();
        let mode = std::fs::metadata(&loose).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        let link = t.path().join("link");
        std::os::unix::fs::symlink(&loose, &link).unwrap();
        assert!(super::create_private_dir_unix(&link).is_err());

        let file = t.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(super::create_private_dir_unix(&file).is_err());
    }

    #[test]
    fn make_file_private_tightens_regular_file_and_rejects_links_and_fifo() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("secret.key");
        std::fs::write(&file, b"secret").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        super::make_file_private(&file).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let link = t.path().join("link.key");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(super::make_file_private(&link).is_err());

        let fifo = t.path().join("pipe");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path inside our tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o644) }, 0);
        assert!(super::make_file_private(&fifo).is_err());
    }
}

#[cfg(test)]
mod append_tests {
    #[test]
    fn lines_from_writers_at_the_same_moment_never_interleave() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("log.jsonl");
        let workers: Vec<_> = (0..16)
            .map(|w| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..200 {
                        let line = serde_json::json!({"worker": w, "i": i, "pad": "x".repeat(200)})
                            .to_string();
                        super::append_line(&path, &line).unwrap(); // a fresh handle each time, like separate processes
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 16 * 200);
        assert!(
            text.lines()
                .all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok())
        );
    }

    #[test]
    fn capped_log_rotates_to_old_past_the_cap() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("usage").join("lean.jsonl");
        let old = t.path().join("usage").join("lean.jsonl.old");
        let line = "x".repeat(10);
        // 11 bytes per line: two lines (22 bytes) stay under a 25-byte cap, and the folder is created on demand.
        super::append_line_capped(&path, &line, 25).unwrap();
        super::append_line_capped(&path, &line, 25).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
        assert!(!old.exists());
        // The third line lands at 33 bytes, past the cap; the fourth rotates those three lines to `.old`.
        super::append_line_capped(&path, &line, 25).unwrap();
        super::append_line_capped(&path, "new", 25).unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap().lines().count(), 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
    }

    #[cfg(unix)]
    #[test]
    fn capped_log_refuses_links() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("target.jsonl");
        std::fs::write(&target, "").unwrap();
        let link = t.path().join("lean.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(super::append_line_capped(&link, "row", super::LOG_CAP).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
        // A link planted at the `.old` name blocks the rotation instead of being followed.
        let real = t.path().join("real.jsonl");
        std::fs::write(&real, "x".repeat(40)).unwrap();
        std::os::unix::fs::symlink(&target, t.path().join("real.jsonl.old")).unwrap();
        assert!(super::append_line_capped(&real, "row", 10).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
    }

    #[cfg(windows)]
    #[test]
    fn capped_log_refuses_links() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let junction = t.path().join("junction");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed");
        assert!(
            super::append_line_capped(&junction.join("lean.jsonl"), "row", super::LOG_CAP).is_err()
        );
        assert!(!target.join("lean.jsonl").exists());
    }

    #[test]
    fn append_line_capped_concurrent_rotation_preserves_history_and_private_dir() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("usage");
        let path = dir.join("lean.jsonl");
        let old = dir.join("lean.jsonl.old");
        let workers: Vec<_> = (0..8)
            .map(|w| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..25 {
                        let line = format!(r#"{{"w":{w},"i":{i},"pad":"{}"}}"#, "x".repeat(60));
                        super::append_line_capped(&path, &line, 512).unwrap();
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        assert!(path.exists());
        assert!(old.exists(), "expected rotation to create .old");
        let old_lines = std::fs::read_to_string(&old).unwrap();
        assert!(
            old_lines.lines().count() >= 4,
            "concurrent rotation overwrote .old with too few lines: {}",
            old_lines.lines().count()
        );
        #[cfg(windows)]
        assert!(
            !super::dir_needs_acl_restriction(&dir).unwrap(),
            "parent dir created by append_line_capped should have private ACL"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }
}

#[cfg(test)]
mod write_private_tests {
    use super::*;

    #[test]
    fn write_private_concurrent_writers_never_collide_or_leak_temp_files() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        ensure_private_dir(&state).unwrap();
        let shared_target = state.join("daemon.token");
        let workers: Vec<_> = (0..12)
            .map(|i| {
                let shared_target = shared_target.clone();
                let per_thread = state.join(format!("key-{i}.secret"));
                std::thread::spawn(move || {
                    let payload = format!("secret-{i:02}-{}", "x".repeat(32));
                    write_private(&shared_target, payload.as_bytes()).unwrap();
                    assert!(write_private(&per_thread, payload.as_bytes()).unwrap());
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let shared = std::fs::read_to_string(&shared_target).unwrap();
        assert!(shared.starts_with("secret-"), "{shared}");
        let entries: Vec<_> = std::fs::read_dir(&state)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !entries.iter().any(|n| n.contains(".tmp")),
            "leftover temp files: {entries:?}"
        );
    }

    #[test]
    fn write_private_rejects_links_and_cleans_up_temp_on_hard_link_error() {
        let t = tempfile::tempdir().unwrap();
        let real_dir = t.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let link_dir = t.path().join("linked");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link_dir)
                    .arg(&real_dir)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok()
            }
        };
        assert!(linked, "creating directory link failed");
        assert!(write_private(&link_dir.join("daemon.token"), b"abc").is_err());
        assert!(!real_dir.join("daemon.token").exists());

        // When `hard_link` fails (`AlreadyExists`), the temp file is still cleaned up.
        let existing = real_dir.join("existing.secret");
        assert!(write_private(&existing, b"first").unwrap());
        assert!(!write_private(&existing, b"second").unwrap());
        assert_eq!(std::fs::read(&existing).unwrap(), b"first");
        let leftovers: Vec<_> = std::fs::read_dir(&real_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec!["existing.secret".to_string()]);
    }

    #[test]
    fn token_file_is_read_bounded_and_only_as_a_regular_file() {
        let t = tempfile::tempdir().unwrap();
        let ok = t.path().join("ok.token");
        std::fs::write(&ok, "a".repeat(64)).unwrap();
        assert_eq!(read_token_file(&ok).unwrap(), "a".repeat(64));

        let big = t.path().join("big.token");
        std::fs::write(&big, "a".repeat(MAX_TOKEN_BYTES as usize + 1)).unwrap();
        let err = read_token_file(&big).unwrap_err();
        assert!(format!("{err:#}").contains("larger than"), "{err:#}");

        let dir = t.path().join("dir.token");
        std::fs::create_dir(&dir).unwrap();
        assert!(read_token_file(&dir).is_err());

        let real = t.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("x.token"), "a".repeat(64)).unwrap();
        let link = t.path().join("link");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real, &link).is_ok();
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .is_ok_and(|o| o.status.success());
        if linked {
            let err = read_token_file(&link.join("x.token")).unwrap_err();
            assert!(
                format!("{err:#}").contains("symlinks/reparse points"),
                "{err:#}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_private_lazy_tightens_an_existing_loose_file_by_handle() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("k");
        std::fs::write(&path, b"x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!write_private(&path, b"y").unwrap());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn write_private_fast_path_skips_generator_and_still_rejects_links() {
        let t = tempfile::tempdir().unwrap();
        let real_dir = t.path().join("real");
        ensure_private_dir(&real_dir).unwrap();
        let existing = real_dir.join("daemon.token");
        assert!(write_private(&existing, b"first").unwrap());

        // Existing regular file returns Ok(false) without invoking the payload generator or leaving temp files.
        let created = write_private_lazy(&existing, || {
            panic!("payload generator must not run when file already exists")
        })
        .unwrap();
        assert!(!created);
        assert!(!write_private(&existing, b"second").unwrap());
        assert_eq!(std::fs::read(&existing).unwrap(), b"first");
        let entries: Vec<_> = std::fs::read_dir(&real_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["daemon.token".to_string()]);

        // Symlinks/junctions to an already-existing regular file must still be rejected before the fast path.
        let link_dir = t.path().join("linked");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link_dir)
                    .arg(&real_dir)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok()
            }
        };
        assert!(linked, "creating directory link failed");
        assert!(write_private(&link_dir.join("daemon.token"), b"third").is_err());
        assert_eq!(std::fs::read(&existing).unwrap(), b"first");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
            let created = write_private_lazy(&existing, || {
                panic!("payload generator must not run on unix chmod fast path")
            })
            .unwrap();
            assert!(!created);
            let mode = std::fs::metadata(&existing).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn ensure_private_dir_secures_all_missing_ancestors() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a");
        let b = a.join("b");
        let leaf = b.join("state");
        ensure_private_dir(&leaf).unwrap();

        for dir in [&a, &b, &leaf] {
            assert!(dir.is_dir(), "{} should exist", dir.display());
            #[cfg(windows)]
            assert!(
                !dir_needs_acl_restriction(dir).unwrap(),
                "{} should have private owner-only ACL",
                dir.display()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(dir).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700, "{} should be 0700", dir.display());
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn write_private_secures_and_tightens_inside_loose_parent_dir() {
        let t = tempfile::tempdir().unwrap();
        let loose_dir = t.path().join("loose");
        std::fs::create_dir_all(&loose_dir).unwrap();
        let grant = std::process::Command::new("icacls")
            .arg(&loose_dir)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(
            grant.status.success(),
            "icacls grant failed: {}",
            String::from_utf8_lossy(&grant.stderr)
        );

        let secret = loose_dir.join("daemon.token");
        assert!(write_private(&secret, b"tok1").unwrap());
        assert!(
            !dir_needs_acl_restriction(&secret).unwrap(),
            "newly created secret file must have owner-only ACL even in loose parent"
        );

        // Pre-existing loose file is tightened by write_private_lazy fast path.
        let pre_existing = loose_dir.join("audit.key");
        std::fs::write(&pre_existing, b"key1").unwrap();
        assert!(
            dir_needs_acl_restriction(&pre_existing).unwrap(),
            "pre-existing file in loose parent should initially need restriction"
        );
        let created = write_private_lazy(&pre_existing, || {
            panic!("payload generator must not run when file already exists")
        })
        .unwrap();
        assert!(!created);
        assert!(
            !dir_needs_acl_restriction(&pre_existing).unwrap(),
            "pre-existing loose secret file must be tightened"
        );
    }

    #[test]
    fn fix_private_dir_rejects_links() {
        let t = tempfile::tempdir().unwrap();
        let real_dir = t.path().join("real");
        ensure_private_dir(&real_dir).unwrap();
        let link_dir = t.path().join("link");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link_dir)
                    .arg(&real_dir)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok()
            }
        };
        assert!(linked, "creating directory link failed");
        assert!(fix_private_dir(&link_dir).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn fix_private_dir_tightens_protected_dacl_with_explicit_non_owner_ace() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("protected_loose");
        ensure_private_dir(&dir).unwrap();
        assert!(!dir_needs_acl_restriction(&dir).unwrap());

        let inh = std::process::Command::new("icacls")
            .arg(&dir)
            .arg("/inheritance:d")
            .output()
            .unwrap();
        assert!(inh.status.success());
        let grant = std::process::Command::new("icacls")
            .arg(&dir)
            .args(["/grant", "*S-1-1-0:R"])
            .output()
            .unwrap();
        assert!(grant.status.success());

        assert!(
            dir_needs_acl_restriction(&dir).unwrap(),
            "protected DACL with explicit Everyone ACE must be detected"
        );
        fix_private_dir(&dir).unwrap();
        assert!(
            !dir_needs_acl_restriction(&dir).unwrap(),
            "fix_private_dir must remove explicit Everyone ACE"
        );
    }

    #[test]
    fn state_dir_ignores_empty_footnote_state_dir() {
        let got = state_dir_with(|k| match k {
            "FOOTNOTE_STATE_DIR" => Some(std::ffi::OsString::from("")),
            "LOCALAPPDATA" => Some(std::ffi::OsString::from("/local")),
            "XDG_STATE_HOME" => Some(std::ffi::OsString::from("/xdg")),
            _ => None,
        })
        .unwrap();
        let expected = if cfg!(windows) {
            PathBuf::from("/local").join("footnote")
        } else {
            PathBuf::from("/xdg").join("footnote")
        };
        assert_eq!(got, expected);
    }

    #[test]
    fn state_dir_preserves_nonempty_explicit_override() {
        let got = state_dir_with(|k| match k {
            "FOOTNOTE_STATE_DIR" => Some(std::ffi::OsString::from("/explicit")),
            "LOCALAPPDATA" | "XDG_STATE_HOME" => Some(std::ffi::OsString::from("/fallback")),
            _ => None,
        })
        .unwrap();
        assert_eq!(got, PathBuf::from("/explicit"));
    }

    #[test]
    fn state_dir_ignores_empty_platform_env_vars() {
        let err = state_dir_with(|k| match k {
            "FOOTNOTE_STATE_DIR" | "LOCALAPPDATA" | "XDG_STATE_HOME" | "HOME" => {
                Some(std::ffi::OsString::from(""))
            }
            _ => None,
        });
        assert!(err.is_err());

        if !cfg!(windows) {
            let got = state_dir_with(|k| match k {
                "XDG_STATE_HOME" => Some(std::ffi::OsString::from("")),
                "HOME" => Some(std::ffi::OsString::from("/home/user")),
                _ => None,
            })
            .unwrap();
            assert_eq!(got, PathBuf::from("/home/user/.local/state/footnote"));
        }
    }

    #[test]
    fn append_line_refuses_links() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("target");
        std::fs::create_dir_all(&target_dir).unwrap();
        let link_dir = dir.path().join("link");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &link_dir.to_string_lossy(),
                    &target_dir.to_string_lossy(),
                ])
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target_dir, &link_dir).unwrap();
        }
        let err = append_line(&link_dir.join("log.jsonl"), "hello").unwrap_err();
        assert!(
            err.to_string().contains("link") || err.to_string().contains("junction"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn load_or_create_key_accepts_raw_32_byte_non_utf8_key() {
        let t = tempfile::tempdir().unwrap();
        let key_file = t.path().join("audit.key");
        let raw_key = [0xff_u8; 32];
        std::fs::write(&key_file, raw_key).unwrap();
        let loaded = load_or_create_key_at(&key_file).unwrap();
        assert_eq!(loaded, key_file);
        assert_eq!(std::fs::read(&key_file).unwrap(), raw_key);
    }

    #[cfg(windows)]
    #[test]
    fn windows_sharing_and_lock_errors_are_retried() {
        assert!(is_windows_sharing_or_lock_error(
            &std::io::Error::from_raw_os_error(32)
        ));
        assert!(is_windows_sharing_or_lock_error(
            &std::io::Error::from_raw_os_error(33)
        ));
        assert!(is_windows_sharing_or_lock_error(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied"
        )));
    }

    #[test]
    fn make_file_private_and_ensure_private_dir_reject_links_and_parent_dir() {
        let t = tempfile::tempdir().unwrap();
        let real_dir = t.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let secret = real_dir.join("secret.key");
        std::fs::write(&secret, b"secret").unwrap();

        assert!(
            ensure_private_dir(&real_dir.join("sub").join("..").join("state")).is_err(),
            "ensure_private_dir must reject ParentDir"
        );
        assert!(
            make_file_private(&real_dir.join("sub").join("..").join("secret.key")).is_err(),
            "make_file_private must reject ParentDir"
        );

        let link_dir = t.path().join("link");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link_dir)
                    .arg(&real_dir)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok()
            }
        };
        assert!(linked, "creating directory link failed");
        assert!(
            ensure_private_dir(&link_dir).is_err(),
            "ensure_private_dir must reject existing link"
        );
        assert!(
            make_file_private(&link_dir.join("secret.key")).is_err(),
            "make_file_private must reject path through link"
        );
    }
}
