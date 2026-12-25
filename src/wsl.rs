//! WSL: say when `claude`, `codex` or `agy` on the shell `PATH` starts the Windows program (#353).
//!
//! An agent that is the Windows program runs its sessions on Windows: memory reaches WSL through `wsl.exe`, but Lean and
//! `footnote gain` read the Linux side and see nothing of it (WSL.md, "Agents inside WSL"). `status`, `install` and
//! `gain --missed` use this to say so. Nothing here starts, installs or changes an agent.
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The agent commands checked: command name, display name. Same list as `scripts/wsl-install.sh`.
const AGENTS: [(&str, &str); 3] = [
    ("claude", "Claude Code"),
    ("codex", "Codex"),
    ("agy", "Antigravity"),
];

/// Where WSL mounts the Windows drives: `/mnt/<letter>/`.
const MOUNT_ROOT: &str = "/mnt";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The Windows program: a file on a Windows drive, or a Windows executable wherever it lies.
    Windows,
    /// An existing executable that is not the Windows program.
    Linux,
    /// Not on `PATH`, or only a dangling link.
    Missing,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Missing => "missing",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Agent {
    pub tool: &'static str,
    pub name: &'static str,
    pub kind: Kind,
    /// Where the command leads, links followed; `None` for `Missing`.
    pub path: Option<PathBuf>,
}

impl Agent {
    /// The warning for an agent that starts the Windows program.
    pub fn warning(&self) -> Option<String> {
        let path = self.path.as_ref().filter(|_| self.kind == Kind::Windows)?;
        Some(format!(
            "`{}` here starts the Windows {} ({}). Its sessions run on Windows: memory works through wsl.exe, but Lean and footnote gain are off for it. To run it natively in WSL, see WSL.md, Agents inside WSL.",
            self.tool,
            self.name,
            path.display()
        ))
    }
}

/// Whether this process runs inside WSL. Windows and other systems: never.
#[cfg(unix)]
pub fn is_wsl() -> bool {
    let set = |key: &str| std::env::var_os(key).is_some_and(|v| !v.is_empty());
    set("WSL_DISTRO_NAME")
        || set("WSL_INTEROP")
        || std::fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|r| {
            let r = r.to_ascii_lowercase();
            r.contains("microsoft") || r.contains("wsl")
        })
}

#[cfg(not(unix))]
pub fn is_wsl() -> bool {
    false
}

