// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: core-fb7e2393bc0ab4ff
// Even the smallest crate can change the course of the future.

//! Footnote's shared foundations: state folder, keys, audit log, metrics, safe file access (ADR 0001).
use anyhow::{Result, bail};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::{fs, path::Path};

pub mod audit;
mod cache;
pub mod config;
pub mod jobs;
pub mod metrics;
pub mod net;
pub mod path_map;
#[cfg(any(windows, unix))]
pub mod pipe_drain;
pub mod plugin_verify;
pub mod redact;
pub mod routing;
pub mod state;
pub use path_map::path_hash_key;

/// Returns whether `part` is a valid npm scope or package segment.
pub fn is_valid_npm_part(part: &str) -> bool {
    !part.is_empty()
        && !part.starts_with('.')
        && !part.ends_with('.')
        && !part.contains("..")
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

/// Whether a path segment names git metadata, including Windows spellings that resolve to it
/// (case, trailing dots/spaces, `::$DATA`-style stream suffixes, and the `GIT~1` short name).
pub fn is_git_segment(seg: &str) -> bool {
    let name = seg.split(':').next().unwrap_or(seg);
    let name = name.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    name == ".git" || name == "git~1"
}

/// Collapses runs of Unicode whitespace into single ASCII spaces and trims leading/trailing whitespace.
#[must_use]
pub fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Normalizes a memory or project scope name (trimmed, lowercased, mapping `"user"` to `"global"`).
#[must_use]
pub fn normalize_scope(scope: &str) -> String {
    let s = scope.trim().to_lowercase();
    if s == "user" { "global".into() } else { s }
}

/// Resolve an executable by its path relative to the Windows system directory.
#[cfg(windows)]
pub fn windows_system_executable(executable: &str) -> std::io::Result<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::io::{Error, ErrorKind};
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Component, PathBuf};
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let relative = Path::new(executable);
    if executable.is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "expected a path under System32",
        ));
    }
    let mut buffer = [0; 260];
    // SAFETY: the buffer is writable for the given number of UTF-16 units.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 {
        return Err(Error::last_os_error());
    }
    if len >= buffer.len() {
        return Err(Error::other("Windows system directory exceeds the buffer"));
    }
    let path = PathBuf::from(OsString::from_wide(&buffer[..len])).join(relative);
    if !path.is_absolute() || !path.is_file() {
        return Err(Error::new(
            ErrorKind::NotFound,
            format!("missing Windows system executable: {}", path.display()),
        ));
    }
    Ok(path)
}

