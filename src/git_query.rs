//! Bounded Git queries shared by context packs and the Memory hook.
use anyhow::{Context, Result};
use std::process::{Command, Stdio};
use std::time::Duration;
use wait_timeout::ChildExt;

/// Default per-call bound for read-only git queries.
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(5);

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
        let mut stdout = child.stdout.take().context("git's output")?;
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stdout, &mut out);
            out
        });
        let Some(status) = child.wait_timeout(timeout)? else {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        };
        let out = reader.join().unwrap_or_default();
        Ok(Some((status.code(), String::from_utf8(out)?)))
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
