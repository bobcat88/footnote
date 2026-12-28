//! `code-index --deep` (#299): make sure the compiler indexer a project needs is there, never installing anything without a
//! yes, and run every indexer with a timeout and capped output. The index an indexer writes is untrusted data (see `precise_at`).
use anyhow::Result;
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

/// A compiler indexer: its upstream, its licence (checked 20 Nov 2026 with `npm view`) and the one command that installs it.
pub struct Tool {
    pub name: &'static str,
    pub launcher: &'static str,
    pub install: &'static [&'static str],
    pub licence: &'static str,
    pub source: &'static str,
}

pub const TYPESCRIPT: Tool = Tool {
    name: "scip-typescript",
    launcher: "scip-typescript",
    install: &["npm", "install", "-g", "@sourcegraph/scip-typescript"],
    licence: "Apache-2.0",
    source: "https://github.com/sourcegraph/scip-typescript",
};
pub const PYTHON: Tool = Tool {
    name: "scip-python",
    launcher: "scip-python",
    install: &["npm", "install", "-g", "@sourcegraph/scip-python"],
    licence: "MIT",
    source: "https://github.com/sourcegraph/scip-python",
};
pub const RUST: Tool = Tool {
    name: "rust-analyzer",
    launcher: "rust-analyzer",
    install: &["rustup", "component", "add", "rust-analyzer"],
    licence: "MIT OR Apache-2.0",
    source: "https://github.com/rust-lang/rust-analyzer",
};

/// How `--deep` treats a missing indexer.
#[non_exhaustive]
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    /// Only say what is missing and the command that installs it (the default without a terminal, and `--no-install`).
    Report,
    /// Ask on the terminal before running the command.
    Ask,
    /// `--yes`: run the command without asking.
    Yes,
}

/// The world `prepare` touches, so tests can stand in for PATH, the terminal and the installer.
pub trait Env {
    fn present(&mut self, tool: &Tool) -> bool;
    fn ask(&mut self, question: &str) -> bool;
    fn install(&mut self, tool: &Tool) -> Result<()>;
}

/// The indexer `index()` would pick: the top folder's first (same marker files, same order), else the one for the first Rust
/// project in a subfolder that `index()` also runs (a Tauri app's `src-tauri`, `backend/Cargo.toml`).
#[must_use]
pub fn tool_for(root: &Path) -> Option<&'static Tool> {
    marked(root).or_else(|| {
        crate::roots(root)
            .iter()
            .filter(|sub| !sub.is_empty())
            .find_map(|sub| marked(&root.join(sub)))
    })
}

/// The indexer for the marker files in `dir` itself.
fn marked(dir: &Path) -> Option<&'static Tool> {
    let has = |f: &str| dir.join(f).is_file();
    if has("Cargo.toml") {
        Some(&RUST)
    } else if has("tsconfig.json") {
        Some(&TYPESCRIPT)
    } else if [
        "pyproject.toml",
        "setup.py",
        "setup.cfg",
        "requirements.txt",
    ]
    .iter()
    .any(|f| has(f))
    {
        Some(&PYTHON)
    } else {
        None
    }
}

/// Where `name` runs from: an absolute file found only in trusted `PATH` directories, never the working directory, an empty or
/// relative entry, or anything inside `excluded` (the project being indexed). Windows resolves a bare name from the working
/// directory first, so a hostile repository could otherwise ship its own `rust-analyzer.exe` or `npm.cmd` (#272).
pub(crate) fn resolve_tool(
    name: &str,
    path: &OsStr,
    pathext: Option<&OsStr>,
    excluded: &[&Path],
) -> Option<PathBuf> {
    footnote_core::resolve_on_path(name, path, pathext, excluded)
}

/// `resolve_tool` against this process's `PATH`, also excluding the working directory.
pub(crate) fn resolve_in_env(name: &str, excluded: &[&Path]) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let excluded: Vec<&Path> = excluded.iter().copied().chain([cwd.as_path()]).collect();
    resolve_tool(
        name,
        &std::env::var_os("PATH")?,
        std::env::var_os("PATHEXT").as_deref(),
        &excluded,
    )
}