/// Ends a child and every process it started, then reaps it. On Windows a plain kill ends only the child, so a `.cmd`
/// launcher's node or cargo's build scripts would go on; `taskkill /T` ends the tree first. It runs only while the child is
/// alive: once it has exited, its PID may already belong to another process. Elsewhere this is a plain kill.
pub fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    if child.try_wait().is_ok_and(|status| status.is_none())
        && let Ok(taskkill) = windows_system_executable("taskkill.exe")
    {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        let _ = std::process::Command::new(taskkill)
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
fn windows_executable_extension(ext: &OsStr) -> bool {
    ["exe", "com", "bat", "cmd"]
        .iter()
        .any(|supported| ext.eq_ignore_ascii_case(supported))
}

/// Finds `program` in the absolute `PATH` directories (never the working directory, `.` or an empty entry), skipping any candidate whose directory or resolved target lies
/// inside one of `excluded` (the working directory, a project root). Fails closed if an excluded path cannot be resolved.
pub fn resolve_on_path(
    program: &str,
    path: &OsStr,
    _pathext: Option<&OsStr>,
    excluded: &[&Path],
) -> Option<PathBuf> {
    resolve_on_path_with_shallow(program, path, _pathext, excluded, &[])
}

/// Like [`resolve_on_path`], but treats any `excluded` directory that is a filesystem root or matches one of `shallow_roots`
/// as shallow-only: candidates directly inside it are still refused, while subdirectories beneath it are allowed.
pub fn resolve_on_path_with_shallow(
    program: &str,
    path: &OsStr,
    _pathext: Option<&OsStr>,
    excluded: &[&Path],
    shallow_roots: &[&Path],
) -> Option<PathBuf> {
    let excluded: Vec<PathBuf> = excluded
        .iter()
        .map(|dir| dir.canonicalize().ok())
        .collect::<Option<_>>()?;
    let shallow_roots: Vec<PathBuf> = shallow_roots
        .iter()
        .filter_map(|dir| dir.canonicalize().ok())
        .collect();
    let is_shallow =
        |dir: &Path| dir.parent().is_none() || shallow_roots.iter().any(|root| root == dir);
    let is_excluded_program = |program: &Path| {
        excluded.iter().any(|dir| {
            if is_shallow(dir) {
                program.parent() == Some(dir.as_path())
            } else {
                program.starts_with(dir)
            }
        })
    };
    let is_excluded_dir = |path_dir: &Path| {
        if excluded.is_empty() {
            return false;
        }
        let canonical = path_dir.canonicalize().ok();
        if let Some(ref c) = canonical
            && excluded
                .iter()
                .any(|dir| is_shallow(dir) && c.as_path() == dir.as_path())
        {
            return true;
        }
        if !excluded.iter().any(|dir| !is_shallow(dir)) {
            return false;
        }
        // Canonicalize each ancestor once across all non-shallow excluded dirs (reusing `path_dir`).
        for (i, parent) in path_dir.ancestors().enumerate() {
            let p = if i == 0 { canonical.as_deref() } else { None };
            let owned;
            let resolved = match p {
                Some(c) => c,
                None => match parent.canonicalize() {
                    Ok(c) => {
                        owned = c;
                        owned.as_path()
                    }
                    Err(_) => continue,
                },
            };
            if excluded
                .iter()
                .any(|dir| !is_shallow(dir) && resolved.starts_with(dir))
            {
                return true;
            }
        }
        false
    };
    #[cfg(windows)]
    let names: Vec<_> = _pathext
        .filter(|ext| !ext.is_empty())
        .unwrap_or(OsStr::new(".COM;.EXE;.BAT;.CMD"))
        .to_string_lossy()
        .split(';')
        .filter_map(|ext| ext.trim().strip_prefix('.'))
        .filter(|ext| windows_executable_extension(OsStr::new(ext)))
        .map(|ext| format!("{program}.{ext}"))
        .collect();
    #[cfg(not(windows))]
    let names = [program];

    for dir in std::env::split_paths(path).filter(|dir| dir.is_absolute()) {
        if is_excluded_dir(&dir) {
            continue;
        }
        let Ok(canon_dir) = dir.canonicalize() else {
            continue;
        };
        for name in &names {
            let candidate = canon_dir.join(name);
            let Ok(canonical) = candidate.canonicalize() else {
                continue;
            };
            // Check source ancestors and final target: a link outside an excluded dir can point inside it,
            // and a script path with `%` or a shadowed `.exe` must fail whether checked on the link or target.
            if is_excluded_program(&canonical)
                || !is_executable_file(&canonical)
                || !is_executable_file(&candidate)
            {
                continue;
            }
            // Keep the link's filename for multicall proxies (e.g. rustup's `rust-analyzer -> rustup`),
            // which dispatch on argv[0]; for regular files return the canonical path (exact on-disk casing).
            if candidate
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
            {
                return Some(candidate);
            }
            return Some(canonical);
        }
    }
    None
}

/// Whether `program` is a regular file this platform can launch safely: an execute bit on Unix; on Windows a supported
/// extension, no `%` in a script path and no `.exe` shadowing a script.
#[must_use]
pub fn is_executable_file(program: &Path) -> bool {
    let Ok(metadata) = program.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        let Some(ext) = program
            .extension()
            .filter(|ext| windows_executable_extension(ext))
        else {
            return false;
        };
        if ext.eq_ignore_ascii_case("exe") {
            return true;
        }
        if (ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
            && program.as_os_str().as_encoded_bytes().contains(&b'%')
        {
            return false; // cmd.exe can expand variables in the script path.
        }
        // Rust checks for an appended .exe even when given an absolute script path.
        let mut shadow = program.as_os_str().to_os_string();
        shadow.push(".exe");
        std::fs::symlink_metadata(shadow)
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    }
}

pub const MAX_FILE: u64 = 16 * 1024 * 1024;

/// Wall-clock time in Unix milliseconds; 0 if the clock is set before 1970.
#[must_use]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
/// Wall-clock time in Unix seconds; 0 if the clock is set before 1970.
#[must_use]
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `now_secs` as `i64` (SQLite and signed-day arithmetic); saturates instead of wrapping.
#[must_use]
pub fn now_secs_i64() -> i64 {
    i64::try_from(now_secs()).unwrap_or(i64::MAX)
}

/// Wall-clock time in Unix nanoseconds; 0 if the clock is set before 1970, saturating at `i64::MAX`.
#[must_use]
pub fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// A path with forward slashes, for config files, JSON and output that must read the same on every platform.
#[must_use]
pub fn portable(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Estimated LLM tokens for a UTF-8 payload: about 4 bytes per token, rounded up.
#[must_use]
pub const fn tokens_est(bytes: u64) -> u64 {
    bytes.div_ceil(4)
}

#[must_use]
pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 15)]));
    }
    out
}
#[must_use]
pub fn hash(data: &[u8]) -> String {
    hex_lower(&Sha256::digest(data))
}

/// Hash bytes as they are read, optionally copying them to a writer.
pub fn hash_copy<R: Read, W: Write>(reader: R, writer: W) -> io::Result<String> {
    hash_copy_with_buf(reader, writer, &mut vec![0_u8; 1 << 20])
}

