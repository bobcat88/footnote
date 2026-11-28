// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://github.com/bobcat88/footnote. footnote-canary: core-fb7e2393bc0ab4ff
// Even the smallest crate can change the course of the future.

//! Footnote's shared foundations: state folder, keys, audit log, metrics, safe file access (ADR 0001).
use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

pub mod audit;
pub mod config;
pub mod jobs;
pub mod metrics;
pub mod path_map;
pub mod state;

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

pub const MAX_FILE: u64 = 16 * 1024 * 1024;
#[must_use]
pub fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
#[must_use]
pub fn hash(data: &[u8]) -> String {
    hex_lower(&Sha256::digest(data))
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
/// Stat checks compare only mtime, size and mode (`core.checkStat=minimal`, `core.trustctime=false`). A
/// repository mounted into a container keeps the host's index, whose inode, device and ctime never match. A full
/// check made `status` re-hash every file, and with a Windows checkout's CRLF it listed every file as changed.
pub fn git_command(cwd: &Path) -> std::io::Result<std::process::Command> {
    #[cfg(windows)]
    let mut cmd = {
        let here = std::env::current_dir()?.canonicalize()?;
        let checkout = cwd.canonicalize()?;
        let git = std::env::var_os("PATH")
            .and_then(|path| git_on_windows_path(&path, &here, &checkout))
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "git.exe not found on PATH")
            })?;
        std::process::Command::new(git)
    };
    #[cfg(not(windows))]
    let mut cmd = std::process::Command::new("git");
    cmd.args([
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.checkStat=minimal",
        "-c",
        "core.trustctime=false",
    ])
    .current_dir(cwd)
    .stdin(std::process::Stdio::null());
    Ok(cmd)
}

#[cfg(windows)]
fn git_on_windows_path(
    path: &std::ffi::OsStr,
    here: &Path,
    checkout: &Path,
) -> Option<std::path::PathBuf> {
    // An absolute executable bypasses the implicit Windows search of both working dirs.
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .filter_map(|dir| {
            let exe = dir.join("git.exe").canonicalize().ok()?;
            let dir = dir.canonicalize().ok()?;
            (dir != here && dir != checkout).then_some(exe)
        })
        .find(|exe| {
            exe.parent()
                .is_some_and(|dir| dir != here && dir != checkout)
                && exe.is_file()
        })
}
#[must_use]
pub fn is_link(p: &Path) -> bool {
    let Ok(m) = fs::symlink_metadata(p) else {
        return false;
    };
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
/// never behind a link.
pub fn scratch_dir() -> Result<std::path::PathBuf> {
    let scratch = std::env::var_os("TMPDIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .map(|p| std::path::PathBuf::from(p).join("Footnote/scratch"))
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|p| std::path::PathBuf::from(p).join(".cache/Footnote/scratch"))
        })
        .ok_or_else(|| anyhow::anyhow!("configure TMPDIR for helper scratch space"))?;
    no_links(&scratch)?;
    std::fs::create_dir_all(&scratch)?;
    Ok(scratch)
}

pub fn no_links(p: &Path) -> Result<()> {
    let abs = std::path::absolute(p)?;
    if abs.ancestors().any(is_link) {
        bail!("symlinks/reparse points are not allowed");
    }
    Ok(())
}
pub fn bounded_read(p: &Path) -> Result<Vec<u8>> {
    no_links(p)?;
    if fs::metadata(p)?.len() > MAX_FILE {
        bail!("source exceeds 16 MiB");
    }
    if !fs::metadata(p)?.is_file() {
        bail!("source must be a regular file");
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(p)?
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        bail!("source grew beyond bound");
    }
    Ok(bytes)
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

    #[cfg(windows)]
    #[test]
    fn git_path_lookup_skips_relative_and_working_directories() {
        let temp = tempfile::tempdir().unwrap();
        let here = temp.path().join("here");
        let checkout = temp.path().join("checkout");
        let bin = temp.path().join("bin");
        for dir in [&here, &checkout, &bin] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("git.exe"), b"").unwrap();
        }
        let path =
            std::env::join_paths([std::path::Path::new("."), &here, &checkout, &bin]).unwrap();
        assert_eq!(
            crate::git_on_windows_path(
                &path,
                &here.canonicalize().unwrap(),
                &checkout.canonicalize().unwrap()
            ),
            Some(bin.join("git.exe").canonicalize().unwrap())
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
    }
}
