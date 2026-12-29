//! Bounded Git queries shared by context packs and the Memory hook.
use anyhow::{Context, Result};
use std::process::{Command, Stdio};
use std::time::Duration;
use wait_timeout::ChildExt;

/// Default per-call bound for read-only git queries.
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum stdout bytes buffered from a read-only git query.
pub(crate) const MAX_GIT_OUTPUT_BYTES: usize = 512 * 1024;
/// How long after git exits its output is still read. Its own output is in the pipe by then; only a background process
/// that inherited stdout can keep the pipe open longer (#1079).
const POST_EXIT_DRAIN: Duration = Duration::from_millis(150);

/// The Unix counterpart of `footnote_core::pipe_drain` (Windows): stdout that ends at the real end of the pipe, or once
/// the window after git's exit is over.
#[cfg(unix)]
struct ExitBoundedStdout {
    pipe: std::process::ChildStdout,
    exited: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Counted from when the reader first sees the exit, so a reader scheduled late still gets the whole window.
    stop_at: Option<std::time::Instant>,
}

#[cfg(unix)]
impl std::io::Read for ExitBoundedStdout {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::fd::AsRawFd;
        loop {
            if self.stop_at.is_none() && self.exited.load(std::sync::atomic::Ordering::Acquire) {
                self.stop_at = Some(std::time::Instant::now() + POST_EXIT_DRAIN);
            }
            if self
                .stop_at
                .is_some_and(|at| std::time::Instant::now() >= at)
            {
                return Ok(0);
            }
            let mut fd = libc::pollfd {
                fd: self.pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `fd` is one live pollfd for the pipe this reader owns.
            match unsafe { libc::poll(&mut fd, 1, 10) } {
                0 => {}
                n if n > 0 => return self.pipe.read(buf),
                _ => {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
            }
        }
    }
}

fn hidden(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    command
}

pub(crate) fn run_git_command(
    mut command: Command,
    args: &[&str],
    timeout: Duration,
) -> Option<(Option<i32>, String)> {
    (|| -> Result<Option<(Option<i32>, String)>> {
        let mut child = hidden(
            command
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .spawn()?;
        // Read while git runs: output past the pipe's buffer (about 4 KB on Windows, a `git status` of a few hundred changed
        // files) would otherwise block git until the timeout, and the answer would be empty.
        // Bound reads to MAX_GIT_OUTPUT_BYTES so huge diffs/logs cannot allocate unbounded memory.
        let stdout = child.stdout.take().context("git's output")?;
        // A background process started by git can inherit stdout and hold it open after git exits.
        #[cfg(windows)]
        let (stdout, _) =
            footnote_core::pipe_drain::bound_to_exit(&child, stdout, None, POST_EXIT_DRAIN);
        #[cfg(unix)]
        let exited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        #[cfg(unix)]
        let stdout = ExitBoundedStdout {
            pipe: stdout,
            exited: exited.clone(),
            stop_at: None,
        };
        let overflowed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let over_limit = overflowed.clone();
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let mut limited = std::io::Read::take(stdout, (MAX_GIT_OUTPUT_BYTES + 1) as u64);
            let _ = std::io::Read::read_to_end(&mut limited, &mut out);
            let truncated = out.len() > MAX_GIT_OUTPUT_BYTES;
            if truncated {
                out.truncate(MAX_GIT_OUTPUT_BYTES);
                over_limit.store(true, std::sync::atomic::Ordering::Release);
            }
            (out, truncated)
        });
        // Nothing reads past the limit, and on Windows the drain keeps the pipe open, so git would block until the
        // timeout: stop it instead. Waiting in slices costs nothing, as `wait_timeout` returns as soon as git exits.
        let started = std::time::Instant::now();
        let status = loop {
            let left = timeout.saturating_sub(started.elapsed());
            let over = overflowed.load(std::sync::atomic::Ordering::Acquire);
            match child.wait_timeout(left.min(Duration::from_millis(10))) {
                Ok(Some(status)) => break Some(status.code()),
                Ok(None) if !over && !left.is_zero() => {}
                Ok(None) | Err(_) => {
                    footnote_core::kill_process_tree(&mut child);
                    // A killed git has no exit code of its own.
                    break over.then_some(None);
                }
            }
        };
        #[cfg(unix)]
        exited.store(true, std::sync::atomic::Ordering::Release);
        let Some(code) = status else {
            // A descendant can still hold stdout open. Do not wait for EOF here.
            drop(reader);
            return Ok(None);
        };
        let (out, truncated) = reader.join().unwrap_or_default();
        let text = match String::from_utf8(out) {
            Ok(s) => s,
            Err(err) if truncated => {
                let valid = err.utf8_error().valid_up_to();
                let mut bytes = err.into_bytes();
                bytes.truncate(valid);
                String::from_utf8(bytes)?
            }
            Err(err) => return Err(err.into()),
        };
        let code = if truncated { None } else { code };
        Ok(Some((code, text)))
    })()
    .ok()
    .flatten()
}

const GIT_FILTER_KEYS: [&str; 5] = [
    "config",
    "--show-scope",
    "--name-only",
    "--get-regexp",
    r"^filter\.",
];