/// [`hash_copy`] through a caller's scratch buffer, which must not be empty.
pub fn hash_copy_with_buf<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    buffer: &mut [u8],
) -> io::Result<String> {
    if buffer.is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut hasher = Sha256::new();
    loop {
        let n = reader.read(buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        writer.write_all(&buffer[..n])?;
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Hash a reader without retaining its contents.
pub fn hash_reader(reader: impl Read) -> io::Result<String> {
    hash_copy(reader, io::sink())
}

/// Streaming SHA-256 over `ring` (BoringSSL assembly, hardware accelerated): the one hasher the workspace uses.
#[derive(Clone)]
pub struct Sha256(ring::digest::Context);

impl Sha256 {
    #[must_use]
    pub fn new() -> Self {
        Self(ring::digest::Context::new(&ring::digest::SHA256))
    }

    pub fn update(&mut self, data: impl AsRef<[u8]>) {
        self.0.update(data.as_ref());
    }

    #[must_use]
    pub fn finalize(self) -> [u8; 32] {
        let mut out = [0_u8; 32];
        out.copy_from_slice(self.0.finish().as_ref());
        out
    }

    #[must_use]
    pub fn digest(data: impl AsRef<[u8]>) -> [u8; 32] {
        let mut hasher = Self::new();
        hasher.update(data);
        hasher.finalize()
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

/// Lets serializers such as `serde_json::to_writer` stream straight into the hash.
impl Write for Sha256 {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
/// Build a child process with a scrubbed environment.
///
/// The MCP host spawns this binary inside the agent's own environment, which
/// typically carries provider credentials (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`,
/// GitHub tokens, ...). Helper subprocesses parse untrusted documents, so they
/// must never inherit those secrets. Only the variables a helper genuinely needs
/// are passed through; everything else is dropped.
pub fn helper_env(cmd: &mut std::process::Command) {
    cmd.env_clear();
    for key in [
        "PATH",
        "SYSTEMDRIVE",
        "SYSTEMROOT",
        "WINDIR",
        "TMPDIR",
        "TMP",
        "TEMP",
        "HOME",
        "USERPROFILE",
        "LOCALAPPDATA",
        "APPDATA",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
    ] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
}
/// A read-only `git` query that a repository's own config cannot use to start a program.
///
/// Footnote only asks git questions (`ls-files`, `rev-parse`, `remote get-url`, `status`). A repository's
/// `.git/config` can still name a program git runs while answering them: `core.fsmonitor` runs on every index
/// read. The container image trusts every mounted repository for ownership (`safe.directory`), and there the
/// state volume holds every project's memories and the audit key. So the query turns fsmonitor off on the
/// command line, which outranks the repository's config. On Windows, only absolute PATH entries
/// outside the process and checkout working directories can supply Git. `--no-optional-locks` keeps `status` from rewriting
/// the index (a read-only mount, or the user's own git running at the same moment). Filter drivers (`git status`)
/// are handled by the memory hook, which skips `status` for a repository that defines its own.
///
/// A repository can also turn on `log.showSignature` and name the verifier (`gpg.program`, `gpg.openpgp.program`,
/// `gpg.ssh.program`, `gpg.x509.program`), which `log` and `show` then run on a signed commit. Signature display is off
/// and every verifier is empty, so a format that asks for a signature starts nothing either. In a partial clone, reading
/// a missing object fetches it through the repository's remote settings (`remote.<name>.uploadpack`, `core.sshCommand`):
/// `GIT_NO_LAZY_FETCH` turns that off.
///
/// Stat checks compare only mtime, size and mode (`core.checkStat=minimal`, `core.trustctime=false`). A
/// repository mounted into a container keeps the host's index, whose inode, device and ctime never match. A full
/// check made `status` re-hash every file, and with a Windows checkout's CRLF it listed every file as changed.
pub fn git_command(cwd: &Path) -> std::io::Result<std::process::Command> {
    git_command_with(cwd, |k| std::env::var_os(k))
}

fn git_command_with(
    cwd: &Path,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> std::io::Result<std::process::Command> {
    #[cfg(windows)]
    let mut cmd = {
        let here = std::env::current_dir()?.canonicalize()?;
        let checkout = cwd.canonicalize()?;
        let home = env("USERPROFILE").map(PathBuf::from);
        let shallow_roots: Vec<&Path> = home.iter().map(PathBuf::as_path).collect();
        let git = env("PATH")
            .and_then(|path| {
                resolve_on_path_with_shallow(
                    "git",
                    &path,
                    Some(std::ffi::OsStr::new(".exe")),
                    &[&here, &checkout],
                    &shallow_roots,
                )
            })
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "git.exe not found on PATH")
            })?;
        std::process::Command::new(git)
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let _ = env;
        std::process::Command::new("git")
    };
    cmd.args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.checkStat=minimal",
        "-c",
        "core.trustctime=false",
        "-c",
        "log.showSignature=false",
        "-c",
        "gpg.program=",
        "-c",
        "gpg.openpgp.program=",
        "-c",
        "gpg.ssh.program=",
        "-c",
        "gpg.x509.program=",
    ])
    .env("GIT_NO_LAZY_FETCH", "1")
    .current_dir(cwd)
    .stdin(std::process::Stdio::null());
    Ok(cmd)
}

#[must_use]
pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Borrow the UTF-16 code units of a non-null, NUL-terminated Win32 `PWSTR`.
///
/// # Safety
/// `ptr` must be non-null and point to a NUL-terminated UTF-16 buffer that remains valid for `'a`.
#[cfg(windows)]
pub(crate) unsafe fn pwstr_as_u16_slice<'a>(ptr: *const u16) -> &'a [u16] {
    let mut len = 0usize;
    // SAFETY: caller guarantees `ptr` is non-null and NUL-terminated.
    while unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `ptr` points to `len` initialized `u16` code units within the same allocation.
    unsafe { std::slice::from_raw_parts(ptr, len) }
}

#[must_use]
pub fn is_link(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| is_link_meta(&m))
}
/// [`is_link`] on metadata already taken with `fs::symlink_metadata`, so a caller
/// that needs the metadata anyway pays one stat call, not two.
#[must_use]
pub fn is_link_meta(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        m.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        m.file_type().is_symlink()
    }
}
/// Private scratch directory for helper input/output: `TMPDIR`, else a per-user
/// folder (`%LOCALAPPDATA%` on Windows, `~/.cache` elsewhere). Created on demand,
/// never behind a link; a fallback folder is created private to the current user.
pub fn scratch_dir() -> Result<std::path::PathBuf> {
    create_scratch_dir(|k| std::env::var_os(k))
}

fn create_scratch_dir<F>(mut get_env: F) -> Result<std::path::PathBuf>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    let user_tmpdir = get_env("TMPDIR").is_some_and(|v| !v.is_empty());
    let scratch = scratch_dir_with(get_env)?;
    no_links(&scratch)?;
    if user_tmpdir {
        std::fs::create_dir_all(&scratch)?;
    } else {
        state::ensure_private_dir(&scratch)?;
    }
    Ok(scratch)
}

fn scratch_dir_with<F>(mut get_env: F) -> Result<std::path::PathBuf>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    get_env("TMPDIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            get_env("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(|p| std::path::PathBuf::from(p).join("Footnote/scratch"))
        })
        .or_else(|| {
            get_env("HOME")
                .filter(|v| !v.is_empty())
                .map(|p| std::path::PathBuf::from(p).join(".cache/Footnote/scratch"))
        })
        .ok_or_else(|| anyhow::anyhow!("configure TMPDIR for helper scratch space"))
}

pub fn no_links(p: &Path) -> Result<()> {
    no_links_with_leaf_meta(p).map(|_| ())
}