/// Whether the indexer runs here. rustup's `rust-analyzer` proxy exists without the component and says "Unknown binary".
pub fn is_present(tool: &Tool, root: &Path) -> bool {
    resolve_in_env(tool.launcher, &[root]).is_some_and(|program| {
        run_limited(
            Command::new(program).arg("--version"),
            Duration::from_secs(60),
            None,
        )
        .is_ok_and(|o| !String::from_utf8_lossy(&o.stderr).contains("Unknown binary"))
    })
}

/// The real system: PATH (never the project or working directory), the terminal, and an install run exactly as printed (no
/// shell, constant arguments).
pub struct System<'a> {
    root: &'a Path,
}

impl<'a> System<'a> {
    #[must_use]
    pub fn new(root: &'a Path) -> Self {
        Self { root }
    }
}

impl Env for System<'_> {
    fn present(&mut self, tool: &Tool) -> bool {
        is_present(tool, self.root)
    }
    fn ask(&mut self, question: &str) -> bool {
        eprint!("{question} [y/N] ");
        let mut line = String::new();
        io::stdin().read_line(&mut line).is_ok() && matches!(line.trim(), "y" | "Y" | "yes")
    }
    fn install(&mut self, tool: &Tool) -> Result<()> {
        let program = resolve_in_env(tool.install[0], &[self.root]).ok_or_else(|| {
            anyhow::anyhow!(
                "{} was not found on PATH outside the project, so nothing was run",
                tool.install[0]
            )
        })?;
        let out = run_limited(
            Command::new(program).args(&tool.install[1..]),
            Duration::from_secs(600),
            None,
        )?;
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
        anyhow::ensure!(
            out.status.success(),
            "{} exited with {}",
            command(tool),
            out.status
        );
        Ok(())
    }
}

pub fn command(tool: &Tool) -> String {
    tool.install.join(" ")
}

/// Check the indexer the project needs; offer or run its install as `mode` allows. One entry in the answer per indexer.
pub fn prepare(root: &Path, mode: Mode, env: &mut dyn Env) -> Vec<Value> {
    let Some(tool) = tool_for(root) else {
        return vec![];
    };
    let mut entry = json!({"indexer": tool.name, "licence": tool.licence, "source": tool.source, "install": command(tool)});
    entry["status"] = if env.present(tool) {
        "ready".into()
    } else {
        let go = match mode {
            Mode::Yes => true,
            Mode::Ask => env.ask(&format!(
                "{} ({}, {}) is not installed. Run `{}`?",
                tool.name,
                tool.licence,
                tool.source,
                command(tool)
            )),
            Mode::Report => false,
        };
        if !go {
            entry["next"] = json!(format!(
                "run `{}` yourself, or run again with --yes to let Footnote run it",
                command(tool)
            ));
            "missing".into()
        } else if let Err(e) = env.install(tool) {
            entry["error"] = json!(format!("{e:#}"));
            "install_failed".into()
        } else if env.present(tool) {
            "installed".into()
        } else {
            entry["error"] = json!("installed, but not found on PATH (open a new terminal)");
            "install_failed".into()
        }
    };
    vec![entry]
}

/// Longest an indexer may run, `FOOTNOTE_CODE_INDEXER_TIMEOUT_SECS` to change (default 30 minutes).
pub fn timeout() -> Duration {
    let secs = std::env::var("FOOTNOTE_CODE_INDEXER_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1800);
    Duration::from_secs(secs)
}

/// An index larger than this is not read: it is data from another program, and is read whole into memory.
pub const MAX_INDEX_BYTES: u64 = 512 << 20;
const MAX_OUTPUT: usize = 64 << 10;

/// Keep the first `MAX_OUTPUT` bytes of a stream and drop the rest, reading to the end so the child never blocks on a full pipe.
fn drain(mut r: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let (mut keep, mut buf) = (Vec::new(), [0u8; 8192]);
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 {
                break;
            }
            let room = MAX_OUTPUT.saturating_sub(keep.len());
            keep.extend_from_slice(&buf[..n.min(room)]);
        }
        keep
    })
}