pub(crate) fn has_untrusted_filter(
    run: impl FnOnce(&[&str]) -> Option<(Option<i32>, String)>,
) -> bool {
    match run(&GIT_FILTER_KEYS) {
        // Exit code 1: no `filter.*` key in any scope.
        Some((Some(1), _)) => false,
        Some((Some(0), keys)) => !keys
            .lines()
            .all(|l| matches!(l.split('\t').next(), Some("global" | "system"))),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_with_inherited_stdout() {
        const MODE: &str = "FOOTNOTE_GIT_QUERY_TIMEOUT_TEST";
        match std::env::var(MODE).as_deref() {
            Ok("grandchild") => {
                std::thread::sleep(Duration::from_secs(5));
                return;
            }
            Ok("child") => {
                let mut grandchild = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "git_query::tests::timeout_with_inherited_stdout"])
                    .env(MODE, "grandchild")
                    .spawn()
                    .unwrap();
                std::fs::write(
                    std::env::var_os("FOOTNOTE_GIT_QUERY_PID_FILE").unwrap(),
                    grandchild.id().to_string(),
                )
                .unwrap();
                let _ = grandchild.wait();
                return;
            }
            _ => {}
        }
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("pid");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env(MODE, "child")
            .env("FOOTNOTE_GIT_QUERY_PID_FILE", &pid_file);
        let start = std::time::Instant::now();
        let result = run_git_command(
            command,
            &["--exact", "git_query::tests::timeout_with_inherited_stdout"],
            Duration::from_millis(300),
        );
        let elapsed = start.elapsed();
        if elapsed < Duration::from_secs(3) {
            let pid = std::fs::read_to_string(&pid_file).expect("grandchild started");
            #[cfg(windows)]
            let _ = Command::new("taskkill").args(["/F", "/PID", &pid]).output();
            #[cfg(unix)]
            let _ = Command::new("kill").args(["-KILL", &pid]).output();
        } else {
            // On a slow failure, let the bounded grandchild exit before the assertion.
            std::thread::sleep(Duration::from_secs(6));
        }
        assert!(result.is_none());
        assert!(elapsed < Duration::from_secs(3));
    }

    // The child leaves its grandchild running on purpose.
    #[allow(clippy::zombie_processes)]
    #[test]
    fn exit_with_inherited_stdout() {
        const NAME: &str = "git_query::tests::exit_with_inherited_stdout";
        const MODE: &str = "FOOTNOTE_GIT_QUERY_EXIT_TEST";
        match std::env::var(MODE).as_deref() {
            Ok("grandchild") => {
                std::thread::sleep(Duration::from_secs(5));
                return;
            }
            Ok("child") => {
                // Written to the handle itself: the test harness captures `print!`.
                std::io::Write::write_all(&mut std::io::stdout(), b"child-output\n").unwrap();
                let grandchild = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", NAME])
                    .env(MODE, "grandchild")
                    .spawn()
                    .unwrap();
                std::fs::write(
                    std::env::var_os("FOOTNOTE_GIT_QUERY_PID_FILE").unwrap(),
                    grandchild.id().to_string(),
                )
                .unwrap();
                return;
            }
            _ => {}
        }
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("pid");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env(MODE, "child")
            .env("FOOTNOTE_GIT_QUERY_PID_FILE", &pid_file);
        let start = std::time::Instant::now();
        let result = run_git_command(command, &["--exact", NAME], GIT_TIMEOUT);
        let elapsed = start.elapsed();
        // A slow run already waited for the grandchild to exit by itself.
        if elapsed < Duration::from_secs(3) {
            let pid = std::fs::read_to_string(&pid_file).expect("grandchild started");
            #[cfg(windows)]
            let _ = Command::new("taskkill").args(["/F", "/PID", &pid]).output();
            #[cfg(unix)]
            let _ = Command::new("kill").args(["-KILL", &pid]).output();
        }
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
        let (code, out) = result.expect("the child exited cleanly");
        assert_eq!(code, Some(0));
        assert!(out.contains("child-output"), "{out:?}");
    }

    #[test]
    fn run_git_command_bounds_output_size() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .current_dir(repo)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        run(&["init", "-q"]);
        // Write > 600 KiB so `git log -p` exceeds the 512 KiB output bound.
        let big = format!("{}\n", "a".repeat(650 * 1024));
        std::fs::write(repo.join("big.txt"), &big).unwrap();
        run(&["add", "big.txt"]);
        run(&["commit", "-qm", "big"]);

        let mut cmd = Command::new("git");
        cmd.current_dir(repo);
        let start = std::time::Instant::now();
        let (code, out) = run_git_command(cmd, &["log", "-p"], GIT_TIMEOUT).unwrap();
        assert!(start.elapsed() < GIT_TIMEOUT, "git was left blocked");
        assert_ne!(code, Some(0), "a truncated answer is not a success");
        assert!(
            out.len() <= 512 * 1024,
            "run_git_command must bound output size, got {} bytes",
            out.len()
        );
        assert!(!out.is_empty());
    }

    #[test]
    fn truncated_fast_exit_never_reports_zero() {
        const NAME: &str = "git_query::tests::truncated_fast_exit_never_reports_zero";
        const MODE: &str = "FOOTNOTE_GIT_QUERY_TRUNCATED_TEST";
        if std::env::var(MODE).as_deref() == Ok("child") {
            let chunk = vec![b'x'; MAX_GIT_OUTPUT_BYTES + 1024];
            let _ = std::io::Write::write_all(&mut std::io::stdout(), &chunk);
            return;
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env(MODE, "child");
        let (code, out) = run_git_command(command, &["--exact", NAME], GIT_TIMEOUT).unwrap();
        assert_eq!(code, None, "truncated output must clear exit code");
        assert_eq!(out.len(), MAX_GIT_OUTPUT_BYTES);
    }
}