/// [`no_links`], handing back the leaf's `symlink_metadata` the walk already took, so a caller that needs it does not
/// stat the leaf twice. The inner result is what `fs::symlink_metadata(p)` would give.
pub fn no_links_leaf_meta(p: &Path) -> Result<io::Result<fs::Metadata>> {
    Ok(match no_links_with_leaf_meta(p)? {
        Some(meta) => Ok(meta),
        None => fs::symlink_metadata(p),
    })
}

/// In-process caches for small files and folder listings, valid while every path they were built from keeps its stamp.
///
/// A hit costs one `symlink_metadata` per watched path. Loaders run [`no_links`] themselves, so the link walk happens on
/// every miss. A hit does not walk: an ancestor turned into a link keeps the leaf's stamp, so a caller whose answer
/// sends someone to open a path, or that refused links on every call, runs [`no_links`] around the lookup. Nothing is kept when a watched path is a link, was modified within [`RACY`] (a second write could share
/// its timestamp), when the loader fails, or when the key is relative.
pub mod stamped {
    use super::{Path, Result, fs, is_link_meta};
    use std::any::{Any, TypeId};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, SystemTime};

    const RACY: Duration = Duration::from_millis(50);
    const MAX_ENTRIES: usize = 512;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Stamp {
        len: u64,
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
        dir: bool,
        /// Device, inode and status-change time on Unix; zero elsewhere.
        id: (u64, u64, i64, i64),
    }

    fn stamp(meta: &fs::Metadata) -> Stamp {
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
        };
        #[cfg(not(unix))]
        let id = (0, 0, 0, 0);
        Stamp {
            len: meta.len(),
            modified: meta.modified().ok(),
            created: meta.created().ok(),
            dir: meta.is_dir(),
            id,
        }
    }

    /// The paths a loader read, stamped before it read them. A missing path is a stamp too.
    #[derive(Default)]
    pub struct Watch {
        seen: Vec<(PathBuf, Option<Stamp>)>,
        uncacheable: bool,
    }

    impl Watch {
        /// Stamp `path`. Call before reading it, so a change made during the read is seen next time.
        pub fn path(&mut self, path: &Path) {
            let now = match fs::symlink_metadata(path) {
                Ok(meta) => {
                    let racy = meta.modified().map_or(true, |m| {
                        SystemTime::now()
                            .duration_since(m)
                            .map_or(true, |age| age < RACY)
                    });
                    self.uncacheable |= racy || is_link_meta(&meta);
                    Some(stamp(&meta))
                }
                Err(e) => {
                    self.uncacheable |= e.kind() != std::io::ErrorKind::NotFound;
                    None
                }
            };
            self.seen.push((path.to_path_buf(), now));
        }

        /// Keep this load's value out of the cache (a partial or failed read).
        pub fn uncacheable(&mut self) {
            self.uncacheable = true;
        }
    }

    type Value = Arc<dyn Any + Send + Sync>;
    type Seen = Arc<Vec<(PathBuf, Option<Stamp>)>>;
    static CACHE: Mutex<BTreeMap<(PathBuf, TypeId), (Seen, Value)>> = Mutex::new(BTreeMap::new());

    fn cache() -> MutexGuard<'static, BTreeMap<(PathBuf, TypeId), (Seen, Value)>> {
        CACHE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The value `load` made for `(key, T)`, reloaded when a path it watched changed.
    pub fn get_or_load<T: Send + Sync + 'static>(
        key: &Path,
        load: impl FnOnce(&mut Watch) -> Result<T>,
    ) -> Result<Arc<T>> {
        let id = (key.to_path_buf(), TypeId::of::<T>());
        let hit = cache().get(&id).cloned();
        if let Some((seen, value)) = hit
            && seen
                .iter()
                .all(|(path, then)| match fs::symlink_metadata(path) {
                    Ok(meta) => !is_link_meta(&meta) && *then == Some(stamp(&meta)),
                    Err(e) => e.kind() == std::io::ErrorKind::NotFound && then.is_none(),
                })
            && let Ok(value) = value.downcast::<T>()
        {
            return Ok(value);
        }
        let mut watch = Watch::default();
        let value = Arc::new(load(&mut watch)?);
        let mut map = cache();
        if watch.uncacheable || watch.seen.is_empty() || !key.is_absolute() {
            map.remove(&id);
        } else {
            if map.len() >= MAX_ENTRIES && !map.contains_key(&id) {
                map.clear();
            }
            let kept: Value = value.clone();
            map.insert(id, (Arc::new(watch.seen), kept));
        }
        Ok(value)
    }

    /// Drop every cached value (an idle daemon gives the memory back).
    pub fn clear() {
        cache().clear();
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::Cell;

        fn age(path: &Path) {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(60))
                .unwrap();
        }

        #[test]
        fn a_value_is_reused_until_a_watched_file_changes() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.txt");
            let loads = Cell::new(0);
            let read = || {
                get_or_load(&path, |watch| {
                    watch.path(&path);
                    loads.set(loads.get() + 1);
                    Ok(fs::read_to_string(&path).unwrap_or_default())
                })
                .unwrap()
            };
            fs::write(&path, "one").unwrap();
            assert_eq!(*read(), "one");
            assert_eq!(*read(), "one");
            assert_eq!(loads.get(), 2, "a fresh write is never cached");
            age(&path);
            read();
            read();
            assert_eq!(loads.get(), 3);
            fs::write(&path, "three").unwrap();
            assert_eq!(*read(), "three");
            fs::remove_file(&path).unwrap();
            assert_eq!(*read(), "");
            read();
            assert_eq!(loads.get(), 5, "a missing file is a stamp too");
        }

        #[test]
        fn errors_are_not_cached() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("missing");
            let loads = Cell::new(0);
            for _ in 0..2 {
                let got = get_or_load::<u8>(&path, |watch| {
                    watch.path(&path);
                    loads.set(loads.get() + 1);
                    anyhow::bail!("no")
                });
                assert!(got.is_err());
            }
            assert_eq!(loads.get(), 2);
        }
    }
}

