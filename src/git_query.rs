//! Bounded Git queries shared by context packs and the Memory hook.
use anyhow::{Context, Result};
use std::process::{Command, Stdio};
use std::time::Duration;
use wait_timeout::ChildExt;

/// Default per-call bound for read-only git queries.
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum stdout bytes buffered from a read-only git query.
pub(crate) const MAX_GIT_OUTPUT_BYTES: usize = 512 * 1024;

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
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let mut limited = std::io::Read::take(stdout, (MAX_GIT_OUTPUT_BYTES + 1) as u64);
            let _ = std::io::Read::read_to_end(&mut limited, &mut out);
            let truncated = out.len() > MAX_GIT_OUTPUT_BYTES;
            if truncated {
                out.truncate(MAX_GIT_OUTPUT_BYTES);
            }
            (out, truncated)
        });
        let Some(status) = child.wait_timeout(timeout)? else {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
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
        Ok(Some((status.code(), text)))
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
        let (_, out) = run_git_command(cmd, &["log", "-p"], GIT_TIMEOUT).unwrap();
        assert!(
            out.len() <= 512 * 1024,
            "run_git_command must bound output size, got {} bytes",
            out.len()
        );
        assert!(!out.is_empty());
    }
}