/// Read stdout up to `cap + 1` bytes so exact-cap outputs pass and over-cap outputs set `overflowed` immediately.
fn drain_capped(
    mut r: impl Read + Send + 'static,
    cap: usize,
    overflowed: Arc<AtomicBool>,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut keep = Vec::new();
        let mut buf = [0u8; 8192];
        let limit = cap.saturating_add(1);
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 {
                break;
            }
            let room = limit.saturating_sub(keep.len());
            keep.extend_from_slice(&buf[..n.min(room)]);
            if keep.len() > cap {
                overflowed.store(true, Ordering::Release);
                break;
            }
        }
        keep
    })
}

/// Run a command with no stdin, capped output and a time limit; a command past its limit is killed with its children.
/// When `max_stdout` is `Some(cap)`, reads 1 byte past `cap` and returns an `InvalidData` error (never a partial result)
/// if stdout exceeds `cap`; when `None`, drains both streams while keeping only the first 64 KiB.
pub fn run_limited(
    cmd: &mut Command,
    limit: Duration,
    max_stdout: Option<usize>,
) -> io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        // Not reached (both are piped above), but never leave the child running on an error.
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::other(
            "the child's stdout or stderr is not piped",
        ));
    };
    let overflowed = Arc::new(AtomicBool::new(false));
    let out = match max_stdout {
        Some(cap) => drain_capped(stdout, cap, Arc::clone(&overflowed)),
        None => drain(stdout),
    };
    let err = drain(stderr);
    let started = Instant::now();
    let status = loop {
        if overflowed.load(Ordering::Acquire) {
            footnote_core::kill_process_tree(&mut child);
            let _ = out.join();
            let _ = err.join();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("stdout exceeded {} bytes", max_stdout.unwrap_or(MAX_OUTPUT)),
            ));
        }
        let left = limit.saturating_sub(started.elapsed());
        if left.is_zero() {
            // The npm launcher is a .cmd that starts node: kill the whole tree, not only the launcher.
            footnote_core::kill_process_tree(&mut child);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out after {} s", limit.as_secs()),
            ));
        }
        match child.wait_timeout(left.min(Duration::from_millis(10)))? {
            Some(s) => break s,
            None => continue,
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if let Some(cap) = max_stdout
        && (overflowed.load(Ordering::Acquire) || stdout.len() > cap)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("stdout exceeded {cap} bytes"),
        ));
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        present: bool,
        yes: bool,
        asked: u32,
        installed: u32,
    }
    impl Env for Fake {
        fn present(&mut self, _: &Tool) -> bool {
            self.present
        }
        fn ask(&mut self, _: &str) -> bool {
            self.asked += 1;
            self.yes
        }
        fn install(&mut self, _: &Tool) -> Result<()> {
            self.installed += 1;
            self.present = true;
            Ok(())
        }
    }

    fn ts_project() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("tsconfig.json"), "{}").unwrap();
        d
    }

    fn launcher_for(files: &[&str]) -> Option<&'static str> {
        let d = tempfile::tempdir().unwrap();
        for f in files {
            let p = d.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        tool_for(d.path()).map(|t| t.launcher)
    }

    #[test]
    fn a_rust_crate_in_a_subfolder_is_found_and_the_top_folder_wins() {
        assert_eq!(launcher_for(&["sub/Cargo.toml"]), Some(RUST.launcher));
        assert_eq!(
            launcher_for(&["apps/desktop/src-tauri/Cargo.toml"]),
            Some(RUST.launcher)
        );
        assert_eq!(
            launcher_for(&["tsconfig.json", "backend/Cargo.toml"]),
            Some(TYPESCRIPT.launcher)
        );
        // `index()` skips vendored and hidden folders, so this does too.
        assert_eq!(launcher_for(&["vendor/lib/Cargo.toml"]), None);
        assert_eq!(launcher_for(&["README.md"]), None);
    }

    fn run(mode: Mode, present: bool, yes: bool) -> (Fake, Value) {
        let d = ts_project();
        let mut f = Fake {
            present,
            yes,
            asked: 0,
            installed: 0,
        };
        let v = prepare(d.path(), mode, &mut f).remove(0);
        (f, v)
    }

    #[test]
    fn a_missing_indexer_is_reported_and_never_installed_without_a_yes() {
        let (f, v) = run(Mode::Report, false, true);
        assert_eq!(
            (f.asked, f.installed, v["status"].as_str()),
            (0, 0, Some("missing"))
        );
        assert_eq!(v["install"], "npm install -g @sourcegraph/scip-typescript");
        let (f, v) = run(Mode::Ask, false, false);
        assert_eq!(
            (f.asked, f.installed, v["status"].as_str()),
            (1, 0, Some("missing"))
        );
    }

    #[test]
    fn confirmation_or_yes_runs_the_install_once() {
        let (f, v) = run(Mode::Ask, false, true);
        assert_eq!(
            (f.asked, f.installed, v["status"].as_str()),
            (1, 1, Some("installed"))
        );
        let (f, v) = run(Mode::Yes, false, false);
        assert_eq!(
            (f.asked, f.installed, v["status"].as_str()),
            (0, 1, Some("installed"))
        );
    }

    #[test]
    fn an_installed_indexer_is_left_alone() {
        let (f, v) = run(Mode::Yes, true, true);
        assert_eq!(
            (f.asked, f.installed, v["status"].as_str()),
            (0, 0, Some("ready"))
        );
    }

    /// A program file named like `name` that the OS would run.
    fn fixture(dir: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let file = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&file, b"MZ").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        file
    }

    #[test]
    fn a_program_in_the_project_or_working_directory_is_never_resolved() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, cwd, trusted) = (
            tmp.path().join("repo"),
            tmp.path().join("cwd"),
            tmp.path().join("trusted"),
        );
        let names = [
            "rust-analyzer",
            "scip-typescript",
            "scip-python",
            "node",
            "npm",
            "rustup",
        ];
        for name in names {
            fixture(&root, name);
            fixture(&cwd, name);
        }
        // PATH entries an attacker controls: empty, ".", relative, the project, the working directory.
        let hostile = std::env::join_paths([
            Path::new(""),
            Path::new("."),
            Path::new("repo"),
            &root,
            &cwd,
        ])
        .unwrap();
        for name in names {
            assert_eq!(
                resolve_tool(name, &hostile, None, &[&cwd, &root]),
                None,
                "{name} must not come from the project or working directory"
            );
        }
        let path =
            std::env::join_paths([root.as_path(), cwd.as_path(), trusted.as_path()]).unwrap();
        for name in names {
            let good = fixture(&trusted, name);
            let got = resolve_tool(name, &path, None, &[&cwd, &root]).unwrap();
            assert!(got.is_absolute());
            assert_eq!(got, good.canonicalize().unwrap());
        }
    }

    #[test]
    fn a_command_past_its_limit_is_killed() {
        let mut c = if cfg!(windows) {
            let mut c = Command::new("ping");
            c.args(["-n", "30", "127.0.0.1"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        let started = Instant::now();
        let e = run_limited(&mut c, Duration::from_millis(300), None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn stdout_cap_allows_exact_size_and_rejects_one_byte_over() {
        let emit = |bytes: usize| {
            if cfg!(windows) {
                let mut c = Command::new("powershell");
                c.args([
                    "-NoProfile",
                    "-Command",
                    &format!("[Console]::Out.Write('a' * {bytes})"),
                ]);
                c
            } else {
                let mut c = Command::new("sh");
                c.args(["-c", &format!("printf '%0*d' {bytes} 0")]);
                c
            }
        };
        let exact = run_limited(&mut emit(16), Duration::from_secs(10), Some(16)).unwrap();
        assert_eq!(exact.stdout.len(), 16);
        let over = run_limited(&mut emit(17), Duration::from_secs(10), Some(16)).unwrap_err();
        assert_eq!(over.kind(), io::ErrorKind::InvalidData);
        assert!(over.to_string().contains("16"), "{over}");
    }
}