fn no_links_with_leaf_meta(p: &Path) -> Result<Option<fs::Metadata>> {
    use std::path::{Component, PathBuf};

    if p.as_os_str().is_empty() {
        let _ = std::path::absolute(p)?;
    }

    let walk_components = |cur: &mut PathBuf,
                           components: std::path::Components<'_>,
                           last_meta: &mut Option<fs::Metadata>|
     -> Result<()> {
        for comp in components {
            match comp {
                Component::Prefix(pr) => {
                    cur.push(pr.as_os_str());
                    *last_meta = None;
                }
                Component::RootDir => {
                    cur.push(Component::RootDir);
                    *last_meta = None;
                }
                Component::CurDir => {}
                Component::Normal(seg) => {
                    cur.push(seg);
                    match fs::symlink_metadata(&*cur) {
                        Ok(m) => {
                            if is_link_meta(&m) {
                                bail!("symlinks/reparse points are not allowed");
                            }
                            *last_meta = Some(m);
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                            ) =>
                        {
                            *last_meta = None;
                        }
                        Err(e) => {
                            return Err(anyhow::Error::new(e)
                                .context(format!("inspect path component {}", cur.display())));
                        }
                    }
                }
                Component::ParentDir => {
                    cur.pop();
                    *last_meta = None;
                }
            }
        }
        Ok(())
    };

    let mut cur = PathBuf::new();
    let mut last_meta = None;
    let mut comps = p.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Prefix(_)), Some(Component::RootDir)) => {
            walk_components(&mut cur, p.components(), &mut last_meta)?;
        }
        (Some(Component::RootDir), _) if !cfg!(windows) => {
            walk_components(&mut cur, p.components(), &mut last_meta)?;
        }
        (Some(Component::Prefix(pr)), _) => {
            let base = std::path::absolute(Path::new(pr.as_os_str()))?;
            walk_components(&mut cur, base.components(), &mut last_meta)?;
            let mut rest = p.components();
            rest.next();
            walk_components(&mut cur, rest, &mut last_meta)?;
        }
        (Some(Component::RootDir), _) => {
            let root = std::path::absolute(Path::new("\\"))?;
            let mut root_comps = root.components();
            if let Some(Component::Prefix(pr)) = root_comps.next() {
                cur.push(pr.as_os_str());
            }
            walk_components(&mut cur, p.components(), &mut last_meta)?;
        }
        _ => {
            let cwd = std::env::current_dir()?;
            walk_components(&mut cur, cwd.components(), &mut last_meta)?;
            walk_components(&mut cur, p.components(), &mut last_meta)?;
        }
    }
    Ok(last_meta)
}
/// Reads a regular file of at most `MAX_FILE` bytes. The size and type are checked
/// on the opened handle and the read itself is capped, so a file that grows or is
/// swapped after the check cannot push more than `MAX_FILE + 1` bytes into memory.
pub fn bounded_read(p: &Path) -> Result<Vec<u8>> {
    // Cheap pre-check from leaf metadata so opening a FIFO or device never blocks; the handle is authoritative.
    if let Some(leaf_meta) = no_links_with_leaf_meta(p)?
        && !leaf_meta.is_file()
    {
        bail!("source must be a regular file");
    }
    bounded_read_checked(p)
}

/// Like [`bounded_read`], but returns `Ok(None)` when `p` does not exist.
pub fn bounded_read_optional(p: &Path) -> Result<Option<Vec<u8>>> {
    match bounded_read(p) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Read at most `max + 1` bytes of `reader` into the empty `out`; `false` when the source holds more than `max`.
pub(crate) fn read_capped(reader: impl Read, max: u64, out: &mut Vec<u8>) -> io::Result<bool> {
    reader.take(max.saturating_add(1)).read_to_end(out)?;
    Ok(out.len() as u64 <= max)
}

pub(crate) fn bounded_read_checked(p: &Path) -> Result<Vec<u8>> {
    let file = state::open_regular_read(p)?;
    let meta = file.metadata()?;
    if meta.len() > MAX_FILE {
        bail!("source exceeds 16 MiB");
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).saturating_add(1));
    if !read_capped(file, MAX_FILE, &mut bytes)? {
        bail!("source grew beyond bound");
    }
    Ok(bytes)
}

#[cfg(test)]
mod sha256_tests {
    use super::*;

    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const BLOCK_448: &str = "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1";
    const BLOCK_896: &str = "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1";
    const MILLION_A: &str = "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0";

    /// FIPS 180-4 / NIST CSRC SHA-256 examples: one block, two blocks, empty, and one million `a`.
    #[test]
    fn fips_180_4_vectors() {
        assert_eq!(hash(b""), EMPTY);
        assert_eq!(hash(b"abc"), ABC);
        assert_eq!(
            hash(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            BLOCK_448
        );
        assert_eq!(
            hash(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            ),
            BLOCK_896
        );
        assert_eq!(hash(&vec![b'a'; 1_000_000]), MILLION_A);
    }

    #[test]
    fn streaming_matches_one_shot_for_every_chunking() {
        let million = vec![b'a'; 1_000_000];
        for chunk in [1, 63, 64, 65, 997, 65_536] {
            let mut h = Sha256::new();
            for part in million.chunks(chunk) {
                h.update(part);
            }
            assert_eq!(hex_lower(&h.finalize()), MILLION_A, "chunk {chunk}");
        }
        let mut h = Sha256::new();
        h.update(b"a");
        h.update(b"b");
        h.update(b"c");
        let streamed: [u8; 32] = h.finalize();
        let one_shot: [u8; 32] = Sha256::digest(b"abc");
        assert_eq!(streamed, one_shot);
        assert_eq!(hex_lower(&one_shot), ABC);
    }

    #[test]
    fn hash_copy_hashes_and_copies_the_same_stream() {
        let input = vec![b'x'; (1 << 20) + 17];
        let mut output = Vec::new();
        let digest = hash_copy(input.as_slice(), &mut output).unwrap();
        assert_eq!(output, input);
        assert_eq!(digest, hash(&output));
        assert_eq!(hash_reader(input.as_slice()).unwrap(), digest);
    }

    /// The `write!("{b:02x}")` loop `hex_lower` replaced.
    fn hex_by_format(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn hex_lower_matches_the_formatted_output_on_every_byte_and_random_input() {
        assert_eq!(hex_lower(&[]), "");
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(hex_lower(&all), hex_by_format(&all));
        assert!(hex_lower(&all).starts_with("000102") && hex_lower(&all).ends_with("fdfeff"));
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for len in (0..300).chain([1023, 1024, 4096, 65_537]) {
            let bytes: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 24) as u8
                })
                .collect();
            assert_eq!(hex_lower(&bytes), hex_by_format(&bytes), "len {len}");
        }
    }
}