/// The three agents as the shell `PATH` of this process finds them; empty outside WSL.
pub fn check() -> Vec<Agent> {
    if !is_wsl() {
        return Vec::new();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    check_in(&path, Path::new(MOUNT_ROOT))
}

/// The warnings for the agents that start the Windows program; empty outside WSL.
pub fn warnings() -> Vec<String> {
    check().iter().filter_map(Agent::warning).collect()
}

/// The `status` section, or `None` outside WSL.
pub fn status_section() -> Option<Value> {
    if !is_wsl() {
        return None;
    }
    let agents = check();
    let by_tool: serde_json::Map<String, Value> = agents
        .iter()
        .map(|a| {
            (
                a.tool.to_string(),
                json!({"runs": a.kind.label(), "path": a.path.as_ref().map(|p| p.display().to_string())}),
            )
        })
        .collect();
    let warnings: Vec<String> = agents.iter().filter_map(Agent::warning).collect();
    Some(json!({"agents": by_tool, "warnings": warnings}))
}

fn check_in(path_env: &OsStr, mount_root: &Path) -> Vec<Agent> {
    AGENTS
        .iter()
        .map(|&(tool, name)| classify(tool, name, path_env, mount_root))
        .collect()
}

fn classify(tool: &'static str, name: &'static str, path_env: &OsStr, mount_root: &Path) -> Agent {
    // `resolve_on_path` follows links, so a dangling link is skipped like the shell skips it.
    let real = crate::status::resolve_on_path(tool, path_env, None)
        .and_then(|found| std::fs::canonicalize(found).ok());
    let kind = match &real {
        None => Kind::Missing,
        Some(p) if on_windows_drive(p, mount_root) || starts_with_mz(p) => Kind::Windows,
        Some(_) => Kind::Linux,
    };
    Agent {
        tool,
        name,
        kind,
        path: real,
    }
}

/// `real` lies under `<mount_root>/<one ASCII letter>/`.
fn on_windows_drive(real: &Path, mount_root: &Path) -> bool {
    let root = std::fs::canonicalize(mount_root).unwrap_or_else(|_| mount_root.to_path_buf());
    let Ok(rest) = real.strip_prefix(root) else {
        return false;
    };
    let mut parts = rest.components();
    let drive = parts.next().and_then(|c| c.as_os_str().to_str());
    drive.is_some_and(|d| d.len() == 1 && d.as_bytes()[0].is_ascii_alphabetic())
        && parts.next().is_some()
}

/// A Windows executable (`MZ`), also where it was copied or linked outside the drive mounts.
fn starts_with_mz(path: &Path) -> bool {
    let mut magic = [0u8; 2];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"MZ"
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const ELF: &[u8] = b"\x7fELF\x02\x01\x01\0";

    #[allow(clippy::unwrap_used)]
    fn write_exec(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `claude` as found on a `PATH` made of `dir` alone, with `mnt` as the drive mounts.
    fn kind_of(dir: &Path, mnt: &Path) -> Kind {
        classify("claude", "Claude Code", dir.as_os_str(), mnt).kind
    }

    #[test]
    fn link_to_a_windows_exe_on_a_drive_is_windows() {
        let t = tempfile::tempdir().unwrap();
        let mnt = t.path().join("mnt");
        write_exec(&mnt.join("c/Users/me/.local/bin/claude.exe"), b"MZ\x90\0");
        let bin = t.path().join("home/.local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        symlink(
            mnt.join("c/Users/me/.local/bin/claude.exe"),
            bin.join("claude"),
        )
        .unwrap();
        let agent = classify("claude", "Claude Code", bin.as_os_str(), &mnt);
        assert_eq!(agent.kind, Kind::Windows);
        let warning = agent.warning().unwrap();
        assert!(
            warning.starts_with("`claude` here starts the Windows Claude Code (")
                && warning.contains("claude.exe). Its sessions run on Windows: memory works through wsl.exe, but Lean and footnote gain are off for it. To run it natively in WSL, see WSL.md, Agents inside WSL."),
            "{warning}"
        );
    }

    #[test]
    fn npm_text_shim_on_a_drive_is_windows() {
        let t = tempfile::tempdir().unwrap();
        let mnt = t.path().join("mnt");
        let shim = mnt.join("c/Users/me/AppData/Roaming/npm");
        write_exec(
            &shim.join("claude"),
            b"#!/bin/sh\nexec node \"$0.js\" \"$@\"\n",
        );
        assert_eq!(kind_of(&shim, &mnt), Kind::Windows);
    }

    #[test]
    fn a_windows_executable_is_windows_wherever_it_lies() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        write_exec(&bin.join("claude"), b"MZ\x90\0\x03");
        assert_eq!(kind_of(&bin, &t.path().join("mnt")), Kind::Windows);
    }

    #[test]
    fn an_elf_under_local_share_is_linux() {
        let t = tempfile::tempdir().unwrap();
        let mnt = t.path().join("mnt");
        std::fs::create_dir_all(mnt.join("c")).unwrap();
        write_exec(
            &t.path().join("home/.local/share/claude/versions/2.1.0"),
            ELF,
        );
        let bin = t.path().join("home/.local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        symlink(
            t.path().join("home/.local/share/claude/versions/2.1.0"),
            bin.join("claude"),
        )
        .unwrap();
        let agent = classify("claude", "Claude Code", bin.as_os_str(), &mnt);
        assert_eq!(agent.kind, Kind::Linux);
        assert_eq!(agent.warning(), None);
    }

    #[test]
    fn a_dangling_link_into_the_mounts_is_missing() {
        let t = tempfile::tempdir().unwrap();
        let mnt = t.path().join("mnt");
        std::fs::create_dir_all(mnt.join("c")).unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        symlink(mnt.join("c/gone/claude.exe"), bin.join("claude")).unwrap();
        assert_eq!(kind_of(&bin, &mnt), Kind::Missing);
        // The real `/mnt/c` too.
        let real = t.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        symlink("/mnt/c/footnote-test-gone/claude.exe", real.join("claude")).unwrap();
        assert_eq!(kind_of(&real, Path::new("/mnt")), Kind::Missing);
    }

    #[test]
    fn nothing_on_the_path_is_missing() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(kind_of(t.path(), Path::new("/mnt")), Kind::Missing);
        assert_eq!(kind_of(Path::new(""), Path::new("/mnt")), Kind::Missing);
    }

    #[test]
    fn a_snap_launcher_is_linux() {
        let t = tempfile::tempdir().unwrap();
        write_exec(&t.path().join("usr/bin/snap"), ELF);
        let bin = t.path().join("snap/bin");
        std::fs::create_dir_all(&bin).unwrap();
        symlink("../../usr/bin/snap", bin.join("agy")).unwrap();
        let agent = classify("agy", "Antigravity", bin.as_os_str(), Path::new("/mnt"));
        assert_eq!(agent.kind, Kind::Linux);
    }

    #[test]
    fn only_a_single_letter_directory_is_a_drive() {
        let t = tempfile::tempdir().unwrap();
        let mnt = t.path().join("mnt");
        for (dir, windows) in [("c", true), ("Z", true), ("wsl", false), ("cc", false)] {
            let bin = mnt.join(dir).join("bin");
            write_exec(&bin.join("codex"), b"#!/bin/sh\n");
            let kind = classify("codex", "Codex", bin.as_os_str(), &mnt).kind;
            assert_eq!(kind == Kind::Windows, windows, "/mnt/{dir}");
        }
    }
}