#[cfg(test)]
mod bounded_read_tests {
    use super::*;

    #[test]
    fn reads_a_file_at_the_bound_and_rejects_one_byte_over() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok.bin");
        fs::write(&ok, vec![7u8; MAX_FILE as usize]).unwrap();
        assert_eq!(bounded_read(&ok).unwrap().len() as u64, MAX_FILE);
        let big = dir.path().join("big.bin");
        fs::write(&big, vec![7u8; MAX_FILE as usize + 1]).unwrap();
        let err = bounded_read(&big).unwrap_err().to_string();
        assert!(err.contains("exceeds 16 MiB"), "{err}");
    }

    #[test]
    fn rejects_directories_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(bounded_read(dir.path()).is_err());
        assert!(bounded_read(&dir.path().join("nope")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_device_files() {
        // /dev/zero would read forever; it must be refused before any read.
        assert!(bounded_read(Path::new("/dev/zero")).is_err());
    }
}

#[cfg(test)]
mod no_links_tests {
    use super::no_links;
    use std::path::PathBuf;

    #[cfg(windows)]
    #[test]
    fn no_links_rejects_trailing_slash_and_parent_traversal_through_junction() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let junc = temp.path().join("junc");
        std::fs::create_dir(&target).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junc)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");

        let trailing = format!("{}\\", junc.display());
        assert!(
            no_links(&PathBuf::from(&trailing)).is_err(),
            "no_links should reject trailing backslash on junction: {trailing}"
        );
        assert!(
            no_links(&junc.join("..").join("target")).is_err(),
            "no_links should reject .. traversal through junction"
        );
        assert!(
            crate::config::validate_dir_option("library.corpora_dir", &trailing).is_err(),
            "validate_dir_option should reject trailing backslash on junction: {trailing}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn no_links_rejects_trailing_slash_and_parent_traversal_through_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let link = temp.path().join("link");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let trailing = format!("{}/", link.display());
        assert!(
            no_links(&PathBuf::from(&trailing)).is_err(),
            "no_links should reject trailing slash on symlink: {trailing}"
        );
        assert!(
            no_links(&link.join("..").join("target")).is_err(),
            "no_links should reject .. traversal through symlink"
        );
        assert!(
            crate::config::validate_dir_option("library.corpora_dir", &trailing).is_err(),
            "validate_dir_option should reject trailing slash on symlink: {trailing}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn no_links_rejects_root_relative_parent_traversal_through_junction() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let junc = temp.path().join("junc");
        std::fs::create_dir(&target).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junc)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");

        let traversal = junc.join("..").join("target");
        let s = traversal.to_string_lossy();
        if let Some(rest) = s.strip_prefix("C:").or_else(|| s.strip_prefix("c:"))
            && rest.starts_with('\\')
            && std::env::current_dir()
                .ok()
                .and_then(|c| {
                    c.to_str()
                        .map(|cs| cs.starts_with("C:") || cs.starts_with("c:"))
                })
                .unwrap_or(false)
        {
            assert!(
                no_links(std::path::Path::new(rest)).is_err(),
                "no_links should reject root-relative .. traversal through junction: {rest}"
            );
        }
    }

    #[test]
    fn no_links_propagates_permission_denied() {
        let temp = tempfile::tempdir().unwrap();
        let locked = temp.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let probe = locked.join("child");
        std::fs::write(&probe, b"x").unwrap();

        #[cfg(windows)]
        {
            let out = std::process::Command::new("icacls")
                .arg(&locked)
                .args(["/inheritance:r", "/deny", "*S-1-1-0:(OI)(CI)F"])
                .output()
                .unwrap();
            assert!(out.status.success(), "icacls failed: {out:?}");
            let res = no_links(&probe);
            let _ = std::process::Command::new("icacls")
                .arg(&locked)
                .args(["/reset"])
                .output();
            assert!(res.is_err(), "no_links must propagate PermissionDenied");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let is_root = std::fs::symlink_metadata(&probe)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            let res = no_links(&probe);
            let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700));
            if !is_root {
                assert!(res.is_err(), "no_links must propagate PermissionDenied");
            }
        }
    }

    #[test]
    fn bounded_read_preallocates_eof_slack_and_checks_file_type() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("sample.txt");
        let payload = b"hello footnote";
        std::fs::write(&file, payload).unwrap();

        let bytes = crate::bounded_read(&file).unwrap();
        assert_eq!(bytes, payload);
        assert!(
            bytes.capacity() > bytes.len(),
            "expected capacity > len to avoid EOF reallocation, got {} vs {}",
            bytes.capacity(),
            bytes.len()
        );
        assert!(crate::bounded_read(temp.path()).is_err());
        assert!(crate::bounded_read(&temp.path().join("missing.txt")).is_err());
    }
}

#[cfg(test)]
mod kill_tests {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// A child that starts a grandchild and outlives the test unless killed.
    fn sleeper() -> std::process::Child {
        #[cfg(windows)]
        let mut cmd = {
            let mut cmd = Command::new(crate::windows_system_executable("cmd.exe").unwrap());
            cmd.args(["/D", "/C", "ping -n 60 127.0.0.1"]);
            cmd
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 60; true"]);
            cmd
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn kills_and_reaps_a_running_child() {
        let mut child = sleeper();
        let started = Instant::now();
        crate::kill_process_tree(&mut child);
        assert!(started.elapsed() < Duration::from_secs(20));
        let status = child.try_wait().unwrap().expect("the child is reaped");
        assert!(!status.success());
        // A second call on the reaped child is a no-op.
        crate::kill_process_tree(&mut child);
    }

    #[test]
    fn leaves_an_exited_child_alone() {
        #[cfg(windows)]
        let mut cmd = Command::new(crate::windows_system_executable("cmd.exe").unwrap());
        #[cfg(windows)]
        cmd.args(["/D", "/C", "exit 0"]);
        #[cfg(not(windows))]
        let mut cmd = Command::new("true");
        let mut child = cmd.stdin(Stdio::null()).spawn().unwrap();
        let exited = child.wait().unwrap();
        crate::kill_process_tree(&mut child);
        assert_eq!(child.wait().unwrap(), exited);
        assert!(exited.success());
    }
}

#[cfg(test)]
mod helper_env_tests {
    #[cfg(windows)]
    #[test]
    fn windows_tools_are_resolved_under_system32() {
        use std::path::PathBuf;

        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        for tool in [
            "taskkill.exe",
            "schtasks.exe",
            "WindowsPowerShell/v1.0/powershell.exe",
        ] {
            let path = crate::windows_system_executable(tool).unwrap();
            assert!(path.is_absolute(), "{path:?}");
            assert!(path.is_file(), "{path:?}");
            assert_eq!(
                path.canonicalize().unwrap(),
                system.join(tool).canonicalize().unwrap()
            );
        }
        assert!(crate::windows_system_executable("../explorer.exe").is_err());
        assert!(crate::windows_system_executable("footnote-missing.exe").is_err());
    }
    #[cfg(windows)]
    #[test]
    fn git_command_uses_an_absolute_executable() {
        let checkout = tempfile::tempdir().unwrap();
        let cmd = crate::git_command(checkout.path()).unwrap();
        assert!(std::path::Path::new(cmd.get_program()).is_absolute());
    }

    #[test]
    fn git_command_disables_signature_programs_and_lazy_fetch() {
        let checkout = tempfile::tempdir().unwrap();
        let cmd = crate::git_command(checkout.path()).unwrap();
        let args: Vec<_> = cmd.get_args().collect();
        for setting in [
            "log.showSignature=false",
            "gpg.program=",
            "gpg.openpgp.program=",
            "gpg.ssh.program=",
            "gpg.x509.program=",
        ] {
            assert!(
                args.windows(2).any(|w| w[0] == "-c" && w[1] == setting),
                "-c {setting} missing from {args:?}"
            );
        }
        assert!(
            cmd.get_envs().any(|(key, value)| key == "GIT_NO_LAZY_FETCH"
                && value == Some(std::ffi::OsStr::new("1"))),
            "GIT_NO_LAZY_FETCH=1 missing"
        );
    }

    #[cfg(windows)]
    #[test]
    fn git_command_skips_checkout_bin_on_path() {
        let temp = tempfile::tempdir().unwrap();
        let checkout = temp.path().join("checkout");
        let checkout_bin = checkout.join("bin");
        std::fs::create_dir_all(&checkout_bin).unwrap();
        std::fs::write(checkout_bin.join("git.exe"), b"").unwrap();

        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let new_path = std::env::join_paths(
            std::iter::once(checkout_bin.clone()).chain(std::env::split_paths(&old_path)),
        )
        .unwrap();
        let cmd = crate::git_command_with(&checkout, |k| match k {
            "PATH" => Some(new_path.clone()),
            _ => std::env::var_os(k),
        })
        .unwrap();
        let resolved = std::path::PathBuf::from(cmd.get_program())
            .canonicalize()
            .unwrap();
        assert_ne!(
            resolved,
            checkout_bin.join("git.exe").canonicalize().unwrap(),
            "git_command must skip <checkout>\\bin\\git.exe"
        );
    }

    #[cfg(windows)]
    #[test]
    fn git_path_lookup_skips_relative_and_working_directories() {
        let temp = tempfile::tempdir().unwrap();
        let here = temp.path().join("here");
        let checkout = temp.path().join("checkout");
        let checkout_bin = checkout.join("bin");
        let bin = temp.path().join("bin");
        for dir in [&here, &checkout, &checkout_bin, &bin] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("git.exe"), b"").unwrap();
        }
        let path = std::env::join_paths([
            std::path::Path::new("."),
            &here,
            &checkout,
            &checkout_bin,
            &bin,
        ])
        .unwrap();
        assert_eq!(
            crate::resolve_on_path(
                "git",
                &path,
                Some(std::ffi::OsStr::new(".exe")),
                &[&here, &checkout],
            ),
            Some(bin.join("git.exe").canonicalize().unwrap())
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_on_path_with_shallow_allows_nested_under_home_but_refuses_direct_and_project_subtrees()
     {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let scoop_shims = home.join("scoop").join("shims");
        let project = temp.path().join("project");
        let project_bin = project.join("bin");
        for dir in [&home, &scoop_shims, &project, &project_bin] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("git.exe"), b"").unwrap();
        }

        // Direct git.exe in home and nested git.exe in project/bin are both refused;
        // nested git.exe in home/scoop/shims is allowed.
        let path = std::env::join_paths([&home, &project_bin, &scoop_shims]).unwrap();
        assert_eq!(
            crate::resolve_on_path_with_shallow(
                "git",
                &path,
                Some(std::ffi::OsStr::new(".exe")),
                &[&home, &project],
                &[&home],
            ),
            Some(scoop_shims.join("git.exe").canonicalize().unwrap())
        );

        // If only direct home and project_bin are on PATH, nothing resolves.
        let blocked_path = std::env::join_paths([&home, &project_bin]).unwrap();
        assert_eq!(
            crate::resolve_on_path_with_shallow(
                "git",
                &blocked_path,
                Some(std::ffi::OsStr::new(".exe")),
                &[&home, &project],
                &[&home],
            ),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_on_path_with_shallow_allows_nested_under_drive_root() {
        let temp = tempfile::tempdir().unwrap();
        let canonical_temp = temp.path().canonicalize().unwrap();
        let root = canonical_temp.ancestors().last().unwrap();
        assert!(root.parent().is_none());

        let nested = temp.path().join("ProgramFiles").join("Git").join("cmd");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("git.exe"), b"").unwrap();

        let path = std::env::join_paths([&nested]).unwrap();
        assert_eq!(
            crate::resolve_on_path_with_shallow(
                "git",
                &path,
                Some(std::ffi::OsStr::new(".exe")),
                &[root],
                &[],
            ),
            Some(nested.join("git.exe").canonicalize().unwrap())
        );
    }

    #[test]
    fn resolve_on_path_preserves_multicall_symlink_name_while_rejecting_excluded_target() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        let excluded = temp.path().join("repo");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&excluded).unwrap();

        #[cfg(windows)]
        let (target_name, proxy_name, bad_name) = ("rustup.exe", "rust-analyzer.exe", "evil.exe");
        #[cfg(not(windows))]
        let (target_name, proxy_name, bad_name) = ("rustup", "rust-analyzer", "evil");

        let real_target = bin.join(target_name);
        let excluded_target = excluded.join(bad_name);
        std::fs::write(&real_target, b"").unwrap();
        std::fs::write(&excluded_target, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&real_target, perms.clone()).unwrap();
            std::fs::set_permissions(&excluded_target, perms).unwrap();
        }

        let proxy_link = bin.join(proxy_name);
        let bad_link = bin.join(bad_name);
        #[cfg(windows)]
        let mk_link = |src: &std::path::Path, dst: &std::path::Path| {
            std::os::windows::fs::symlink_file(src, dst)
        };
        #[cfg(unix)]
        let mk_link =
            |src: &std::path::Path, dst: &std::path::Path| std::os::unix::fs::symlink(src, dst);
        if let Err(err) = mk_link(&real_target, &proxy_link) {
            #[cfg(windows)]
            if err.kind() == std::io::ErrorKind::PermissionDenied
                || err.raw_os_error() == Some(1314)
            {
                eprintln!("symlinks require Developer Mode or elevation on Windows: {err}");
                return;
            }
            panic!("failed to create proxy symlink: {err}");
        }
        mk_link(&excluded_target, &bad_link).unwrap();

        let path = std::env::join_paths([&bin]).unwrap();
        #[cfg(windows)]
        let pathext = Some(std::ffi::OsStr::new(".exe"));
        #[cfg(not(windows))]
        let pathext = None;

        assert_eq!(
            crate::resolve_on_path("rust-analyzer", &path, pathext, &[&excluded]),
            Some(bin.canonicalize().unwrap().join(proxy_name))
        );
        assert_eq!(
            crate::resolve_on_path("evil", &path, pathext, &[&excluded]),
            None
        );
    }

    /// The scrubbed helper environment must drop everything the agent host
    /// injected (credentials, Cargo/CI variables) while keeping the handful of
    /// system variables a Python/ONNX helper needs to start.
    #[test]
    fn helper_env_clears_inherited_secrets_and_keeps_system_variables() {
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/c", "set"]);
            c
        } else {
            std::process::Command::new("env")
        };
        crate::helper_env(&mut cmd);
        let out = cmd.output().expect("probe command must run");
        let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
        // Set in this test process by Cargo, deliberately NOT in the allowlist.
        assert!(
            !text.contains("cargo_manifest_dir"),
            "helper inherited the agent/cargo environment"
        );
        assert!(
            !text.contains("cargo_pkg_"),
            "helper inherited the agent/cargo environment"
        );
        assert!(text.contains("path"), "helper lost PATH");
        #[cfg(windows)]
        if std::env::var_os("SYSTEMDRIVE").is_some() {
            assert!(text.contains("systemdrive="), "helper lost SYSTEMDRIVE");
        }
    }

    #[test]
    fn scratch_dir_creates_a_private_fallback_folder() {
        let temp = tempfile::tempdir().unwrap();
        // macOS reaches its temp folder through a link, which `no_links` refuses.
        #[cfg(unix)]
        let base = temp.path().canonicalize().unwrap();
        #[cfg(windows)]
        let base = temp.path().to_path_buf();
        let got = crate::create_scratch_dir(|k| {
            (k == "LOCALAPPDATA").then(|| base.clone().into_os_string())
        })
        .unwrap();
        assert!(got.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(got.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
        #[cfg(windows)]
        {
            let out = std::process::Command::new("icacls")
                .arg(&got)
                .output()
                .unwrap();
            let acl = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && !acl.contains("(I)"), "{acl}");
        }
    }

    #[test]
    fn scratch_dir_ignores_empty_env_vars() {
        let got = crate::scratch_dir_with(|k| match k {
            "TMPDIR" => Some(std::ffi::OsString::from("")),
            "LOCALAPPDATA" => Some(std::ffi::OsString::from("")),
            "HOME" => Some(std::ffi::OsString::from("/home/user")),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            got,
            std::path::PathBuf::from("/home/user").join(".cache/Footnote/scratch")
        );

        let err = crate::scratch_dir_with(|k| match k {
            "TMPDIR" | "LOCALAPPDATA" | "HOME" => Some(std::ffi::OsString::from("")),
            _ => None,
        });
        assert!(err.is_err());
    }
}
