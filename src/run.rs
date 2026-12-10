//! Lean D (#243): preservation-first shell command runner (`footnote run`) and reversible local output store (`footnote output`).
//!
//! Core invariants:
//! - Never emit more bytes than the raw command output (including footer and code-graph links); if not smaller, pass raw through.
//! - On any filter error or panic, pass raw output and the exact child exit code through untouched.
//! - Output containing potential credentials is NEVER written to the local handle store (fail-closed).
//! - Preserve tracebacks, failing assertions, compiler spans, error lines, conflict markers, and byte-exact edit anchors.
use anyhow::{Context, Result, bail};
use regex::{Regex, RegexSet};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Default threshold above which generic (unrecognized) command output is summarized.
const GENERIC_THRESHOLD_BYTES: usize = 12 * 1024;
/// Test-runner output this small is shown as printed (#328).
const TEST_RUNNER_PASSTHROUGH_BYTES: usize = 200;
/// Minimum stdout size for uniform JSON-array compaction (#381).
const JSON_ARRAY_MIN_BYTES: usize = 1024;
/// Minimum object count for uniform JSON-array compaction (#381).
const JSON_ARRAY_MIN_ITEMS: usize = 8;
/// Maximum middle anomaly rows retained inline inside a compacted JSON array.
const JSON_ARRAY_MAX_ANOMALIES: usize = 15;
/// Maximum serialized byte size allowed for any non-candidate sibling field in a JSON envelope.
const JSON_ENVELOPE_MAX_SIBLING_BYTES: usize = 512;
/// Maximum number of uniform object arrays unwrapped in a single JSON envelope.
const JSON_ENVELOPE_MAX_ARRAYS: usize = 4;
/// Session window (seconds) during which identical consecutive failures collapse to a 3-line repeat delta (#381).
const REPEAT_WINDOW_SECS: u64 = 30 * 60;
/// Maximum number of `(cwd, command)` repeat-run entries retained on disk (#381).
const MAX_REPEAT_ENTRIES: usize = 64;
/// Expire stored raw output handles older than 24 hours.
const HANDLE_TTL_SECS: u64 = 24 * 3600;
/// Cap the local handle store to at most this many files (oldest evicted first).
const MAX_HANDLES: usize = 200;
/// Cap the raw output stored per handle (8 MiB) to bound disk usage.
pub(crate) const MAX_STORE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommandFamily {
    CargoTest,
    CargoBuild,
    TestRunner,
    Git,
    Search,
    Linter,
    JsonArray,
    Listing,
    Generic,
}

impl CommandFamily {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CargoTest => "cargo-test",
            Self::CargoBuild => "cargo-build",
            Self::TestRunner => "tests",
            Self::Git => "git",
            Self::Search => "search",
            Self::Linter => "linter",
            Self::JsonArray => "json-array",
            Self::Listing => "listing",
            Self::Generic => "generic",
        }
    }

    #[must_use]
    pub fn parse_override(name: &str) -> Option<Self> {
        match name {
            "cargo-test" => Some(Self::CargoTest),
            "cargo-build" => Some(Self::CargoBuild),
            "tests" => Some(Self::TestRunner),
            "git" => Some(Self::Git),
            "search" => Some(Self::Search),
            "linter" => Some(Self::Linter),
            "json-array" => Some(Self::JsonArray),
            "listing" => Some(Self::Listing),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }
}

/// Classify a command invocation (`argv`) into its preservation-first filter family.
#[must_use]
pub fn classify_command(cmd: &[String]) -> CommandFamily {
    let Some(first) = cmd.first() else {
        return CommandFamily::Generic;
    };
    let bin = Path::new(first)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(first.as_str())
        .to_ascii_lowercase();
    let sub = subcommand_of(cmd).map(str::to_ascii_lowercase);

    match bin.as_str() {
        "cargo" => match sub.as_deref() {
            Some("test" | "nextest") => CommandFamily::CargoTest,
            Some("build" | "check" | "clippy" | "doc" | "b" | "c") => CommandFamily::CargoBuild,
            _ => CommandFamily::Generic,
        },
        "git" => match sub.as_deref() {
            Some("grep") => CommandFamily::Search,
            Some(
                "status" | "diff" | "log" | "branch" | "show" | "fetch" | "pull" | "push"
                | "checkout" | "switch" | "merge" | "rebase" | "add" | "commit" | "worktree"
                | "stash" | "ls-files" | "ls-tree" | "ls-remote" | "blame" | "shortlog" | "reflog"
                | "tag" | "remote" | "clone" | "cherry-pick" | "restore" | "reset" | "rm" | "mv"
                | "clean" | "rev-list" | "submodule",
            ) => CommandFamily::Git,
            _ => CommandFamily::Generic,
        },
        "rg" | "grep" | "egrep" | "fgrep" | "findstr" | "ag" => CommandFamily::Search,
        "ls" => CommandFamily::Listing,
        "pytest" | "jest" | "vitest" | "mocha" => CommandFamily::TestRunner,
        "go" if sub.as_deref() == Some("test") => CommandFamily::TestRunner,
        "node" if cmd.iter().any(|a| a == "--test") => CommandFamily::TestRunner,
        "npm" | "pnpm" | "yarn" | "bun" if matches!(sub.as_deref(), Some("test" | "t")) => {
            CommandFamily::TestRunner
        }
        "python" | "python3" | "py" => classify_python_args(&cmd[1..]),
        "uv" => classify_uv_invocation(&cmd[1..]),
        "ruff" | "eslint" | "tsc" | "mypy" | "flake8" | "biome" | "pylint" => CommandFamily::Linter,
        "gh" if matches!(
            sub.as_deref(),
            Some("issue" | "pr" | "run" | "release" | "repo")
        ) && cmd.iter().any(|a| a == "--json") =>
        {
            CommandFamily::JsonArray
        }
        "glab"
            if matches!(
                sub.as_deref(),
                Some("issue" | "mr" | "ci" | "release" | "repo")
            ) && !cmd.iter().any(|a| {
                matches!(a.as_str(), "auth" | "config" | "-q" | "--jq" | "--template")
            }) =>
        {
            CommandFamily::JsonArray
        }
        "npx" | "pnpx" | "bunx" => match sub.as_deref() {
            Some("jest" | "vitest" | "mocha" | "playwright") => CommandFamily::TestRunner,
            Some("eslint" | "tsc" | "biome") => CommandFamily::Linter,
            _ => CommandFamily::Generic,
        },
        _ => CommandFamily::Generic,
    }
}

/// The subcommand of `cmd`: its first argument that is not an option, skipping the values of the global options that
/// take one, so `git -C <dir> status` is `status` and `cargo +nightly test` is `test`.
#[must_use]
pub fn subcommand_of(cmd: &[String]) -> Option<&str> {
    let bin = Path::new(cmd.first()?)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let takes_value: &[&str] = match bin.as_str() {
        "git" => &[
            "-C",
            "-c",
            "--git-dir",
            "--work-tree",
            "--namespace",
            "--config-env",
        ],
        "cargo" => &["-C", "--config", "-Z"],
        _ => &[],
    };
    let mut args = cmd.iter().skip(1);
    while let Some(a) = args.next() {
        if takes_value.contains(&a.as_str()) {
            args.next();
            continue;
        }
        if a.starts_with('-') || (bin == "cargo" && a.starts_with('+')) {
            continue;
        }
        return Some(a);
    }
    None
}

/// Check whether `footnote` (or `footnote.exe` on Windows) is resolvable on the current `PATH`.
#[must_use]
pub fn footnote_on_path() -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    let bin_name = if cfg!(windows) {
        "footnote.exe"
    } else {
        "footnote"
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(bin_name).is_file())
}

/// Format an executable path cleanly for POSIX and Windows shells (quoting only if it contains whitespace).
fn format_exe_for_shell(exe: &Path, shell: Shell) -> String {
    let norm = exe.to_string_lossy().replace('\\', "/");
    match (norm.chars().any(char::is_whitespace), shell) {
        (false, _) => norm,
        // PowerShell reads a quoted path as a string, not a command, without the call operator.
        (true, Shell::PowerShell) => format!("& \"{norm}\""),
        (true, Shell::Posix) => format!("\"{norm}\""),
    }
}

/// The shell a command line is written for. It matters only for names the shell resolves itself: in PowerShell `ls`
/// is an alias of `Get-ChildItem`, so `footnote run -- ls` would start a different program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Posix,
    PowerShell,
}

/// Rewrite the parts of a shell command line that Footnote Lean filters to `footnote run -- <part>`, inside a
/// PreToolUse hook. Returns `None` when nothing is rewritten.
#[must_use]
pub fn rewrite_command(cmd: &str) -> Option<String> {
    rewrite_command_in(cmd, "footnote", Shell::Posix)
}

/// Rewrite a command line written for `shell`.
///
/// Agents rarely send one bare command: they write `cd X && cargo test 2>&1 | tail -5`, `Set-Location X; rg …`,
/// `git status && git diff`. The line is split at top-level `&&`, `||`, `;` and newlines, and each part that runs a
/// filtered program gets `footnote run -- ` in front of that program. Everything else in the line is kept byte for
/// byte, so separators, `cd` and `$env:` statements and exit-code semantics are unchanged (#565).
///
/// A part is left alone when it writes stdout to a file or pipes into anything but `head`, `tail` or
/// `Select-Object -First/-Last`, because filtered output would change what lands there. A part that sends stderr
/// elsewhere (`2>/dev/null`) gets `--raw-stderr`, so the program's stderr still goes where the agent sent it. A part
/// holding a group (`( )`, `{ }`, `$( )`, `@( )`) or an input redirect is left alone, and the parts around it are still
/// rewritten. A line with a heredoc, here-string, backtick, background `&`, unbalanced group or unclosed quote is left
/// whole, since its separators cannot be found safely, and so is a line whose loop or `if` output is piped or
/// redirected (`done | grep x`), since that would carry the body's filtered output.
#[must_use]
pub fn rewrite_command_in(cmd: &str, bin_cmd: &str, shell: Shell) -> Option<String> {
    let inserts = rewrite_points(cmd, shell).ok()?;
    Some(render_rewrite(cmd, bin_cmd, inserts)).filter(|out| quoted_len(out) <= REWRITE_MAX_LEN)
}

/// Claude Code on Windows fails a Bash command near 8,000 characters before bash runs it: bash only reports
/// `unexpected EOF while looking for matching ''`, whatever the command holds (#303). Measured on Claude Code 2.1.318 to
/// 2.1.332 over 153 commands of 6,000 characters or more: every one with a `quoted_len` of 7,804 or more failed, every
/// one of 7,739 or less ran.
const CLAUDE_WINDOWS_BASH_MAX_LEN: usize = 8_000;

/// A rewrite stays well below that limit, so adding `footnote run -- ` never turns a command that runs into one that fails.
const REWRITE_MAX_LEN: usize = 7_000;

/// The length a command takes once the agent's shell quotes it: each `'` grows to about six characters there.
fn quoted_len(cmd: &str) -> usize {
    cmd.len() + 5 * cmd.matches('\'').count()
}

/// Why a Bash command from Claude Code on Windows is too long to run, or `None` when it fits.
fn too_long_for_claude_windows_bash(cmd: &str, agent: &str, tool: &str) -> Option<String> {
    let len = quoted_len(cmd);
    (cfg!(windows)
        && agent == "claude-code"
        && tool.eq_ignore_ascii_case("bash")
        && len > CLAUDE_WINDOWS_BASH_MAX_LEN)
        .then(|| {
            format!(
                "Not run: this Bash command is about {len} characters once quoted, and Claude Code on Windows fails Bash \
                 commands above about 7,800 before bash starts, with an `unexpected EOF while looking for matching` \
                 quote error that has nothing to do with the command's quotes or heredoc. Footnote did not change the \
                 command. Write long file content with the Write tool, or save the script to a file and run that file."
            )
        })
}

fn rewrite_points(cmd: &str, shell: Shell) -> Result<Vec<(usize, RunFlags)>, &'static str> {
    if cmd.trim().is_empty() {
        return Err("empty");
    }
    let parts = line_parts(cmd).ok_or("compound")?;
    if parts.iter().any(|p| {
        (p.redirects_stdout || p.redirects_stderr || !p.pipes.is_empty())
            && closes_compound(&cmd[p.start..p.end])
    }) {
        return Err("compound");
    }
    let inserts: Vec<(usize, RunFlags)> = parts
        .iter()
        .filter_map(|part| part_rewrite_point(cmd, part, shell))
        .collect();
    if inserts.is_empty() {
        return Err(
            if parts
                .iter()
                .any(|p| p.opaque || p.redirects_stdout || !p.pipes.is_empty())
            {
                "compound"
            } else {
                "not-covered"
            },
        );
    }
    Ok(inserts)
}

pub(crate) fn shell_for_agent(agent: &str, tool: &str) -> Shell {
    if tool.eq_ignore_ascii_case("powershell")
        || (cfg!(windows) && (agent == "codex" || !tool.eq_ignore_ascii_case("bash")))
    {
        Shell::PowerShell
    } else {
        Shell::Posix
    }
}

pub(crate) fn would_rewrite(cmd: &str, agent: &str, tool: &str) -> bool {
    rewrite_points(cmd, shell_for_agent(agent, tool)).is_ok()
}

/// Fail-closed check used by `PostToolUse` hooks (#535): true only when every top-level command and pipe stage is
/// strictly read-only with no stdout or non-null stderr redirects and no shell-escape bypasses.
#[cfg(all(feature = "memory", feature = "code"))]
pub(crate) fn is_read_only_shell_command(cmd: &str) -> bool {
    if has_shell_escape_or_ansi_quote(cmd) {
        return false;
    }
    let Some(parts) = line_parts(cmd) else {
        return false;
    };
    if parts.is_empty() {
        return false;
    }
    for part in parts {
        if part.opaque || part.redirects_stdout {
            return false;
        }
        let mut bounds = Vec::with_capacity(part.pipes.len() + 2);
        bounds.push(part.start);
        bounds.extend_from_slice(&part.pipes);
        bounds.push(part.end);
        for (idx, w) in bounds.windows(2).enumerate() {
            let start = if idx == 0 { w[0] } else { w[0] + 1 };
            let stage = &cmd[start..w[1]];
            if !stage_is_read_only(stage) {
                return false;
            }
        }
    }
    true
}

/// Reject bash `$'...'` ANSI-C strings, bare `\r` statement breaks, PowerShell-ambiguous `\"`/`\``/`\$` inside
/// double quotes, and unquoted backslashes not followed by a safe Windows path/identifier character
/// (`alnum`, `_`, `.`, `/`).
#[cfg(all(feature = "memory", feature = "code"))]
fn has_shell_escape_or_ansi_quote(cmd: &str) -> bool {
    if cmd.contains("$'")
        || cmd
            .as_bytes()
            .windows(2)
            .any(|w| w[0] == b'\r' && w[1] != b'\n')
        || cmd.ends_with('\r')
    {
        return true;
    }
    let b = cmd.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < b.len() {
        match (quote, b[i]) {
            (Some(b'\''), b'\'') => {
                quote = None;
                i += 1;
            }
            (Some(b'\''), _) => i += 1,
            (Some(b'"'), b'\\') => {
                if matches!(b.get(i + 1), Some(b'"' | b'`' | b'$')) {
                    return true;
                }
                i += 2;
            }
            (Some(b'"'), b'"') => {
                quote = None;
                i += 1;
            }
            (Some(b'"'), _) => i += 1,
            (None, b'\'' | b'"') => {
                quote = Some(b[i]);
                i += 1;
            }
            (None, b'\\') => {
                let next = b.get(i + 1).copied();
                if !next
                    .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'/'))
                {
                    return true;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    quote.is_some()
}

#[cfg(all(feature = "memory", feature = "code"))]
fn is_safe_env_prefix(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    if !is_env_assignment(word) {
        return false;
    }
    let upper = name.to_ascii_uppercase();
    !upper.starts_with("GIT_")
        && !upper.starts_with("LD_")
        && !upper.starts_with("DYLD_")
        && !upper.starts_with("LESS")
        && !upper.starts_with("BASH_")
        && !matches!(
            upper.as_str(),
            "PATH"
                | "IFS"
                | "ENV"
                | "PROMPT_COMMAND"
                | "PS4"
                | "PAGER"
                | "EDITOR"
                | "VISUAL"
                | "RIPGREP_CONFIG_PATH"
                | "GREP_OPTIONS"
        )
}

#[cfg(all(feature = "memory", feature = "code"))]
fn stage_is_read_only(stage: &str) -> bool {
    let Some(words) = word_spans(stage) else {
        return false;
    };
    let mut first = 0usize;
    while first < words.len() {
        let (start, _, ref word) = words[first];
        let unquoted = !stage[start..].starts_with(['\'', '"']);
        if unquoted && is_env_assignment(word) {
            if !is_safe_env_prefix(word) {
                return false;
            }
            first += 1;
            continue;
        }
        break;
    }
    if first >= words.len() {
        return false;
    }
    let mut argv: Vec<&str> = Vec::with_capacity(words.len() - first);
    let mut skip_next_null = false;
    for (start, _, word) in &words[first..] {
        let unquoted = !stage[*start..].starts_with(['\'', '"']);
        if word.contains('\\')
            && (word.starts_with("\\-")
                || word.starts_with('-')
                || (unquoted && word.contains('=')))
        {
            return false;
        }
        if skip_next_null {
            if unquoted && matches!(word.as_str(), "/dev/null" | "$null") {
                skip_next_null = false;
                continue;
            }
            return false;
        }
        if unquoted && word == "2>" {
            skip_next_null = true;
            continue;
        }
        if unquoted && matches!(word.as_str(), "2>&1" | "2>/dev/null" | "2>$null") {
            continue;
        }
        if unquoted && word.starts_with("2>") {
            return false;
        }
        argv.push(word.as_str());
    }
    if skip_next_null {
        return false;
    }
    argv_is_read_only(&argv)
}

#[cfg(all(feature = "memory", feature = "code"))]
fn has_short_flag(args: &[&str], needle: char) -> bool {
    args.iter().any(|a| {
        if !a.starts_with('-') || a.starts_with("--") || a.len() < 2 {
            return false;
        }
        let cluster = a[1..].split('=').next().unwrap_or("");
        cluster.contains(needle)
    })
}

#[cfg(all(feature = "memory", feature = "code"))]
fn argv_is_read_only(argv: &[&str]) -> bool {
    let Some(head) = argv.first() else {
        return false;
    };
    let head_path = Path::new(head);
    if (head.contains('/') || head.contains('\\')) && !head_path.is_absolute() {
        return false;
    }
    let file_name = head_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bin = file_name.strip_suffix(".exe").unwrap_or(&file_name);
    let rest = &argv[1..];
    match bin {
        "footnote" => {
            if rest.first().copied() == Some("run") {
                let Some(dash_pos) = rest[1..].iter().position(|a| *a == "--") else {
                    return false;
                };
                if !rest[1..1 + dash_pos].iter().all(|f| f.starts_with('-')) {
                    return false;
                }
                return argv_is_read_only(&rest[1 + dash_pos + 1..]);
            }
            matches!(
                rest.first().copied(),
                Some(
                    "status"
                        | "grep"
                        | "output"
                        | "recall"
                        | "code"
                        | "find"
                        | "list"
                        | "help"
                        | "-h"
                        | "--help"
                        | "-V"
                        | "--version"
                )
            )
        }
        "git" => git_is_read_only(rest),
        "pytest" | "py.test" | "mypy" | "flake8" => check_args_are_read_only(rest),
        "ruff" => rest.first() == Some(&"check") && check_args_are_read_only(&rest[1..]),
        "cargo" => {
            matches!(rest.first().copied(), Some("test" | "clippy" | "check"))
                && check_args_are_read_only(&rest[1..])
        }
        "python" | "python3" | "py" => python_check_is_read_only(rest),
        "env" => rest
            .iter()
            .all(|a| matches!(*a, "-0" | "--null" | "--help" | "-h" | "--version")),
        "sort" => {
            !has_short_flag(rest, 'o')
                && !rest
                    .iter()
                    .any(|a| a.starts_with("--o") || a.starts_with("--co"))
        }
        "tree" => !has_short_flag(rest, 'o') && !rest.iter().any(|a| a.starts_with("--output")),
        "uniq" => uniq_is_read_only(rest),
        "rg" => !rest.iter().any(|a| {
            *a == "--pre"
                || a.starts_with("--pre=")
                || *a == "--hostname-bin"
                || a.starts_with("--hostname-bin=")
                || *a == "--generate"
                || a.starts_with("--generate=")
        }),
        "cd" | "pwd" | "echo" | "printf" | "true" | "false" | "which" | "where" | "type"
        | "printenv" | "uname" | "whoami" | "hostname" | "date" | "id" | "set-location"
        | "get-location" | "write-host" | "write-output" | "ls" | "dir" | "stat" | "file"
        | "wc" | "head" | "tail" | "cat" | "nl" | "less" | "more" | "cut" | "tr" | "diff"
        | "cmp" | "comm" | "md5sum" | "sha256sum" | "cksum" | "readlink" | "realpath"
        | "basename" | "dirname" | "du" | "df" | "grep" | "egrep" | "fgrep" | "ag"
        | "get-childitem" | "get-content" | "get-item" | "get-itemproperty" | "get-filehash"
        | "test-path" | "select-object" | "select-string" | "measure-object" | "format-table"
        | "format-list" | "out-string" => true,
        _ => false,
    }
}

/// Test and lint runs (#612) leave tracked sources alone unless a flag asks them to fix, write or emit a report file.
// shortcut: best-effort flag denylist, so plugin flags (`pytest --snapshot-update`) and tests or `build.rs` that rewrite
// tracked files still run without the pre-check sync until the next sync; upgrade to a sandbox if that matters.
#[cfg(all(feature = "memory", feature = "code"))]
fn check_args_are_read_only(args: &[&str]) -> bool {
    !args.iter().any(|a| {
        matches!(
            *a,
            "-i" | "-o"
                | "--fix"
                | "--fix-only"
                | "--unsafe-fixes"
                | "--add-noqa"
                | "--write"
                | "--in-place"
                | "--watch"
                | "-w"
                | "--cache-clear"
        ) || [
            "--fix",
            "--output",
            "--junit",
            "--html",
            "--xml",
            "--cov-report",
            "--report",
            "--write",
            "--in-place",
        ]
        .iter()
        .any(|p| a.starts_with(p))
    })
}

/// `python -m unittest|pytest|mypy|flake8|ruff check ...` and `python tools/lint_check.py ...`.
#[cfg(all(feature = "memory", feature = "code"))]
fn python_check_is_read_only(rest: &[&str]) -> bool {
    match rest {
        ["-m", "unittest" | "pytest" | "mypy" | "flake8", tail @ ..] => {
            check_args_are_read_only(tail)
        }
        ["-m", "ruff", "check", tail @ ..] => check_args_are_read_only(tail),
        [script, tail @ ..] if !script.starts_with('-') => {
            Path::new(script).file_name().and_then(|n| n.to_str()) == Some("lint_check.py")
                && check_args_are_read_only(tail)
        }
        _ => false,
    }
}

#[cfg(all(feature = "memory", feature = "code"))]
fn uniq_is_read_only(args: &[&str]) -> bool {
    let mut i = 0;
    let mut positionals = 0usize;
    let mut after_dash_dash = false;
    while i < args.len() {
        let a = args[i];
        if a == "--" && !after_dash_dash {
            after_dash_dash = true;
            i += 1;
            continue;
        }
        if !after_dash_dash
            && matches!(
                a,
                "-f" | "-s" | "-w" | "--skip-fields" | "--skip-chars" | "--check-chars"
            )
        {
            if i + 1 >= args.len() {
                return false;
            }
            i += 2;
            continue;
        }
        if after_dash_dash || !a.starts_with('-') || a == "-" {
            positionals += 1;
        }
        i += 1;
    }
    positionals <= 1
}

#[cfg(all(feature = "memory", feature = "code"))]
fn git_is_read_only(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if !arg.starts_with('-') {
            break;
        }
        if matches!(arg, "-C" | "--git-dir" | "--work-tree" | "--namespace") {
            if i + 1 >= args.len() {
                return false;
            }
            i += 2;
            continue;
        }
        if matches!(
            arg,
            "--no-pager" | "-P" | "--literal-pathspecs" | "--no-optional-locks" | "--bare"
        ) || arg.starts_with("-C")
            || arg.starts_with("--git-dir=")
            || arg.starts_with("--work-tree=")
            || arg.starts_with("--namespace=")
        {
            i += 1;
            continue;
        }
        return false;
    }
    let Some(sub) = args.get(i).copied() else {
        return false;
    };
    let rest = &args[i + 1..];
    if rest
        .iter()
        .any(|a| *a == "-o" || a.starts_with("--output") || *a == "--ext-diff")
    {
        return false;
    }
    match sub {
        "status" | "diff" | "log" | "show" | "blame" | "rev-parse" | "rev-list" | "ls-files"
        | "ls-tree" | "cat-file" | "describe" | "shortlog" | "merge-base" | "name-rev"
        | "for-each-ref" => true,
        "grep" => {
            !has_short_flag(rest, 'O')
                && !rest.iter().any(|a| a.starts_with("--open-files-in-pager"))
        }
        "branch" => rest.iter().all(|a| {
            matches!(
                *a,
                "-a" | "--all"
                    | "-r"
                    | "--remotes"
                    | "-v"
                    | "-vv"
                    | "--verbose"
                    | "--show-current"
                    | "--list"
            )
        }),
        "tag" => rest.iter().all(|a| matches!(*a, "-l" | "--list" | "-n")),
        "remote" => {
            rest.is_empty()
                || rest == ["-v"]
                || matches!(rest.first().copied(), Some("show" | "get-url"))
        }
        "config" => {
            let mut non_flags = rest.iter().copied().filter(|a| !a.starts_with('-'));
            let first_pos = non_flags.next();
            let extra_pos = non_flags.next();
            if first_pos == Some("list") && extra_pos.is_none() {
                return rest.iter().all(|a| {
                    *a == "list"
                        || matches!(
                            *a,
                            "--local"
                                | "--global"
                                | "--system"
                                | "--show-origin"
                                | "--show-scope"
                                | "--null"
                                | "-z"
                        )
                });
            }
            if first_pos == Some("get") && extra_pos.is_some() && non_flags.next().is_none() {
                return rest.iter().all(|a| {
                    !a.starts_with('-')
                        || matches!(
                            *a,
                            "--local"
                                | "--global"
                                | "--system"
                                | "--show-origin"
                                | "--show-scope"
                                | "--all"
                        )
                });
            }
            let has_read_flag = rest
                .iter()
                .any(|a| matches!(*a, "-l" | "--list" | "--get" | "--get-all"));
            let has_write_flag = rest.iter().any(|a| {
                matches!(
                    *a,
                    "--unset"
                        | "--unset-all"
                        | "--replace-all"
                        | "--add"
                        | "--remove-section"
                        | "--rename-section"
                        | "-e"
                        | "--edit"
                )
            });
            if !has_read_flag || has_write_flag {
                return false;
            }
            if rest.iter().any(|a| matches!(*a, "-l" | "--list")) {
                first_pos.is_none()
            } else {
                first_pos.is_some() && extra_pos.is_none()
            }
        }
        "stash" => matches!(rest.first().copied(), Some("list" | "show")),
        _ => false,
    }
}

fn render_rewrite(cmd: &str, bin_cmd: &str, inserts: Vec<(usize, RunFlags)>) -> String {
    let mut out = String::with_capacity(cmd.len() + inserts.len() * 48);
    let mut last = 0;
    for (at, flags) in inserts {
        out.push_str(&cmd[last..at]);
        out.push_str(bin_cmd);
        out.push_str(" run ");
        if flags.no_footer {
            out.push_str("--no-footer ");
        }
        if flags.raw_stderr {
            out.push_str("--raw-stderr ");
        }
        out.push_str("-- ");
        if let Some(dot_at) = flags.append_dot_at {
            out.push_str(&cmd[at..dot_at]);
            out.push_str(" .");
            last = dot_at;
        } else {
            last = at;
        }
    }
    out.push_str(&cmd[last..]);
    out.trim().to_string()
}

/// The `footnote run` options a rewritten part needs.
#[derive(Debug, Clone, Copy, Default)]
struct RunFlags {
    /// Output piped into `tail` or `-Last`: the closing note would take one of the last lines.
    no_footer: bool,
    /// Stderr sent elsewhere (`2>/dev/null`, `2>err.txt`): it must not be merged into what the agent reads.
    raw_stderr: bool,
    /// Byte offset after the last command word where an explicit `.` path should be inserted.
    append_dot_at: Option<usize>,
}

/// Whether a part starts with the word that closes a bash loop, `if` or `case`.
fn closes_compound(part: &str) -> bool {
    matches!(part.split_whitespace().next(), Some("done" | "fi" | "esac"))
}

/// One top-level part of a command line: the bytes between `&&`, `||`, `;` and newlines, with the offsets of its `|`
/// pipes, where its output goes, and whether it holds a group or input redirect (`opaque`), which leaves it alone.
struct LinePart {
    start: usize,
    end: usize,
    pipes: Vec<usize>,
    /// Stdout goes to a file or to stderr (`>`, `>>`, `1>`, `>&2`, `&>`, `*>`).
    redirects_stdout: bool,
    /// Stderr goes somewhere other than stdout (`2>file`, `2>/dev/null`); `2>&1` is not counted.
    redirects_stderr: bool,
    opaque: bool,
}

impl LinePart {
    fn at(start: usize) -> Self {
        Self {
            start,
            end: start,
            pipes: Vec::new(),
            redirects_stdout: false,
            redirects_stderr: false,
            opaque: false,
        }
    }
}

/// Split a command line into its top-level parts. Separators inside a group (`( )`, `{ }`, `$( )`, `${ }`, `@( )`,
/// `@{ }`) do not split it; the part holding the group is marked opaque. `None` when the line holds a construct whose
/// separators a quote-aware scan cannot find safely: a heredoc or here-string, a backtick, `$(…)` inside double quotes,
/// a background `&`, an unbalanced group, or an unclosed quote.
fn line_parts(cmd: &str) -> Option<Vec<LinePart>> {
    let b = cmd.as_bytes();
    let n = b.len();
    let mut parts = Vec::new();
    let mut part = LinePart::at(0);
    let close = |parts: &mut Vec<LinePart>, part: &mut LinePart, end: usize, next: usize| {
        part.end = end;
        let done = std::mem::replace(part, LinePart::at(next));
        if !cmd[done.start..done.end].trim().is_empty() {
            parts.push(done);
        }
    };
    let mut depth = 0usize;
    let mut word_start = true;
    let mut i = 0;
    while i < n {
        match b[i] {
            b'\'' => {
                i = i + 1 + cmd[i + 1..].find('\'')? + 1;
                word_start = false;
            }
            b'"' => {
                let mut j = i + 1;
                loop {
                    match b.get(j)? {
                        b'\\' => j += 2,
                        b'"' => break,
                        // PowerShell escapes with a backtick (`"` included), and `$(…)` may hold quotes of its own:
                        // either way the closing quote cannot be found safely.
                        b'`' => return None,
                        b'$' if b.get(j + 1) == Some(&b'(') => return None,
                        b'$' if b.get(j + 1) == Some(&b'{') => {
                            part.opaque = true;
                            j += 2;
                        }
                        _ => j += 1,
                    }
                }
                i = j + 1;
                word_start = false;
            }
            b'\\' => {
                i += 2;
                word_start = false;
            }
            // A top-level backtick continues a PowerShell line or substitutes in bash.
            b'`' | b'\0' => return None,
            b'<' if b.get(i + 1) == Some(&b'<') => return None,
            b'@' if matches!(b.get(i + 1), Some(b'\'' | b'"')) => return None,
            b'<' => {
                // Input redirect or `<(…)`: the program reads something other than the agent's stdin.
                part.opaque = true;
                i += 1;
                word_start = true;
            }
            b'(' | b'{' => {
                depth += 1;
                part.opaque = true;
                i += 1;
                word_start = true;
            }
            b')' | b'}' => {
                depth = depth.checked_sub(1)?;
                i += 1;
                word_start = false;
            }
            b'#' if word_start => {
                while i < n && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'&' if b.get(i + 1) == Some(&b'&') => {
                if depth == 0 {
                    close(&mut parts, &mut part, i, i + 2);
                }
                i += 2;
                word_start = true;
            }
            b'|' if b.get(i + 1) == Some(&b'|') => {
                if depth == 0 {
                    close(&mut parts, &mut part, i, i + 2);
                }
                i += 2;
                word_start = true;
            }
            b';' | b'\n' => {
                if depth == 0 {
                    close(&mut parts, &mut part, i, i + 1);
                }
                i += 1;
                word_start = true;
            }
            b'|' => {
                if depth == 0 {
                    part.pipes.push(i);
                }
                i += 1;
                word_start = true;
            }
            b'>' => {
                // `2>&1` merges stderr into what the agent reads anyway. `2>target` sends stderr away, which
                // `--raw-stderr` keeps working. Any other redirect sends stdout away from the agent.
                let stderr = i > 0 && b[i - 1] == b'2' && (i < 2 || b[i - 2].is_ascii_whitespace());
                i += 1;
                let merges_stderr =
                    stderr && b.get(i) == Some(&b'&') && b.get(i + 1) == Some(&b'1');
                if b.get(i) == Some(&b'&') {
                    i += 1;
                    while i < n && b[i].is_ascii_digit() {
                        i += 1;
                    }
                } else {
                    if b.get(i) == Some(&b'>') {
                        i += 1;
                    }
                    while i < n && matches!(b[i], b' ' | b'\t') {
                        i += 1;
                    }
                    while i < n
                        && !b[i].is_ascii_whitespace()
                        && !matches!(b[i], b';' | b'|' | b'&' | b'(' | b')' | b'{' | b'}')
                    {
                        i += 1;
                    }
                }
                if merges_stderr {
                } else if stderr {
                    part.redirects_stderr = true;
                } else {
                    part.redirects_stdout = true;
                }
                word_start = false;
            }
            b'&' => {
                if b.get(i + 1) == Some(&b'>') {
                    // `&>file`: both streams to a file.
                    part.redirects_stdout = true;
                    i += 2;
                    word_start = false;
                    continue;
                }
                // PowerShell's call operator starts a stage (`& "C:\x\tool.exe" …`); anywhere else `&` backgrounds.
                let stage_start = part.pipes.last().map_or(part.start, |p| p + 1);
                if depth == 0 && !cmd[stage_start..i].trim().is_empty() {
                    return None;
                }
                i += 1;
                word_start = true;
            }
            c if c.is_ascii_whitespace() => {
                i += 1;
                word_start = true;
            }
            _ => {
                i += 1;
                word_start = false;
            }
        }
    }
    if depth != 0 {
        return None;
    }
    close(&mut parts, &mut part, n, n);
    Some(parts)
}

/// Where `footnote run -- ` goes in this part (the byte offset of the program that starts its pipeline) and the options
/// it needs, or `None` when the part runs nothing Footnote Lean filters, or its output goes somewhere a filter would
/// change.
fn part_rewrite_point(cmd: &str, part: &LinePart, shell: Shell) -> Option<(usize, RunFlags)> {
    if part.opaque || part.redirects_stdout {
        return None;
    }
    // Every later pipeline stage must only keep the first or last lines, which a filtered stream does not change.
    // Before `tail` or `-Last` the note line is left out, or it would take one of the last lines the agent asked for.
    let mut bounds = part.pipes.clone();
    bounds.push(part.end);
    let mut no_footer = false;
    for w in bounds.windows(2) {
        no_footer |= trims_lines(&cmd[w[0] + 1..w[1]])?;
    }
    let producer = &cmd[part.start..bounds[0]];
    let words = word_spans(producer)?;
    // `FOO=1 cargo test`: the assignments stay in front so the program still sees them. So do the bash keywords that
    // can start a part (`then cargo test`, `do git show $f`, `time cargo build`).
    let first = words.iter().position(|(_, _, w)| {
        !is_env_assignment(w)
            && !(shell == Shell::Posix
                && matches!(
                    w.as_str(),
                    "if" | "elif" | "then" | "else" | "do" | "while" | "until" | "time"
                ))
    })?;
    let mut argv = Vec::new();
    let mut last_arg_end = None;
    let mut skip_next = false;
    for (start, end, word) in &words[first..] {
        if skip_next {
            skip_next = false;
            continue;
        }
        let unquoted = !producer[*start..].starts_with(['\'', '"']);
        if unquoted && (word == "2>" || word == "2>>") {
            skip_next = true;
            continue;
        }
        if unquoted && word.starts_with("2>") {
            continue;
        }
        argv.push(word.clone());
        last_arg_end = Some(*end);
    }
    let bin = Path::new(argv.first()?)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        bin.as_str(),
        "footnote" | "rtk" | "env" | "printenv" | "set" | "export" | "ssh" | "vim" | "less"
    ) {
        return None;
    }
    if bin == "git" && git_waits_on_user(&argv) {
        return None;
    }
    // In PowerShell `ls` is `Get-ChildItem`; `footnote run` would start another program.
    if bin == "ls" && shell != Shell::Posix {
        return None;
    }
    if classify_command(&argv) == CommandFamily::Generic && !worth_wrapping(&argv) {
        return None;
    }
    // Non-TTY harnesses often leave `stdin` open as an empty pipe, causing pathless `rg` to read `stdin`
    // instead of searching `.`. Append `.` only when the invocation unambiguously targets the workspace.
    let append_dot_at = if bin == "rg" && rg_needs_explicit_dot(&argv) {
        last_arg_end.map(|end| part.start + end)
    } else {
        None
    };
    Some((
        part.start + words[first].0,
        RunFlags {
            no_footer,
            raw_stderr: part.redirects_stderr,
            append_dot_at,
        },
    ))
}

/// Whether an `rg` invocation has a pattern, no explicit path operand, and no flag disabling workspace search.
/// Fails safe (`false`) on unrecognized flags so unknown flag arity never corrupts a command.
fn rg_needs_explicit_dot(argv: &[String]) -> bool {
    let mut i = 1;
    let mut after_dash_dash = false;
    let mut has_explicit_pattern = false;
    let mut positionals = 0usize;

    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "-" {
            return false;
        }
        if after_dash_dash || !arg.starts_with('-') {
            positionals += 1;
            i += 1;
            continue;
        }
        if arg == "--" {
            after_dash_dash = true;
            i += 1;
            continue;
        }
        if arg.starts_with("--") {
            let (flag, has_eq_val) = match arg.split_once('=') {
                Some((f, _)) => (f, true),
                None => (arg, false),
            };
            if matches!(
                flag,
                "--files"
                    | "--type-list"
                    | "--help"
                    | "--version"
                    | "--pcre2-version"
                    | "--generate"
                    | "--in"
                    | "--in0"
            ) {
                return false;
            }
            if matches!(flag, "--regexp" | "--file") {
                has_explicit_pattern = true;
                if !has_eq_val && i + 1 >= argv.len() {
                    return false;
                }
                i += if has_eq_val { 1 } else { 2 };
                continue;
            }
            if matches!(
                flag,
                "--pre"
                    | "--pre-glob"
                    | "--dfa-size-limit"
                    | "--encoding"
                    | "--engine"
                    | "--max-bytes"
                    | "--max-count"
                    | "--regex-size-limit"
                    | "--threads"
                    | "--glob"
                    | "--glob-not"
                    | "--iglob"
                    | "--ignore-file"
                    | "--max-depth"
                    | "--max-filesize"
                    | "--type"
                    | "--type-not"
                    | "--type-add"
                    | "--type-clear"
                    | "--after-context"
                    | "--before-context"
                    | "--color"
                    | "--colors"
                    | "--context"
                    | "--context-separator"
                    | "--field-context-separator"
                    | "--field-match-separator"
                    | "--hostname-bin"
                    | "--hyperlink-format"
                    | "--max-columns"
                    | "--path-separator"
                    | "--replace"
                    | "--sort"
                    | "--sortr"
            ) {
                if !has_eq_val && i + 1 >= argv.len() {
                    return false;
                }
                i += if has_eq_val { 1 } else { 2 };
                continue;
            }
            if has_eq_val {
                return false;
            }
            if matches!(
                flag,
                "--search-zip"
                    | "--case-sensitive"
                    | "--crlf"
                    | "--fixed-strings"
                    | "--ignore-case"
                    | "--invert-match"
                    | "--line-regexp"
                    | "--mmap"
                    | "--multiline"
                    | "--multiline-dotall"
                    | "--no-unicode"
                    | "--null-data"
                    | "--pcre2"
                    | "--smart-case"
                    | "--stop-on-nonmatch"
                    | "--text"
                    | "--word-regexp"
                    | "--auto-hybrid-regex"
                    | "--no-pcre2-unicode"
                    | "--binary"
                    | "--follow"
                    | "--hidden"
                    | "--glob-case-insensitive"
                    | "--ignore-file-case-insensitive"
                    | "--no-ignore"
                    | "--no-ignore-dot"
                    | "--no-ignore-exclude"
                    | "--no-ignore-files"
                    | "--no-ignore-global"
                    | "--no-ignore-parent"
                    | "--no-ignore-vcs"
                    | "--no-require-git"
                    | "--one-file-system"
                    | "--unrestricted"
                    | "--block-buffered"
                    | "--byte-offset"
                    | "--column"
                    | "--heading"
                    | "--include-zero"
                    | "--line-buffered"
                    | "--line-number"
                    | "--no-line-number"
                    | "--max-columns-preview"
                    | "--null"
                    | "--only-matching"
                    | "--passthru"
                    | "--pretty"
                    | "--quiet"
                    | "--trim"
                    | "--vimgrep"
                    | "--with-filename"
                    | "--no-filename"
                    | "--sort-files"
                    | "--count"
                    | "--count-matches"
                    | "--files-with-matches"
                    | "--files-without-match"
                    | "--json"
                    | "--debug"
                    | "--no-ignore-messages"
                    | "--no-messages"
                    | "--stats"
                    | "--trace"
                    | "--no-config"
            ) {
                i += 1;
                continue;
            }
            return false;
        }
        let mut chars = arg[1..].chars();
        let mut step = 1usize;
        while let Some(ch) = chars.next() {
            match ch {
                'h' | 'V' => return false,
                'e' | 'f' => {
                    has_explicit_pattern = true;
                    if chars.as_str().is_empty() {
                        if i + 1 >= argv.len() {
                            return false;
                        }
                        step = 2;
                    }
                    break;
                }
                'E' | 'm' | 'j' | 'g' | 'G' | 'd' | 't' | 'T' | 'A' | 'B' | 'C' | 'M' | 'r' => {
                    if chars.as_str().is_empty() {
                        if i + 1 >= argv.len() {
                            return false;
                        }
                        step = 2;
                    }
                    break;
                }
                'z' | 's' | 'F' | 'i' | 'v' | 'x' | 'U' | 'P' | 'S' | 'a' | 'w' | 'L' | '.'
                | 'u' | 'b' | 'n' | 'N' | '0' | 'o' | 'p' | 'q' | 'H' | 'I' | 'c' | 'l' => {}
                _ => return false,
            }
        }
        i += step;
    }

    if has_explicit_pattern {
        positionals == 0
    } else {
        positionals == 1
    }
}

/// Whether a git command waits on the user: `-i`/`-p`/`-e` outside the commands where they shape output, or a commit
/// without a message, which opens an editor. `footnote run` shows output only once the program ends.
fn git_waits_on_user(argv: &[String]) -> bool {
    let Some(sub) = subcommand_of(argv) else {
        return false;
    };
    let sub = sub.to_ascii_lowercase();
    let after: Vec<&str> = argv[1..]
        .iter()
        .skip_while(|a| !a.eq_ignore_ascii_case(&sub))
        .skip(1)
        .map(String::as_str)
        .collect();
    let interactive = after.iter().any(|a| {
        matches!(
            *a,
            "-i" | "--interactive" | "-p" | "--patch" | "-e" | "--edit"
        )
    });
    match sub.as_str() {
        "log" | "show" | "diff" | "grep" | "blame" => false,
        "commit" => {
            interactive
                || !after.iter().any(|a| {
                    a.starts_with("--message")
                        || a.starts_with("--file")
                        || a.starts_with("--fixup")
                        || a.starts_with("--reuse-message")
                        || *a == "--no-edit"
                        || (a.starts_with('-')
                            && !a.starts_with("--")
                            && a.contains(['m', 'F', 'C']))
                })
        }
        _ => interactive,
    }
}

/// Whether a command keeps running or follows something: a dev server, a watcher, a followed log.
fn keeps_running(argv: &[String]) -> bool {
    argv[1..].iter().any(|a| {
        matches!(
            a.to_ascii_lowercase().as_str(),
            "dev"
                | "serve"
                | "start"
                | "preview"
                | "watch"
                | "--watch"
                | "-w"
                | "-f"
                | "--follow"
                | "--web"
                | "-it"
        )
    })
}

/// Commands outside the dedicated filters that still print enough to be worth the generic filter (long output is cut
/// to its head, tail and error lines, with the full text kept behind a handle). Everything else is left alone.
fn worth_wrapping(argv: &[String]) -> bool {
    const BUILD_WORDS: &[&str] = &[
        "build",
        "test",
        "lint",
        "check",
        "typecheck",
        "type-check",
        "deploy",
        "install",
        "add",
        "generate",
        "migrate",
        "publish",
        "format",
        "fmt",
        "audit",
        "ci",
    ];
    let bin = Path::new(&argv[0])
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let sub = subcommand_of(argv).map(str::to_ascii_lowercase);
    if keeps_running(argv) {
        return false;
    }
    let names_build = || {
        argv[1..]
            .iter()
            .any(|a| BUILD_WORDS.contains(&a.to_ascii_lowercase().as_str()))
    };
    match bin.as_str() {
        "find" | "fd" | "tree" | "du" => true,
        "npx" | "pnpx" | "bunx" => names_build(),
        "npm" | "pnpm" | "yarn" | "bun" => match sub.as_deref() {
            Some(
                "ci" | "install" | "i" | "add" | "build" | "lint" | "audit" | "outdated" | "ls"
                | "list",
            ) => true,
            Some("run" | "run-script" | "exec" | "dlx" | "x") => names_build(),
            _ => false,
        },
        "cargo" => matches!(
            sub.as_deref(),
            Some("fmt" | "install" | "update" | "fetch" | "tree")
        ),
        "gh" => {
            !matches!(
                sub.as_deref(),
                Some("auth" | "browse" | "codespace" | "extension" | "alias" | "config")
            ) && !argv[1..]
                .iter()
                .any(|a| a == "-q" || a.starts_with("--jq") || a.starts_with("--template"))
        }
        "uv" => matches!(
            sub.as_deref(),
            Some("sync" | "lock" | "add" | "remove" | "pip")
        ),
        "pip" | "pip3" => matches!(sub.as_deref(), Some("install" | "list")),
        "make" | "mvn" | "mvnw" | "gradle" | "gradlew" => true,
        "dotnet" => matches!(
            sub.as_deref(),
            Some("build" | "test" | "restore" | "format")
        ),
        "go" => matches!(sub.as_deref(), Some("build" | "vet" | "mod")),
        "docker" => matches!(
            sub.as_deref(),
            Some("build" | "ps" | "images" | "logs" | "pull")
        ),
        "kubectl" => matches!(sub.as_deref(), Some("get" | "describe" | "logs")),
        _ => false,
    }
}

/// Whether a pipeline stage only keeps the first or last lines: `head`/`tail` with at most a line count, or PowerShell
/// `Select-Object -First/-Last N`. `Some(true)` when it keeps the last ones, `None` for any other stage.
fn trims_lines(stage: &str) -> Option<bool> {
    let words = split_simple_words(stage.trim())?;
    let count = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit());
    match words[0].to_ascii_lowercase().as_str() {
        name @ ("head" | "tail") => words[1..]
            .iter()
            .all(|w| {
                w == "-n"
                    || count(w)
                    || w.strip_prefix("-n").is_some_and(count)
                    || w.strip_prefix('-').is_some_and(count)
                    || w.strip_prefix("--lines=").is_some_and(count)
            })
            .then_some(name == "tail"),
        "select-object" | "select" if words.len() == 3 && count(&words[2]) => {
            match words[1].to_ascii_lowercase().as_str() {
                "-first" => Some(false),
                "-last" => Some(true),
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_env_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Words of a simple command with the byte span `(start, end, unquoted_word)` where each starts and ends.
fn word_spans(s: &str) -> Option<Vec<(usize, usize, String)>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut start = None;
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (Some(q), ch) if ch == q => quote = None,
            (Some(_), ch) => cur.push(ch),
            (None, '\'' | '"') => {
                start.get_or_insert(i);
                quote = Some(c);
            }
            (None, ch) if ch.is_whitespace() => {
                if let Some(at) = start.take() {
                    words.push((at, i, std::mem::take(&mut cur)));
                }
            }
            (None, ch) => {
                start.get_or_insert(i);
                cur.push(ch);
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if let Some(at) = start {
        words.push((at, s.len(), cur));
    }
    (!words.is_empty()).then_some(words)
}

pub(crate) fn split_simple_words(s: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match (quote, c) {
            (Some(q), ch) if ch == q => quote = None,
            (Some(_), ch) => cur.push(ch),
            (None, '\'' | '"') => quote = Some(c),
            (None, ch) if ch.is_whitespace() => {
                if !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
            }
            (None, ch) => cur.push(ch),
        }
    }
    if quote.is_some() {
        return None;
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    (!words.is_empty()).then_some(words)
}

/// Fail-closed detector for secrets/credentials. Any match prevents persisting raw output to disk.
#[must_use]
pub fn contains_secrets(text: &str) -> bool {
    // One `RegexSet` scans the text once for all patterns. A pattern that fails to compile makes the set
    // fail to build, and then every text counts as secret (fail closed).
    static PATTERNS: OnceLock<Option<RegexSet>> = OnceLock::new();
    let set = PATTERNS.get_or_init(|| {
        RegexSet::new([
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
            r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b",
            r"\bgithub_pat_[A-Za-z0-9_]{20,}\b",
            r"\bsk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{20,}\b",
            r"(?i)\bAuthorization\s*:\s*(?:Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}",
            r"[a-zA-Z][a-zA-Z0-9+.-]*://[^/\s:@]{1,64}:[^/\s@]{6,}@[^\s/]+",
            // Names that merely contain a keyword (AWS_SECRET_ACCESS_KEY, GITLAB_TOKEN); an optional
            // closing quote lets JSON `"password": "..."` match.
            r"(?i)(?:password|passwd|secret|token|credential|api[_-]?key|private[_-]?key)[A-Za-z0-9_-]*['\x22]?\s*[:=]\s*['\x22]?[A-Za-z0-9_/+.-]{8,}",
            r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
            r"\bglpat-[A-Za-z0-9_-]{20,}",
            r"\bxox[bpas]-[A-Za-z0-9-]{10,}",
            r"\bAIza[0-9A-Za-z_-]{30,}",
            r"\bnpm_[A-Za-z0-9]{36}\b",
            r"\b[spr]k_(?:live|test)_[A-Za-z0-9]{16,}",
        ])
        .ok()
    });
    set.as_ref().is_none_or(|set| set.is_match(text))
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub raw: bool,
    pub no_store: bool,
    pub stdin_mode: bool,
    pub rewrite: Option<String>,
    pub family_override: Option<CommandFamily>,
    /// Leave out the closing `[footnote: …]` line: the hook sets it when the output is piped into `tail`.
    pub no_footer: bool,
    /// Leave the program's stderr on Footnote's stderr instead of merging it into the filtered output: the hook sets it
    /// when the agent sent stderr elsewhere (`2>/dev/null`, `2>err.txt`).
    pub raw_stderr: bool,
    pub command: Vec<String>,
}

/// Execute `footnote run` directly, writing filtered (or raw) output to stdout and exiting with the child's exit code.
pub fn run_cli(opts: &RunOptions) -> i32 {
    if let Some(cmd) = &opts.rewrite {
        if let Some(rewritten) = rewrite_command(cmd) {
            println!("{rewritten}");
            return 0;
        }
        return 1;
    }
    match run_inner(opts) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("footnote run: {e:#}");
            1
        }
    }
}

/// `ls -t`, `ls -lt`, `--time-style`, `--full-time`: the listing is about dates, so the filter keeps them.
/// `command` is empty in `--stdin` mode, where only `--family` says what the piped text is.
fn listing_shows_time(family: CommandFamily, command: &[String]) -> bool {
    family == CommandFamily::Listing
        && command.get(1..).unwrap_or_default().iter().any(|a| {
            a.starts_with("--time")
                || a == "--full-time"
                || (a.starts_with('-') && !a.starts_with("--") && a.contains('t'))
        })
}

/// `git status -s`, `--short`, `-sb`, `--porcelain[=v]`, `-z`: the two-column `XY path` format is machine-readable, and
/// its leading space says the change is unstaged, so the filter must not touch it (#544).
fn git_status_is_machine_format(command: &[String]) -> bool {
    let Some(at) = command.iter().position(|a| a == "status") else {
        return false;
    };
    command[at + 1..]
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| {
            a == "--short"
                || a == "--porcelain"
                || a.starts_with("--porcelain=")
                || (a.starts_with('-')
                    && !a.starts_with("--")
                    && !a.starts_with("-u")
                    && a.contains(['s', 'z']))
        })
}

fn is_real_nonlink_file(path: &Path) -> bool {
    footnote_core::no_links(path).is_ok()
        && std::fs::symlink_metadata(path)
            .is_ok_and(|m| !footnote_core::is_link_meta(&m) && m.is_file())
}

fn is_real_nonlink_dir(path: &Path) -> bool {
    footnote_core::no_links(path).is_ok()
        && std::fs::symlink_metadata(path)
            .is_ok_and(|m| !footnote_core::is_link_meta(&m) && m.is_dir())
}

/// Suggest `PYTHONPATH=src` on failing non-stdin Python runs whose missing top-level module lives under `cwd/src/`.
fn python_src_import_hint_with(
    cwd: &Path,
    exit_code: i32,
    output: &str,
    pythonpath: Option<&std::ffi::OsStr>,
) -> Option<String> {
    if exit_code == 0 {
        return None;
    }
    if let Some(pp) = pythonpath {
        for entry in std::env::split_paths(pp) {
            if entry.file_name().and_then(|n| n.to_str()) == Some("src") {
                return None;
            }
        }
    }
    let prefix = "ModuleNotFoundError: No module named '";
    let rest = output.split_once(prefix)?.1;
    let (raw_mod, _) = rest.split_once('\'')?;
    let top = raw_mod.split('.').next()?;
    if top.is_empty()
        || top.len() > 128
        || !top.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    let src_dir = cwd.join("src");
    if !is_real_nonlink_dir(&src_dir) {
        return None;
    }
    let has_pkg = is_real_nonlink_file(&src_dir.join(top).join("__init__.py"))
        || is_real_nonlink_file(&src_dir.join(format!("{top}.py")));
    has_pkg.then(|| format!("footnote hint: '{top}' lives under src/ — rerun with PYTHONPATH=src"))
}

fn python_src_import_hint(cwd: &Path, exit_code: i32, output: &str) -> Option<String> {
    python_src_import_hint_with(
        cwd,
        exit_code,
        output,
        std::env::var_os("PYTHONPATH").as_deref(),
    )
}

fn format_output_with_hint(text: &str, hint: Option<&str>) -> String {
    match hint {
        Some(h) if !text.contains(h) => {
            let trimmed = text.trim_end_matches('\n');
            if trimmed.is_empty() {
                format!("{h}\n")
            } else {
                format!("{trimmed}\n{h}\n")
            }
        }
        _ => text.to_string(),
    }
}

fn emit_stdout_with_hint(
    body: &str,
    cwd: &Path,
    exit_code: i32,
    raw_output: &str,
    stdin_mode: bool,
) -> usize {
    let hint = if stdin_mode {
        None
    } else {
        python_src_import_hint(cwd, exit_code, raw_output)
    };
    let text = format_output_with_hint(body, hint.as_deref());
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
    text.len()
}

fn write_stdout(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

/// Where the input came from: a finished run to print as is, or output to filter.
enum Input {
    Done(i32),
    Captured {
        raw_output: String,
        exit_code: i32,
        family: CommandFamily,
    },
}

/// Read stdin or run the command (behind the Windows Application Control circuit breaker).
fn read_input(opts: &RunOptions, cwd: &Path) -> Result<Input> {
    if opts.stdin_mode {
        let mut input = std::io::stdin().lock();
        let mut bytes = Vec::new();
        input
            .by_ref()
            .take(MAX_STORE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_STORE_BYTES {
            let mut output = std::io::stdout().lock();
            output.write_all(&bytes)?;
            std::io::copy(&mut input, &mut output)?;
            return Ok(Input::Done(0));
        }
        let raw_output = String::from_utf8(bytes).context("read stdin")?;
        let family = opts.family_override.unwrap_or(CommandFamily::Generic);
        return Ok(Input::Captured {
            raw_output,
            exit_code: 0,
            family,
        });
    }
    if opts.command.is_empty() {
        bail!("expected a command after `--` (e.g. `footnote run -- cargo test`)");
    }
    let family = opts
        .family_override
        .unwrap_or_else(|| classify_command(&opts.command));
    let cargo = matches!(family, CommandFamily::CargoBuild | CommandFamily::CargoTest);
    // A chain (`cargo clippy; cargo test`) goes on after a blocked build: the next cargo command in this folder would
    // only raise the same Windows alerts again.
    if cargo && let Some(blocked) = wac_blocked_recently(cwd) {
        write_stdout(&format!(
            "footnote: `{}` not run: `{blocked}` was just blocked by Windows Application Control (os error 4551) in this \
             folder, and would be again. Build in Docker or WSL 2 (HOW-TO.md), or run it again in {WAC_CIRCUIT_SECS} s.\n",
            opts.command.join(" ")
        ));
        return Ok(Input::Done(101));
    }
    let (combined, exit_code, blocked) = spawn_and_capture(&opts.command, opts.raw_stderr, cargo)?;
    if blocked {
        record_wac_block(cwd, &opts.command);
    }
    Ok(match combined {
        Some(raw_output) => Input::Captured {
            raw_output,
            exit_code,
            family,
        },
        None => Input::Done(exit_code),
    })
}

/// Filter `raw_output`; a panic in a filter falls back to the raw text. Uniform JSON-array compaction reports as
/// `JsonArray` so `footnote gain` attributes it cleanly (#381).
fn filter_stage(
    opts: &RunOptions,
    family: CommandFamily,
    raw_output: &str,
    has_secrets: bool,
    exit_code: i32,
) -> (CommandFamily, String) {
    let shows_time = listing_shows_time(family, &opts.command);
    let family_sub = if family == CommandFamily::Listing {
        shows_time.then_some("time")
    } else if family == CommandFamily::Git && git_status_is_machine_format(&opts.command) {
        Some("status-machine")
    } else {
        subcommand_of(&opts.command)
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if matches!(family, CommandFamily::Generic | CommandFamily::JsonArray)
            && !has_secrets
            && let Some(compact) = filter_json_array(raw_output)
        {
            return (CommandFamily::JsonArray, compact);
        }
        (
            family,
            filter_output_for_exit(family, family_sub, raw_output, exit_code),
        )
    }))
    .unwrap_or_else(|_| (family, raw_output.to_string()))
}

/// Everything `emit_raw` and the stages need to know about the run.
struct RunCtx<'a> {
    opts: &'a RunOptions,
    cwd: &'a Path,
    raw_output: &'a str,
    exit_code: i32,
}

/// Print `ctx.raw_output` unchanged and log it. When `fail_sig` is given (a failing diagnostic run that passed
/// through raw), quietly keep a handle so an identical retry can emit a 3-line repeat delta without losing access to
/// the full diagnostic (#381).
fn emit_raw(ctx: &RunCtx, family: CommandFamily, fail_sig: Option<String>) -> i32 {
    let raw_bytes = ctx.raw_output.len();
    if let Some(sig) = fail_sig
        && (512..=MAX_STORE_BYTES).contains(&raw_bytes)
        && let Ok(id) = store_raw_output(ctx.raw_output)
    {
        record_repeat_entry(
            ctx.cwd,
            &ctx.opts.command,
            sig,
            id,
            ctx.exit_code,
            raw_bytes,
        );
    }
    emit_stdout_with_hint(
        ctx.raw_output,
        ctx.cwd,
        ctx.exit_code,
        ctx.raw_output,
        ctx.opts.stdin_mode,
    );
    log_lean_run(family, raw_bytes, raw_bytes, None, ctx.exit_code);
    ctx.exit_code
}

/// The handle `decide` assumes while estimating the footer length before anything is stored.
const PLACEHOLDER_HANDLE: &str = "h-000000000000";

/// The closing `[footnote: …]` line, shared by the length estimate (placeholder handle) and the final text.
fn build_footer(
    family: CommandFamily,
    raw_bytes: usize,
    body_len: usize,
    handle: Option<&str>,
    no_footer: bool,
    has_secrets: bool,
) -> String {
    if no_footer {
        return "\n".to_string();
    }
    let pct = 100usize.saturating_sub(
        body_len
            .saturating_mul(100)
            .checked_div(raw_bytes)
            .unwrap_or(100),
    );
    let family = family.as_str();
    match handle {
        Some(id) => format!(
            "\n[footnote: {family} {raw_bytes}B -> {body_len}B (-{pct}%) | full: footnote output {id} [--grep|--search pat]]\n"
        ),
        None if has_secrets => format!(
            "\n[footnote: {family} {raw_bytes}B -> {body_len}B (-{pct}%) | full output not stored: potential credentials detected]\n"
        ),
        None => format!("\n[footnote: {family} {raw_bytes}B -> {body_len}B (-{pct}%)]\n"),
    }
}

/// Whether the raw output is kept behind a handle: never with credentials, `--no-store` or beyond the size cap.
fn stores_raw(opts: &RunOptions, has_secrets: bool, raw_bytes: usize) -> bool {
    !has_secrets && !opts.no_store && raw_bytes <= MAX_STORE_BYTES
}

/// What `run_inner` prints for a filtered run.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// The filtered text plus its footer is not shorter than the raw output.
    Raw,
    /// The trimmed filtered text to print with a footer.
    Filtered(String),
}

/// Pure: does the filtered text, with its footer, save bytes? The footer is estimated with the real formatter, so the
/// estimate cannot drift from the final text.
fn decide(
    family: CommandFamily,
    raw_bytes: usize,
    candidate: &str,
    stores: bool,
    no_footer: bool,
    has_secrets: bool,
) -> Outcome {
    let body = candidate.trim_end();
    let handle = stores.then_some(PLACEHOLDER_HANDLE);
    let footer = build_footer(
        family,
        raw_bytes,
        body.len(),
        handle,
        no_footer,
        has_secrets,
    );
    if body.len() + footer.len() >= raw_bytes {
        Outcome::Raw
    } else {
        Outcome::Filtered(body.to_string())
    }
}

/// Repeat-failure delta (#381): collapse a repeated identical failing run to 3 lines referencing the prior handle.
/// Returns the signature to record when the run passes through raw, or `Err(exit_code)` once the delta is printed.
fn repeat_stage(
    ctx: &RunCtx,
    family: CommandFamily,
    filtered_body: &str,
    eligible: bool,
) -> Result<Option<String>, i32> {
    if !eligible {
        return Ok(None);
    }
    let (cwd, command, exit_code, raw_bytes) = (
        ctx.cwd,
        &ctx.opts.command,
        ctx.exit_code,
        ctx.raw_output.len(),
    );
    if exit_code == 0 {
        clear_repeat_entry(cwd, command);
        return Ok(None);
    }
    let sig = failure_signature(filtered_body);
    if let Some((prior_handle, count)) = check_and_bump_repeat(cwd, command, &sig, exit_code)
        && let Some(repeat_out) = format_repeat_delta(
            family,
            command,
            exit_code,
            count,
            filtered_body,
            raw_bytes,
            &prior_handle,
        )
        && repeat_out.len() < raw_bytes
    {
        let emitted = emit_stdout_with_hint(
            &repeat_out,
            cwd,
            exit_code,
            ctx.raw_output,
            ctx.opts.stdin_mode,
        );
        log_lean_run(family, raw_bytes, emitted, None, exit_code);
        return Err(exit_code);
    }
    Ok(Some(sig))
}

fn run_inner(opts: &RunOptions) -> Result<i32> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (raw_output, exit_code, family) = match read_input(opts, &cwd)? {
        Input::Done(code) => return Ok(code),
        Input::Captured {
            raw_output,
            exit_code,
            family,
        } => (raw_output, exit_code, family),
    };

    if opts.raw || raw_output.is_empty() {
        write_stdout(&raw_output);
        return Ok(exit_code);
    }

    let raw_bytes = raw_output.len();
    let has_secrets = contains_secrets(&raw_output);
    let (effective_family, filtered_body) =
        filter_stage(opts, family, &raw_output, has_secrets, exit_code);
    let ctx = RunCtx {
        opts,
        cwd: &cwd,
        raw_output: &raw_output,
        exit_code,
    };

    let repeat_eligible = !opts.stdin_mode
        && !opts.command.is_empty()
        && !has_secrets
        && !opts.no_store
        && matches!(
            effective_family,
            CommandFamily::CargoTest
                | CommandFamily::CargoBuild
                | CommandFamily::TestRunner
                | CommandFamily::Linter
        );
    let fail_sig = match repeat_stage(&ctx, effective_family, &filtered_body, repeat_eligible) {
        Ok(sig) => sig,
        Err(code) => return Ok(code),
    };

    if filtered_body.len() >= raw_bytes {
        return Ok(emit_raw(&ctx, effective_family, fail_sig));
    }

    #[cfg(feature = "code")]
    let code_links = if exit_code != 0 || has_error_markers(&filtered_body) {
        resolve_code_links(&cwd, &filtered_body)
    } else {
        String::new()
    };
    #[cfg(not(feature = "code"))]
    let code_links = String::new();

    let candidate_without_footer = if code_links.is_empty() {
        filtered_body
    } else {
        format!("{}\n{code_links}", filtered_body.trim_end())
    };

    let stores = stores_raw(opts, has_secrets, raw_bytes);
    let Outcome::Filtered(body) = decide(
        effective_family,
        raw_bytes,
        &candidate_without_footer,
        stores,
        opts.no_footer,
        has_secrets,
    ) else {
        return Ok(emit_raw(&ctx, effective_family, fail_sig));
    };

    // Only write handle after confirming shortening saves bytes and output is credential-free.
    let handle_id = if stores {
        store_raw_output(&raw_output).ok()
    } else {
        None
    };
    let footer = build_footer(
        effective_family,
        raw_bytes,
        body.len(),
        handle_id.as_deref(),
        opts.no_footer,
        has_secrets,
    );
    let final_out = format!("{body}{footer}");
    if final_out.len() >= raw_bytes {
        if let Some(id) = &handle_id {
            remove_handle(id);
        }
        return Ok(emit_raw(&ctx, effective_family, None));
    }

    if let (Some(sig), Some(id)) = (fail_sig, &handle_id) {
        record_repeat_entry(&cwd, &opts.command, sig, id.clone(), exit_code, raw_bytes);
    }
    let emitted = emit_stdout_with_hint(&final_out, &cwd, exit_code, &raw_output, opts.stdin_mode);
    log_lean_run(
        effective_family,
        raw_bytes,
        emitted,
        handle_id.as_deref(),
        exit_code,
    );
    Ok(exit_code)
}

/// The program `name` names, found the way the agent's shell finds it. On Windows `Command::new` looks in the system
/// folders before `PATH` and tries only `.exe`, so `find` would start `C:\Windows\System32\find.exe` instead of the
/// `find` the shell runs, and `npx`, `npm` and other `.cmd` shims would not start at all.
fn resolve_program(name: &str) -> std::ffi::OsString {
    #[cfg(windows)]
    if !name.contains(['/', '\\', ':']) {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let exts: Vec<String> = pathext
            .split(';')
            .map(str::to_ascii_lowercase)
            .filter(|e| matches!(e.as_str(), ".com" | ".exe" | ".bat" | ".cmd"))
            .collect();
        let has_ext = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| exts.iter().any(|x| x[1..].eq_ignore_ascii_case(e)));
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            if has_ext {
                if dir.join(name).is_file() {
                    return dir.join(name).into_os_string();
                }
                continue;
            }
            for ext in &exts {
                let p = dir.join(format!("{name}{ext}"));
                if p.is_file() {
                    return p.into_os_string();
                }
            }
        }
    }
    name.into()
}

/// How Rust prints `ERROR_SYSTEM_INTEGRITY_POLICY_VIOLATION`: Windows Application Control (Smart App Control, WDAC) refused to
/// start a program. Cargo hits it on the first build script it compiled (#392). The text before it is in the system's
/// language; this part is not.
const WAC_BLOCK: &[u8] = b"(os error 4551)";

/// How long cargo commands in a folder where one was just blocked are not started again: long enough for the rest of a
/// chain typed on one line, short enough not to be in the way once the cause is gone.
const WAC_CIRCUIT_SECS: u64 = 15;

#[derive(serde::Serialize, serde::Deserialize)]
struct WacBlock {
    command: String,
    at: u64,
}

fn wac_blocks_path() -> Result<PathBuf> {
    let dir = crate::state::state_dir()?.join("usage");
    crate::state::ensure_private_dir(&dir)?;
    Ok(dir.join("wac-blocked.json"))
}

fn wac_key(cwd: &Path) -> String {
    footnote_core::hash(cwd.to_string_lossy().as_bytes())[..16].to_string()
}

fn load_wac_blocks(path: &Path) -> BTreeMap<String, WacBlock> {
    let now = now_secs();
    let mut blocks: BTreeMap<String, WacBlock> = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    blocks.retain(|_, b| now.saturating_sub(b.at) < WAC_CIRCUIT_SECS);
    blocks
}

/// The cargo command blocked in `cwd` within the last `WAC_CIRCUIT_SECS` seconds, if any.
fn wac_blocked_recently(cwd: &Path) -> Option<String> {
    let path = wac_blocks_path().ok()?;
    load_wac_blocks(&path)
        .remove(&wac_key(cwd))
        .map(|b| b.command)
}

fn record_wac_block(cwd: &Path, cmd: &[String]) {
    let Ok(path) = wac_blocks_path() else {
        return;
    };
    let mut blocks = load_wac_blocks(&path);
    blocks.insert(
        wac_key(cwd),
        WacBlock {
            command: cmd.join(" "),
            at: now_secs(),
        },
    );
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(&blocks)
        && fs::write(&tmp, bytes).is_ok()
    {
        let _ = fs::rename(&tmp, &path);
    }
}

/// Adds one argument. On Windows an argument with a `"` and no whitespace is quoted here: Rust leaves it bare
/// (`\"discover`), and MSYS programs such as Git's grep then take the rest of the command line as part of it (#345).
/// Never for a `.bat` or `.cmd` program: `cmd.exe` parses those arguments, and only Rust's own escaping is safe there.
fn push_arg(command: &mut Command, arg: &str) {
    #[cfg(windows)]
    if arg.contains('"') && !arg.contains([' ', '\t']) && !is_batch(command.get_program()) {
        use std::os::windows::process::CommandExt;
        let mut quoted = String::from("\"");
        let mut backslashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                    quoted.push('"');
                    backslashes = 0;
                }
                _ => {
                    quoted.push_str(&"\\".repeat(backslashes));
                    quoted.push(c);
                    backslashes = 0;
                }
            }
        }
        quoted.push_str(&"\\".repeat(backslashes * 2));
        quoted.push('"');
        command.raw_arg(quoted);
        return;
    }
    command.arg(arg);
}

#[cfg(windows)]
fn is_batch(program: &std::ffi::OsStr) -> bool {
    Path::new(program)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"))
}

/// Runs `cmd` and returns its output (`None` once it outgrew the store and was streamed), its exit code, and whether Windows
/// Application Control blocked a program it started. With `stop_on_wac` (cargo), the first block ends the run.
fn spawn_and_capture(
    cmd: &[String],
    raw_stderr: bool,
    stop_on_wac: bool,
) -> Result<(Option<String>, i32, bool)> {
    let mut command = Command::new(resolve_program(&cmd[0]));
    for arg in &cmd[1..] {
        push_arg(&mut command, arg);
    }
    let mut child = command
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(if raw_stderr {
            Stdio::inherit()
        } else {
            Stdio::piped()
        })
        .spawn()
        .with_context(|| format!("failed to spawn `{}`", cmd[0]))?;

    let out = child.stdout.take().context("child stdout")?;
    let err = child.stderr.take();
    // Drain both pipes concurrently. Once the combined budget is exceeded, bypass
    // compaction and forward bytes as they arrive without persisting raw output.
    let (sender, receiver) = std::sync::mpsc::sync_channel(4);
    let pump = |mut pipe: Box<dyn Read + Send>,
                stderr,
                tx: std::sync::mpsc::SyncSender<(bool, Vec<u8>)>| {
        std::thread::spawn(move || -> std::io::Result<()> {
            let mut buf = [0u8; 32 * 1024];
            loop {
                let n = match pipe.read(&mut buf) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    result => result?,
                };
                if n == 0 || tx.send((stderr, buf[..n].to_vec())).is_err() {
                    break;
                }
            }
            Ok(())
        })
    };
    let err_reader = err.map(|err| pump(Box::new(err), true, sender.clone()));
    let out_reader = pump(Box::new(out), false, sender);
    let (mut stdout_bytes, mut stderr_bytes) = (Vec::new(), Vec::new());
    let mut streaming = false;
    let mut blocked = false;
    let mut output = std::io::stdout().lock();
    let drained = (|| -> std::io::Result<()> {
        for (stderr, chunk) in receiver {
            if !streaming && stdout_bytes.len() + stderr_bytes.len() + chunk.len() > MAX_STORE_BYTES
            {
                streaming = true;
                output.write_all(&stderr_bytes)?;
                output.write_all(&stdout_bytes)?;
                stdout_bytes.clear();
                stderr_bytes.clear();
            }
            if streaming {
                output.write_all(&chunk)?;
            } else if stderr {
                stderr_bytes.extend_from_slice(&chunk);
                // Only the new bytes, plus enough before them for a mark split across two reads.
                let from = stderr_bytes
                    .len()
                    .saturating_sub(chunk.len() + WAC_BLOCK.len() - 1);
                if stop_on_wac
                    && !blocked
                    && stderr_bytes[from..]
                        .windows(WAC_BLOCK.len())
                        .any(|w| w == WAC_BLOCK)
                {
                    blocked = true;
                    // Ends the build scripts cargo started too: each blocked one would raise its own alert.
                    footnote_core::kill_process_tree(&mut child);
                }
            } else {
                stdout_bytes.extend_from_slice(&chunk);
            }
        }
        Ok(())
    })();
    if drained.is_err() {
        footnote_core::kill_process_tree(&mut child);
    }
    let exit_code = child
        .wait()
        .context("wait for child process")?
        .code()
        .unwrap_or(1);
    out_reader
        .join()
        .map_err(|_| anyhow::anyhow!("stdout reader failed"))??;
    if let Some(err_reader) = err_reader {
        err_reader
            .join()
            .map_err(|_| anyhow::anyhow!("stderr reader failed"))??;
    }
    drained?;
    if streaming {
        return Ok((None, exit_code, blocked));
    }

    let stdout_str = String::from_utf8_lossy(&stdout_bytes);
    let stderr_str = String::from_utf8_lossy(&stderr_bytes);

    let combined = match (stdout_str.is_empty(), stderr_str.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout_str.into_owned(),
        (true, false) => stderr_str.into_owned(),
        (false, false) => {
            if stderr_str.ends_with('\n') {
                format!("{stderr_str}{stdout_str}")
            } else {
                format!("{stderr_str}\n{stdout_str}")
            }
        }
    };
    Ok((Some(combined), exit_code, blocked))
}

/// Core preservation-first dispatcher across the shipped command families.
#[cfg(test)]
#[must_use]
pub fn filter_output(family: CommandFamily, subcommand: Option<&str>, raw: &str) -> String {
    filter_output_inner(family, subcommand, raw, None)
}

#[must_use]
pub fn filter_output_for_exit(
    family: CommandFamily,
    subcommand: Option<&str>,
    raw: &str,
    exit_code: i32,
) -> String {
    filter_output_inner(family, subcommand, raw, Some(exit_code))
}

fn filter_output_inner(
    family: CommandFamily,
    subcommand: Option<&str>,
    raw: &str,
    exit_code: Option<i32>,
) -> String {
    match family {
        CommandFamily::CargoTest => filter_cargo_test(raw),
        CommandFamily::CargoBuild => filter_cargo_build(raw),
        CommandFamily::TestRunner => filter_test_runner_with_exit(raw, exit_code),
        CommandFamily::Git => filter_git(subcommand, raw),
        CommandFamily::Search => filter_search(raw),
        CommandFamily::Linter => filter_linter(raw),
        CommandFamily::JsonArray => filter_json_array(raw).unwrap_or_else(|| filter_generic(raw)),
        CommandFamily::Listing => filter_listing(raw, subcommand == Some("time")),
        CommandFamily::Generic => filter_json_array(raw)
            .or_else(|| filter_tabular(raw))
            .or_else(|| filter_structured_config(raw))
            .unwrap_or_else(|| filter_generic(raw)),
    }
}

fn is_python_runner_stem(token: &str) -> bool {
    let stem = Path::new(token)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(token)
        .to_ascii_lowercase();
    stem.split(['_', '-', '.']).any(|part| {
        matches!(
            part,
            "test"
                | "tests"
                | "pytest"
                | "unittest"
                | "check"
                | "checks"
                | "lint"
                | "verify"
                | "bench"
                | "benchmark"
        )
    })
}

fn classify_python_module(module: &str) -> CommandFamily {
    let top = module
        .split('.')
        .next()
        .unwrap_or(module)
        .to_ascii_lowercase();
    match top.as_str() {
        "pytest" | "unittest" => CommandFamily::TestRunner,
        "ruff" | "mypy" | "flake8" | "pylint" => CommandFamily::Linter,
        _ => CommandFamily::Generic,
    }
}

fn classify_python_args(args: &[String]) -> CommandFamily {
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "-m" {
            return args
                .get(i + 1)
                .map_or(CommandFamily::Generic, |m| classify_python_module(m));
        }
        if let Some(module) = arg.strip_prefix("-m")
            && !module.is_empty()
        {
            return classify_python_module(module);
        }
        if arg == "-c" || arg.starts_with("-c") || arg == "-" {
            return CommandFamily::Generic;
        }
        if matches!(arg, "-W" | "-X" | "--check-hash-based-pycs") {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return if is_python_runner_stem(arg) {
            CommandFamily::TestRunner
        } else {
            CommandFamily::Generic
        };
    }
    CommandFamily::Generic
}

fn classify_uv_invocation(args: &[String]) -> CommandFamily {
    let Some(sub_idx) = args.iter().position(|a| !a.starts_with('-')) else {
        return CommandFamily::Generic;
    };
    if !args[sub_idx].eq_ignore_ascii_case("run") {
        return CommandFamily::Generic;
    }
    let mut i = sub_idx + 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(
            arg,
            "-p" | "--python"
                | "--with"
                | "--with-editable"
                | "--with-requirements"
                | "--directory"
                | "--project"
                | "-C"
                | "--extra"
                | "--group"
                | "--env-file"
                | "--index"
                | "--from"
                | "--index-url"
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        let tool = Path::new(arg)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(arg)
            .to_ascii_lowercase();
        return match tool.as_str() {
            "pytest" => CommandFamily::TestRunner,
            "ruff" | "mypy" | "flake8" | "pylint" => CommandFamily::Linter,
            "python" | "python3" | "py" => classify_python_args(&args[i + 1..]),
            _ if arg.ends_with(".py") || arg.ends_with(".pyw") => {
                if is_python_runner_stem(arg) {
                    CommandFamily::TestRunner
                } else {
                    CommandFamily::Generic
                }
            }
            _ => CommandFamily::Generic,
        };
    }
    CommandFamily::Generic
}

/// `ls -l` keeps each entry's name, size and kind (`dir/`, `tool*` for an executable, `link -> target`) and drops the
/// permission, link-count, owner and group columns, and the date unless the listing is sorted or shown by time
/// (`subcommand` is `"time"` then). `.` and `..` and the `total` line go; other lines (plain `ls`, `dir:` headers of
/// `ls -R`) pass through.
fn filter_listing(raw: &str, keep_time: bool) -> String {
    let mut out = String::with_capacity(raw.len() / 2);
    for line in raw.lines() {
        if line.strip_prefix("total ").is_some_and(|n| {
            n.trim()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.')
        }) {
            continue;
        }
        match long_listing_entry(line, keep_time) {
            Some(None) => continue,
            Some(Some(entry)) => out.push_str(&entry),
            None => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// One `ls -l` line made short: `None` when the line is not a long-format entry, `Some(None)` for `.` and `..`.
fn long_listing_entry(line: &str, keep_time: bool) -> Option<Option<String>> {
    let mut tokens: Vec<(usize, &str)> = Vec::with_capacity(9);
    let mut rest = line;
    let mut offset = 0;
    while tokens.len() < 9 {
        let trimmed = rest.trim_start();
        if trimmed.is_empty() {
            break;
        }
        let start = offset + (rest.len() - trimmed.len());
        let len = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        tokens.push((start, &trimmed[..len]));
        offset = start + len;
        rest = &line[offset..];
    }
    let perms = tokens.first()?.1.as_bytes();
    let kinds = b"-dlcbps";
    if !(10..=11).contains(&perms.len())
        || !kinds.contains(&perms[0])
        || !perms[1..10].iter().all(|c| b"rwxsStT-".contains(c))
    {
        return None;
    }
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit());
    if tokens.len() < 8 || !digits(tokens[1].1) || !digits(tokens[4].1) {
        return None;
    }
    let size: u64 = tokens[4].1.parse().ok()?;
    // `2026-11-23 10:31[:00.000] [+0100]` (`--time-style`) or `Nov 23 10:31` / `Nov 23  2025`.
    let date_end = if tokens[5].1.len() == 10 && tokens[5].1.as_bytes()[4] == b'-' {
        let mut end = 6;
        if tokens.get(end).is_some_and(|t| t.1.contains(':')) {
            end += 1;
        }
        if tokens
            .get(end)
            .is_some_and(|t| t.1.len() == 5 && matches!(t.1.as_bytes()[0], b'+' | b'-'))
        {
            end += 1;
        }
        end
    } else if tokens[5].1.len() == 3
        && tokens[5].1.bytes().all(|c| c.is_ascii_alphabetic())
        && digits(tokens[6].1)
    {
        8
    } else {
        return None;
    };
    let name_at = tokens.get(date_end)?.0;
    let name = &line[name_at..];
    if name == "." || name == ".." || name == "./" || name == "../" {
        return Some(None);
    }
    let mut entry = String::new();
    if keep_time {
        entry.push_str(&line[tokens[5].0..tokens[date_end - 1].0 + tokens[date_end - 1].1.len()]);
        entry.push_str("  ");
    }
    entry.push_str(name);
    match perms[0] {
        b'd' if !name.ends_with('/') => entry.push('/'),
        b'd' | b'l' => {}
        _ => {
            if [perms[3], perms[6], perms[9]]
                .iter()
                .any(|c| matches!(c, b'x' | b's' | b't'))
            {
                entry.push('*');
            }
            entry.push_str("  ");
            entry.push_str(&human_size(size));
        }
    }
    Some(Some(entry))
}

fn human_size(bytes: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let b = bytes as f64;
    match bytes {
        0..1024 => format!("{bytes}"),
        1024..1_048_576 => format!("{:.1}K", b / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1}M", b / 1_048_576.0),
        _ => format!("{:.1}G", b / 1_073_741_824.0),
    }
}

/// Compact a uniform JSON array (objects, strings, or finite numbers) or 1-level JSON envelope
/// (`{..., "<k>": [...]}` with 1..=4 candidate arrays) of >= 8 items (> 1 KB) with zero detected secrets
/// into a schema-preserving summary + distributions + head/tail/anomaly rows (#381, #404).
/// Returns `None` if criteria do not match (e.g. mixed arrays or unsafe sibling subtrees).
#[must_use]
pub fn filter_json_array(raw: &str) -> Option<String> {
    if raw.len() <= JSON_ARRAY_MIN_BYTES || contains_secrets(raw) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let Value::Array(items) = serde_json::from_str::<Value>(trimmed).ok()? else {
            return None;
        };
        let sec = compact_json_array_section(&items, JSON_ARRAY_MAX_ANOMALIES)?;
        let mut out = Vec::with_capacity(sec.lines.len() + 1);
        out.push(format!("json array: {}", sec.descriptor));
        out.extend(sec.lines);
        let rendered = out.join("\n");
        return (rendered.len() < raw.len()).then_some(rendered);
    }

    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        let env = extract_json_envelope(trimmed)?;
        let mut out = Vec::new();
        if env.sections.len() == 1 {
            let (ek, items) = env.sections.into_iter().next()?;
            let sec = compact_json_array_section(&items, JSON_ARRAY_MAX_ANOMALIES)?;
            out.push(format!("json envelope ({ek}): {}", sec.descriptor));
            if !env.meta.is_empty() {
                out.push(format!("envelope: {}", env.meta.join(" | ")));
            }
            out.extend(sec.lines);
        } else {
            let per_sec_anomalies = (JSON_ARRAY_MAX_ANOMALIES / env.sections.len()).max(4);
            let mut compacted: Vec<(String, CompactedArray)> =
                Vec::with_capacity(env.sections.len());
            let mut total_items = 0usize;
            for (sk, items) in &env.sections {
                // Fail closed if any sibling candidate array is malformed or heterogeneous.
                let sec = compact_json_array_section(items, per_sec_anomalies)?;
                total_items += sec.item_count;
                compacted.push((sk.clone(), sec));
            }
            let key_list: Vec<&str> = compacted.iter().map(|(k, _)| k.as_str()).collect();
            out.push(format!(
                "json envelope ({}): {total_items} items across {} arrays",
                key_list.join(", "),
                compacted.len()
            ));
            if !env.meta.is_empty() {
                out.push(format!("envelope: {}", env.meta.join(" | ")));
            }
            for (sk, sec) in compacted {
                out.push(format!("section {sk}: {}", sec.descriptor));
                out.extend(sec.lines);
            }
        }
        let rendered = out.join("\n");
        return (rendered.len() < raw.len()).then_some(rendered);
    }

    None
}

struct JsonEnvelope {
    meta: Vec<String>,
    sections: Vec<(String, Vec<Value>)>,
}

struct CompactedArray {
    item_count: usize,
    descriptor: String,
    lines: Vec<String>,
}

struct NumericStats {
    min: f64,
    median: f64,
    mean: f64,
    max: f64,
    outliers: Vec<usize>,
}

#[derive(Default, Clone, Copy)]
struct KeyStats {
    count: usize,
    numeric_count: usize,
}

#[derive(Clone, Copy)]
enum TokenScope {
    Level,
    Message,
}

#[derive(Clone, Copy)]
enum AnomalyKeyRole {
    ErrorValue,
    BoolExpectTrue,
    BoolExpectFalse,
    Status,
    ExitCode,
    LevelToken,
    MessageToken,
}

struct JsonAnomaly<'a> {
    priority: u8,
    diag_keys: Vec<&'a str>,
}

/// Bounded byte-counting writer that aborts serialization once a sibling subtree exceeds `limit`
/// while retaining up to `preview_cap` bytes for inline display without intermediate allocations.
struct BoundedCountWriter {
    limit: usize,
    count: usize,
    preview: Vec<u8>,
    preview_cap: usize,
}

impl BoundedCountWriter {
    #[must_use]
    fn new(limit: usize, preview_cap: usize) -> Self {
        Self {
            limit,
            count: 0,
            preview: Vec::with_capacity(preview_cap.min(limit)),
            preview_cap,
        }
    }

    #[must_use]
    const fn count(&self) -> usize {
        self.count
    }

    #[must_use]
    fn into_preview(self) -> Vec<u8> {
        self.preview
    }
}

impl Write for BoundedCountWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.count.saturating_add(buf.len());
        if next > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "envelope sibling limit exceeded",
            ));
        }
        if self.preview.len() < self.preview_cap {
            let take = (self.preview_cap - self.preview.len()).min(buf.len());
            self.preview.extend_from_slice(&buf[..take]);
        }
        self.count = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[must_use]
fn is_blob_key(k: &str) -> bool {
    [
        "body",
        "description",
        "content",
        "diff",
        "raw",
        "html",
        "patch",
        "stack",
        "stack_trace",
        "traceback",
    ]
    .iter()
    .any(|&b| k.eq_ignore_ascii_case(b))
}

#[must_use]
fn is_non_empty_scalar(v: &Value) -> bool {
    match v {
        Value::Bool(_) | Value::Number(_) => true,
        Value::String(s) => !s.trim().is_empty(),
        Value::Null | Value::Array(_) | Value::Object(_) => false,
    }
}

fn lower_ascii_tok<'a>(raw: &str, buf: &'a mut [u8]) -> Option<&'a str> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > buf.len() || !bytes.is_ascii() {
        return None;
    }
    for (dst, &src) in buf.iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    std::str::from_utf8(&buf[..bytes.len()]).ok()
}

fn classify_anomaly_key(k: &str) -> Option<AnomalyKeyRole> {
    let mut buf = [0u8; 20];
    let kl = lower_ascii_tok(k, &mut buf)?;
    match kl {
        "error" | "err" | "errors" | "error_code" | "error_message" | "errmsg" | "stack"
        | "stack_trace" | "traceback" | "exception" | "failure" | "failure_reason" | "failures" => {
            Some(AnomalyKeyRole::ErrorValue)
        }
        "ok" | "success" | "succeeded" | "passed" | "healthy" | "valid" => {
            Some(AnomalyKeyRole::BoolExpectTrue)
        }
        "failed" | "is_error" | "has_error" | "crashed" | "timed_out" | "timeout" => {
            Some(AnomalyKeyRole::BoolExpectFalse)
        }
        "status" | "status_code" | "http_status" => Some(AnomalyKeyRole::Status),
        "exit_code" | "returncode" => Some(AnomalyKeyRole::ExitCode),
        "level" | "severity" | "lvl" | "state" | "conclusion" | "outcome" | "result" | "phase"
        | "health" | "verdict" => Some(AnomalyKeyRole::LevelToken),
        "message" | "msg" | "detail" | "details" | "reason" | "summary" | "description"
        | "output" | "text" | "log" | "note" => Some(AnomalyKeyRole::MessageToken),
        _ => None,
    }
}

fn is_numeric_skip_key(k: &str) -> bool {
    let mut buf = [0u8; 20];
    let Some(kl) = lower_ascii_tok(k, &mut buf) else {
        return false;
    };
    matches!(
        kl,
        "id" | "seq"
            | "index"
            | "idx"
            | "line"
            | "lineno"
            | "number"
            | "row"
            | "offset"
            | "ts"
            | "timestamp"
            | "time"
            | "created_at"
            | "updated_at"
    )
}

fn count_nested_tree_entries(objs: &[&serde_json::Map<String, Value>]) -> usize {
    const MAX_NODES: usize = 4096;
    const MAX_DEPTH: usize = 8;
    let mut stack: Vec<(&serde_json::Map<String, Value>, usize)> = Vec::new();
    for &obj in objs {
        if let Some(Value::Array(kids)) = obj.get("children") {
            for kid in kids {
                if let Some(kmap) = kid.as_object() {
                    stack.push((kmap, 1));
                }
            }
        }
    }
    let mut total = 0usize;
    while let Some((node, depth)) = stack.pop() {
        total += 1;
        if total >= MAX_NODES {
            break;
        }
        if depth < MAX_DEPTH
            && let Some(Value::Array(kids)) = node.get("children")
        {
            for kid in kids {
                if let Some(kmap) = kid.as_object() {
                    stack.push((kmap, depth + 1));
                }
            }
        }
    }
    total
}

#[must_use]
fn format_tree_children(kids: &[Value]) -> String {
    if kids.is_empty() {
        return "[]".into();
    }
    let mut items = Vec::with_capacity(kids.len().min(4));
    for kid in kids.iter().take(4) {
        if let Some(obj) = kid.as_object() {
            let label = ["name", "path", "id", "title"]
                .into_iter()
                .find_map(|k| obj.get(k).and_then(Value::as_str))
                .unwrap_or("node");
            if let Some(Value::Array(grandkids)) = obj.get("children")
                && !grandkids.is_empty()
            {
                items.push(format!("{label}/ ({})", grandkids.len()));
            } else {
                items.push(label.to_string());
            }
        } else {
            let compact = compact_json_val_with_cap(kid, 24);
            if !compact.is_empty() {
                items.push(compact);
            }
        }
    }
    if items.is_empty() {
        format!("[{} items]", kids.len())
    } else if kids.len() > 4 {
        format!("[{}, +{}]", items.join(","), kids.len() - 4)
    } else {
        format!("[{}]", items.join(","))
    }
}

/// Emit head (`<= 3`), up to `max_anomalies` priority-selected middle rows (`[anomaly]`),
/// elision gap counts (`... N more items ...`), and tail (`<= 2`) uniformly for object, string,
/// and numeric JSON arrays.
fn push_head_mid_tail<F>(
    lines: &mut Vec<String>,
    len: usize,
    max_anomalies: usize,
    priorities: &[u8],
    mut format_item: F,
) where
    F: FnMut(usize, bool) -> String,
{
    let head = 3usize.min(len);
    for i in 0..head {
        lines.push(format_item(i, priorities.get(i).copied().unwrap_or(0) > 0));
    }
    if len > 5 {
        let tail_start = len - 2;
        let mut mid_anomalies: Vec<(usize, u8)> = (head..tail_start)
            .filter_map(|i| {
                let p = priorities.get(i).copied().unwrap_or(0);
                (p > 0).then_some((i, p))
            })
            .collect();
        let total_mid_anomalies = mid_anomalies.len();
        mid_anomalies.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        mid_anomalies.truncate(max_anomalies);
        let mut selected_mid: Vec<usize> = mid_anomalies.into_iter().map(|(i, _)| i).collect();
        selected_mid.sort_unstable();

        let mut cursor = head;
        for &mid_idx in &selected_mid {
            if mid_idx > cursor {
                lines.push(format!("  ... {} more items ...", mid_idx - cursor));
            }
            lines.push(format_item(mid_idx, true));
            cursor = mid_idx + 1;
        }
        if tail_start > cursor {
            lines.push(format!("  ... {} more items ...", tail_start - cursor));
        }
        for idx in tail_start..len {
            lines.push(format_item(
                idx,
                priorities.get(idx).copied().unwrap_or(0) > 0,
            ));
        }
        if total_mid_anomalies > selected_mid.len() {
            lines.push(format!(
                "note: {} of {total_mid_anomalies} middle anomalous items shown",
                selected_mid.len()
            ));
        }
    } else if len > head {
        for idx in head..len {
            lines.push(format_item(
                idx,
                priorities.get(idx).copied().unwrap_or(0) > 0,
            ));
        }
    }
}

fn detect_numeric_outliers(points: &[(usize, f64)]) -> Option<NumericStats> {
    if points.len() < JSON_ARRAY_MIN_ITEMS {
        return None;
    }
    let mut sorted: Vec<f64> = Vec::with_capacity(points.len());
    sorted.extend(points.iter().map(|(_, v)| *v));
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let trim = (n / 10).max(1);
    let (core_mean, core_std) = mean_and_std(&sorted[trim..n - trim]);
    let (full_mean, full_std) = mean_and_std(&sorted);
    let min = sorted[0];
    let median = sorted[n / 2];
    let max = sorted[n - 1];

    let mut outliers: Vec<usize> = Vec::new();
    for &(idx, val) in points {
        let core_hit = if core_std > 1e-9 {
            (val - core_mean).abs() > 4.0 * core_std
        } else {
            (val - median).abs() >= median.abs() * 0.5 + 1.0
        };
        let full_hit = full_std > 1e-9 && (val - full_mean).abs() > 3.0 * full_std;
        if core_hit || full_hit {
            outliers.push(idx);
        }
    }
    // Only flag rare spikes (< 25% of rows) as anomalies so uniform/bimodal distributions stay calm.
    if outliers.len() * 4 >= n {
        outliers.clear();
    }
    Some(NumericStats {
        min,
        median,
        mean: full_mean,
        max,
        outliers,
    })
}

#[must_use]
fn format_summary_float(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 && v.abs() < 1e12 {
        format!("{:.0}", v)
    } else {
        format!("{v:.2}")
    }
}

#[must_use]
fn is_supported_homogeneous_array(arr: &[Value]) -> bool {
    if arr.len() < JSON_ARRAY_MIN_ITEMS {
        return false;
    }
    arr.iter()
        .all(|it| it.as_object().is_some_and(|o| !o.is_empty()))
        || arr.iter().all(Value::is_string)
        || arr.iter().all(|it| it.as_f64().is_some_and(f64::is_finite))
}

fn compact_json_array_section(items: &[Value], max_anomalies: usize) -> Option<CompactedArray> {
    if items.len() < JSON_ARRAY_MIN_ITEMS {
        return None;
    }
    if items
        .iter()
        .all(|v| v.as_object().is_some_and(|o| !o.is_empty()))
    {
        return compact_object_array(items, max_anomalies);
    }
    if items.iter().all(Value::is_string) {
        return compact_string_array(items, max_anomalies);
    }
    if items.iter().all(|v| v.as_f64().is_some_and(f64::is_finite)) {
        return compact_number_array(items, max_anomalies);
    }
    None
}

fn compact_string_array(items: &[Value], max_anomalies: usize) -> Option<CompactedArray> {
    let strs: Vec<&str> = items
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    let mut priorities = Vec::with_capacity(strs.len());
    for &s in &strs {
        priorities.push(if has_unnegated_token(s, TokenScope::Message) {
            2
        } else {
            0
        });
    }
    let mut lines = Vec::new();
    push_head_mid_tail(
        &mut lines,
        items.len(),
        max_anomalies,
        &priorities,
        |idx, is_anom| {
            let cap = if is_anom { 220 } else { 80 };
            let rendered = compact_json_val_with_cap(&items[idx], cap);
            if is_anom {
                format!("  [{idx}] {rendered} [anomaly]")
            } else {
                format!("  [{idx}] {rendered}")
            }
        },
    );
    Some(CompactedArray {
        item_count: items.len(),
        descriptor: format!("{} strings", items.len()),
        lines,
    })
}

fn compact_number_array(items: &[Value], max_anomalies: usize) -> Option<CompactedArray> {
    let mut points: Vec<(usize, f64)> = Vec::with_capacity(items.len());
    for (idx, val) in items.iter().enumerate() {
        let num = val.as_f64().filter(|x| x.is_finite())?;
        points.push((idx, num));
    }
    let stats = detect_numeric_outliers(&points)?;
    let mut priorities = vec![0u8; items.len()];
    for &idx in &stats.outliers {
        if let Some(slot) = priorities.get_mut(idx) {
            *slot = 1;
        }
    }
    let mut lines = Vec::new();
    lines.push(format!(
        "summary: min={}, median={}, mean={}, max={}",
        format_summary_float(stats.min),
        format_summary_float(stats.median),
        format_summary_float(stats.mean),
        format_summary_float(stats.max)
    ));
    push_head_mid_tail(
        &mut lines,
        items.len(),
        max_anomalies,
        &priorities,
        |idx, is_anom| {
            let rendered = &items[idx];
            if is_anom {
                format!("  [{idx}] {rendered} [anomaly]")
            } else {
                format!("  [{idx}] {rendered}")
            }
        },
    );
    Some(CompactedArray {
        item_count: items.len(),
        descriptor: format!("{} numbers", items.len()),
        lines,
    })
}

fn compact_object_array(items: &[Value], max_anomalies: usize) -> Option<CompactedArray> {
    if items.len() < JSON_ARRAY_MIN_ITEMS {
        return None;
    }
    let objs: Vec<&serde_json::Map<String, Value>> = items
        .iter()
        .map(Value::as_object)
        .collect::<Option<Vec<_>>>()?;
    if objs.iter().any(|o| o.is_empty()) {
        return None;
    }

    // Single pass: collect key occurrence counts and finite numeric counts for schema check & outlier prefilter.
    let mut key_stats: BTreeMap<&str, KeyStats> = BTreeMap::new();
    for obj in &objs {
        for (k, v) in *obj {
            let entry = key_stats.entry(k.as_str()).or_default();
            entry.count += 1;
            if v.as_f64().is_some_and(f64::is_finite) {
                entry.numeric_count += 1;
            }
        }
    }
    let min_common = objs.len().div_ceil(2);
    let core_keys: std::collections::HashSet<&str> = key_stats
        .iter()
        .filter(|(_, s)| s.count >= min_common)
        .map(|(k, _)| *k)
        .collect();
    if core_keys.is_empty() {
        return None;
    }
    for obj in &objs {
        let shared = obj
            .keys()
            .filter(|k| core_keys.contains(k.as_str()))
            .count();
        if shared * 5 < obj.len() * 3 {
            return None;
        }
    }

    const PRIORITY_KEYS: &[&str] = &[
        "number",
        "id",
        "key",
        "name",
        "title",
        "full_name",
        "level",
        "severity",
        "state",
        "status",
        "kind",
        "type",
        "error",
        "error_code",
        "message",
        "msg",
        "service",
        "server",
        "host",
        "hostname",
        "node",
        "pod",
        "url",
        "path",
    ];
    let mut ordered_keys: Vec<&str> = Vec::with_capacity(key_stats.len());
    for &pk in PRIORITY_KEYS {
        if key_stats.contains_key(pk) {
            ordered_keys.push(pk);
        }
    }
    for &k in key_stats.keys() {
        if !ordered_keys.contains(&k) {
            ordered_keys.push(k);
        }
    }

    let listed_keys = if ordered_keys.len() > 12 {
        format!(
            "{}, +{} more",
            ordered_keys[..12].join(", "),
            ordered_keys.len() - 12
        )
    } else {
        ordered_keys.join(", ")
    };

    let mut lines = Vec::new();

    // Summarize low-cardinality categorical fields (e.g. `level: ERROR=2, INFO=98 | state: OPEN=12`).
    let mut dists = Vec::new();
    for &field in &[
        "level",
        "severity",
        "state",
        "status",
        "kind",
        "type",
        "conclusion",
    ] {
        if !key_stats.contains_key(field) {
            continue;
        }
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for obj in &objs {
            if let Some(s) = obj.get(field).and_then(Value::as_str) {
                *counts.entry(s).or_default() += 1;
            }
        }
        if !counts.is_empty() && counts.len() <= 6 {
            let parts: Vec<String> = counts
                .into_iter()
                .map(|(k, c)| format!("{k}={c}"))
                .collect();
            dists.push(format!("{field}: {}", parts.join(", ")));
        }
    }
    if !dists.is_empty() {
        lines.push(format!("summary: {}", dists.join(" | ")));
    }

    let nested_tree_entries = if key_stats.contains_key("children") {
        count_nested_tree_entries(&objs)
    } else {
        0
    };
    if nested_tree_entries > 0 {
        lines.push(format!(
            "tree: {nested_tree_entries} nested entries (depth-2 preview; full tree in handle)"
        ));
    }

    let anomalies = detect_json_anomalies(&objs, &key_stats);
    let priorities: Vec<u8> = anomalies
        .iter()
        .map(|a| a.as_ref().map_or(0, |x| x.priority))
        .collect();

    // Pick up to 4 most informative core non-blob keys first, filling from sparse non-blob keys if needed.
    let mut display_keys: Vec<&str> = ordered_keys
        .iter()
        .copied()
        .filter(|k| core_keys.contains(k) && !is_blob_key(k))
        .take(4)
        .collect();
    if display_keys.len() < 4 {
        for &k in &ordered_keys {
            if display_keys.len() >= 4 {
                break;
            }
            if !display_keys.contains(&k) && !is_blob_key(k) {
                display_keys.push(k);
            }
        }
    }
    if display_keys.is_empty() {
        display_keys.extend(ordered_keys.iter().copied().take(3));
    }

    push_head_mid_tail(
        &mut lines,
        objs.len(),
        max_anomalies,
        &priorities,
        |idx, _is_anom| {
            let obj = objs[idx];
            let anomaly = anomalies[idx].as_ref();
            let mut row_keys: Vec<&str> = Vec::with_capacity(display_keys.len() + 6);
            row_keys.extend_from_slice(&display_keys);
            if nested_tree_entries > 0
                && obj
                    .get("children")
                    .and_then(Value::as_array)
                    .is_some_and(|kids| !kids.is_empty())
                && !row_keys.contains(&"children")
            {
                row_keys.push("children");
            }
            if let Some(a) = anomaly {
                let diag_cap = row_keys.len() + 4;
                for &dk in &a.diag_keys {
                    if !row_keys.contains(&dk) && row_keys.len() < diag_cap {
                        row_keys.push(dk);
                    }
                }
                let anomaly_cap = display_keys.len() + 6;
                for &k in &ordered_keys {
                    if row_keys.len() >= anomaly_cap {
                        break;
                    }
                    if !row_keys.contains(&k)
                        && !is_blob_key(k)
                        && let Some(val) = obj.get(k)
                        && is_non_empty_scalar(val)
                    {
                        row_keys.push(k);
                    }
                }
            }
            let str_cap = if anomaly.is_some() { 220 } else { 64 };
            let mut parts = Vec::with_capacity(row_keys.len());
            for &k in &row_keys {
                if let Some(v) = obj.get(k) {
                    let rendered = if k == "children"
                        && let Some(kids) = v.as_array()
                        && !kids.is_empty()
                    {
                        format_tree_children(kids)
                    } else {
                        compact_json_val_with_cap(v, str_cap)
                    };
                    if !rendered.is_empty() {
                        parts.push(format!("{k}={rendered}"));
                    }
                }
            }
            if anomaly.is_some() {
                format!("  [{idx}] {} [anomaly]", parts.join(" "))
            } else {
                format!("  [{idx}] {}", parts.join(" "))
            }
        },
    );

    Some(CompactedArray {
        item_count: objs.len(),
        descriptor: format!(
            "{} items, {} keys ({listed_keys})",
            objs.len(),
            ordered_keys.len()
        ),
        lines,
    })
}

/// Extract 1..=4 homogeneous arrays (objects, strings, or finite numbers) from a 1-level JSON
/// envelope (`{..., "<k>": [...]}`). Refuses > 4 candidate arrays and any non-candidate sibling
/// exceeding `JSON_ENVELOPE_MAX_SIBLING_BYTES`.
fn extract_json_envelope(trimmed: &str) -> Option<JsonEnvelope> {
    let Value::Object(mut root) = serde_json::from_str::<Value>(trimmed).ok()? else {
        return None;
    };
    let mut candidate_keys: Vec<String> = Vec::new();
    for (k, v) in &root {
        if let Value::Array(arr) = v
            && is_supported_homogeneous_array(arr)
        {
            candidate_keys.push(k.clone());
            if candidate_keys.len() > JSON_ENVELOPE_MAX_ARRAYS {
                return None;
            }
        }
    }
    if candidate_keys.is_empty() {
        return None;
    }

    let mut total_sibling_bytes = 0usize;
    let mut meta = Vec::new();
    for (k, v) in &root {
        if candidate_keys.contains(k) {
            continue;
        }
        let mut writer = BoundedCountWriter::new(JSON_ENVELOPE_MAX_SIBLING_BYTES, 160);
        if serde_json::to_writer(&mut writer, v).is_err() {
            return None;
        }
        let sibling_len = writer.count();
        total_sibling_bytes += sibling_len;
        if total_sibling_bytes > JSON_ENVELOPE_MAX_SIBLING_BYTES * 4 {
            return None;
        }
        let rendered = match v {
            Value::Null => "null".to_string(),
            Value::Array(_) | Value::Object(_) if sibling_len <= 160 => {
                String::from_utf8(writer.into_preview()).ok()?
            }
            _ => compact_json_val_with_cap(v, 96),
        };
        if !rendered.is_empty() {
            meta.push(format!("{k}={rendered}"));
        }
    }

    let mut sections = Vec::with_capacity(candidate_keys.len());
    for key in candidate_keys {
        let Some(Value::Array(items)) = root.remove(&key) else {
            return None;
        };
        sections.push((key, items));
    }
    Some(JsonEnvelope { meta, sections })
}

/// Scan object rows for explicit error/failure markers and statistical numeric outliers so anomalous
/// middle rows survive array elision.
fn detect_json_anomalies<'a>(
    objs: &[&'a serde_json::Map<String, Value>],
    key_stats: &BTreeMap<&'a str, KeyStats>,
) -> Vec<Option<JsonAnomaly<'a>>> {
    let mut flags: Vec<Option<JsonAnomaly<'a>>> = (0..objs.len()).map(|_| None).collect();

    // Classify unique keys once before scanning rows to avoid O(N * K) lowercasing allocations.
    let role_keys: Vec<(&'a str, AnomalyKeyRole)> = key_stats
        .keys()
        .filter_map(|&k| classify_anomaly_key(k).map(|role| (k, role)))
        .collect();

    if !role_keys.is_empty() {
        for (idx, &obj) in objs.iter().enumerate() {
            for &(k, role) in &role_keys {
                let Some(v) = obj.get(k) else {
                    continue;
                };
                let hit = match role {
                    AnomalyKeyRole::ErrorValue => value_is_active_error(v),
                    AnomalyKeyRole::BoolExpectTrue => matches!(v, Value::Bool(false)),
                    AnomalyKeyRole::BoolExpectFalse => matches!(v, Value::Bool(true)),
                    AnomalyKeyRole::Status => {
                        v.as_i64().is_some_and(|c| (500..=599).contains(&c))
                            || v.as_str()
                                .is_some_and(|s| has_unnegated_token(s, TokenScope::Level))
                    }
                    AnomalyKeyRole::ExitCode => v.as_i64().is_some_and(|c| c != 0),
                    AnomalyKeyRole::LevelToken => v
                        .as_str()
                        .is_some_and(|s| has_unnegated_token(s, TokenScope::Level)),
                    AnomalyKeyRole::MessageToken => v
                        .as_str()
                        .is_some_and(|s| has_unnegated_token(s, TokenScope::Message)),
                };
                if hit {
                    record_anomaly(&mut flags[idx], 2, k);
                }
            }
        }
    }

    for (&k, &stats) in key_stats {
        if stats.numeric_count < JSON_ARRAY_MIN_ITEMS || is_numeric_skip_key(k) {
            continue;
        }
        let mut points: Vec<(usize, f64)> = Vec::with_capacity(stats.numeric_count);
        for (idx, obj) in objs.iter().enumerate() {
            if let Some(num) = obj.get(k).and_then(Value::as_f64)
                && num.is_finite()
            {
                points.push((idx, num));
            }
        }
        if let Some(num_stats) = detect_numeric_outliers(&points) {
            for idx in num_stats.outliers {
                record_anomaly(&mut flags[idx], 1, k);
            }
        }
    }

    flags
}

fn record_anomaly<'a>(slot: &mut Option<JsonAnomaly<'a>>, priority: u8, key: &'a str) {
    match slot {
        Some(existing) => {
            existing.priority = existing.priority.max(priority);
            if !existing.diag_keys.contains(&key) {
                existing.diag_keys.push(key);
            }
        }
        None => {
            *slot = Some(JsonAnomaly {
                priority,
                diag_keys: vec![key],
            });
        }
    }
}

#[must_use]
fn value_is_active_error(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => {
            let st = s.trim();
            !st.is_empty()
                && !["none", "null", "ok", "false", "0", "na", "n/a", "-"]
                    .iter()
                    .any(|&ign| st.eq_ignore_ascii_case(ign))
        }
        Value::Array(arr) => !arr.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

#[must_use]
fn has_unnegated_token(raw: &str, scope: TokenScope) -> bool {
    let mut prev: Option<&str> = None;
    let mut iter = raw
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .peekable();
    let mut buf = [0u8; 32];
    while let Some(tok) = iter.next() {
        let is_hit = lower_ascii_tok(tok, &mut buf).is_some_and(|tl| match scope {
            TokenScope::Message => matches!(
                tl,
                "error"
                    | "fatal"
                    | "critical"
                    | "panic"
                    | "exception"
                    | "timeout"
                    | "oom"
                    | "traceback"
                    | "failed"
                    | "failure"
            ),
            TokenScope::Level => matches!(
                tl,
                "error"
                    | "err"
                    | "fatal"
                    | "critical"
                    | "crit"
                    | "alert"
                    | "emerg"
                    | "fail"
                    | "failed"
                    | "failure"
                    | "exception"
                    | "timeout"
                    | "panic"
                    | "crash"
                    | "crashed"
                    | "crashloopbackoff"
                    | "oomkilled"
                    | "imagepullbackoff"
                    | "errimagepull"
                    | "createcontainerconfigerror"
                    | "evicted"
                    | "terminated"
                    | "killed"
                    | "oom"
                    | "unhealthy"
                    | "degraded"
                    | "rejected"
                    | "denied"
                    | "aborted"
                    | "500"
                    | "502"
                    | "503"
                    | "504"
            ),
        });
        if is_hit {
            let next = iter.peek().copied();
            let negated = prev.is_some_and(|p| {
                ["0", "no", "zero", "without", "non"]
                    .iter()
                    .any(|&w| p.eq_ignore_ascii_case(w))
            }) || next.is_some_and(|n| {
                ["0", "none", "false"]
                    .iter()
                    .any(|&w| n.eq_ignore_ascii_case(w))
            });
            if !negated {
                return true;
            }
        }
        prev = Some(tok);
    }
    false
}

fn mean_and_std(vals: &[f64]) -> (f64, f64) {
    if vals.is_empty() {
        return (0.0, 0.0);
    }
    let count = vals.len() as f64;
    let mean = vals.iter().sum::<f64>() / count;
    let var = vals
        .iter()
        .map(|v| {
            let d = *v - mean;
            d * d
        })
        .sum::<f64>()
        / count;
    (mean, var.sqrt())
}

#[must_use]
fn compact_json_val_with_cap(v: &Value, max_str_chars: usize) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let mut out = String::with_capacity(max_str_chars.min(s.len()) + 5);
            out.push('"');
            let mut char_count = 0usize;
            let mut truncated = false;
            let take = max_str_chars.saturating_sub(3);
            let mut prefix_end_byte = 1usize;
            let mut first_word = true;
            'words: for word in s.split_whitespace() {
                if !first_word {
                    if char_count == take {
                        prefix_end_byte = out.len();
                    }
                    char_count += 1;
                    if char_count > max_str_chars {
                        truncated = true;
                        break;
                    }
                    out.push(' ');
                }
                first_word = false;
                for ch in word.chars() {
                    if char_count == take {
                        prefix_end_byte = out.len();
                    }
                    char_count += 1;
                    if char_count > max_str_chars {
                        truncated = true;
                        break 'words;
                    }
                    out.push(ch);
                }
            }
            if truncated {
                out.truncate(prefix_end_byte);
                out.push_str("...");
            }
            out.push('"');
            out
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                "[]".into()
            } else {
                let names: Vec<&str> = arr
                    .iter()
                    .take(3)
                    .filter_map(|it| {
                        it.as_str()
                            .or_else(|| it.get("name").and_then(Value::as_str))
                            .or_else(|| it.get("login").and_then(Value::as_str))
                    })
                    .collect();
                if names.is_empty() {
                    format!("[{} items]", arr.len())
                } else if arr.len() > 3 {
                    format!("[{}, +{}]", names.join(","), arr.len() - 3)
                } else {
                    format!("[{}]", names.join(","))
                }
            }
        }
        Value::Object(map) => {
            for k in ["login", "full_name", "name", "id", "title"] {
                if let Some(s) = map.get(k).and_then(Value::as_str) {
                    return s.to_string();
                }
            }
            format!("{{{} keys}}", map.len())
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RepeatEntry {
    sig: String,
    handle: String,
    exit_code: i32,
    raw_bytes: usize,
    count: u32,
    updated_at_secs: u64,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn repeat_state_path() -> Result<PathBuf> {
    let dir = crate::state::state_dir()?.join("usage");
    crate::state::ensure_private_dir(&dir)?;
    Ok(dir.join("repeat-runs.json"))
}

fn repeat_key(cwd: &Path, cmd: &[String]) -> String {
    let joined = format!("{}|{}", cwd.to_string_lossy(), cmd.join("\0"));
    footnote_core::hash(joined.as_bytes())[..16].to_string()
}

/// Normalize timing/address jitter out of failing diagnostics while keeping every error, path, line number,
/// and assertion value intact (#381).
fn failure_signature(filtered: &str) -> String {
    static TIME_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static HEX_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let time_re = TIME_RE
        .get_or_init(|| Regex::new(r"\b\d+(?:\.\d+)?\s*(?:ms|s)\b").ok())
        .as_ref();
    let hex_re = HEX_RE
        .get_or_init(|| Regex::new(r"\b0x[0-9a-fA-F]{6,}\b").ok())
        .as_ref();

    let clean = strip_ansi(filtered);
    let mut norm = String::new();
    for line in clean.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let s = match time_re {
            Some(re) => re.replace_all(t, "<T>").into_owned(),
            None => t.to_string(),
        };
        let s = match hex_re {
            Some(re) => re.replace_all(&s, "<HEX>").into_owned(),
            None => s,
        };
        norm.push_str(&s);
        norm.push('\n');
    }
    footnote_core::hash(norm.as_bytes())[..24].to_string()
}

fn load_repeat_state(path: &Path) -> BTreeMap<String, RepeatEntry> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_repeat_state(path: &Path, mut map: BTreeMap<String, RepeatEntry>) {
    let now = now_secs();
    map.retain(|_, v| now.saturating_sub(v.updated_at_secs) <= REPEAT_WINDOW_SECS);
    if map.len() > MAX_REPEAT_ENTRIES {
        let mut by_age: Vec<(u64, String)> = map
            .iter()
            .map(|(k, v)| (v.updated_at_secs, k.clone()))
            .collect();
        by_age.sort_by_key(|(t, _)| *t);
        for (_, old_k) in by_age.into_iter().take(map.len() - MAX_REPEAT_ENTRIES) {
            map.remove(&old_k);
        }
    }
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(&map)
        && fs::write(&tmp, bytes).is_ok()
    {
        let _ = fs::rename(&tmp, path);
    }
}

fn clear_repeat_entry(cwd: &Path, cmd: &[String]) {
    let Ok(path) = repeat_state_path() else {
        return;
    };
    if !path.is_file() {
        return;
    }
    let mut map = load_repeat_state(&path);
    if map.remove(&repeat_key(cwd, cmd)).is_some() {
        save_repeat_state(&path, map);
    }
}

fn check_and_bump_repeat(
    cwd: &Path,
    cmd: &[String],
    sig: &str,
    exit_code: i32,
) -> Option<(String, u32)> {
    let path = repeat_state_path().ok()?;
    let mut map = load_repeat_state(&path);
    let key = repeat_key(cwd, cmd);
    let now = now_secs();
    let entry = map.get_mut(&key)?;
    if now.saturating_sub(entry.updated_at_secs) > REPEAT_WINDOW_SECS
        || entry.sig != sig
        || entry.exit_code != exit_code
    {
        return None;
    }
    let handle_file = outputs_dir().ok()?.join(format!("{}.txt", entry.handle));
    if !handle_file.is_file() {
        return None;
    }
    entry.count = entry.count.saturating_add(1);
    entry.updated_at_secs = now;
    let res = (entry.handle.clone(), entry.count);
    save_repeat_state(&path, map);
    Some(res)
}

fn record_repeat_entry(
    cwd: &Path,
    cmd: &[String],
    sig: String,
    handle: String,
    exit_code: i32,
    raw_bytes: usize,
) {
    let Ok(path) = repeat_state_path() else {
        return;
    };
    let mut map = load_repeat_state(&path);
    map.insert(
        repeat_key(cwd, cmd),
        RepeatEntry {
            sig,
            handle,
            exit_code,
            raw_bytes,
            count: 1,
            updated_at_secs: now_secs(),
        },
    );
    save_repeat_state(&path, map);
}

fn format_repeat_delta(
    family: CommandFamily,
    cmd: &[String],
    exit_code: i32,
    count: u32,
    filtered: &str,
    raw_bytes: usize,
    prior_handle: &str,
) -> Option<String> {
    let cmd_preview: String = cmd.join(" ").chars().take(72).collect();
    let diag_lines = filtered.lines().filter(|l| !l.trim().is_empty()).count();
    let first_marker = filtered
        .lines()
        .find(|l| is_important_line(l))
        .or_else(|| filtered.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or("identical failure")
        .trim();
    let first_marker: String = first_marker.chars().take(100).collect();
    let line1 =
        format!("repeat failure (#{count} identical in session, exit {exit_code}): {cmd_preview}");
    let line2 = format!("same diagnostic ({diag_lines} lines) — {first_marker}");
    let body_len = line1.len() + 1 + line2.len();
    let pct = 100usize.saturating_sub(
        (body_len.saturating_mul(100))
            .checked_div(raw_bytes)
            .unwrap_or(100),
    );
    let line3 = format!(
        "[footnote: {} repeat-delta {}B -> {}B (-{}%) | prior full: footnote output {} [--grep|--search pat]]",
        family.as_str(),
        raw_bytes,
        body_len,
        pct,
        prior_handle
    );
    Some(format!("{line1}\n{line2}\n{line3}\n"))
}

fn strip_ansi(s: &str) -> String {
    strip_ansi_cow(s).into_owned()
}

/// `s` without ANSI escapes; borrowed (no copy) when it has none.
fn strip_ansi_cow(s: &str) -> std::borrow::Cow<'_, str> {
    static ANSI_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let Some(rx) = ANSI_RE
        .get_or_init(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").ok())
        .as_ref()
    else {
        return std::borrow::Cow::Borrowed(s);
    };
    rx.replace_all(s, "")
}

fn is_cargo_progress_line(trimmed: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "Compiling ",
        "Checking ",
        "Downloading ",
        "Downloaded ",
        "Updating ",
        "Locking ",
        "Fresh ",
        "Documenting ",
        "Blocking waiting for file lock",
        "Packaging ",
        "Archiving ",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

fn is_rustc_diag_start(trimmed: &str) -> bool {
    trimmed.starts_with("error[")
        || trimmed.starts_with("error:")
        || trimmed.starts_with("warning:")
        || trimmed.starts_with("warning[")
}

fn is_rustc_diag_continuation(line: &str, trimmed: &str) -> bool {
    trimmed.starts_with("--> ")
        || trimmed.starts_with("|")
        || trimmed.starts_with("= ")
        || trimmed.starts_with("note:")
        || trimmed.starts_with("help:")
        || trimmed.starts_with("...")
        || line
            .bytes()
            .take_while(|b| b.is_ascii_whitespace() || b.is_ascii_digit())
            .count()
            > 0
            && line.contains(" | ")
        || line.trim_start().starts_with("| ")
}

/// Cargo's `Caused by:` chain holds the real error for manifest, build-script and crashed-test failures (#542). True for
/// a `Caused by:` line and for the indented lines under it, blank lines between chained blocks included; a blank line
/// leaves the block open, any other unindented line, or a cargo progress line, closes it.
fn in_caused_by_chain(line: &str, trimmed: &str, open: &mut bool) -> bool {
    if trimmed.starts_with("Caused by:") {
        *open = true;
        return true;
    }
    if trimmed.is_empty() {
        return false;
    }
    let indented = line.starts_with(|c: char| c.is_ascii_whitespace());
    *open = *open
        && indented
        && !is_cargo_progress_line(trimmed)
        && !trimmed.starts_with("Running ")
        && !trimmed.starts_with("Doc-tests ");
    *open
}

/// Cargo output where Windows Application Control blocked the programs cargo built (#392): the first block, which names the
/// crate and the program, then one note instead of the same error once per build script still running at that moment.
fn first_wac_block(clean: &str) -> Option<String> {
    let blocked = |line: &str| line.trim_end().as_bytes().ends_with(WAC_BLOCK);
    let blocks = clean.lines().filter(|l| blocked(l)).count();
    if blocks == 0 {
        return None;
    }
    let mut kept = Vec::new();
    let mut compiled = 0usize;
    for line in clean.lines() {
        let trimmed = line.trim();
        if is_cargo_progress_line(trimmed) {
            if trimmed.starts_with("Compiling ") || trimmed.starts_with("Checking ") {
                compiled += 1;
            }
            continue;
        }
        if !trimmed.is_empty() {
            kept.push(line.to_string());
        }
        if blocked(line) {
            break;
        }
    }
    if compiled > 0 {
        kept.insert(0, format!("cargo: {compiled} crates compiled/checked"));
    }
    let more = match blocks - 1 {
        0 => String::new(),
        n => format!(" {n} more blocked build script(s) left out."),
    };
    kept.push(format!(
        "note: Windows Application Control does not let programs built on this machine run (os error 4551).{more} \
         Build in Docker or WSL 2 instead (HOW-TO.md)."
    ));
    Some(kept.join("\n"))
}

fn filter_cargo_build(raw: &str) -> String {
    let clean = strip_ansi(raw);
    if let Some(wac) = first_wac_block(&clean) {
        return wac;
    }
    let mut kept = Vec::new();
    let mut compiled = 0usize;
    let mut in_diag = false;
    let mut in_caused_by = false;

    for line in clean.lines() {
        let trimmed = line.trim();
        if in_caused_by_chain(line, trimmed, &mut in_caused_by) {
            kept.push(line.to_string());
            in_diag = false;
            continue;
        }
        if trimmed.is_empty() {
            if in_diag {
                kept.push(String::new());
                in_diag = false;
            }
            continue;
        }
        if is_cargo_progress_line(trimmed) {
            if trimmed.starts_with("Compiling ") || trimmed.starts_with("Checking ") {
                compiled += 1;
            }
            in_diag = false;
            continue;
        }
        if is_rustc_diag_start(trimmed) {
            in_diag = true;
            kept.push(line.to_string());
            continue;
        }
        if in_diag && is_rustc_diag_continuation(line, trimmed) {
            kept.push(line.to_string());
            continue;
        }
        in_diag = false;
        if trimmed.starts_with("Finished ")
            || trimmed.starts_with("error")
            || trimmed.contains("could not compile")
            || trimmed.contains("aborting due to")
            || trimmed.contains("generated ")
            || trimmed.starts_with("Caused by:")
            || trimmed.starts_with("note:")
        {
            kept.push(line.to_string());
        }
    }

    if kept.is_empty() && compiled > 0 {
        return format!("cargo: ok ({compiled} crates)");
    }
    if compiled > 0 && !kept.iter().any(|l| l.starts_with("Finished ")) {
        kept.insert(0, format!("cargo: {compiled} crates compiled/checked"));
    }
    kept.join("\n")
}

fn filter_cargo_test(raw: &str) -> String {
    let clean = strip_ansi(raw);
    if let Some(wac) = first_wac_block(&clean) {
        return wac;
    }
    let mut kept = Vec::new();
    let mut in_diag = false;
    let mut in_failures = false;
    let mut in_caused_by = false;
    let mut suites_ok = 0usize;
    let mut total_passed = 0usize;
    let mut total_failed = 0usize;
    let mut total_ignored = 0usize;

    static RESULT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let result_re = RESULT_RE
        .get_or_init(|| {
            Regex::new(r"^test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored;").ok()
        })
        .as_ref();

    for line in clean.lines() {
        let trimmed = line.trim();

        if in_caused_by_chain(line, trimmed, &mut in_caused_by) {
            kept.push(line.to_string());
            in_diag = false;
            continue;
        }

        if trimmed == "failures:" {
            in_failures = true;
            in_diag = false;
            kept.push(line.to_string());
            continue;
        }

        if let Some(re) = result_re
            && let Some(cap) = re.captures(trimmed)
        {
            in_failures = false;
            in_diag = false;
            let status = cap.get(1).map_or("", |m| m.as_str());
            let passed: usize = cap
                .get(2)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            let failed: usize = cap
                .get(3)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            let ignored: usize = cap
                .get(4)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            total_passed += passed;
            total_failed += failed;
            total_ignored += ignored;
            if status == "ok" && failed == 0 {
                suites_ok += 1;
            } else {
                kept.push(line.to_string());
            }
            continue;
        }

        if in_failures {
            kept.push(line.to_string());
            continue;
        }

        if trimmed.is_empty() {
            if in_diag {
                kept.push(String::new());
                in_diag = false;
            }
            continue;
        }

        if is_cargo_progress_line(trimmed)
            || trimmed.starts_with("Running ")
            || trimmed.starts_with("Doc-tests ")
            || trimmed.starts_with("running ")
            || (trimmed.starts_with("test ") && trimmed.ends_with(" ... ok"))
            || (trimmed.starts_with("test ") && trimmed.ends_with(" ... ignored"))
            || trimmed.starts_with("Finished ")
        {
            in_diag = false;
            continue;
        }

        if is_rustc_diag_start(trimmed) {
            in_diag = true;
            kept.push(line.to_string());
            continue;
        }

        if in_diag && is_rustc_diag_continuation(line, trimmed) {
            kept.push(line.to_string());
            continue;
        }
        in_diag = false;

        if (trimmed.starts_with("test ") && trimmed.contains("FAILED"))
            || trimmed.contains("panicked at")
            || trimmed.contains("assertion")
            || trimmed.starts_with("error")
            || trimmed.contains("could not compile")
            || trimmed.contains("test failed")
        {
            kept.push(line.to_string());
        }
    }

    if suites_ok > 0 || total_passed > 0 || total_failed > 0 {
        let summary = format!(
            "test summary: {} suites ok, {} passed, {} failed, {} ignored",
            suites_ok, total_passed, total_failed, total_ignored
        );
        kept.push(summary);
    }

    if kept.is_empty() {
        raw.to_string()
    } else {
        let joined = kept.join("\n");
        const TEST_RUNNER_MAX_BYTES: usize = 2_400;
        if joined.len() <= TEST_RUNNER_MAX_BYTES {
            joined
        } else {
            let head_budget = (TEST_RUNNER_MAX_BYTES * 28) / 100;
            let tail_budget = TEST_RUNNER_MAX_BYTES.saturating_sub(head_budget + 40);
            let head_end = joined.floor_char_boundary(head_budget);
            let tail_start = joined.ceil_char_boundary(joined.len().saturating_sub(tail_budget));
            format!(
                "{}\n[... middle truncated ...]\n{}",
                &joined[..head_end],
                &joined[tail_start..]
            )
        }
    }
}

/// A line where the runner itself states a total or the verdict: unittest `Ran 24 tests in 0.5s` and `OK`, pytest
/// `120 passed in 3.4s`. These are kept verbatim so a summary never has to count anything (#328).
fn is_runner_total(trimmed: &str) -> bool {
    let counted = |word: &str| {
        trimmed
            .split_whitespace()
            .next()
            .is_some_and(|w| w.chars().all(|c| c.is_ascii_digit()) && !w.is_empty())
            && trimmed.contains(word)
    };
    (trimmed.starts_with("Ran ") && trimmed.contains(" test"))
        || trimmed == "OK"
        || trimmed.starts_with("OK (")
        || counted(" passed")
        || counted(" failed")
}

/// `file.go:5:2: undefined: foo`, `src/a.ts:3:1: error`, `C:\x\a.go:9: msg`: a compiler diagnostic at the start of a
/// line. Indented lines are not (`    a_test.go:12: t.Log text` is a test's own log).
fn is_path_diagnostic(line: &str) -> bool {
    if line.starts_with(char::is_whitespace) {
        return false;
    }
    let b = line.as_bytes();
    let rest = if b.len() > 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b[2], b'\\' | b'/')
    {
        &line[2..]
    } else {
        line
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let Some((path, tail)) = rest.split_once(':') else {
        return false;
    };
    if path.is_empty() || path.contains(char::is_whitespace) || !path.contains('.') {
        return false;
    }
    let Some((row, after)) = tail.split_once(':') else {
        return false;
    };
    digits(row)
        && match after.split_once(':') {
            Some((col, msg)) if digits(col) => msg.starts_with(' '),
            _ => after.starts_with(' '),
        }
}

/// Go prints `# pkg` or `# pkg [pkg.test]` above the compiler errors of a package that does not build.
fn is_go_package_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("# ") else {
        return false;
    };
    let mut words = rest.split_whitespace();
    words.next().is_some_and(|p| !p.is_empty())
        && words.next().is_none_or(|w| w.starts_with('['))
        && words.next().is_none()
}

fn normalize_terminal_output(raw: &str) -> String {
    let norm = if raw.contains("\r\n") {
        std::borrow::Cow::Owned(raw.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let mut out = String::with_capacity(norm.len());
    let mut first = true;
    let mut push = |frame: &str| {
        if !first {
            out.push('\n');
        }
        first = false;
        out.push_str(frame);
    };
    for line in norm.split('\n') {
        let after_2k = line.rsplit("\x1b[2K").next().unwrap_or(line);
        if after_2k.contains('\r') {
            let last_non_empty = after_2k
                .split('\r')
                .map(strip_ansi_cow)
                .rfind(|s| !s.trim().is_empty());
            match last_non_empty {
                Some(s) => push(&s),
                None => continue,
            }
        } else {
            let stripped = strip_ansi_cow(after_2k);
            if line.contains("\x1b[2K") && stripped.trim().is_empty() {
                continue;
            }
            push(&stripped);
        }
    }
    out
}

fn strip_benign_zero_counts(line: &str) -> String {
    let mut s = line.to_ascii_lowercase();
    for pat in [
        "0 errors",
        "0 error",
        "0 warnings",
        "0 warning",
        "0 failures",
        "0 failure",
        "no errors",
        "no warnings",
        "errors: 0",
        "errors=0",
        "failures: 0",
        "failures=0",
        "warnings: 0",
        "warnings=0",
    ] {
        let mut search_from = 0usize;
        while let Some(rel) = s[search_from..].find(pat) {
            let pos = search_from + rel;
            let prefix = &s[..pos];
            let next = s.as_bytes().get(pos + pat.len()).copied();
            let left_ok = prefix
                .as_bytes()
                .last()
                .is_none_or(|b| !b.is_ascii_alphanumeric())
                && !prefix.ends_with("worker #")
                && !prefix.ends_with("task-");
            let right_ok = if pat.ends_with('0') {
                next.is_none_or(|b| !b.is_ascii_digit())
            } else {
                next.is_none_or(|b| !b.is_ascii_alphanumeric())
            };
            if left_ok && right_ok {
                s.replace_range(pos..pos + pat.len(), " ");
                search_from = pos + 1;
            } else {
                search_from = pos + pat.len();
            }
        }
    }
    s
}

fn is_benign_zero_noise(trimmed: &str) -> bool {
    if is_runner_total(trimmed) {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    let stripped = strip_benign_zero_counts(&low);
    stripped != low
        && !["fail", "error", "assert", "panic", "exception", "traceback"]
            .iter()
            .any(|kw| stripped.contains(kw))
}

fn is_json_info_log(trimmed: &str) -> bool {
    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    let is_info_level = low.contains("\"level\":10")
        || low.contains("\"level\":20")
        || low.contains("\"level\":30")
        || low.contains("\"level\": 10")
        || low.contains("\"level\": 20")
        || low.contains("\"level\": 30")
        || low.contains("\"level\":\"trace\"")
        || low.contains("\"level\":\"debug\"")
        || low.contains("\"level\":\"info\"")
        || low.contains("\"level\": \"trace\"")
        || low.contains("\"level\": \"debug\"")
        || low.contains("\"level\": \"info\"");
    if !is_info_level {
        return false;
    }
    let cleaned = strip_benign_zero_counts(&low);
    let has_real_error = cleaned.contains("\"statuscode\":5")
        || cleaned.contains("\"statuscode\": 5")
        || cleaned.contains("status=5")
        || cleaned.contains("http/1.1 5")
        || cleaned.contains("http/2 5")
        || cleaned.contains("error")
        || cleaned.contains("exception")
        || cleaned.contains("failed")
        || cleaned.contains("fatal")
        || cleaned.contains("panic");
    !has_real_error
}

#[cfg(test)]
fn filter_test_runner(raw: &str) -> String {
    filter_test_runner_with_exit(raw, None)
}

/// Compact suite/module breakdown for passing test lines omitted from a partial failure run.
fn extract_passing_suite(trimmed: &str) -> Option<String> {
    if let Some(before_ok) = trimmed.strip_suffix(" ... ok") {
        if let Some(without_paren) = before_ok.strip_suffix(')')
            && let Some(open) = without_paren.rfind('(')
        {
            let inner = without_paren[open + 1..].trim();
            let mut parts = inner.split('.').filter(|s| !s.is_empty());
            if let Some(first) = parts.next() {
                if first == "tests"
                    && let Some(second) = parts.next()
                    && second.starts_with(|c: char| !c.is_uppercase())
                {
                    return Some(format!("tests.{second}"));
                }
                return Some(first.to_string());
            }
        }
        if let Some(rest) = before_ok.strip_prefix("test ") {
            let clean = rest.trim();
            if let Some((module, _)) = clean.rsplit_once("::") {
                return Some(module.to_string());
            }
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    if let Some((head, tail)) = trimmed.split_once(" PASSED")
        && (tail.is_empty() || tail.starts_with([' ', '\t', '[']))
    {
        let suite = head
            .split_once("::")
            .map_or(head, |(file_part, _)| file_part)
            .trim();
        if !suite.is_empty() {
            return Some(suite.to_string());
        }
    }
    if let Some(rest) = trimmed.strip_prefix("PASS ")
        && let Some(suite) = rest.split_whitespace().next().filter(|s| !s.is_empty())
    {
        return Some(suite.to_string());
    }
    None
}

fn format_passing_summary(total: usize, groups: &BTreeMap<String, usize>) -> String {
    const MAX_GROUPS: usize = 8;
    const MAX_LINE_BYTES: usize = 180;
    let prefix = format!("passed ({total}): ");
    let mut rendered = Vec::new();
    let mut len = prefix.len();
    let total_groups = groups.len();
    for (idx, (suite, count)) in groups.iter().enumerate() {
        if idx >= MAX_GROUPS {
            break;
        }
        let item = format!("{suite} ({count})");
        let rem_after = total_groups.saturating_sub(idx + 1);
        let tail_reserve = if rem_after > 0 {
            format!(", +{rem_after} more").len()
        } else {
            0
        };
        let sep = if rendered.is_empty() { 0 } else { 2 };
        if len + sep + item.len() + tail_reserve <= MAX_LINE_BYTES || rendered.is_empty() {
            len += sep + item.len();
            rendered.push(item);
        } else {
            break;
        }
    }
    let rem = total_groups.saturating_sub(rendered.len());
    let mut out = format!("{prefix}{}", rendered.join(", "));
    if rem > 0 {
        out.push_str(&format!(", +{rem} more"));
    }
    out
}

/// `_____ test_name _____`: pytest's failure header, underscores widening with the name's length.
fn is_pytest_header(trimmed: &str) -> bool {
    trimmed.starts_with("___")
        && trimmed.ends_with("___")
        && trimmed.trim_start_matches('_').starts_with(' ')
        && trimmed.trim_end_matches('_').ends_with(' ')
        && !trimmed.trim_matches('_').trim().is_empty()
}

/// A line of only `=` or only `-`, 20 or more long: the banners unittest puts around each failure (#610).
fn is_unittest_banner(trimmed: &str) -> bool {
    trimmed.len() >= 20
        && (trimmed.bytes().all(|b| b == b'=') || trimmed.bytes().all(|b| b == b'-'))
}

/// `File "tests/a.py", line 21, in test_x` -> (`tests/a.py`, 21, `test_x`).
fn parse_python_frame(trimmed: &str) -> Option<(&str, &str, &str)> {
    let rest = trimmed.strip_prefix("File \"")?;
    let (path, rest) = rest.split_once("\", line ")?;
    let (num, func) = rest.split_once(", in ").unwrap_or((rest, ""));
    num.bytes()
        .all(|b| b.is_ascii_digit())
        .then_some((path, num, func))
}

fn is_python_library_frame(path: &str) -> bool {
    path.starts_with('<')
        || path.contains("site-packages")
        || path.contains("dist-packages")
        || path.contains("/lib/python")
        || path.contains(r"\lib\python")
}

/// One unittest `FAIL:`/`ERROR:` block (header first, banners excluded) as the test id, the failing `file:line` and the
/// exception text. `None` keeps the block verbatim: chained exceptions, no traceback, no exception line.
fn compact_unittest_block(block: &[&str]) -> Option<Vec<String>> {
    let tracebacks = block
        .iter()
        .filter(|l| l.trim() == "Traceback (most recent call last):")
        .count();
    if tracebacks != 1
        || block.iter().any(|l| {
            l.starts_with("The above exception was") || l.starts_with("During handling of")
        })
    {
        return None;
    }
    let start = block
        .iter()
        .position(|l| l.trim() == "Traceback (most recent call last):")?;
    let mut frames = Vec::new();
    let mut idx = start + 1;
    while idx < block.len() {
        let line = block[idx];
        if line.trim().is_empty() {
            idx += 1;
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            break;
        }
        if let Some(frame) = parse_python_frame(line.trim()) {
            frames.push(frame);
        }
        idx += 1;
    }
    const MAX_EXCEPTION_LINES: usize = 8;
    let exception: Vec<&str> = block[idx.min(block.len())..]
        .iter()
        .take_while(|l| !l.trim().is_empty())
        .take(MAX_EXCEPTION_LINES)
        .copied()
        .collect();
    if exception.is_empty() || frames.is_empty() {
        return None;
    }
    let deepest = *frames.last()?;
    let project = frames
        .iter()
        .rev()
        .find(|f| !is_python_library_frame(f.0))
        .copied()
        .unwrap_or(deepest);
    let show = |(path, num, func): (&str, &str, &str)| {
        if func.is_empty() {
            format!("  {path}:{num}")
        } else {
            format!("  {path}:{num} in {func}")
        }
    };
    let mut out = vec![block[0].trim_end().to_string(), show(project)];
    if deepest != project {
        out.push(show(deepest));
    }
    out.extend(exception.iter().map(|l| l.trim_end().to_string()));
    Some(out)
}

/// One pytest `___ test ___` block (header first) as the test id, the failing `file:line: Exception` location and the
/// `E   ` lines. Source excerpts, intermediate frames and captured output are left to `footnote output`.
fn compact_pytest_block(block: &[&str]) -> Option<Vec<String>> {
    const MAX_E_LINES: usize = 8;
    let is_location = |l: &str| {
        // `tests/test_a.py:12: AssertionError`; intermediate frames read `src/a.py:5: in func`.
        l.split_once(':').is_some_and(|(path, rest)| {
            !path.contains(char::is_whitespace)
                && path.contains('.')
                && rest.split_once(':').is_some_and(|(n, tail)| {
                    !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit())
                        && !tail.trim().is_empty()
                })
        })
    };
    let location = block[1..]
        .iter()
        .rev()
        .map(|l| l.trim_end())
        .find(|l| !l.starts_with(char::is_whitespace) && is_location(l))?;
    let e_lines: Vec<&str> = block[1..]
        .iter()
        .map(|l| l.trim_end())
        .filter(|l| l.starts_with("E  "))
        .take(MAX_E_LINES)
        .collect();
    if e_lines.is_empty() {
        return None;
    }
    let mut out = vec![block[0].trim_end().to_string(), location.to_string()];
    out.extend(e_lines.iter().map(|l| (*l).to_string()));
    Some(out)
}

/// Shrink Python `unittest` and `pytest` failure blocks to test id, failing location and exception (#610). Text that
/// holds neither shape, and any block that cannot be read safely, comes back unchanged; the full text stays behind
/// `footnote output <handle>`.
fn compact_python_failures(clean: &str) -> Cow<'_, str> {
    let lines: Vec<&str> = clean.lines().collect();
    let pytest = lines
        .iter()
        .any(|l| l.starts_with("===") && l.contains("FAILURES"));
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut changed = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        let unittest_header = (trimmed.starts_with("FAIL: ") || trimmed.starts_with("ERROR: "))
            && !line.starts_with(char::is_whitespace);
        let pytest_header =
            pytest && is_pytest_header(trimmed) && !line.starts_with(char::is_whitespace);
        if !unittest_header && !pytest_header {
            out.push(line.to_string());
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < lines.len() {
            let t = lines[end].trim();
            let stop = if unittest_header {
                (is_unittest_banner(t) && end > i + 1)
                    || ((t.starts_with("FAIL: ") || t.starts_with("ERROR: "))
                        && !lines[end].starts_with(char::is_whitespace))
            } else {
                t.starts_with("===") || is_pytest_header(t)
            };
            if stop {
                break;
            }
            end += 1;
        }
        let block = &lines[i..end];
        let compact = if unittest_header {
            compact_unittest_block(block)
        } else {
            compact_pytest_block(block)
        };
        let shrunk = compact.filter(|c| {
            c.iter().map(|l| l.len() + 1).sum::<usize>()
                < block.iter().map(|l| l.len() + 1).sum::<usize>()
        });
        let compacted = shrunk.is_some();
        match shrunk {
            Some(c) => {
                if unittest_header && out.last().is_some_and(|l| is_unittest_banner(l.trim())) {
                    out.pop();
                }
                out.extend(c);
            }
            None => out.extend(block.iter().map(|l| (*l).to_string())),
        }
        changed |= compacted;
        // A unittest banner that closed the block carries nothing the next header or `Ran N tests` does not.
        i = end;
        if unittest_header && compacted && i < lines.len() && is_unittest_banner(lines[i].trim()) {
            i += 1;
        }
    }
    if changed {
        Cow::Owned(out.join("\n"))
    } else {
        Cow::Borrowed(clean)
    }
}

fn filter_test_runner_with_exit(raw: &str, exit_code: Option<i32>) -> String {
    if raw.len() <= TEST_RUNNER_PASSTHROUGH_BYTES {
        return raw.to_string();
    }
    let normalized = normalize_terminal_output(raw);
    let clean = compact_python_failures(&normalized);
    let mut kept = Vec::new();
    let mut saw_passing = false;
    let mut passing_total = 0usize;
    let mut passing_groups: BTreeMap<String, usize> = BTreeMap::new();
    let mut in_failure_block = false;
    let mut dropped_noise = 0usize;
    let mut non_noise_tail: Vec<String> = Vec::new();
    let mut non_noise_all: Vec<&str> = Vec::new();
    let push_tail = |tail: &mut Vec<String>, line: &str| {
        if tail.len() == 5 {
            tail.remove(0);
        }
        tail.push(line.to_string());
    };

    for line in clean.lines() {
        let trimmed = line.trim();

        // Detect passing individual test lines across pytest, node --test, jest/vitest, go test, unittest.
        if !in_failure_block
            && (trimmed.starts_with("✔ ")
                || trimmed.starts_with("✓ ")
                || trimmed.starts_with("PASS ")
                || trimmed.starts_with("--- PASS:")
                || trimmed.starts_with("=== RUN ")
                || trimmed.starts_with("ok  \t")
                || trimmed.ends_with(" PASSED")
                || trimmed.contains(" PASSED [")
                || ((trimmed.starts_with("test_") || trimmed.starts_with("test "))
                    && trimmed.ends_with(" ... ok"))
                || (trimmed.chars().all(|c| c == '.' || c == 's' || c == ' ')
                    && trimmed.contains('.')))
        {
            saw_passing = true;
            if let Some(suite) = extract_passing_suite(trimmed) {
                passing_total += 1;
                *passing_groups.entry(suite).or_insert(0) += 1;
            }
            continue;
        }

        if is_json_info_log(trimmed) || is_benign_zero_noise(trimmed) {
            dropped_noise += 1;
            continue;
        }

        // Skip pytest/node boilerplate lines outside failure blocks.
        if !in_failure_block
            && (trimmed.starts_with("platform ")
                || trimmed.starts_with("cachedir:")
                || trimmed.starts_with("rootdir:")
                || trimmed.starts_with("configfile:")
                || trimmed.starts_with("plugins:")
                || trimmed.starts_with("collecting ...")
                || trimmed.starts_with("collected ")
                || trimmed.starts_with("ℹ suites 0")
                || trimmed.starts_with("ℹ cancelled 0")
                || trimmed.starts_with("ℹ skipped 0")
                || trimmed.starts_with("ℹ todo 0")
                || trimmed.starts_with("ℹ duration_ms "))
        {
            continue;
        }

        if !trimmed.is_empty() {
            push_tail(&mut non_noise_tail, line);
            non_noise_all.push(line);
        }

        if !in_failure_block && trimmed.starts_with("PASS:") {
            saw_passing = true;
            if kept.len() < 12 {
                kept.push(line.to_string());
            }
            continue;
        }

        // Unittest verdict/count lines close any failure block rather than opening one on `FAILED (...)`.
        if trimmed.starts_with("FAILED (")
            || (trimmed.starts_with("Ran ") && trimmed.contains(" tests in "))
        {
            in_failure_block = false;
            kept.push(line.to_string());
            continue;
        }

        if trimmed.starts_with("===") && trimmed.contains("FAILURES")
            || trimmed.starts_with("___ ")
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("FAIL:")
            || trimmed.starts_with("ERROR:")
            || trimmed.starts_with("FAILED ")
            || trimmed.starts_with("--- FAIL:")
            || trimmed.starts_with("✖ ")
            || trimmed.starts_with("Traceback (most recent call last):")
        {
            in_failure_block = true;
            kept.push(line.to_string());
            continue;
        }

        if in_failure_block {
            if trimmed.starts_with("===")
                && (trimmed.contains("short test summary") || trimmed.contains(" passed"))
            {
                in_failure_block = false;
            }
            kept.push(line.to_string());
            continue;
        }

        // An error header (`TypeError: …`, `Error [ERR_MODULE_NOT_FOUND]: …`) is often the only cause node prints (#679).
        if is_runner_total(trimmed) {
            kept.push(line.to_string());
            continue;
        }

        let error_header = trimmed.split_once([':', ' ']).is_some_and(|(head, _)| {
            head.ends_with("Error") && head.chars().all(char::is_alphanumeric)
        });
        if error_header
            || trimmed.starts_with("E   ")
            || trimmed.contains("FAILED")
            || trimmed.contains("ERROR")
            || trimmed.contains("AssertionError")
            || trimmed.contains("Assert")
            || trimmed.starts_with("ℹ tests ")
            || trimmed.starts_with("ℹ pass ")
            || trimmed.starts_with("ℹ fail ")
            || (trimmed.starts_with("===") && trimmed.ends_with("==="))
            || trimmed.starts_with("Tests:")
            || trimmed.starts_with("Test Suites:")
            || trimmed.starts_with("FAIL\t")
            // The only explanation of a Go build failure or a test timeout (#543).
            || trimmed.starts_with("panic:")
            || is_go_package_header(line)
            || is_path_diagnostic(line)
        {
            kept.push(line.to_string());
        }
    }

    const TEST_RUNNER_MAX_BYTES: usize = 2_400;
    let cap_output = |joined: String| -> String {
        if joined.len() <= TEST_RUNNER_MAX_BYTES {
            joined
        } else {
            let head_budget = (TEST_RUNNER_MAX_BYTES * 28) / 100;
            let tail_budget = TEST_RUNNER_MAX_BYTES.saturating_sub(head_budget + 40);
            let head_end = joined.floor_char_boundary(head_budget);
            let tail_start = joined.ceil_char_boundary(joined.len().saturating_sub(tail_budget));
            format!(
                "{}\n[... middle truncated ...]\n{}",
                &joined[..head_end],
                &joined[tail_start..]
            )
        }
    };

    let failed = exit_code.is_some_and(|code| code != 0);
    if kept.is_empty() && failed {
        return if non_noise_all.is_empty() {
            cap_output(clean.into_owned())
        } else {
            cap_output(non_noise_all.join("\n"))
        };
    }

    // Passing lines are counted by no runner here, so the summary states no number the raw output did not print (#328).
    if kept.is_empty() && saw_passing {
        return "tests: ok".to_string();
    }
    if kept.is_empty() && dropped_noise > 0 {
        return if non_noise_tail.is_empty() {
            "tests: ok".to_string()
        } else {
            cap_output(non_noise_tail.join("\n"))
        };
    }
    if saw_passing
        && !kept.iter().any(|l| {
            l.contains("passed") || l.contains("pass ") || l.trim_start().starts_with("PASS:")
        })
    {
        if !passing_groups.is_empty() {
            kept.push(format_passing_summary(passing_total, &passing_groups));
        } else {
            kept.push("(passing test lines omitted)".to_string());
        }
    }
    if kept.is_empty() {
        raw.to_string()
    } else {
        cap_output(kept.join("\n"))
    }
}

fn filter_git(subcommand: Option<&str>, raw: &str) -> String {
    if subcommand == Some("status-machine") {
        return raw.to_string();
    }
    let collapsed = collapse_line_ending_warnings(raw);
    let raw = collapsed.as_str();
    match subcommand {
        Some("push" | "pull" | "fetch" | "clone") => filter_git_transfer(raw),
        Some("status") => filter_git_status(raw),
        Some("log") => filter_git_log(raw),
        Some("diff" | "show") => filter_git_diff(raw),
        None if (raw.starts_with("diff --git ") || raw.starts_with("commit "))
            && raw
                .lines()
                .skip_while(|line| !line.starts_with("diff --git "))
                .any(|line| line.starts_with("@@ ")) =>
        {
            filter_git_diff(raw)
        }
        _ => filter_generic(raw),
    }
}

/// Git prints one `warning: in the working copy of 'x', LF will be replaced by CRLF …` line per file on Windows; two or
/// more become one line naming the first files.
fn collapse_line_ending_warnings(raw: &str) -> String {
    let file_of = |line: &str| {
        let rest = line.strip_prefix("warning: in the working copy of '")?;
        let (file, tail) = rest.split_once("', ")?;
        (tail.contains("will be replaced by") && tail.ends_with("the next time Git touches it"))
            .then_some(file.to_string())
    };
    let files: Vec<String> = raw.lines().filter_map(file_of).collect();
    if files.len() < 2 {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut said = false;
    for line in raw.lines() {
        if file_of(line).is_some() {
            if !said {
                let shown: Vec<&str> = files.iter().take(5).map(String::as_str).collect();
                let more = files.len().saturating_sub(5);
                out.push_str(&format!(
                    "warning: Git will change line endings in {} files the next time it touches them: {}{}",
                    files.len(),
                    shown.join(", "),
                    if more > 0 { format!(" and {more} more") } else { String::new() }
                ));
                out.push('\n');
                said = true;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `git push/pull/fetch/clone` keep their ref updates, summaries and errors; object-counting progress, `remote:`
/// banners (such as the link to open a pull request) and `hint:` advice go.
fn filter_git_transfer(raw: &str) -> String {
    const PROGRESS: &[&str] = &[
        "Enumerating objects",
        "Counting objects",
        "Compressing objects",
        "Writing objects",
        "Receiving objects",
        "Resolving deltas",
        "Unpacking objects",
        "Delta compression",
        "Total ",
    ];
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let line = line.rsplit('\r').next().unwrap_or(line);
        let low = line.to_ascii_lowercase();
        let alarming = ["error", "fatal", "rejected", "denied", "failed", "warning"]
            .iter()
            .any(|w| low.contains(w));
        if let Some(rest) = line.strip_prefix("remote: ")
            && (!alarming || PROGRESS.iter().any(|p| rest.starts_with(p)))
        {
            continue;
        }
        if line == "remote:" || line.starts_with("hint: ") || line == "hint:" {
            continue;
        }
        if PROGRESS.iter().any(|p| line.starts_with(p)) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn filter_git_status(raw: &str) -> String {
    let mut out = Vec::new();
    let mut section = "";
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("(use \"git ") {
            continue;
        }
        if trimmed.starts_with("On branch ")
            || trimmed.starts_with("HEAD detached")
            || trimmed.starts_with("Your branch ")
            || trimmed.starts_with("nothing to commit")
            || trimmed.starts_with("You have unmerged paths")
        {
            out.push(trimmed.to_string());
            continue;
        }
        if trimmed == "Changes to be committed:" {
            section = "staged";
            continue;
        }
        if trimmed == "Changes not staged for commit:" {
            section = "unstaged";
            continue;
        }
        if trimmed == "Untracked files:" {
            section = "untracked";
            continue;
        }
        if trimmed == "Unmerged paths:" {
            section = "conflict";
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("modified:") {
            let code = if section == "staged" { "M " } else { " M" };
            out.push(format!("{code} {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("new file:") {
            out.push(format!("A  {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("deleted:") {
            let code = if section == "staged" { "D " } else { " D" };
            out.push(format!("{code} {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("renamed:") {
            out.push(format!("R  {}", rest.trim()));
        } else if let Some(rest) = trimmed.strip_prefix("both modified:") {
            out.push(format!("UU {}", rest.trim()));
        } else if trimmed.starts_with("no changes added")
            || trimmed.starts_with("nothing added to commit")
        {
            // git's closing hint: dropped, and never read as an untracked file.
        } else if section == "untracked" && line.starts_with(char::is_whitespace) {
            out.push(format!("?? {trimmed}"));
        } else {
            out.push(trimmed.to_string());
        }
    }
    if out.is_empty() {
        raw.to_string()
    } else {
        out.join("\n")
    }
}

fn filter_git_log(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    if !lines.iter().any(|l| l.starts_with("commit ")) {
        return filter_generic(raw);
    }
    let mut out = Vec::new();
    let mut sha = String::new();
    let mut author = String::new();
    let mut date = String::new();
    let mut subject = String::new();
    let flush = |out: &mut Vec<String>,
                 sha: &mut String,
                 author: &mut String,
                 date: &mut String,
                 subject: &mut String| {
        if !sha.is_empty() {
            let short = &sha[..sha.floor_char_boundary(8)];
            let a = author.split('<').next().unwrap_or(author).trim();
            out.push(format!("{short} {date} [{a}] {subject}"));
            sha.clear();
            author.clear();
            date.clear();
            subject.clear();
        }
    };
    for line in lines {
        if let Some(rest) = line.strip_prefix("commit ") {
            flush(&mut out, &mut sha, &mut author, &mut date, &mut subject);
            sha = rest.split_whitespace().next().unwrap_or("").to_string();
        } else if let Some(rest) = line.strip_prefix("Author:") {
            author = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("Date:") {
            // Keep compact date (drop timezone noise when standard git date).
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            date = if tokens.len() >= 5 {
                format!("{} {} {}", tokens[1], tokens[2], tokens[4])
            } else {
                rest.trim().to_string()
            };
        } else if line.starts_with("Merge:") {
            continue;
        } else if subject.is_empty() && !line.trim().is_empty() {
            subject = line.trim().to_string();
        } else if line.contains("files changed") || line.contains("file changed") {
            flush(&mut out, &mut sha, &mut author, &mut date, &mut subject);
            out.push(format!("  {}", line.trim()));
        }
    }
    flush(&mut out, &mut sha, &mut author, &mut date, &mut subject);
    if out.is_empty() {
        raw.to_string()
    } else {
        out.join("\n")
    }
}

fn filter_git_diff(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let mut out = Vec::new();
    let mut in_patch = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("diff --") || line.starts_with("@@ ") {
            in_patch = true;
        }
        if line.starts_with("index ")
            || line.starts_with("old mode ")
            || line.starts_with("new mode ")
        {
            i += 1;
            continue;
        }
        // Keep headers, hunk markers, additions/deletions, conflict markers verbatim.
        let is_header = line.starts_with("diff --git ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("@@ ")
            || line.starts_with("Binary files ")
            || line.starts_with("new file mode ")
            || line.starts_with("deleted file mode ")
            || line.starts_with("rename from ")
            || line.starts_with("rename to ");
        let is_change = (line.starts_with('+') && !line.starts_with("+++ "))
            || (line.starts_with('-') && !line.starts_with("--- "))
            || line.starts_with("<<<<<<<")
            || line.starts_with("=======")
            || line.starts_with(">>>>>>>");

        if is_header || is_change {
            out.push(line);
        } else if in_patch && line.starts_with(' ') {
            // Preserve 1 line of adjacent unchanged context around any edit as byte-exact anchor.
            let prev_change = i > 0 && is_diff_edit_line(lines[i - 1]);
            let next_change = i + 1 < lines.len() && is_diff_edit_line(lines[i + 1]);
            if prev_change || next_change {
                out.push(line);
            }
        } else if !line.is_empty() {
            out.push(line);
        }
        i += 1;
    }
    if out.is_empty() {
        raw.to_string()
    } else {
        out.join("\n")
    }
}

fn is_diff_edit_line(line: &str) -> bool {
    (line.starts_with('+') && !line.starts_with("+++ "))
        || (line.starts_with('-') && !line.starts_with("--- "))
}

fn filter_search(raw: &str) -> String {
    let clean = strip_ansi(raw);
    if clean.lines().any(|line| {
        line == "--" || split_search_record(line).is_some_and(|(_, separator, _)| separator == '-')
    }) && clean
        .lines()
        .any(|line| split_search_record(line).is_some_and(|(_, separator, _)| separator == ':'))
    {
        return compact_search_context(&clean).unwrap_or_else(|| raw.to_string());
    }

    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut ungrouped: Vec<String> = Vec::new();

    for line in clean.lines() {
        if let Some((path, rest)) = split_path_line(line) {
            if !groups.contains_key(path) {
                order.push(path.to_string());
            }
            groups
                .entry(path.to_string())
                .or_default()
                .push(rest.to_string());
        } else if !line.trim().is_empty() {
            ungrouped.push(line.to_string());
        }
    }

    if groups.is_empty() {
        return filter_generic(raw);
    }

    let mut out = Vec::new();
    for path in &order {
        if let Some(hits) = groups.get(path) {
            out.push(path.clone());
            for hit in hits {
                out.push(hit.clone());
            }
        }
    }
    for u in ungrouped {
        out.push(u);
    }
    out.join("\n")
}

/// Path-prefixed grep context blocks have one path, consecutive line numbers,
/// and at least one match. Match rows supply the path for the shortened context rows.
fn compact_search_context(raw: &str) -> Option<String> {
    let lines: Vec<_> = raw.lines().collect();
    let mut output = Vec::with_capacity(lines.len());
    let mut shortened = false;
    for (index, block) in lines.split(|line| *line == "--").enumerate() {
        let (block_path, _, _) = split_search_record(block.first()?)?;
        let mut previous: Option<u64> = None;
        let mut has_match = false;
        if index != 0 {
            output.push("--");
        }
        for line in block {
            let (path, separator, rest) = split_search_record(line)?;
            let number: u64 = rest.split_once(separator)?.0.parse().ok()?;
            if path != block_path
                || previous.is_some_and(|prev| prev.checked_add(1) != Some(number))
            {
                return None;
            }
            previous = Some(number);
            if separator == ':' {
                has_match = true;
                output.push(line);
            } else {
                shortened = true;
                output.push(rest);
            }
        }
        if !has_match {
            return None;
        }
    }
    shortened.then(|| output.join("\n"))
}

fn split_search_record(line: &str) -> Option<(&str, char, &str)> {
    for (index, separator) in line.match_indices([':', '-']) {
        let separator = separator.as_bytes()[0];
        let rest = &line[index + 1..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if index > 0 && digits > 0 && rest.as_bytes().get(digits) == Some(&separator) {
            return Some((&line[..index], char::from(separator), rest));
        }
    }
    None
}

/// Split `path:line:rest` or `C:\path:line:rest` into `(&str path, &str "line:rest")`.
fn split_path_line(line: &str) -> Option<(&str, &str)> {
    let start = if line.len() > 2 && line.as_bytes()[1] == b':' {
        2
    } else {
        0
    };
    let rel_colon = line[start..].find(':')?;
    let colon = start + rel_colon;
    let path = &line[..colon];
    if path.is_empty() || path.chars().any(char::is_whitespace) {
        return None;
    }
    let after = &line[colon + 1..];
    let digits = after.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || after.as_bytes().get(digits) != Some(&b':') {
        return None;
    }
    Some((path, after))
}

fn filter_linter(raw: &str) -> String {
    static TSC_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let tsc_re = TSC_RE
        .get_or_init(|| Regex::new(r"^([^\s(]+)\((\d+),(\d+)\):\s*(.+)$").ok())
        .as_ref();

    let clean = strip_ansi(raw);
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut summaries: Vec<String> = Vec::new();

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("help:")
            || trimmed.starts_with("[*]")
            || trimmed.starts_with("= help:")
        {
            continue;
        }
        if let Some(re) = tsc_re
            && let Some(cap) = re.captures(trimmed)
        {
            let path = cap.get(1).map_or("", |m| m.as_str());
            let ln = cap.get(2).map_or("", |m| m.as_str());
            let col = cap.get(3).map_or("", |m| m.as_str());
            let msg = cap.get(4).map_or("", |m| m.as_str());
            if !groups.contains_key(path) {
                order.push(path.to_string());
            }
            groups
                .entry(path.to_string())
                .or_default()
                .push(format!("{ln}:{col} {msg}"));
            continue;
        }
        if let Some((path, rest)) = split_path_line(trimmed) {
            if !groups.contains_key(path) {
                order.push(path.to_string());
            }
            groups
                .entry(path.to_string())
                .or_default()
                .push(rest.to_string());
            continue;
        }
        if trimmed.contains("Found ")
            || trimmed.contains("error")
            || trimmed.contains("warning")
            || trimmed.contains("problem")
        {
            summaries.push(trimmed.to_string());
        }
    }

    if groups.is_empty() {
        return filter_generic(raw);
    }

    let mut out = Vec::new();
    for path in &order {
        if let Some(diags) = groups.get(path) {
            out.push(format!("{path}:"));
            for d in diags {
                out.push(format!("  {d}"));
            }
        }
    }
    for s in summaries {
        out.push(s);
    }
    out.join("\n")
}

fn filter_generic(raw: &str) -> String {
    if raw.len() <= 256 {
        return raw.to_string();
    }
    let clean = normalize_terminal_output(raw);
    let mut filtered_lines: Vec<&str> = Vec::new();
    let mut info_omitted = 0usize;
    for l in clean.lines() {
        if is_json_info_log(l.trim()) {
            info_omitted += 1;
        } else {
            filtered_lines.push(l);
        }
    }
    if info_omitted < 4 && raw.len() <= GENERIC_THRESHOLD_BYTES {
        return raw.to_string();
    }
    if info_omitted >= 4 {
        let mut body = filtered_lines.join("\n");
        body.push_str(&format!(
            "\n[... {info_omitted} info log lines omitted ...]"
        ));
        if filtered_lines.len() <= 60 && body.len() <= GENERIC_THRESHOLD_BYTES {
            return body;
        }
    }
    let lines = if info_omitted >= 4 {
        filtered_lines
    } else {
        clean.lines().collect()
    };
    if lines.len() <= 60 {
        return lines.join("\n");
    }
    let head = 20usize;
    let tail = 20usize;
    let mut out: Vec<String> = Vec::new();
    for l in &lines[..head] {
        out.push((*l).to_string());
    }
    let mut middle_markers = Vec::new();
    for (idx, l) in lines[head..lines.len() - tail].iter().enumerate() {
        if is_important_line(l) && middle_markers.len() < 120 {
            middle_markers.push(format!("L{}: {l}", head + idx + 1));
        }
    }
    let omitted = lines
        .len()
        .saturating_sub(head + tail + middle_markers.len());
    out.push(format!(
        "[... {omitted} lines omitted, {} marker lines kept ...]",
        middle_markers.len()
    ));
    out.extend(middle_markers);
    out.push("[... tail ...]".to_string());
    for l in &lines[lines.len() - tail..] {
        out.push((*l).to_string());
    }
    out.join("\n")
}

#[must_use]
fn is_important_line(line: &str) -> bool {
    let low = strip_benign_zero_counts(line);
    low.contains("error")
        || low.contains("failed")
        || low.contains("panic")
        || low.contains("exception")
        || low.contains("traceback")
        || low.contains("assertion")
        || low.contains("assert")
        || low.contains("warning:")
        || low.contains(" err!")
        || low.starts_with("err!")
        || low.contains("eresolve")
        || low.contains("fatal")
        || low.contains("critical")
        || low.contains("timeout")
        || low.contains("timed out")
        || low.contains("crashloopbackoff")
        || low.contains("oomkilled")
        || low.contains("imagepullbackoff")
        || low.contains("errimagepull")
        || low.contains("createcontainerconfigerror")
        || low.contains("evicted")
        || low.contains("permission denied")
        || low.contains("access denied")
        || low.contains("connection refused")
        || low.contains("econnrefused")
        || low.contains("eacces")
        || low.contains("status=500")
        || low.contains("status=502")
        || low.contains("status=503")
        || low.contains("status=504")
        || low.contains("http/1.1 5")
        || low.contains("http/2 5")
        || low
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| tok == "fail")
        || line.contains("--> ")
        || line.starts_with("<<<<<<<")
}

/// Compact uniform CSV, TSV, Markdown pipe tables, or fixed-width CLI tables through the same
/// anomaly-preserving path as uniform JSON object arrays (`compact_json_array_section`, #405).
#[must_use]
pub fn filter_tabular(raw: &str) -> Option<String> {
    if raw.len() <= JSON_ARRAY_MIN_BYTES || contains_secrets(raw) {
        return None;
    }
    let non_empty: Vec<&str> = raw
        .lines()
        .map(|l| l.trim_end_matches('\r').trim_end())
        .filter(|l| !l.trim().is_empty())
        .collect();
    if non_empty.len() < 11 {
        return None;
    }
    let first = non_empty[0].trim_start_matches('\u{feff}').trim_start();
    if first.starts_with("diff --git ")
        || first.starts_with("commit ")
        || first.starts_with('{')
        || first.starts_with('[')
    {
        return None;
    }
    let (fmt, rows) = parse_markdown_table(&non_empty)
        .or_else(|| parse_delimited_table(&non_empty, '\t', "tsv"))
        .or_else(|| parse_delimited_table(&non_empty, ',', "csv"))
        .or_else(|| parse_fixed_width_table(&non_empty))?;
    let sec = compact_json_array_section(&rows, JSON_ARRAY_MAX_ANOMALIES)?;
    let mut out = Vec::with_capacity(sec.lines.len() + 1);
    out.push(format!("table ({fmt}): {}", sec.descriptor));
    out.extend(sec.lines);
    let rendered = out.join("\n");
    (rendered.len() < raw.len()).then_some(rendered)
}

fn normalize_table_keys(headers: &[String]) -> Option<Vec<String>> {
    if !(2..=32).contains(&headers.len()) {
        return None;
    }
    let mut keys = Vec::with_capacity(headers.len());
    for (idx, h) in headers.iter().enumerate() {
        let mut norm = String::with_capacity(h.len());
        let mut prev_us = false;
        for ch in h.trim().chars() {
            if ch.is_ascii_alphanumeric() {
                norm.push(ch.to_ascii_lowercase());
                prev_us = false;
            } else if !prev_us && !norm.is_empty() {
                norm.push('_');
                prev_us = true;
            }
        }
        while norm.ends_with('_') {
            norm.pop();
        }
        if norm.is_empty() {
            norm = format!("col_{idx}");
        }
        if keys.contains(&norm) {
            norm = format!("{norm}_{idx}");
        }
        keys.push(norm);
    }
    Some(keys)
}

#[must_use]
fn tabular_cell_to_json(raw: &str) -> Value {
    let s = raw.trim();
    if s.is_empty() {
        return Value::String(String::new());
    }
    let leading_zero = s.len() > 1 && s.starts_with('0') && !s.starts_with("0.");
    if !leading_zero {
        if let Ok(n) = s.parse::<i64>() {
            return Value::Number(n.into());
        }
        if let Ok(f) = s.parse::<f64>()
            && f.is_finite()
            && let Some(num) = serde_json::Number::from_f64(f)
        {
            return Value::Number(num);
        }
    }
    Value::String(s.to_string())
}

fn build_tabular_rows(keys: &[String], raw_rows: Vec<Vec<String>>) -> Vec<Value> {
    raw_rows
        .into_iter()
        .map(|cells| {
            let mut map = serde_json::Map::with_capacity(keys.len());
            for (k, v) in keys.iter().zip(cells) {
                map.insert(k.clone(), tabular_cell_to_json(&v));
            }
            Value::Object(map)
        })
        .collect()
}

fn is_valid_table_header(h: &str, reject_colon: bool) -> bool {
    let t = h.trim();
    !t.is_empty()
        && t.len() <= 40
        && !t.contains(['{', '}', ';', '(', ')', '|'])
        && !t.contains("=>")
        && (!reject_colon || !t.contains(':'))
}

fn split_markdown_pipe_cells(line: &str) -> Option<Vec<String>> {
    let t = line.trim();
    if !t.contains('|') {
        return None;
    }
    let inner = t.strip_prefix('|').unwrap_or(t);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let cells: Vec<String> = inner.split('|').map(|c| c.trim().to_string()).collect();
    (cells.len() >= 2).then_some(cells)
}

fn is_markdown_separator(cells: &[String]) -> bool {
    cells.iter().all(|c| {
        let t = c.trim();
        !t.is_empty() && t.contains('-') && t.chars().all(|ch| matches!(ch, '-' | ':' | ' '))
    })
}

fn parse_markdown_table(lines: &[&str]) -> Option<(&'static str, Vec<Value>)> {
    if lines.len() < 12 {
        return None;
    }
    let headers = split_markdown_pipe_cells(lines[0].trim_start_matches('\u{feff}'))?;
    if !headers.iter().all(|h| is_valid_table_header(h, true)) {
        return None;
    }
    let sep = split_markdown_pipe_cells(lines[1])?;
    if sep.len() != headers.len() || !is_markdown_separator(&sep) {
        return None;
    }
    let keys = normalize_table_keys(&headers)?;
    let mut parsed = Vec::with_capacity(lines.len() - 2);
    for &line in &lines[2..] {
        let row = split_markdown_pipe_cells(line)?;
        if row.len() != keys.len() {
            return None;
        }
        parsed.push(row);
    }
    (parsed.len() >= 10).then(|| ("markdown", build_tabular_rows(&keys, parsed)))
}

fn parse_delimited_row(line: &str, delim: char) -> Vec<String> {
    if delim == '\t' || !line.contains('"') {
        return line.split(delim).map(|c| c.trim().to_string()).collect();
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if in_quotes && chars.peek() == Some(&'"') => {
                let _ = chars.next();
                cur.push('"');
            }
            '"' => in_quotes = !in_quotes,
            c if c == delim && !in_quotes => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            c => cur.push(c),
        }
    }
    out.push(cur.trim().to_string());
    out
}

fn parse_delimited_table(
    lines: &[&str],
    delim: char,
    fmt: &'static str,
) -> Option<(&'static str, Vec<Value>)> {
    if lines.len() < 13 {
        return None;
    }
    let head = lines[0].trim_start_matches('\u{feff}');
    if !head.contains(delim) || head.contains(['|', '{', '}', ';']) {
        return None;
    }
    let headers = parse_delimited_row(head, delim);
    if !headers
        .iter()
        .all(|h| is_valid_table_header(h, delim == ','))
    {
        return None;
    }
    let keys = normalize_table_keys(&headers)?;
    let mut parsed = Vec::with_capacity(lines.len() - 1);
    for &line in &lines[1..] {
        let row = parse_delimited_row(line, delim);
        if row.len() != keys.len() {
            return None;
        }
        parsed.push(row);
    }
    (parsed.len() >= 12).then(|| (fmt, build_tabular_rows(&keys, parsed)))
}

fn split_ws_runs(line: &str) -> Vec<(usize, &str)> {
    let mut runs = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() {
            if bytes[i] == b' ' && i + 1 < bytes.len() && bytes[i + 1] == b' ' {
                break;
            }
            i += 1;
        }
        let slice = line[start..i].trim_end();
        if !slice.is_empty() {
            runs.push((start, slice));
        }
    }
    runs
}

fn slice_fixed_width_by_starts(line: &str, starts: &[usize]) -> Option<Vec<String>> {
    if starts.len() < 3 || !line.is_ascii() {
        return None;
    }
    let len = line.len();
    if len <= *starts.last()? {
        return None;
    }
    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let s = starts[idx].min(len);
        let e = starts.get(idx + 1).copied().unwrap_or(len).min(len);
        let cell = line[s..e].trim();
        if cell.is_empty() {
            return None;
        }
        out.push(cell.to_string());
    }
    Some(out)
}

fn parse_fixed_width_table(lines: &[&str]) -> Option<(&'static str, Vec<Value>)> {
    if lines.len() < 13 {
        return None;
    }
    let head = lines[0].trim_start_matches('\u{feff}');
    if head.contains([':', ';', '{', '}', '(', ')', '=', '"', '\'', ',', '|']) {
        return None;
    }
    let hdr_runs = split_ws_runs(head);
    if !(3..=20).contains(&hdr_runs.len()) {
        return None;
    }
    let upper_cli = hdr_runs
        .iter()
        .filter(|(_, h)| {
            h.len() <= 28
                && h.bytes().any(|b| b.is_ascii_uppercase())
                && h.bytes().all(|b| {
                    b.is_ascii_uppercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'_' | b'-' | b'/' | b'%' | b'#' | b' ')
                })
        })
        .count();
    if upper_cli * 4 < hdr_runs.len() * 3 {
        return None;
    }
    let starts: Vec<usize> = hdr_runs.iter().map(|(s, _)| *s).collect();
    let headers: Vec<String> = hdr_runs.iter().map(|(_, h)| (*h).to_string()).collect();
    let keys = normalize_table_keys(&headers)?;

    let mut parsed = Vec::with_capacity(lines.len() - 1);
    let mut mismatches = 0usize;
    for &line in &lines[1..] {
        let runs = split_ws_runs(line);
        if runs.len() == keys.len() {
            parsed.push(runs.into_iter().map(|(_, v)| v.to_string()).collect());
        } else if let Some(sliced) = slice_fixed_width_by_starts(line, &starts) {
            parsed.push(sliced);
        } else {
            mismatches += 1;
            if mismatches * 10 > lines.len() {
                return None;
            }
        }
    }
    (parsed.len() >= 12 && mismatches * 10 <= parsed.len())
        .then(|| ("fixed-width", build_tabular_rows(&keys, parsed)))
}

/// Lossless-preserving structured configuration compactor for multi-document YAML (`---`),
/// INI/TOML sections, and large single-document YAML (#405). Fails closed on code, diffs, and secrets.
#[must_use]
pub fn filter_structured_config(raw: &str) -> Option<String> {
    if raw.len() <= JSON_ARRAY_MIN_BYTES || contains_secrets(raw) {
        return None;
    }
    let trimmed_start = raw.trim_start();
    let first_non_empty = trimmed_start.lines().next().unwrap_or("").trim();
    if trimmed_start.starts_with("<!doctype")
        || trimmed_start.starts_with("<!DOCTYPE")
        || trimmed_start.starts_with("<html")
        || trimmed_start.starts_with('{')
        || (trimmed_start.starts_with('[') && parse_section_header(first_non_empty).is_none())
        || raw.contains("diff --git ")
    {
        return None;
    }
    let lines: Vec<&str> = raw
        .lines()
        .map(|l| l.trim_end_matches('\r').trim_end())
        .collect();
    let non_empty: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if non_empty.len() < 12 || looks_like_source_code_or_diff(&non_empty) {
        return None;
    }
    let rendered = fold_multidoc_yaml(&lines)
        .or_else(|| fold_ini_or_toml(&lines))
        .or_else(|| fold_large_yaml(raw.len(), &lines, &non_empty))?;
    (rendered.len() < raw.len()).then_some(rendered)
}

fn looks_like_source_code_or_diff(non_empty: &[&str]) -> bool {
    if non_empty
        .iter()
        .take(25)
        .any(|l| l.starts_with("@@ ") || l.starts_with("<<<<<<<") || l.starts_with("======="))
    {
        return true;
    }
    let mut top_decls = 0usize;
    let mut code_punct = 0usize;
    let mut search_hits = 0usize;
    for &l in non_empty {
        let t = l.trim();
        if !l.starts_with(' ')
            && !l.starts_with('\t')
            && [
                "fn ",
                "pub fn ",
                "pub struct ",
                "struct ",
                "enum ",
                "impl ",
                "use ",
                "def ",
                "class ",
                "function ",
                "export ",
                "import ",
                "package ",
                "interface ",
            ]
            .iter()
            .any(|kw| t.starts_with(kw))
        {
            top_decls += 1;
        }
        if t.ends_with('{') || t.ends_with("};") || t.ends_with(");") {
            code_punct += 1;
        }
        if split_path_line(t).is_some() {
            search_hits += 1;
        }
    }
    top_decls >= 3 || code_punct * 5 >= non_empty.len() || search_hits * 4 >= non_empty.len()
}

#[must_use]
fn yaml_key_value(line: &str) -> Option<(usize, &str, &str)> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    let trimmed = line[indent..].trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let body = trimmed
        .strip_prefix("- ")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let colon = body.find(':')?;
    let key = body[..colon].trim();
    if key.is_empty() || key.contains([' ', '\t', '{', '}', '[', ']']) || key.starts_with("http") {
        return None;
    }
    let after = &body[colon + 1..];
    if !after.is_empty() && !after.starts_with(' ') {
        return None;
    }
    let val = after.trim();
    Some((indent, key, val))
}

struct YamlDoc<'a> {
    stripped: Vec<&'a str>,
    leaves: Vec<(String, String)>,
    kind: String,
    label: String,
    has_marker: bool,
}

fn is_identifier_leaf(path: &str, distinct_count: usize, group_len: usize) -> bool {
    let last = path.rsplit('.').next().unwrap_or(path);
    matches!(last, "name" | "id" | "uid" | "hostname") && distinct_count * 5 >= group_len * 4
}

fn fold_multidoc_yaml(lines: &[&str]) -> Option<String> {
    let mut raw_docs: Vec<&[&str]> = Vec::new();
    let mut start = 0usize;
    for (idx, &l) in lines.iter().enumerate() {
        if l.trim() == "---" {
            if idx > start {
                raw_docs.push(&lines[start..idx]);
            }
            start = idx + 1;
        }
    }
    if start < lines.len() {
        raw_docs.push(&lines[start..]);
    }
    let docs: Vec<YamlDoc<'_>> = raw_docs
        .into_iter()
        .filter_map(|chunk| {
            let stripped: Vec<&str> = chunk
                .iter()
                .copied()
                .filter(|l| {
                    let t = l.trim();
                    !t.is_empty() && !t.starts_with('#')
                })
                .collect();
            if stripped.len() < 3 {
                return None;
            }
            let mut stack: Vec<(usize, String)> = Vec::new();
            let mut leaves: Vec<(String, String)> = Vec::new();
            let mut api_version = "";
            let mut kind = "";
            let mut meta_name = "";
            let mut has_marker = false;
            for &l in &stripped {
                if is_important_line(l) {
                    has_marker = true;
                }
                if let Some((indent, k, v)) = yaml_key_value(l) {
                    while let Some((top_ind, _)) = stack.last() {
                        if *top_ind >= indent {
                            stack.pop();
                        } else {
                            break;
                        }
                    }
                    stack.push((indent, k.to_string()));
                    let full_path: String = stack
                        .iter()
                        .map(|(_, seg)| seg.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    if full_path == "apiVersion" {
                        api_version = v;
                    } else if full_path == "kind" {
                        kind = v;
                    } else if full_path == "metadata.name" || (meta_name.is_empty() && k == "name")
                    {
                        meta_name = v;
                    }
                    if !v.is_empty() && !matches!(v, "|" | ">" | "|-" | ">-") {
                        leaves.push((full_path, v.to_string()));
                    }
                }
            }
            if leaves.len() < 2 {
                return None;
            }
            let doc_kind = if !kind.is_empty() {
                if api_version.is_empty() {
                    kind.to_string()
                } else {
                    format!("{api_version}/{kind}")
                }
            } else {
                leaves[0].0.clone()
            };
            let label = if !meta_name.is_empty() {
                meta_name.to_string()
            } else {
                format!("doc-{}", leaves.len())
            };
            Some(YamlDoc {
                stripped,
                leaves,
                kind: doc_kind,
                label,
                has_marker,
            })
        })
        .collect();

    if docs.len() < 6 {
        return None;
    }

    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, d) in docs.iter().enumerate() {
        groups.entry(d.kind.as_str()).or_default().push(i);
    }
    let mut keep = vec![false; docs.len()];
    let mut has_foldable_group = false;
    let mut omission_note: BTreeMap<usize, String> = BTreeMap::new();

    for (gk, idxs) in &groups {
        if idxs.len() < 6 {
            for &i in idxs {
                keep[i] = true;
            }
            continue;
        }
        has_foldable_group = true;
        let mut counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        let mut distinct: BTreeMap<&str, std::collections::BTreeSet<&str>> = BTreeMap::new();
        for &di in idxs {
            for (p, v) in &docs[di].leaves {
                *counts.entry((p.as_str(), v.as_str())).or_default() += 1;
                distinct.entry(p.as_str()).or_default().insert(v.as_str());
            }
        }
        let mut anom_flags = Vec::new();
        for (pos, &di) in idxs.iter().enumerate() {
            if pos < 2 || pos + 1 >= idxs.len() {
                keep[di] = true;
                continue;
            }
            let is_anom = docs[di].has_marker
                || docs[di].leaves.iter().any(|(p, v)| {
                    let dist_n = distinct
                        .get(p.as_str())
                        .map_or(0, std::collections::BTreeSet::len);
                    let cnt = counts.get(&(p.as_str(), v.as_str())).copied().unwrap_or(0);
                    !is_identifier_leaf(p.as_str(), dist_n, idxs.len()) && cnt * 4 < idxs.len()
                });
            if is_anom {
                anom_flags.push(di);
            }
        }
        for di in anom_flags.into_iter().take(JSON_ARRAY_MAX_ANOMALIES) {
            keep[di] = true;
        }
        let mut pos = 0usize;
        while pos < idxs.len() {
            if keep[idxs[pos]] {
                pos += 1;
                continue;
            }
            let start_pos = pos;
            while pos < idxs.len() && !keep[idxs[pos]] {
                pos += 1;
            }
            let omitted = pos - start_pos;
            let first_lbl = &docs[idxs[start_pos]].label;
            let last_lbl = &docs[idxs[pos - 1]].label;
            omission_note.insert(
                idxs[start_pos],
                format!("# [... {omitted} similar {gk} docs omitted: {first_lbl}..{last_lbl} ...]"),
            );
        }
    }

    if !has_foldable_group {
        return None;
    }

    let mut out = Vec::new();
    for (i, d) in docs.iter().enumerate() {
        if keep[i] {
            out.push("---".to_string());
            for &l in &d.stripped {
                out.push(l.to_string());
            }
        } else if let Some(note) = omission_note.get(&i) {
            out.push(note.clone());
        }
    }
    Some(out.join("\n"))
}

fn parse_section_header(trimmed: &str) -> Option<&str> {
    if trimmed.starts_with("#[") || trimmed.contains(['=', ';']) {
        return None;
    }
    if trimmed.starts_with("[[") && trimmed.ends_with("]]") && trimmed.len() > 4 {
        let inner = trimmed[2..trimmed.len() - 2].trim();
        return (!inner.is_empty()).then_some(trimmed);
    }
    if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
        let inner = trimmed[1..trimmed.len() - 1].trim();
        if !inner.is_empty() && !inner.contains(['[', ']']) {
            return Some(trimmed);
        }
    }
    None
}

fn compact_toml_multiline_arrays(lines: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let cur = lines[i];
        let trimmed = cur.trim();
        if let Some((lhs, rhs)) = trimmed.split_once('=')
            && rhs.trim() == "["
        {
            let indent_len = cur.bytes().take_while(|&b| b == b' ').count();
            let mut j = i + 1;
            let mut elems = Vec::new();
            let mut ok = true;
            while j < lines.len() {
                let lt = lines[j].trim();
                if lt == "]" {
                    break;
                }
                if lt.is_empty() || lt.starts_with('#') {
                    j += 1;
                    continue;
                }
                if lt.contains(['{', '}', '=']) {
                    ok = false;
                    break;
                }
                let item = lt.trim_end_matches(',').trim();
                if !item.is_empty() {
                    elems.push(item);
                }
                j += 1;
            }
            if ok && j < lines.len() && lines[j].trim() == "]" && elems.len() >= 3 {
                let joined = format!(
                    "{}{} = [{}]",
                    &cur[..indent_len],
                    lhs.trim(),
                    elems.join(", ")
                );
                if joined.len() <= 180 {
                    out.push(joined);
                    i = j + 1;
                    continue;
                }
            }
        }
        out.push(cur.to_string());
        i += 1;
    }
    out
}

struct IniSection {
    header: String,
    lines: Vec<String>,
    kvs: Vec<(String, String)>,
    sorted_keys: Vec<String>,
    has_marker: bool,
}

fn fold_ini_or_toml(lines: &[&str]) -> Option<String> {
    let non_empty: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let mut hdr_count = 0usize;
    let mut cfg_like = 0usize;
    for &l in &non_empty {
        let t = l.trim();
        if parse_section_header(t).is_some() {
            hdr_count += 1;
            cfg_like += 1;
        } else if t.starts_with('#')
            || t.starts_with(';')
            || t.contains('=')
            || t.starts_with(['"', '\'', ']', '}'])
        {
            cfg_like += 1;
        }
    }
    if hdr_count < 2 || cfg_like * 100 < non_empty.len() * 45 {
        return None;
    }

    let mut preamble: Vec<&str> = Vec::new();
    let mut raw_sections: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut cur_hdr: Option<&str> = None;
    let mut cur_body: Vec<&str> = Vec::new();

    for &l in lines {
        let t = l.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if let Some(hdr) = parse_section_header(t) {
            if let Some(prev) = cur_hdr {
                raw_sections.push((prev, std::mem::take(&mut cur_body)));
            }
            cur_hdr = Some(hdr);
        } else if cur_hdr.is_some() {
            cur_body.push(l);
        } else {
            preamble.push(l);
        }
    }
    if let Some(prev) = cur_hdr {
        raw_sections.push((prev, cur_body));
    }

    let sections: Vec<IniSection> = raw_sections
        .into_iter()
        .map(|(hdr, body)| {
            let compacted = compact_toml_multiline_arrays(&body);
            let mut kvs = Vec::new();
            let mut keys = Vec::new();
            let mut has_marker = false;
            for line in &compacted {
                if is_important_line(line) {
                    has_marker = true;
                }
                if let Some((k, v)) = line.trim().split_once('=') {
                    let ks = k.trim().to_string();
                    let vs = v.trim().to_string();
                    if !ks.is_empty() && !keys.contains(&ks) {
                        keys.push(ks.clone());
                    }
                    kvs.push((ks, vs));
                }
            }
            keys.sort();
            IniSection {
                header: hdr.to_string(),
                lines: compacted,
                kvs,
                sorted_keys: keys,
                has_marker,
            }
        })
        .collect();

    let mut groups: BTreeMap<&[String], Vec<usize>> = BTreeMap::new();
    for (idx, sec) in sections.iter().enumerate() {
        if !sec.sorted_keys.is_empty() && !sec.header.starts_with("[[") {
            groups
                .entry(sec.sorted_keys.as_slice())
                .or_default()
                .push(idx);
        }
    }

    let mut keep = vec![true; sections.len()];
    let mut omission_note: BTreeMap<usize, String> = BTreeMap::new();

    for (key_sig, idxs) in groups {
        if idxs.len() < 6 {
            continue;
        }
        let mut modal_defaults: Vec<(String, String)> = Vec::new();
        for k in key_sig {
            let mut freq: BTreeMap<&str, usize> = BTreeMap::new();
            for &si in &idxs {
                if let Some((_, val)) = sections[si].kvs.iter().find(|(kk, _)| kk == k) {
                    *freq.entry(val.as_str()).or_default() += 1;
                }
            }
            if let Some((best_v, best_cnt)) = freq.into_iter().max_by_key(|(_, c)| *c)
                && best_cnt * 4 >= idxs.len() * 3
            {
                modal_defaults.push((k.clone(), best_v.to_string()));
            }
        }
        if modal_defaults.is_empty() {
            continue;
        }
        for &si in &idxs {
            keep[si] = false;
        }
        let mut anoms = Vec::new();
        for (pos, &si) in idxs.iter().enumerate() {
            if pos < 2 || pos + 1 >= idxs.len() {
                keep[si] = true;
                continue;
            }
            let dev = sections[si].has_marker
                || modal_defaults.iter().any(|(dk, dv)| {
                    sections[si]
                        .kvs
                        .iter()
                        .find(|(kk, _)| kk == dk)
                        .is_some_and(|(_, sv)| sv != dv)
                });
            if dev {
                anoms.push(si);
            }
        }
        for si in anoms.into_iter().take(JSON_ARRAY_MAX_ANOMALIES) {
            keep[si] = true;
        }
        let defaults_str: String = modal_defaults
            .iter()
            .take(5)
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut pos = 0usize;
        while pos < idxs.len() {
            if keep[idxs[pos]] {
                pos += 1;
                continue;
            }
            let start_pos = pos;
            while pos < idxs.len() && !keep[idxs[pos]] {
                pos += 1;
            }
            let omitted = pos - start_pos;
            omission_note.insert(
                idxs[start_pos],
                format!(
                    "# [... {omitted} similar sections omitted: {}..{} ({defaults_str}) ...]",
                    sections[idxs[start_pos]].header,
                    sections[idxs[pos - 1]].header
                ),
            );
        }
    }

    let mut out = Vec::new();
    for p in preamble {
        out.push(p.to_string());
    }
    for (idx, sec) in sections.iter().enumerate() {
        if keep[idx] {
            out.push(sec.header.clone());
            out.extend(sec.lines.iter().cloned());
        } else if let Some(note) = omission_note.get(&idx) {
            out.push(note.clone());
        }
    }
    Some(out.join("\n"))
}

fn is_yaml_structural_key(trimmed: &str) -> bool {
    const KEEP_KEYS: &[&str] = &[
        "stage:",
        "stages:",
        "image:",
        "needs:",
        "extends:",
        "rules:",
        "only:",
        "except:",
        "when:",
        "allow_failure:",
        "variables:",
        "artifacts:",
        "cache:",
        "services:",
        "tags:",
        "environment:",
        "script:",
        "before_script:",
        "after_script:",
        "trigger:",
        "timeout:",
        "retry:",
    ];
    KEEP_KEYS.iter().any(|k| trimmed.starts_with(k))
}

fn fold_large_yaml(raw_len: usize, lines: &[&str], non_empty: &[&str]) -> Option<String> {
    if raw_len <= 6 * 1024 || non_empty.len() <= 60 {
        return None;
    }
    let mut top_keys = 0usize;
    let mut yaml_lines = 0usize;
    let mut toml_hdrs = 0usize;
    for &l in non_empty {
        let t = l.trim();
        if parse_section_header(t).is_some() {
            toml_hdrs += 1;
        }
        if l.starts_with(' ') || l.starts_with('#') || t.starts_with("- ") {
            yaml_lines += 1;
        } else if let Some((indent, _, _)) = yaml_key_value(l) {
            yaml_lines += 1;
            if indent == 0 {
                top_keys += 1;
            }
        }
    }
    if toml_hdrs >= 2 || top_keys < 4 || yaml_lines * 2 < non_empty.len() {
        return None;
    }

    let mut out = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if indent == 0
            || is_yaml_structural_key(trimmed)
            || yaml_key_value(line).is_some()
            || is_important_line(line)
        {
            out.push(line.to_string());
            i += 1;
            continue;
        }
        let mut j = i;
        let mut run = Vec::new();
        while j < lines.len() {
            let lj = lines[j];
            let tj = lj.trim();
            if tj.is_empty() || tj.starts_with('#') {
                j += 1;
                continue;
            }
            let ind_j = lj.bytes().take_while(|&b| b == b' ').count();
            if ind_j == 0 || is_yaml_structural_key(tj) || yaml_key_value(lj).is_some() {
                break;
            }
            run.push(lj);
            j += 1;
        }
        if run.len() <= 5 {
            for r in run {
                out.push(r.to_string());
            }
        } else {
            let pad = &run[0][..run[0].bytes().take_while(|&b| b == b' ').count()];
            let mut omitted = 0usize;
            for (k, r) in run.iter().enumerate() {
                if k < 2 || k + 1 == run.len() || is_important_line(r) {
                    out.push((*r).to_string());
                } else {
                    omitted += 1;
                }
            }
            if omitted > 0 {
                out.push(format!(
                    "{pad}# [... {omitted} script/body lines omitted ...]"
                ));
            }
        }
        i = j;
    }
    Some(out.join("\n"))
}

#[cfg(feature = "code")]
fn has_error_markers(text: &str) -> bool {
    text.lines().any(is_important_line)
}

/// Link failing tests or compiler errors to their symbols in the project's Footnote Code graph (read-only).
#[cfg(feature = "code")]
fn resolve_code_links(cwd: &Path, digest: &str) -> String {
    let Ok(db) = crate::app::code_db(cwd) else {
        return String::new();
    };
    if !db.is_file() {
        return String::new();
    }
    let Ok(conn) =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return String::new();
    };

    static FILE_LINE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = FILE_LINE_RE
        .get_or_init(|| {
            Regex::new(r"([A-Za-z0-9_./\\-]+\.(?:rs|py|ts|tsx|js|jsx|go|java)):(\d+)").ok()
        })
        .as_ref();
    let Some(re) = re else {
        return String::new();
    };

    let mut links = Vec::new();
    let mut seen_syms: std::collections::HashSet<String> = std::collections::HashSet::new();

    let mut tried: std::collections::HashSet<(String, i64)> = std::collections::HashSet::new();
    // Equality on `files.path` uses its UNIQUE index; the graph stores `/` paths, a Windows-built one may hold `\`.
    let mut stmt = match conn.prepare(
        "SELECT s.name, s.kind, f.path, s.line,
                (SELECT count(DISTINCT r.caller_id) FROM refs r WHERE r.symbol_id = s.id AND r.caller_id != s.id)
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE f.path = ?1
           AND s.kind != 'module'
           AND s.line <= ?2
           AND (s.end_line IS NULL OR s.end_line >= ?2)
         ORDER BY s.line DESC LIMIT 1",
    ) {
        Ok(stmt) => stmt,
        Err(_) => return String::new(),
    };

    for cap in re.captures_iter(digest) {
        if links.len() >= 3 {
            break;
        }
        let raw_path = cap.get(1).map_or("", |m| m.as_str()).replace('\\', "/");
        let path = raw_path.trim_start_matches("./");
        let Ok(line) = cap.get(2).map_or("", |m| m.as_str()).parse::<i64>() else {
            continue;
        };
        // The same `path:line` seen again resolves to the same row (or none): query once.
        if !tried.insert((path.to_string(), line)) {
            continue;
        }
        let mut lookup = |p: &str| -> Option<(String, String, String, i64, i64)> {
            stmt.query_row(rusqlite::params![p, line], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .ok()
        };
        let row = lookup(path).or_else(|| {
            path.contains('/')
                .then(|| lookup(&path.replace('/', "\\")))
                .flatten()
        });
        if let Some((name, kind, fpath, sline, callers)) = row {
            let key = format!("{name}@{fpath}:{sline}");
            if seen_syms.insert(key) {
                links.push(format!(
                    "  {} ({}, {}:{}, {} callers) -> `footnote code {}`",
                    name,
                    kind,
                    fpath.replace('\\', "/"),
                    sline,
                    callers,
                    name
                ));
            }
        }
    }

    if links.is_empty() {
        String::new()
    } else {
        format!("code graph:\n{}", links.join("\n"))
    }
}

fn outputs_dir() -> Result<PathBuf> {
    let dir = crate::state::state_dir()?.join("outputs");
    crate::state::ensure_private_dir(&dir)?;
    Ok(dir)
}

pub(crate) fn store_raw_output(raw: &str) -> Result<String> {
    let dir = outputs_dir()?;
    prune_handles(&dir);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seed = format!("{now}:{}:{}", std::process::id(), raw.len());
    let mut hash_input = seed.into_bytes();
    hash_input.extend_from_slice(&raw.as_bytes()[..raw.len().min(4096)]);
    let digest = footnote_core::hash(&hash_input);
    let id = format!("h-{}", &digest[..12]);
    let target = dir.join(format!("{id}.txt"));
    let tmp = dir.join(format!(".{id}.{}.tmp", std::process::id()));
    fs::write(&tmp, raw.as_bytes()).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, &target).with_context(|| format!("persist {}", target.display()))?;
    Ok(id)
}

fn remove_handle(id: &str) {
    if let Ok(dir) = outputs_dir() {
        let _ = fs::remove_file(dir.join(format!("{id}.txt")));
    }
}

fn prune_handles(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(HANDLE_TTL_SECS))
        .unwrap_or(UNIX_EPOCH);
    let mut entries: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("txt") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        if mtime < cutoff {
            let _ = fs::remove_file(&path);
        } else {
            entries.push((mtime, path));
        }
    }
    if entries.len() > MAX_HANDLES {
        entries.sort_by_key(|(t, _)| *t);
        for (_, path) in &entries[..entries.len() - MAX_HANDLES] {
            let _ = fs::remove_file(path);
        }
    }
}

fn validate_handle_id(id: &str) -> Result<()> {
    let valid = (3..=32).contains(&id.len())
        && id.starts_with("h-")
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid {
        bail!("invalid output handle id `{id}` (expected `h-<hex>`)");
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct OutputQuery {
    pub id: String,
    pub grep: Option<String>,
    pub head: Option<usize>,
    pub tail: Option<usize>,
    pub lines: Option<String>,
    /// Search by error block, newest first (`--search`, #644); excludes the four slicing options above.
    pub search: Option<String>,
    /// Read `search` as a regular expression instead of a plain substring.
    pub regex: bool,
    /// Result blocks to skip, to read the next page of a search.
    pub skip: usize,
}

/// Read or search a stored full output handle (`footnote output <id>`).
pub fn output_cli(q: &OutputQuery) -> Result<Value> {
    validate_handle_id(&q.id)?;
    let path = outputs_dir()?.join(format!("{}.txt", q.id));
    if !path.is_file() {
        bail!(
            "output handle `{}` not found (expired, pruned, or not stored)",
            q.id
        );
    }
    if let Some(pat) = &q.search {
        let matcher = crate::run_search::Matcher::new(pat, q.regex)?;
        if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_STORE_BYTES as u64) {
            bail!(
                "output handle `{}` is over the 8 MiB store cap; use --grep with --tail",
                q.id
            );
        }
        let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let out = crate::run_search::search(&q.id, &text, &matcher, q.skip)?;
        log_lean_retrieve(&q.id, out["content"].as_str().map_or(0, str::len));
        return Ok(out);
    }
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();

    let mut selected: Vec<(usize, &str)> = all_lines
        .iter()
        .enumerate()
        .map(|(i, l)| (i + 1, *l))
        .collect();

    if let Some(range) = &q.lines {
        let (a, b) = parse_line_range(range)?;
        selected.retain(|(ln, _)| *ln >= a && *ln <= b);
    }

    if let Some(pat) = &q.grep {
        if let Ok(re) = Regex::new(pat) {
            selected.retain(|(_, l)| re.is_match(l));
        } else {
            let needle = pat.to_ascii_lowercase();
            selected.retain(|(_, l)| l.to_ascii_lowercase().contains(&needle));
        }
    }

    if let Some(n) = q.head {
        selected.truncate(n);
    } else if let Some(n) = q.tail
        && selected.len() > n
    {
        selected = selected.split_off(selected.len() - n);
    }

    let rendered = selected
        .iter()
        .map(|(ln, l)| format!("{ln}: {l}"))
        .collect::<Vec<_>>()
        .join("\n");

    log_lean_retrieve(&q.id, rendered.len());

    Ok(json!({
        "id": q.id,
        "total_lines": total_lines,
        "returned_lines": selected.len(),
        "content": rendered,
    }))
}

fn parse_line_range(spec: &str) -> Result<(usize, usize)> {
    let (a, b) = spec
        .split_once(':')
        .or_else(|| spec.split_once('-'))
        .with_context(|| format!("invalid --lines range `{spec}` (expected start:end)"))?;
    let start: usize = a.trim().parse().context("invalid start line")?;
    let end: usize = b.trim().parse().context("invalid end line")?;
    if start == 0 || end < start {
        bail!("invalid --lines range `{spec}` (1-based start <= end required)");
    }
    Ok((start, end))
}

fn log_lean_run(
    family: CommandFamily,
    before: usize,
    after: usize,
    handle: Option<&str>,
    exit_code: i32,
) {
    let row = json!({
        "t": footnote_core::now_ms(),
        "tool": "run",
        "family": family.as_str(),
        "before": before,
        "after": after,
        "stored": handle.is_some(),
        "handle": handle,
        "exit_code": exit_code,
    });
    crate::usage::append_lean_log(&row);
}

fn log_lean_retrieve(handle: &str, returned_bytes: usize) {
    let row = json!({
        "t": footnote_core::now_ms(),
        "tool": "output",
        "handle": handle,
        "miss": true,
        "before": 0,
        "after": returned_bytes,
    });
    crate::usage::append_lean_log(&row);
}

/// Handle a PreToolUse hook event from Claude Code, Codex or Antigravity:
/// rewrite eligible shell commands to `footnote run -- <cmd>` using each CLI's native wire format.
/// Returns `None` when the event is not a rewritable shell call (passthrough untouched).
#[cfg(any(feature = "memory", test))]
#[must_use]
pub fn pre_tool_use_hook(event: &Value) -> Option<Value> {
    let (agent, tool) = hook_agent_tool(event);
    match hook_decision(event, agent, tool).0 {
        HookDecision::Rewrite(output) => Some(output),
        _ => None,
    }
}

enum HookDecision {
    Rewrite(Value),
    Pass(&'static str),
    Error(&'static str),
}

fn hook_agent_tool(event: &Value) -> (&'static str, &str) {
    let agent = if event.get("toolCall").is_some()
        || event.get("conversationId").is_some()
        || event.get("hookEventName").is_some()
    {
        "antigravity"
    } else if event.get("turn_id").is_some() {
        "codex"
    } else {
        "claude-code"
    };
    let tool = event["tool_name"]
        .as_str()
        .or_else(|| event["toolName"].as_str())
        .or_else(|| event["toolCall"]["name"].as_str())
        .unwrap_or("");
    (agent, tool)
}

fn hook_decision(event: &Value, agent: &str, tool: &str) -> (HookDecision, Option<&'static str>) {
    use HookDecision::{Error, Pass, Rewrite};
    let ev_name = event["hook_event_name"]
        .as_str()
        .or_else(|| event["hookEventName"].as_str())
        .unwrap_or("");
    if !ev_name.is_empty() && ev_name != "PreToolUse" {
        return (Pass("wrong-event"), None);
    }
    #[cfg(feature = "code")]
    if tool == "Read" && agent != "antigravity" {
        return (
            outline_instead(event, agent)
                .or_else(|| crate::read_cap::cap_instead(event))
                .map_or(Pass("not-covered"), |reason| {
                    Rewrite(json!({"hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "permissionDecision": "deny",
                        "permissionDecisionReason": reason,
                    }}))
                }),
            None,
        );
    }
    if agent == "antigravity" {
        if is_agy_read_tool(tool) {
            let Some(input) = tool_input_object(event) else {
                return (Pass("not-covered"), None);
            };
            #[cfg(feature = "code")]
            if let Some(reason) =
                outline_instead(event, agent).or_else(|| crate::read_cap::cap_instead(event))
            {
                return (
                    Rewrite(json!({
                        "decision": "deny",
                        "reason": reason,
                    })),
                    None,
                );
            }
            if let Some(reason) = agy_reread_check_and_record(event, input) {
                return (
                    Rewrite(json!({
                        "decision": "deny",
                        "reason": reason,
                    })),
                    None,
                );
            }
            return (Pass("not-covered"), None);
        }
        if is_agy_edit_tool(tool) {
            if let Some(input) = tool_input_object(event) {
                agy_reread_invalidate(event, input);
            }
            return (Pass("not-covered"), None);
        }
        #[cfg(feature = "code")]
        if tool.eq_ignore_ascii_case("grep_search") {
            if let Some(reason) = agy_grep_guidance(event) {
                return (
                    Rewrite(json!({
                        "decision": "allow",
                        "reason": reason,
                    })),
                    None,
                );
            }
            return (Pass("not-covered"), None);
        }
    }
    if !SHELL_TOOLS
        .iter()
        .any(|name| tool.eq_ignore_ascii_case(name))
    {
        return (Pass("not-covered"), None);
    }
    // A Windows agent that reaches this Linux build through `wsl.exe` sends its Windows cwd; its command runs on
    // Windows, so a rewrite to `footnote run` would change what it means (#349).
    if cfg!(unix)
        && event_cwd(event)
            .and_then(Path::to_str)
            .is_some_and(is_windows_cwd)
    {
        return (Pass("windows-agent"), None);
    }
    if agent == "antigravity" {
        agy_reread_note_step(event);
    }
    let Some(input) = tool_input_object(event) else {
        return (Error("missing-input"), None);
    };
    let (cmd_key, cmd_str) = if let Some(s) = input.get("command").and_then(Value::as_str) {
        ("command", s)
    } else if let Some(s) = input.get("CommandLine").and_then(Value::as_str) {
        ("CommandLine", s)
    } else {
        return (Error("missing-command"), None);
    };
    if let Some(reason) = too_long_for_claude_windows_bash(cmd_str, agent, tool) {
        return (
            Rewrite(json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }})),
            logged_program(cmd_str),
        );
    }
    // Codex (#573) sends `turn_id`. It names its tool `Bash` but runs PowerShell on Windows, and its shell's PATH can
    // lack `footnote` even when this hook's has it, so it always gets the full path.
    let shell = shell_for_agent(agent, tool);
    let points = match rewrite_points(cmd_str, shell) {
        Ok(points) => points,
        Err(reason) => return (Pass(reason), logged_program(cmd_str)),
    };
    // #546 / #576: verified against codex-cli 0.174.0 (2026-12-09): Codex still rejects `PreToolUse` `updatedInput`
    // without `permissionDecision: "allow"` and rejects `permissionDecision: "ask"`, `PermissionRequest` fails closed on
    // `updatedInput`, and `PostToolUse` has no shell output replacement field. Emitting `allow` would bypass Codex's
    // approval prompts and execpolicy rules (for destructive and user-restricted commands alike), so Codex gets no rewrite.
    if agent == "codex" {
        return (
            Pass("codex-needs-allow"),
            logged_program(&cmd_str[points[0].0..]),
        );
    }
    let bin_cmd = match std::env::current_exe() {
        Ok(exe) if agent == "codex" || !footnote_on_path() => format_exe_for_shell(&exe, shell),
        _ => "footnote".to_string(),
    };
    let program = logged_program(&cmd_str[points[0].0..]);
    let rewritten = render_rewrite(cmd_str, &bin_cmd, points);
    if quoted_len(&rewritten) > REWRITE_MAX_LEN {
        return (Pass("too-long"), logged_program(cmd_str));
    }
    if agent == "antigravity" {
        // Antigravity PreToolUse contract: shallow merge into `toolCall.args` via `overwrite`. It treats a missing
        // `decision` as a deny, so every passthrough already answers `allow` (#546): the rewrite grants nothing extra.
        let mut overwrite = serde_json::Map::new();
        overwrite.insert(cmd_key.to_string(), json!(rewritten));
        return (
            Rewrite(json!({
                "decision": "allow",
                "overwrite": overwrite,
            })),
            program,
        );
    }
    // Claude Code (#546): `updatedInput` with no `permissionDecision`, so the user's allow/ask/deny rules and prompts
    // still decide on the rewritten command. An `allow` here would skip the prompt for `git push --force`, `gh pr merge`.
    let mut updated = input.clone();
    updated.insert(cmd_key.to_string(), json!(rewritten));
    (
        Rewrite(json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "updatedInput": updated,
            }
        })),
        program,
    )
}

const SHELL_TOOLS: &[&str] = &[
    "bash",
    "powershell",
    "shell",
    "run_command",
    "run_shell_command",
    "command",
    "terminal",
];

/// Canonical Antigravity edit tools intercepted across hook installers, cache invalidation, and telemetry.
pub(crate) const AGY_EDIT_TOOLS: &[&str] = &[
    "edit_file",
    "write_file",
    "write_to_file",
    "sed_file",
    "multi_edit",
    "replace_file_content",
    "multi_replace_file_content",
];

/// Canonical non-Antigravity edit tools normalized in lowercase for telemetry and hook guards.
const OTHER_EDIT_TOOLS: &[&str] = &["edit", "multiedit", "write", "apply_patch"];

/// Canonical Claude-compatible edit tools intercepted by memory hooks.
#[cfg(feature = "memory")]
pub(crate) const CLAUDE_EDIT_TOOLS: &[&str] = &["Edit", "MultiEdit", "Write"];

/// Join disjoint tool name groups into a single regex alternation matcher (`a|b|c`).
pub(crate) fn join_tool_matcher(groups: &[&[&str]]) -> String {
    let mut parts = Vec::new();
    for group in groups {
        parts.extend_from_slice(group);
    }
    parts.join("|")
}

/// Whether `tool` edits a workspace file in any supported agent harness.
#[cfg(feature = "memory")]
pub(crate) fn is_known_edit_tool(tool: &str) -> bool {
    is_agy_edit_tool(tool)
        || OTHER_EDIT_TOOLS
            .iter()
            .any(|known| tool.eq_ignore_ascii_case(known))
}

fn logged_program(command: &str) -> Option<&'static str> {
    const PROGRAMS: &[&str] = &[
        "git",
        "cargo",
        "rg",
        "grep",
        "ls",
        "find",
        "cat",
        "sort",
        "curl",
        "python",
        "python3",
        "py",
        "npm",
        "pnpm",
        "yarn",
        "bun",
        "docker",
        "kubectl",
        "gh",
        "uv",
        "pip",
        "go",
        "pytest",
        "ruff",
        "tsc",
        "eslint",
        "jest",
        "vitest",
        "footnote",
        "rtk",
        "get-childitem",
    ];
    let token = command
        .split_ascii_whitespace()
        .next()?
        .trim_matches(['"', '\'']);
    let name = token.rsplit(['/', '\\']).next()?;
    let stem = Path::new(name).file_stem()?.to_str()?;
    PROGRAMS
        .iter()
        .copied()
        .find(|name| stem.eq_ignore_ascii_case(name))
}

/// Lines and minimum size past which a whole-file Read of an indexed file returns its outline (#240, #405).
#[cfg(feature = "code")]
const OUTLINE_LINES: usize = 200;
/// Minimum byte size required before outlining files between 200 and 499 lines (#405).
#[cfg(feature = "code")]
const OUTLINE_MIN_BYTES: u64 = 6 * 1024;
/// Unconditional line threshold preserving existing >=500-line outline tests (#240).
#[cfg(feature = "code")]
const OUTLINE_UNCONDITIONAL_LINES: usize = 500;
/// Most outline entries listed; past it the agent still has offset and limit.
#[cfg(feature = "code")]
const OUTLINE_MAX: usize = 150;
/// Active step window for the Antigravity unchanged whole-file re-read guard (#569).
const AGY_REREAD_WINDOW_STEPS: u64 = 20;
/// Files larger than this are skipped by the re-read hash cache so the hook stays sub-millisecond.
const AGY_REREAD_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum cached file fingerprints retained per conversation.
const AGY_REREAD_MAX_ENTRIES: usize = 128;
/// Maximum conversation cache files retained under `<state>/lean-read-cache/`.
const AGY_REREAD_MAX_CONVS: usize = 64;
/// Expire idle conversation read caches after 24 hours.
const AGY_REREAD_TTL_SECS: u64 = 24 * 3600;

/// Extensions handled natively as binary/media by `Read` / `read_file` (never outline-blocked or re-read-blocked).
const EXEMPT_READ_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg", "pdf", "ipynb", "mp4", "webm", "mov",
    "mp3", "wav", "ogg", "flac", "zip", "gz", "tar", "wasm", "exe", "dll", "so", "dylib", "db",
    "sqlite", "sqlite3", "bin",
];

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct AgyReadCache {
    last_step: u64,
    entries: BTreeMap<String, AgyReadEntry>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct AgyReadEntry {
    step: u64,
    size: u64,
    mtime_ns: u64,
    content_hash: String,
}

fn tool_input_object(event: &Value) -> Option<&serde_json::Map<String, Value>> {
    event
        .get("tool_input")
        .or_else(|| event.get("toolInput"))
        .or_else(|| event.get("toolCall").and_then(|tc| tc.get("args")))
        .and_then(Value::as_object)
}

/// A cwd written the Windows way: `C:\`, `C:/`, a UNC path, or `//wsl.localhost/` and `//wsl$/` (#349).
fn is_windows_cwd(cwd: &str) -> bool {
    let b = cwd.as_bytes();
    let drive = b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && b.get(2).is_none_or(|c| matches!(c, b'\\' | b'/'));
    drive
        || cwd.starts_with(r"\\")
        || ["//wsl.localhost/", "//wsl$/"]
            .iter()
            .any(|p| cwd.len() >= p.len() && cwd[..p.len()].eq_ignore_ascii_case(p))
}

fn event_cwd(event: &Value) -> Option<&Path> {
    ["cwd", "workspaceRoot"]
        .into_iter()
        .filter_map(|k| event[k].as_str())
        .find(|s| !s.is_empty())
        .or_else(|| {
            event["workspacePaths"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(Path::new)
}

fn is_agy_read_tool(tool: &str) -> bool {
    tool.eq_ignore_ascii_case("read_file") || tool.eq_ignore_ascii_case("view_file")
}

fn is_agy_edit_tool(tool: &str) -> bool {
    AGY_EDIT_TOOLS
        .iter()
        .any(|known| tool.eq_ignore_ascii_case(known))
}

fn has_slice_args(input: &serde_json::Map<String, Value>) -> bool {
    [
        "offset",
        "limit",
        "StartLine",
        "EndLine",
        "ByteOffset",
        "start_line",
        "end_line",
    ]
    .iter()
    .any(|k| input.get(*k).is_some_and(|v| !v.is_null()))
}

fn extract_path_arg(
    event: &Value,
    input: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<(String, PathBuf)> {
    let raw = keys
        .iter()
        .filter_map(|k| input.get(*k).and_then(Value::as_str))
        .find(|s| !s.is_empty())?;
    let p = Path::new(raw);
    let resolved = if p.is_relative()
        && let Some(cwd) = event_cwd(event)
    {
        cwd.join(p)
    } else {
        p.to_path_buf()
    };
    Some((raw.to_string(), resolved))
}

fn is_exempt_read_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    EXEMPT_READ_EXTENSIONS.contains(&ext.as_str())
}

fn conversation_key(event: &Value) -> Option<&str> {
    ["conversationId", "sessionId", "session_id"]
        .iter()
        .filter_map(|k| event[*k].as_str())
        .find(|s| !s.is_empty())
}

fn canonical_path_hash(path: &Path) -> Option<String> {
    let canon = fs::canonicalize(path).ok().or_else(|| {
        let parent = fs::canonicalize(path.parent()?).ok()?;
        Some(parent.join(path.file_name()?))
    })?;
    let normalized = canon.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    let normalized = normalized.to_ascii_lowercase();
    Some(footnote_core::hash(normalized.as_bytes()))
}

fn reread_cache_file(state: &Path, conv_id: &str) -> PathBuf {
    let conv_hash = footnote_core::hash(conv_id.as_bytes());
    state
        .join("lean-read-cache")
        .join(format!("{}.json", &conv_hash[..16]))
}

fn load_reread_cache(path: &Path) -> AgyReadCache {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_reread_cache(dir: &Path, path: &Path, cache: &mut AgyReadCache) {
    if cache.entries.len() > AGY_REREAD_MAX_ENTRIES {
        let mut by_step: Vec<(u64, String)> = cache
            .entries
            .iter()
            .map(|(k, v)| (v.step, k.clone()))
            .collect();
        by_step.sort_by_key(|(step, _)| *step);
        let drop_n = cache.entries.len().saturating_sub(AGY_REREAD_MAX_ENTRIES);
        for (_, key) in by_step.into_iter().take(drop_n) {
            cache.entries.remove(&key);
        }
    }
    if crate::state::ensure_private_dir(dir).is_err() {
        return;
    }
    let Ok(body) = serde_json::to_string(cache) else {
        return;
    };
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
    if fs::write(&tmp, body).is_ok() {
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
        } else {
            prune_reread_cache_dir(dir);
        }
    }
}

fn prune_reread_cache_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let ttl = Duration::from_secs(AGY_REREAD_TTL_SECS);
    let mut kept: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        if now.duration_since(mtime).unwrap_or_default() > ttl {
            let _ = fs::remove_file(&p);
        } else {
            kept.push((mtime, p));
        }
    }
    if kept.len() > AGY_REREAD_MAX_CONVS {
        kept.sort_by_key(|(mtime, _)| *mtime);
        let drop_n = kept.len().saturating_sub(AGY_REREAD_MAX_CONVS);
        for (_, p) in kept.into_iter().take(drop_n) {
            let _ = fs::remove_file(p);
        }
    }
}

/// Unchanged whole-file re-read guard for Antigravity (#569).
///
/// Denies an identical full-file repeat read within `AGY_REREAD_WINDOW_STEPS` when `(canonical_path, size, mtime, sha256)`
/// matches the last full read in the same conversation. Always fails open on slices, images/binaries, edits, file changes,
/// expired step windows, missing metadata, or I/O errors.
fn agy_reread_check_and_record(
    event: &Value,
    input: &serde_json::Map<String, Value>,
) -> Option<String> {
    if has_slice_args(input) {
        return None;
    }
    let conv_id = conversation_key(event)?;
    let (display_path, file) =
        extract_path_arg(event, input, &["Path", "path", "file_path", "AbsolutePath"])?;
    if is_exempt_read_extension(&file) {
        return None;
    }
    let meta = fs::metadata(&file).ok().filter(fs::Metadata::is_file)?;
    let size = meta.len();
    if size > AGY_REREAD_MAX_BYTES {
        return None;
    }
    let mtime_ns = u64::try_from(
        meta.modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    )
    .ok()?;
    let bytes = fs::read(&file).ok()?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return None;
    }
    let content_hash = footnote_core::hash(&bytes);
    let path_key = canonical_path_hash(&file)?;
    let state = crate::state::state_dir().ok()?;
    let cache_path = reread_cache_file(&state, conv_id);
    let cache_dir = cache_path.parent()?;
    let mut cache = load_reread_cache(&cache_path);
    let current_step = event["stepIdx"]
        .as_u64()
        .unwrap_or_else(|| cache.last_step.saturating_add(1));

    if let Some(prev) = cache.entries.get(&path_key)
        && prev.size == size
        && prev.mtime_ns == mtime_ns
        && prev.content_hash == content_hash
        && current_step >= prev.step
        && current_step - prev.step <= AGY_REREAD_WINDOW_STEPS
    {
        let prev_step = prev.step;
        cache.last_step = cache.last_step.max(current_step);
        save_reread_cache(cache_dir, &cache_path, &mut cache);
        return Some(format!(
            "{display_path} is unchanged since step {prev_step} (same size and content hash). \
             Reuse the earlier read from context, or pass StartLine and EndLine for a specific range."
        ));
    }

    cache.last_step = cache.last_step.max(current_step);
    cache.entries.insert(
        path_key,
        AgyReadEntry {
            step: current_step,
            size,
            mtime_ns,
            content_hash,
        },
    );
    save_reread_cache(cache_dir, &cache_path, &mut cache);
    None
}

/// Immediately invalidate a file's cached read fingerprint when Antigravity edits or writes it (#569).
fn agy_reread_invalidate(event: &Value, input: &serde_json::Map<String, Value>) {
    let Some(conv_id) = conversation_key(event) else {
        return;
    };
    let Some((_, file)) = extract_path_arg(
        event,
        input,
        &["Path", "path", "TargetFile", "file_path", "AbsolutePath"],
    ) else {
        return;
    };
    let Some(path_key) = canonical_path_hash(&file) else {
        return;
    };
    let Ok(state) = crate::state::state_dir() else {
        return;
    };
    let cache_path = reread_cache_file(&state, conv_id);
    if !cache_path.exists() {
        return;
    }
    let Some(cache_dir) = cache_path.parent() else {
        return;
    };
    let mut cache = load_reread_cache(&cache_path);
    let removed = cache.entries.remove(&path_key).is_some();
    if let Some(step) = event["stepIdx"].as_u64() {
        cache.last_step = cache.last_step.max(step);
    }
    if removed {
        save_reread_cache(cache_dir, &cache_path, &mut cache);
    }
}

/// Advance the fallback step counter on intervening Antigravity tool calls when `stepIdx` is omitted.
fn agy_reread_note_step(event: &Value) {
    if event["stepIdx"].as_u64().is_some() {
        return;
    }
    let Some(conv_id) = conversation_key(event) else {
        return;
    };
    let Ok(state) = crate::state::state_dir() else {
        return;
    };
    let cache_path = reread_cache_file(&state, conv_id);
    if !cache_path.exists() {
        return;
    }
    let Some(cache_dir) = cache_path.parent() else {
        return;
    };
    let mut cache = load_reread_cache(&cache_path);
    cache.last_step = cache.last_step.saturating_add(1);
    save_reread_cache(cache_dir, &cache_path, &mut cache);
}

#[cfg(feature = "code")]
fn candidate_workspace_roots(event: &Value) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push = |p: &Path| {
        if !roots.iter().any(|existing| existing == p) {
            roots.push(p.to_path_buf());
        }
    };
    for key in ["cwd", "workspaceRoot"] {
        if let Some(s) = event[key].as_str().filter(|s| !s.is_empty()) {
            push(Path::new(s));
        }
    }
    if let Some(arr) = event["workspacePaths"].as_array() {
        for item in arr {
            if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                push(Path::new(s));
            }
        }
    }
    roots
}

#[cfg(feature = "code")]
fn find_indexed_root_for_file(event: &Value, file: &Path) -> Option<(PathBuf, PathBuf, String)> {
    let canon_file = fs::canonicalize(file).ok()?;
    for root in candidate_workspace_roots(event) {
        if let Ok(canon_root) = fs::canonicalize(&root)
            && let Ok(rel) = canon_file.strip_prefix(&canon_root)
            && let Ok(db) = crate::app::code_db(&root)
            && db.exists()
        {
            return Some((db, canon_root, rel.to_string_lossy().replace('\\', "/")));
        }
    }
    let mut cur = canon_file.parent();
    for _ in 0..8 {
        let Some(dir) = cur else { break };
        if let Ok(db) = crate::app::code_db(dir)
            && db.exists()
            && let Ok(rel) = canon_file.strip_prefix(dir)
        {
            return Some((
                db,
                dir.to_path_buf(),
                rel.to_string_lossy().replace('\\', "/"),
            ));
        }
        cur = dir.parent();
    }
    None
}

#[cfg(feature = "code")]
fn agy_grep_guidance(event: &Value) -> Option<String> {
    let has_index = candidate_workspace_roots(event)
        .into_iter()
        .any(|root| crate::app::code_db(&root).is_ok_and(|db| db.exists()));
    has_index.then(|| {
        "Footnote Code index is available for this workspace; prefer `footnote_code` (op: \"symbol\" / \"read\") \
         or `footnote grep` for symbol-aware matches."
            .to_string()
    })
}

/// Graph-first reads (#240, #65): a whole-file Claude Code `Read` or Antigravity `read_file`/`view_file` of a large file
/// the code graph indexed gets the file's outline instead, so the agent reads only the part it needs. Anything else
/// (a slice, a small or unindexed file) passes through.
#[cfg(feature = "code")]
fn format_outline_symbols(symbols: &[Value]) -> Option<String> {
    const OUTLINE_DENY_MAX_BYTES: usize = 1_400;
    let filtered: Vec<&Value> = symbols
        .iter()
        .filter(|s| {
            let name = s["name"].as_str().unwrap_or_default().trim();
            let kind = s["kind"].as_str().unwrap_or_default();
            !name.is_empty() && kind != "other"
        })
        .collect();
    if filtered.is_empty() {
        return None;
    }
    let footer_len = |kept_count: usize| -> usize {
        if filtered.len() > kept_count {
            format!("\n... {} more symbols", filtered.len() - kept_count).len()
        } else {
            0
        }
    };
    let mut list: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    for s in filtered.iter().take(OUTLINE_MAX) {
        let mut entry = format!(
            "{}-{} {} {}",
            s["lines"][0],
            s["lines"][1],
            s["kind"].as_str().unwrap_or_default(),
            s["name"].as_str().unwrap_or_default()
        );
        if list.is_empty() {
            let max_first = OUTLINE_DENY_MAX_BYTES.saturating_sub(footer_len(1));
            if entry.len() > max_first {
                let keep = entry.floor_char_boundary(max_first.saturating_sub(3));
                entry = format!("{}...", &entry[..keep]);
                if entry.len() > max_first {
                    entry.truncate(entry.floor_char_boundary(max_first));
                }
            }
            used_bytes = entry.len();
            list.push(entry);
            continue;
        }
        let next_count = list.len() + 1;
        let need = 1 + entry.len();
        if used_bytes + need + footer_len(next_count) > OUTLINE_DENY_MAX_BYTES {
            break;
        }
        used_bytes += need;
        list.push(entry);
    }
    if filtered.len() > list.len() {
        list.push(format!("... {} more symbols", filtered.len() - list.len()));
    }
    Some(list.join("\n"))
}

#[cfg(feature = "code")]
fn outline_instead(event: &Value, agent: &str) -> Option<String> {
    let input = tool_input_object(event)?;
    if has_slice_args(input) {
        return None;
    }
    let (_, file) = extract_path_arg(event, input, &["file_path", "Path", "path", "AbsolutePath"])?;
    if is_exempt_read_extension(&file) {
        return None;
    }
    let meta = fs::metadata(&file).ok().filter(fs::Metadata::is_file)?;
    // Every eligible shape needs at least `OUTLINE_LINES` newlines, so a file with fewer bytes than that cannot qualify:
    // skip the whole-file read on small files (#612).
    if meta.len() > AGY_REREAD_MAX_BYTES || meta.len() < OUTLINE_LINES as u64 {
        return None;
    }
    let lines = fs::read(&file)
        .ok()?
        .iter()
        .filter(|&&b| b == b'\n')
        .count();
    let is_md = file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"));
    // Antigravity locally allowlists `read_file` (~7ms, zero cloud safety review), so only block
    // >=500L code files or >=300L Markdown docs there; keep >=200L/6KB outline-first for other agents.
    let eligible = if agent == "antigravity" {
        lines >= OUTLINE_UNCONDITIONAL_LINES
            || (is_md && lines >= 300 && meta.len() >= OUTLINE_MIN_BYTES)
    } else {
        lines >= OUTLINE_UNCONDITIONAL_LINES
            || (lines >= OUTLINE_LINES && meta.len() >= OUTLINE_MIN_BYTES)
    };
    if !eligible {
        return None;
    }
    let (db, repo_root, rel) = find_indexed_root_for_file(event, &file)?;
    let formatted = if let Ok(v) = footnote_code::outline(&db, &rel)
        && let Some(symbols) = v["symbols"].as_array().filter(|s| !s.is_empty())
    {
        format_outline_symbols(symbols)?
    } else if is_md
        && lines >= 300
        && meta.len() >= OUTLINE_MIN_BYTES
        && let Some(headings) = footnote_code::markdown_outline_lines(&repo_root, &rel, OUTLINE_MAX)
    {
        let md_syms: Vec<Value> = headings
            .into_iter()
            .map(|(s, e, name)| json!({"lines": [s, e], "kind": "heading", "name": name}))
            .collect();
        format_outline_symbols(&md_syms)?
    } else {
        return None;
    };
    let hint = if agent == "antigravity" {
        "Read it again with StartLine and EndLine for the part you need (e.g. StartLine: 1, EndLine: 200)."
    } else {
        "Read it again with offset and limit for the part you need (limit 2000 reads it whole)."
    };
    Some(format!(
        "{rel} has {lines} lines, so Footnote gives its outline first (lines, kind, name):\n{formatted}\n{hint} Or batch slices via footnote_code(op=\"read\", target=[\"path:a-b\",...])."
    ))
}

/// Standalone `footnote hook lean` entrypoint: fast, SQLite-free PreToolUse command rewriter.
/// Never fails closed against the user's shell; any parse or I/O error passes through silently.
pub fn run_lean_hook() {
    const MAX_HOOK_EVENT: u64 = 2 * 1024 * 1024;
    let state = crate::state::state_dir().ok();
    let settings = state
        .as_deref()
        .and_then(|state| footnote_core::config::product_settings(state, "usage").ok());
    let allowed = |key: &str| {
        settings
            .as_ref()
            .and_then(|v| v[key].as_bool())
            .unwrap_or(true)
    };
    let log = |agent, tool, program, decision: &HookDecision| {
        if allowed("lean_log")
            && let Some(state) = &state
        {
            log_hook_decision(state, agent, tool, program, decision);
        }
    };

    let mut raw = String::new();
    if std::io::stdin()
        .take(MAX_HOOK_EVENT + 1)
        .read_to_string(&mut raw)
        .is_err()
    {
        log("unknown", "", None, &HookDecision::Error("read-error"));
        return;
    }
    if raw.len() as u64 > MAX_HOOK_EVENT {
        log("unknown", "", None, &HookDecision::Error("too-large"));
        return;
    }
    let event = match serde_json::from_str::<Value>(&raw) {
        Ok(event) if event.is_object() => event,
        _ => {
            log("unknown", "", None, &HookDecision::Error("invalid-event"));
            return;
        }
    };
    let (agent, tool) = hook_agent_tool(&event);
    let (decision, program) = if allowed("lean_enabled") {
        hook_decision(&event, agent, tool)
    } else {
        (HookDecision::Pass("disabled"), None)
    };
    log(agent, tool, program, &decision);

    if let HookDecision::Rewrite(out) = decision {
        println!("{out}");
    } else if agent == "antigravity" {
        // Antigravity PreToolUse requires an explicit `decision`; `{}` denies the tool call.
        println!("{{\"decision\":\"allow\"}}");
    }
}

pub(crate) const LEAN_HOOK_LOG: &str = "lean-hooks.jsonl";

fn log_hook_decision(
    state: &Path,
    agent: &str,
    tool: &str,
    program: Option<&str>,
    decision: &HookDecision,
) {
    let dir = state.join("usage");
    let path = dir.join(LEAN_HOOK_LOG);
    let open = || fs::OpenOptions::new().create(true).append(true).open(&path);
    let mut file = match open() {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let Ok(file) = crate::state::ensure_private_dir(&dir).and_then(|()| Ok(open()?)) else {
                return;
            };
            file
        }
        Err(_) => return,
    };
    if file
        .metadata()
        .is_ok_and(|m| m.len() >= footnote_core::state::LOG_CAP)
    {
        drop(file);
        let _ = fs::rename(&path, path.with_extension("jsonl.old"));
        let Ok(next) = open() else { return };
        file = next;
    }
    // Tool names can come from plugins. Persist only the fixed vocabulary.
    let tool = SHELL_TOOLS
        .iter()
        .copied()
        .chain(["read", "read_file", "view_file", "grep_search"])
        .chain(AGY_EDIT_TOOLS.iter().copied())
        .chain(OTHER_EDIT_TOOLS.iter().copied())
        .find(|known| tool.eq_ignore_ascii_case(known))
        .unwrap_or("other");
    let (decision, reason) = match decision {
        HookDecision::Rewrite(_) => ("rewrite", None),
        HookDecision::Pass(reason) => ("pass", Some(*reason)),
        HookDecision::Error(reason) => ("error", Some(*reason)),
    };
    let row = json!({
        "t": footnote_core::audit::now_ms(),
        "agent": agent, "tool": tool, "program": program,
        "decision": decision, "reason": reason,
    });
    let mut line = row.to_string();
    line.push('\n');
    // One `write` for the whole row: on a file opened with `append`, another hook's row cannot land inside it, as it could
    // between the calls of `write_all`. Telemetry never fails a hook, so the result is dropped. A short write happens only
    // when the disk or quota is full, where the next write fails as well; the reader skips the partial line it leaves.
    let _ = file.write(line.as_bytes());
}

#[cfg(test)]
mod tests {
    #[cfg(all(feature = "memory", feature = "code"))]
    #[test]
    fn read_only_test_and_lint_runs_skip_code_sync_but_fixers_do_not() {
        for ok in [
            "python -m unittest discover tests",
            "pytest -q",
            "ruff check src",
            "mypy src",
            "flake8 .",
            "cargo test",
            "cargo clippy --all-targets",
            "cargo check --workspace",
            "python tools/lint_check.py",
        ] {
            assert!(is_read_only_shell_command(ok), "{ok}");
        }
        for bad in [
            "cargo fmt",
            "ruff format .",
            "ruff check --fix .",
            "cargo clippy --fix --allow-dirty",
            "pytest > log.txt",
            "python tools/lint_check.py --fix",
            "python -m pip install x",
            "cargo test; cargo fmt",
        ] {
            assert!(!is_read_only_shell_command(bad), "{bad}");
        }
    }

    #[cfg(feature = "code")]
    #[test]
    fn small_whole_file_read_skips_outline_without_reading_it() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("tiny.rs");
        std::fs::write(&f, "fn a() {}\n").unwrap();
        let event = json!({"tool_name": "Read", "tool_input": {"file_path": f}});
        assert!(outline_instead(&event, "claude-code").is_none());
    }

    use super::*;

    /// #540: the estimate and the final footer come from one formatter, so a stored footer with the placeholder
    /// handle is as long as the real one (handles are `h-` plus 12 hex digits).
    #[test]
    fn build_footer_variants_and_placeholder_parity() {
        let fam = CommandFamily::CargoTest;
        let stored = build_footer(fam, 1000, 100, Some("h-abcdef012345"), false, false);
        assert_eq!(
            stored,
            "\n[footnote: cargo-test 1000B -> 100B (-90%) | full: footnote output h-abcdef012345 [--grep|--search pat]]\n"
        );
        let provisional = build_footer(fam, 1000, 100, Some(PLACEHOLDER_HANDLE), false, false);
        assert_eq!(provisional.len(), stored.len());

        assert_eq!(
            build_footer(fam, 1000, 100, None, false, true),
            "\n[footnote: cargo-test 1000B -> 100B (-90%) | full output not stored: potential credentials detected]\n"
        );
        assert_eq!(
            build_footer(fam, 1000, 100, None, false, false),
            "\n[footnote: cargo-test 1000B -> 100B (-90%)]\n"
        );
        assert_eq!(
            build_footer(fam, 1000, 100, Some("h-abcdef012345"), true, false),
            "\n"
        );
        assert_eq!(
            build_footer(fam, 0, 0, None, false, false),
            "
[footnote: cargo-test 0B -> 0B (-0%)]
"
        );
    }

    #[test]
    fn decide_keeps_raw_unless_footer_saves_bytes() {
        let fam = CommandFamily::CargoTest;
        let body = "x".repeat(300);
        let padded = format!(
            "{body}

"
        );
        assert_eq!(
            decide(fam, 1000, &padded, true, false, false),
            Outcome::Filtered(body.clone())
        );
        // The smallest raw size that saves bytes: one byte less passes through raw.
        let first = (301..2000)
            .find(|&raw| decide(fam, raw, &body, true, false, false) != Outcome::Raw)
            .expect("a raw size that saves bytes");
        let footer = build_footer(fam, first, 300, Some(PLACEHOLDER_HANDLE), false, false);
        assert_eq!(300 + footer.len() + 1, first);
        assert_eq!(
            decide(fam, first - 1, &body, true, false, false),
            Outcome::Raw
        );
        // No footer: only the newline counts.
        assert_eq!(decide(fam, 301, &body, true, true, false), Outcome::Raw);
        assert_eq!(
            decide(fam, 302, &body, true, true, false),
            Outcome::Filtered(body)
        );
    }

    /// #345: a quote in an argument without whitespace (`grep -n '"discover' f`) reached MSYS programs such as Git's
    /// grep unquoted, so they swallowed the next arguments into the pattern, then scanned `.` or waited on stdin.
    /// Batch programs keep Rust's own argument escaping, the only one safe for `cmd.exe`.
    #[cfg(windows)]
    #[test]
    fn batch_programs_keep_rust_escaping() {
        assert!(is_batch(std::ffi::OsStr::new(r"C:\node\npm.CMD")));
        assert!(is_batch(std::ffi::OsStr::new("build.bat")));
        assert!(!is_batch(std::ffi::OsStr::new(r"C:\Git\usr\bin\grep.exe")));
        assert!(!is_batch(std::ffi::OsStr::new("grep")));
    }

    #[cfg(windows)]
    #[test]
    fn quote_in_a_bare_argument_does_not_swallow_the_next_argument() {
        let program = resolve_program("grep");
        if !Path::new(&program).is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("y.txt"),
            "\"zzqq
plain
",
        )
        .unwrap();
        // `-r` with a directory: a swallowed directory would make grep scan the current folder instead of hanging on stdin.
        let cmd = vec![
            "grep".to_string(),
            "-rn".to_string(),
            "\"zzqq".to_string(),
            dir.path().to_string_lossy().into_owned(),
        ];
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(spawn_and_capture(&cmd, false, false));
        });
        let (out, code, _) = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("grep hung: the quote swallowed the file argument")
            .unwrap();
        assert_eq!(code, 0);
        assert!(out.unwrap().contains("y.txt:1:\"zzqq"));
    }

    /// #350: `echo a | footnote run --stdin --family listing` has no command, and used to panic on `command[1..]`.
    #[test]
    fn listing_family_without_a_command_does_not_panic() {
        assert!(!listing_shows_time(CommandFamily::Listing, &[]));
        let ls_t: Vec<String> = ["ls", "-lt"].map(String::from).into();
        assert!(listing_shows_time(CommandFamily::Listing, &ls_t));
    }

    #[test]
    fn git_log_compaction_keeps_utf8_commit_tokens_whole() {
        let output = super::filter_git_log("commit ééé€\n\n    Example subject\n");
        assert!(output.starts_with("ééé "), "{output}");
        assert!(output.contains("Example subject"), "{output}");
    }

    /// #679: a node test file that fails on load keeps the error that says why, not only `'test failed'`.
    #[test]
    fn node_test_keeps_the_error_header_of_a_file_that_failed_to_load() {
        let raw = "node:internal/modules/package_json_reader:343\n  throw new ERR_MODULE_NOT_FOUND(packageName);\n\n\
            Error [ERR_MODULE_NOT_FOUND]: Cannot find package '@tauri-apps/api' imported from src/data.js\n    \
            at Object.getPackageJSONURL (node:internal/modules/package_json_reader:343:9)\n\
            ✖ src\\grid.test.js (41.6ms)\n✔ groups by language (4.8ms)\nℹ tests 2\nℹ pass 1\nℹ fail 1\n";
        let out = filter_test_runner(raw);
        assert!(
            out.contains("Error [ERR_MODULE_NOT_FOUND]: Cannot find package '@tauri-apps/api'"),
            "{out}"
        );
        assert!(!out.contains("getPackageJSONURL"), "{out}");
        let py = filter_test_runner(
            "ModuleNotFoundError: No module named 'yaml'\nError handling is fine\n",
        );
        assert!(
            py.contains("ModuleNotFoundError: No module named 'yaml'"),
            "{py}"
        );
    }

    /// #543: a `go test` package that does not compile keeps its compiler errors, not only `FAIL<TAB>pkg [build failed]`.
    #[test]
    fn go_test_build_failure_keeps_the_compiler_errors() {
        let raw = "ok  \texample.com/a\t0.012s\nok  \texample.com/b\t0.015s\nok  \texample.com/c\t0.011s\n\
            # example.com/d [example.com/d.test]\n\
            ./d_test.go:5:2: undefined: foo\n\
            ./d_test.go:9:14: cannot use x (variable of type int) as string value\n\
            FAIL\texample.com/d [build failed]\nFAIL\n";
        assert!(raw.len() > TEST_RUNNER_PASSTHROUGH_BYTES);
        let out = filter_test_runner(raw);
        for want in [
            "# example.com/d [example.com/d.test]",
            "./d_test.go:5:2: undefined: foo",
            "./d_test.go:9:14: cannot use x",
            "FAIL\texample.com/d [build failed]",
        ] {
            assert!(out.contains(want), "{want} missing from {out}");
        }
        assert!(!out.contains("example.com/a"), "{out}");
        // A timeout prints `panic:` with no `--- FAIL:` block before it.
        let timeout = format!(
            "{}panic: test timed out after 10m0s\n\trunning tests:\nFAIL\texample.com/e\t600.003s\n",
            "ok  \texample.com/a\t0.012s\n".repeat(8)
        );
        let out = filter_test_runner(&timeout);
        assert!(out.contains("panic: test timed out after 10m0s"), "{out}");
        // Passing tests with their own log lines stay out, and the all-passing shortcut is unchanged.
        let passing = "=== RUN   TestA\n    a_test.go:12: logged\n--- PASS: TestA (0.00s)\nPASS\nok  \texample.com/a\t0.012s\n"
            .repeat(3);
        assert_eq!(filter_test_runner(&passing), "tests: ok");
    }

    /// #303: a heredoc is never rewritten, and a rewrite never brings a command close to the length at which Claude
    /// Code on Windows fails it.
    #[test]
    fn heredocs_and_long_commands_pass_through_unchanged() {
        for cmd in [
            "cat <<'EOF'\nhello $x 'q' \"r\"\nEOF",
            "cd x && cat > notes.md <<'EOF'\nit's `here`\nEOF\ngit status",
            "git commit -qm \"$(cat <<'EOF'\nfix: x\n\nbody\nEOF\n)\" && git push",
            "python - <<\"PY\"\nprint('a')\nPY",
        ] {
            assert_eq!(rewrite_command(cmd), None, "{cmd}");
        }
        let near_limit = format!("echo '{}' && git status", "x".repeat(6_960));
        assert!(quoted_len(&near_limit) <= REWRITE_MAX_LEN);
        assert_eq!(
            rewrite_command(&near_limit),
            None,
            "the rewrite would cross {REWRITE_MAX_LEN}"
        );
        let short = format!("echo '{}' && git status", "x".repeat(100));
        assert!(rewrite_command(&short).is_some());
    }

    /// #303: a Bash command too long for Claude Code on Windows is refused with a reason that names the cause, since
    /// bash would only report an unmatched quote. Other agents and platforms run it as sent.
    #[test]
    fn claude_windows_bash_refuses_a_command_over_the_length_limit() {
        let long = format!("cat > f.txt <<'EOF'\n{}\nEOF", "line\n".repeat(1_700));
        let event = |extra: Value| {
            let mut e = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
                "tool_input": {"command": long}, "session_id": "s"});
            e.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            e
        };
        let claude = pre_tool_use_hook(&event(json!({})));
        if cfg!(windows) {
            let out = claude.expect("refused");
            assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
            let reason = out["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap();
            assert!(
                reason.contains("7,800") && reason.contains("Write tool"),
                "{reason}"
            );
        } else {
            assert!(claude.is_none());
        }
        assert!(pre_tool_use_hook(&event(json!({"turn_id": "t"}))).is_none());
        let short = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
            "tool_input": {"command": "cat > f.txt <<'EOF'\nx\nEOF"}, "session_id": "s"});
        assert!(pre_tool_use_hook(&short).is_none());
    }

    #[cfg(unix)]
    fn shell_event(tool: &str, command: &str, cwd: &str) -> Value {
        json!({"hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": {"command": command},
            "cwd": cwd, "session_id": "s"})
    }

    /// #349: a Windows agent that reaches the Linux build through `wsl.exe` sends its Windows cwd. Its command never
    /// runs in WSL, so the rewrite is skipped and logged as `windows-agent`; a Linux cwd still rewrites.
    #[cfg(unix)]
    #[test]
    fn windows_agent_cwd_is_never_rewritten_on_unix() {
        for (tool, cwd) in [
            ("PowerShell", r"\\wsl.localhost\Ubuntu\home\u\repo"),
            ("PowerShell", "//wsl.localhost/Ubuntu/home/u/repo"),
            ("Bash", r"C:\work\repo"),
            ("Bash", "D:/work/repo"),
        ] {
            let event = shell_event(tool, "git status", cwd);
            let (agent, tool) = hook_agent_tool(&event);
            let (decision, _) = hook_decision(&event, agent, tool);
            assert!(
                matches!(decision, HookDecision::Pass("windows-agent")),
                "{tool} {cwd}"
            );
            assert!(pre_tool_use_hook(&event).is_none(), "{tool} {cwd}");
        }
        let dir = tempfile::tempdir().unwrap();
        log_hook_decision(
            dir.path(),
            "claude-code",
            "PowerShell",
            Some("git"),
            &HookDecision::Pass("windows-agent"),
        );
        let row: Value = serde_json::from_str(
            fs::read_to_string(dir.path().join("usage").join(LEAN_HOOK_LOG))
                .unwrap()
                .trim(),
        )
        .unwrap();
        assert_eq!(
            (row["decision"].as_str(), row["reason"].as_str()),
            (Some("pass"), Some("windows-agent"))
        );
        let linux = shell_event("Bash", "git status", "/home/u/repo");
        assert!(pre_tool_use_hook(&linux).is_some());
    }

    /// #349: a tool named PowerShell runs PowerShell on every OS, so `ls` (an alias of Get-ChildItem) is not rewritten.
    #[test]
    fn powershell_tool_means_powershell_everywhere() {
        assert!(matches!(
            shell_for_agent("claude-code", "PowerShell"),
            Shell::PowerShell
        ));
        assert!(!would_rewrite("ls", "claude-code", "PowerShell"));
    }

    #[test]
    fn windows_cwd_forms() {
        for cwd in [
            r"C:\x",
            "c:/x",
            "C:",
            r"\\wsl.localhost\Ubuntu",
            r"\\server\share",
            "//wsl.localhost/Ubuntu/x",
            "//wsl$/Ubuntu",
        ] {
            assert!(is_windows_cwd(cwd), "{cwd}");
        }
        for cwd in ["/home/u", "relative/C:", "", "C", "//etc"] {
            assert!(!is_windows_cwd(cwd), "{cwd}");
        }
    }

    #[test]
    fn log_hook_decision_attributes_all_agy_edit_tools_not_other() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            ("edit_file", "edit_file"),
            ("write_file", "write_file"),
            ("write_to_file", "write_to_file"),
            ("Write_To_File", "write_to_file"),
            ("sed_file", "sed_file"),
            ("multi_edit", "multi_edit"),
            ("replace_file_content", "replace_file_content"),
            ("multi_replace_file_content", "multi_replace_file_content"),
            ("Edit", "edit"),
            ("edit", "edit"),
            ("MultiEdit", "multiedit"),
            ("Write", "write"),
            ("apply_patch", "apply_patch"),
            ("Apply_Patch", "apply_patch"),
        ];
        for (input_tool, expected_tool) in cases {
            log_hook_decision(
                dir.path(),
                "antigravity",
                input_tool,
                None,
                &HookDecision::Pass("edit-allow"),
            );
            let log = fs::read_to_string(dir.path().join("usage").join(LEAN_HOOK_LOG)).unwrap();
            let last: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
            assert_eq!(last["tool"].as_str(), Some(expected_tool), "{input_tool}");
            assert_ne!(last["tool"].as_str(), Some("other"), "{input_tool}");
        }
    }

    /// Git Bash on Windows (not WSL's `bash.exe` in System32), `bash` elsewhere; `None` when there is none.
    fn test_bash() -> Option<PathBuf> {
        let bash = if cfg!(windows) {
            PathBuf::from("C:/Program Files/Git/bin/bash.exe")
        } else {
            PathBuf::from("bash")
        };
        Command::new(&bash)
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|_| bash)
    }

    /// #303: a rewritten Claude Code Bash command still parses, and runs like the original. `fnrun` stands in for
    /// `footnote run`, running what follows `--` unchanged, so only the shell syntax around it is under test.
    #[test]
    fn rewritten_bash_commands_parse_and_run_like_the_original() {
        let Some(bash) = test_bash() else {
            eprintln!("skipped: no bash");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        let run = |script: &str, check_only: bool| {
            let script = format!(
                "fnrun() {{ while [ \"$1\" != -- ]; do shift; done; shift; \"$@\"; }}\n{script}"
            );
            let mut cmd = Command::new(&bash);
            if check_only {
                cmd.arg("-n");
            }
            let out = cmd
                .args(["-c", &script])
                .current_dir(dir.path())
                .env("LC_ALL", "C")
                .output()
                .unwrap();
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        let cases = [
            "ls",
            "ls -1 | head -1",
            "ls -1 2>/dev/null | tail -1",
            "ls # what's here? `x` $(y)",
            "# list it's files\nls -1",
            "ls \\\n  -1",
            "ls -1\nfind . -name 'a*'",
            "echo $'it\\'s' && ls -1",
            "X='a b' ls -1 && echo \"say \\\"hi\\\" $X\"",
            "for f in a b; do ls $f.txt; done",
            "if ls a.txt; then echo yes; else echo no; fi",
            "time ls -1 2>&1 | head -2",
            "ls -1 nope 2>&1 || echo \"missing: it's fine\"",
            "ls -1 &&\n  find . -name \"*.txt\" -newer nope 2>/dev/null; echo done",
            "cat <<'EOF'\nhello $HOME 'q' `x`\nEOF",
            "cat <<'EOF' && ls -1\nbody\nEOF",
            "git commit -m \"$(cat <<'EOF'\nfix: x\nEOF\n)\" 2>/dev/null; echo after",
        ];
        let mut rewritten = 0;
        for cmd in cases {
            let Some(new) = rewrite_command_in(cmd, "fnrun", Shell::Posix) else {
                continue;
            };
            rewritten += 1;
            let (code, _, err) = run(&new, true);
            assert_eq!(code, Some(0), "{new:?} does not parse: {err}");
            let (want_code, want_out, _) = run(cmd, false);
            let (got_code, got_out, err) = run(&new, false);
            assert_eq!(
                (got_code, &got_out),
                (want_code, &want_out),
                "{cmd:?} became {new:?}: {err}"
            );
        }
        assert!(rewritten >= 12, "only {rewritten} cases were rewritten");
    }

    /// #546 / #576: a rewrite must not answer `allow`, or the host skips the prompt it would show for consequential
    /// or policy-gated commands. Claude Code gets `updatedInput` with no decision; Codex (verified on 0.174.0) requires
    /// `permissionDecision: "allow"` for `updatedInput`, so it is left alone on destructive and normal commands alike.
    #[test]
    fn rewrite_never_grants_permission() {
        let make_event = |cmd: &str, extra: Value| {
            let mut e = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
                "tool_input": {"command": cmd}, "session_id": "s"});
            e.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            e
        };
        for cmd in [
            "git push --force origin main",
            "gh pr merge 12 --squash",
            "make deploy",
            "git status",
            "git diff",
            "rg TODO src",
            "cargo test",
        ] {
            let claude = pre_tool_use_hook(&make_event(cmd, json!({})))
                .unwrap_or_else(|| panic!("{cmd:?} should be rewritten for Claude Code"));
            let out = &claude["hookSpecificOutput"];
            assert!(
                out["updatedInput"]["command"]
                    .as_str()
                    .unwrap()
                    .contains("run -- "),
                "{cmd:?}: {claude}"
            );
            assert!(out.get("permissionDecision").is_none(), "{cmd:?}: {claude}");
            assert!(
                pre_tool_use_hook(&make_event(cmd, json!({"turn_id": "t"}))).is_none(),
                "{cmd:?}: Codex cannot rewrite without allow"
            );
        }
        // Non-rewritten destructive commands must also never receive `allow` on either host.
        for cmd in ["rm -rf target", "rm -rf /tmp/example"] {
            for extra in [json!({}), json!({"turn_id": "t"})] {
                let out = pre_tool_use_hook(&make_event(cmd, extra));
                assert!(
                    out.is_none(),
                    "{cmd:?}: destructive command must not be rewritten or allowed: {out:?}"
                );
            }
        }
    }

    /// #573: Codex's shell may not have `footnote` on PATH. #546: Codex now gets no rewrite at all (it needs `allow`).
    #[test]
    fn codex_is_left_alone() {
        let event = |extra: Value| {
            let mut e = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
                "tool_input": {"command": "git log -3"}, "session_id": "s"});
            e.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            e
        };
        assert!(pre_tool_use_hook(&event(json!({"turn_id": "t"}))).is_none());
        let claude = pre_tool_use_hook(&event(json!({}))).unwrap();
        assert!(
            claude["hookSpecificOutput"]["updatedInput"]["command"]
                .as_str()
                .unwrap()
                .ends_with("run -- git log -3")
        );
        assert_eq!(
            format_exe_for_shell(
                Path::new("C:/Program Files/footnote/footnote.exe"),
                Shell::PowerShell
            ),
            "& \"C:/Program Files/footnote/footnote.exe\""
        );
    }

    #[test]
    fn classifies_all_five_core_families() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(
            classify_command(&v("cargo test --workspace")),
            CommandFamily::CargoTest
        );
        assert_eq!(
            classify_command(&v("cargo clippy --all-targets")),
            CommandFamily::CargoBuild
        );
        assert_eq!(classify_command(&v("pytest -q")), CommandFamily::TestRunner);
        assert_eq!(
            classify_command(&v("node --test a.test.js")),
            CommandFamily::TestRunner
        );
        assert_eq!(classify_command(&v("git status")), CommandFamily::Git);
        assert_eq!(classify_command(&v("git diff")), CommandFamily::Git);
        assert_eq!(classify_command(&v("rg TODO src")), CommandFamily::Search);
        assert_eq!(classify_command(&v("git grep foo")), CommandFamily::Search);
        assert_eq!(classify_command(&v("ruff check .")), CommandFamily::Linter);
        assert_eq!(classify_command(&v("tsc --noEmit")), CommandFamily::Linter);
    }

    #[test]
    fn rewrite_command_skips_pipes_redirects_chains_and_footnote() {
        assert_eq!(
            rewrite_command("cargo test --workspace").as_deref(),
            Some("footnote run -- cargo test --workspace")
        );
        assert_eq!(
            rewrite_command("git status").as_deref(),
            Some("footnote run -- git status")
        );
        assert_eq!(rewrite_command("rg foo src | sort"), None);
        assert_eq!(rewrite_command("cargo test > out.txt"), None);
        assert_eq!(rewrite_command("footnote run -- cargo test"), None);
        assert_eq!(rewrite_command("rtk cargo test"), None);
        assert_eq!(rewrite_command("echo $(whoami)"), None);
        assert_eq!(rewrite_command("env"), None);
    }

    /// #565: agents send compound lines; each filtered part is wrapped and every other byte is kept.
    #[test]
    fn rewrite_command_wraps_each_filtered_part_of_a_compound_line() {
        let cases: &[(&str, Option<&str>)] = &[
            // Bash, as Claude Code writes it.
            (
                "cd D:/x && cargo test --test mcp 2>&1 | head -40",
                Some("cd D:/x && footnote run -- cargo test --test mcp 2>&1 | head -40"),
            ),
            (
                "git status && git diff",
                Some("footnote run -- git status && footnote run -- git diff"),
            ),
            (
                "cargo fmt --check && cargo test --test lean_d2 && git status -s",
                Some(
                    "footnote run -- cargo fmt --check && footnote run -- cargo test --test lean_d2 && footnote run -- git status -s",
                ),
            ),
            (
                "rg -n \"fn tag\" crates | head -20",
                Some("footnote run -- rg -n \"fn tag\" crates | head -20"),
            ),
            (
                "RUST_LOG=debug cargo test",
                Some("RUST_LOG=debug footnote run -- cargo test"),
            ),
            (
                "cargo test 2>&1 || echo failed",
                Some("footnote run -- cargo test 2>&1 || echo failed"),
            ),
            // PowerShell, as Antigravity and Codex write it.
            (
                "Set-Location D:\\x; rg -n foo src",
                Some("Set-Location D:\\x; footnote run -- rg -n foo src"),
            ),
            (
                "$env:RUSTC_WRAPPER = ''\ncargo fmt --all &&\ncargo test --test mcp",
                Some(
                    "$env:RUSTC_WRAPPER = ''\nfootnote run -- cargo fmt --all &&\nfootnote run -- cargo test --test mcp",
                ),
            ),
            (
                "git diff --stat | Select-Object -First 20",
                Some("footnote run -- git diff --stat | Select-Object -First 20"),
            ),
            (
                "Write-Host \"=== a; b ===\"; git log --oneline -3",
                Some("Write-Host \"=== a; b ===\"; footnote run -- git log --oneline -3"),
            ),
            // Separators inside quotes and comments are not separators.
            ("echo \"a && cargo test\"", None),
            (
                "git commit -m \"a && cargo test\"",
                Some("footnote run -- git commit -m \"a && cargo test\""),
            ),
            ("echo 'x; cargo test'", None),
            ("# cargo test; git status\necho hi", None),
            // Output that goes somewhere a filter would change is left alone.
            ("cargo test | grep FAILED", None),
            (
                "git diff > patch.txt && git status",
                Some("git diff > patch.txt && footnote run -- git status"),
            ),
            ("cargo test >&2", None),
            ("cargo test &> log.txt", None),
            ("git log | wc -l", None),
            // `footnote run` ends with a note line, which `tail` and `-Last` would return instead of the program's.
            (
                "cargo test 2>&1 | tail -5",
                Some("footnote run --no-footer -- cargo test 2>&1 | tail -5"),
            ),
            (
                "git log --oneline | Select-Object -Last 3",
                Some("footnote run --no-footer -- git log --oneline | Select-Object -Last 3"),
            ),
            ("cargo test 2>&1 | tail -n +5", None),
            ("cargo test 2>&1 | tail -f", None),
            // Global options before the subcommand.
            (
                "git -C D:/x status --short",
                Some("footnote run -- git -C D:/x status --short"),
            ),
            (
                "cargo +nightly test -p core",
                Some("footnote run -- cargo +nightly test -p core"),
            ),
            (
                "git -C D:/x fetch -q origin",
                Some("footnote run -- git -C D:/x fetch -q origin"),
            ),
            // Stderr sent elsewhere stays out of the filtered output and goes where the agent sent it.
            (
                "git diff --nope 2>/dev/null && echo ok",
                Some("footnote run --raw-stderr -- git diff --nope 2>/dev/null && echo ok"),
            ),
            (
                "git status 2>$null",
                Some("footnote run --raw-stderr -- git status 2>$null"),
            ),
            (
                "ls docs 2>/dev/null | tail -3",
                Some("footnote run --no-footer --raw-stderr -- ls docs 2>/dev/null | tail -3"),
            ),
            // A part with a group is left alone; the parts around it are still rewritten.
            (
                "cd x && cargo build; echo \"$?\" && (cd y && cargo test); git status",
                Some(
                    "cd x && footnote run -- cargo build; echo \"$?\" && (cd y && cargo test); footnote run -- git status",
                ),
            ),
            (
                "if ($LASTEXITCODE -eq 0) { cargo test }\ngit push -q origin main",
                Some(
                    "if ($LASTEXITCODE -eq 0) { cargo test }\nfootnote run -- git push -q origin main",
                ),
            ),
            (
                "for f in a b; do git show $f; done",
                Some("for f in a b; do footnote run -- git show $f; done"),
            ),
            (
                "if cargo test; then git push; fi",
                Some("if footnote run -- cargo test; then footnote run -- git push; fi"),
            ),
            (
                "wc -l < x.txt && git status",
                Some("wc -l < x.txt && footnote run -- git status"),
            ),
            // A loop whose output is piped or redirected carries its body's output there.
            ("for f in a b; do git show $f; done | grep x", None),
            ("for f in a b; do git show $f; done > all.txt", None),
            // Commands that wait on the user or keep running.
            ("git commit", None),
            ("git rebase -i HEAD~3", None),
            ("git add -p", None),
            (
                "git commit -qam \"x\" && git push",
                Some("footnote run -- git commit -qam \"x\" && footnote run -- git push"),
            ),
            ("npx vite --port 5391", None),
            ("npm run dev", None),
            ("docker logs -f api", None),
            (
                "npx -y wrangler@4 deploy --dry-run 2>&1",
                Some("footnote run -- npx -y wrangler@4 deploy --dry-run 2>&1"),
            ),
            (
                "npm ci && npx tauri build",
                Some("footnote run -- npm ci && footnote run -- npx tauri build"),
            ),
            ("gh api repos/o/r -q .name", None),
            ("gh pr checks 12", Some("footnote run -- gh pr checks 12")),
            // Constructs whose separators cannot be found safely leave the whole line alone.
            ("cat <<'EOF' | cargo test\nx\nEOF", None),
            ("for f in a b; do (cd $f && cargo test); done", None),
            ("if (Test-Path x) { cargo test }", None),
            ("case $x in a) cargo test;; esac", None),
            ("cargo test & git status", None),
            ("echo \"$(git status)\" && cargo test", None),
            ("git status `\n && cargo test", None),
            ("$out = @'\ncargo test\n'@", None),
            ("echo \"unclosed && cargo test", None),
            ("cd x && ls -la", Some("cd x && footnote run -- ls -la")),
            // Nothing filtered at all.
            ("cd x && pwd", None),
            ("& \"C:\\tools\\x.exe\" --help; Write-Output done", None),
        ];
        for (cmd, want) in cases {
            assert_eq!(rewrite_command(cmd).as_deref(), *want, "{cmd:?}");
            // Only insertions: removing every `footnote run -- ` gives back the original line.
            if let Some(w) = want {
                let back = w
                    .replace("footnote run --no-footer --raw-stderr -- ", "")
                    .replace("footnote run --no-footer -- ", "")
                    .replace("footnote run --raw-stderr -- ", "")
                    .replace("footnote run -- ", "");
                assert_eq!(back, cmd.trim(), "{cmd:?}");
            }
        }
        // In PowerShell `ls` is `Get-ChildItem`, and bash keywords are not keywords.
        assert_eq!(
            rewrite_command_in("cd x; ls", "footnote", Shell::PowerShell),
            None
        );
        assert_eq!(
            rewrite_command_in("Set-Location x; git status", "footnote", Shell::PowerShell)
                .as_deref(),
            Some("Set-Location x; footnote run -- git status")
        );
    }

    #[test]
    fn rewrite_command_appends_dot_only_to_pathless_rg() {
        let cases: &[(&str, Option<&str>)] = &[
            ("rg TODO", Some("footnote run -- rg TODO .")),
            (
                "rg -in --no-ignore count_by_kind",
                Some("footnote run -- rg -in --no-ignore count_by_kind ."),
            ),
            (
                "rg -e foo -e bar",
                Some("footnote run -- rg -e foo -e bar ."),
            ),
            (
                "rg -t py -C 2 -g '*.py' count_by_kind",
                Some("footnote run -- rg -t py -C 2 -g '*.py' count_by_kind ."),
            ),
            (
                "rg -- \"-flag-pat\"",
                Some("footnote run -- rg -- \"-flag-pat\" ."),
            ),
            (
                "rg -n \"count_by_kind\" | head -20",
                Some("footnote run -- rg -n \"count_by_kind\" . | head -20"),
            ),
            (
                "rg -n count_by_kind 2>/dev/null",
                Some("footnote run --raw-stderr -- rg -n count_by_kind . 2>/dev/null"),
            ),
            (
                "rg -n count_by_kind 2> err.txt",
                Some("footnote run --raw-stderr -- rg -n count_by_kind . 2> err.txt"),
            ),
            (
                "rg -n count_by_kind 2>> err.txt",
                Some("footnote run --raw-stderr -- rg -n count_by_kind . 2>> err.txt"),
            ),
            (
                "rg -n count_by_kind 2>&1",
                Some("footnote run -- rg -n count_by_kind . 2>&1"),
            ),
            (
                "rg -n 2> err.txt",
                Some("footnote run --raw-stderr -- rg -n 2> err.txt"),
            ),
            (
                "rg -n 2> err.txt count_by_kind",
                Some("footnote run --raw-stderr -- rg -n 2> err.txt count_by_kind ."),
            ),
            ("rg \"2>\" src", Some("footnote run -- rg \"2>\" src")),
            ("rg \"2>\"", Some("footnote run -- rg \"2>\" .")),
            (
                "rg -n count_by_kind && git status",
                Some("footnote run -- rg -n count_by_kind . && footnote run -- git status"),
            ),
            ("rg \"<\"", Some("footnote run -- rg \"<\" .")),
            // Explicit paths, stdin indicators, info modes, unknown flags, and redirected/piped stdin stay untouched.
            ("rg TODO src", Some("footnote run -- rg TODO src")),
            ("rg TODO .", Some("footnote run -- rg TODO .")),
            ("rg TODO -", Some("footnote run -- rg TODO -")),
            (
                "rg -e foo src/lib.rs",
                Some("footnote run -- rg -e foo src/lib.rs"),
            ),
            ("rg --files", Some("footnote run -- rg --files")),
            ("rg --type-list", Some("footnote run -- rg --type-list")),
            ("rg --version", Some("footnote run -- rg --version")),
            (
                "rg --in paths.txt foo",
                Some("footnote run -- rg --in paths.txt foo"),
            ),
            (
                "rg --unknown-future-flag foo",
                Some("footnote run -- rg --unknown-future-flag foo"),
            ),
            ("cat a.txt | rg foo", None),
            ("rg foo < a.txt", None),
            ("rg -e foo <a.txt", None),
            ("rg", Some("footnote run -- rg")),
        ];
        for (cmd, want) in cases {
            assert_eq!(rewrite_command(cmd).as_deref(), *want, "{cmd:?}");
        }
    }

    #[test]
    fn listing_keeps_names_sizes_and_kinds_and_drops_the_other_columns() {
        let raw = "total 48\n\
drwxr-xr-x 1 johan 197609     0 Nov 23 10:31 ./\n\
drwxr-xr-x 1 johan 197609     0 Nov 22 09:00 ../\n\
-rw-r--r-- 1 johan 197609  2150 Nov 23 10:31 Cargo.toml\n\
drwxr-xr-x 1 johan 197609     0 Nov 23 10:31 src\n\
-rwxr-xr-x 1 johan 197609 91234 Nov  2  2025 build tool.sh\n\
lrwxrwxrwx 1 johan 197609     7 Nov 23 10:31 latest -> v0.5.0\n";
        assert_eq!(
            filter_listing(raw, false),
            "Cargo.toml  2.1K\nsrc/\nbuild tool.sh*  89.1K\nlatest -> v0.5.0\n"
        );
        let iso = "-rw-r--r-- 1 j 1 512 2026-11-23 10:31:07.123456789 +0100 a.txt\n";
        assert_eq!(
            filter_listing(iso, true),
            "2026-11-23 10:31:07.123456789 +0100  a.txt  512\n"
        );
        // Plain `ls` and `ls -R` headers pass through.
        assert_eq!(
            filter_listing("a\nb\n\nsrc:\nc\n", false),
            "a\nb\n\nsrc:\nc\n"
        );
    }

    #[test]
    fn git_drops_transfer_noise_and_collapses_line_ending_warnings() {
        let push = "Enumerating objects: 9, done.\nCounting objects: 100% (9/9), done.\n\
Writing objects: 100% (5/5), 1.2 KiB | 1.2 MiB/s, done.\nTotal 5 (delta 4), reused 0 (delta 0)\n\
remote: Resolving deltas: 100% (4/4)\nremote:\nremote: Create a pull request for 'x' on GitHub by visiting:\n\
remote:      https://github.com/o/r/pull/new/x\nremote:\nTo github.com:o/r.git\n * [new branch]      x -> x\n\
hint: use --set-upstream\nremote: error: GH006: Protected branch update failed\n";
        assert_eq!(
            filter_git(Some("push"), push),
            "To github.com:o/r.git\n * [new branch]      x -> x\nremote: error: GH006: Protected branch update failed\n"
        );
        let add = "warning: in the working copy of 'a.rs', LF will be replaced by CRLF the next time Git touches it\n\
warning: in the working copy of 'b.rs', LF will be replaced by CRLF the next time Git touches it\n\
warning: in the working copy of 'c.rs', LF will be replaced by CRLF the next time Git touches it\n";
        assert_eq!(
            filter_git(Some("add"), add).trim_end(),
            "warning: Git will change line endings in 3 files the next time it touches them: a.rs, b.rs, c.rs"
        );
    }

    #[test]
    fn secret_detector_catches_common_credentials_and_ignores_benign_logs() {
        assert!(contains_secrets("AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE"));
        assert!(contains_secrets(
            "token ghp_1234567890abcdef1234567890abcdef"
        ));
        assert!(contains_secrets(
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abcdef12345.sig12345678"
        ));
        assert!(contains_secrets("-----BEGIN OPENSSH PRIVATE KEY-----\nabc"));
        assert!(contains_secrets(
            "postgres://admin:supersecret99@db.example.com/app"
        ));
        assert!(contains_secrets(
            "api_key = \"sk-ant-api03-abcdefghijklmnopqrstuvwx\""
        ));
        assert!(!contains_secrets(
            "test result: ok. 42 passed; 0 failed; 0 ignored;"
        ));
        assert!(!contains_secrets(
            "error[E0308]: mismatched types\n --> src/main.rs:10:5"
        ));
    }

    #[test]
    fn secret_set_covers_every_pattern_family() {
        // One sample per pattern of the single-pass set: a pattern that stopped compiling would fail here.
        for secret in [
            "-----BEGIN RSA PRIVATE KEY-----",
            "AKIAIOSFODNN7EXAMPLE",
            "ghp_abcdefghijklmnopqrstuvwx",
            "github_pat_abcdefghijklmnopqrstuvwx",
            "sk-abcdefghijklmnopqrstuvwx",
            "Authorization: Basic dXNlcjpwYXNzd29yZA==",
            "https://user:hunter22pw@example.com/x",
            "password = abcdefgh1234",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghij1234",
            "glpat-abcdefghijklmnopqrstuvwx",
            "xoxb-1234567890-abcdef",
            "AIzaSyA-abcdefghijklmnopqrstuvwxyz012345",
            "npm_abcdefghijklmnopqrstuvwxyz0123456789",
            "sk_live_abcdefghijklmnop",
        ] {
            assert!(contains_secrets(secret), "missed: {secret}");
        }
    }

    #[test]
    fn terminal_normalization_keeps_frames_and_borrows_clean_text() {
        assert!(matches!(
            strip_ansi_cow("plain text"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(strip_ansi_cow("\x1b[31mred\x1b[0m"), "red");
        let raw = "a\r\nspin 1\rspin 2\x1b[0m\r\n\x1b[2K\x1b[32mdone\x1b[0m\n\x1b[2K\n";
        assert_eq!(normalize_terminal_output(raw), "a\nspin 2\ndone\n");
        assert_eq!(normalize_terminal_output("x\n\ny"), "x\n\ny");
    }

    #[test]
    fn secret_detector_catches_env_style_names_and_vendor_tokens() {
        for secret in [
            "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "GITLAB_TOKEN=glpat-xxxxxxxxxxxxxxxxxxxx",
            "NPM_TOKEN=npm_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "TOKEN=abcdefgh12345678",
            "MYSQL_PASSWORD=Sup3rS3cretValue",
            "DB_CREDENTIALS: user-pass-12345",
            "{\"password\": \"Sup3rS3cretValue\"}",
            "found glpat-abcdefghij0123456789 in the log",
            "slack xoxb-123456789012-abcdefghijkl",
            "key AIzaSyA1234567890abcdefghijklmnopqrstuv",
            "stripe sk_live_abcdefghijklmnop1234",
            "stripe rk_test_abcdefghijklmnop1234",
            "stripe pk_live_abcdefghijklmnop1234",
        ] {
            assert!(contains_secrets(secret), "missed: {secret}");
        }
        for benign in [
            "tokens: 1200",
            "secret_count = 3",
            "max_tokens: 4096",
            "the password policy was updated",
            "token_count=12 elapsed=3s",
            "xoxo hugs and kisses",
        ] {
            assert!(!contains_secrets(benign), "false positive: {benign}");
        }
    }

    #[test]
    fn cargo_test_preserves_failure_blocks_and_shrinks_passing_noise() {
        let mut raw = String::new();
        for i in 0..40 {
            raw.push_str(&format!("   Compiling crate-{i} v0.1.0\n"));
        }
        raw.push_str("    Finished `test` profile in 2.1s\n     Running unittests src/lib.rs\n\nrunning 30 tests\n");
        for i in 0..29 {
            raw.push_str(&format!("test suite::case_{i} ... ok\n"));
        }
        raw.push_str("test suite::broken_case ... FAILED\n\nfailures:\n\n---- suite::broken_case stdout ----\nthread 'suite::broken_case' panicked at src/lib.rs:42:9:\nassertion `left == right` failed\n  left: 1\n right: 2\n\nfailures:\n    suite::broken_case\n\ntest result: FAILED. 29 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n");

        let out = filter_output(CommandFamily::CargoTest, Some("test"), &raw);
        assert!(
            out.len() < raw.len() / 2,
            "expected >50% shrink: {} vs {}",
            out.len(),
            raw.len()
        );
        assert!(out.contains("suite::broken_case ... FAILED"));
        assert!(out.contains("panicked at src/lib.rs:42:9"));
        assert!(out.contains("left: 1"));
        assert!(out.contains("right: 2"));
        assert!(out.contains("29 passed; 1 failed"));
    }

    #[test]
    fn git_status_keeps_untracked_files_and_drops_the_closing_hint() {
        let raw = "On branch main
Changes not staged for commit:
  (use \"git add <file>...\" to update what will be committed)
	modified:   src/run.rs

Untracked files:
  (use \"git add <file>...\" to include in what will be committed)
	notes.md

no changes added to commit (use \"git add\" and/or \"git commit -a\")
";
        let out = filter_output(CommandFamily::Git, Some("status"), raw);
        assert_eq!(
            out,
            "On branch main
 M src/run.rs
?? notes.md",
            "{out}"
        );
    }

    #[test]
    fn git_status_short_and_porcelain_pass_through_with_the_column() {
        let argv = |s: &str| -> Vec<String> { s.split(' ').map(String::from).collect() };
        for flags in [
            "-s",
            "--short",
            "-sb",
            "--porcelain",
            "--porcelain=v1",
            "-z",
        ] {
            let cmd = argv(&format!("git status {flags}"));
            assert!(git_status_is_machine_format(&cmd), "{flags}");
            let raw = "## main
 M a.rs
M  b.rs
?? c.rs
";
            let sub = subcommand_of(&cmd);
            assert_eq!(sub, Some("status"));
            assert_eq!(
                filter_output(CommandFamily::Git, Some("status-machine"), raw),
                raw
            );
        }
        assert!(git_status_is_machine_format(&argv(
            "git -C D:/x status --short"
        )));
        assert!(!git_status_is_machine_format(&argv("git status")));
        assert!(!git_status_is_machine_format(&argv("git status -uno")));
        assert!(!git_status_is_machine_format(&argv("git status -- -s")));
        assert!(!git_status_is_machine_format(&argv("git diff -s")));
    }

    #[test]
    fn search_groups_by_file_preserving_every_line_and_match() {
        let raw = "crates/search/src/semantic.rs:10:fn alpha() {}\ncrates/search/src/semantic.rs:20:fn beta() {}\ncrates/search/src/semantic.rs:30:fn gamma() {}\ncrates/search/src/store.rs:5:fn open() {}\n";
        let out = filter_output(CommandFamily::Search, None, raw);
        assert!(out.len() < raw.len());
        assert!(out.contains(
            "crates/search/src/semantic.rs\n10:fn alpha() {}\n20:fn beta() {}\n30:fn gamma() {}"
        ));
        assert!(out.contains("crates/search/src/store.rs\n5:fn open() {}"));
        assert!(!out.contains("crates/search/src/semantic.rs:\n  10:"));

        let win_raw = (0..16)
            .map(|i| {
                format!(
                    r"D:\Projets\footnote\src\mod_{}.rs:{}:pub fn helper_{i}() {{}}",
                    i / 4,
                    10 + i
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let win_out = filter_output(CommandFamily::Search, None, &win_raw);
        assert!(win_out.len() < win_raw.len(), "{win_out}");
        assert!(win_out.contains("D:\\Projets\\footnote\\src\\mod_0.rs\n10:pub fn helper_0()"));
    }

    #[test]
    fn git_diff_preserves_hunks_edits_and_adjacent_anchors() {
        let raw = "diff --git a/src/a.rs b/src/a.rs\nindex 1111111..2222222 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,9 +1,9 @@\n ctx1\n ctx2\n ctx3\n anchor_before\n-old_line\n+new_line\n anchor_after\n ctx4\n ctx5\n";
        let out = filter_output(CommandFamily::Git, Some("diff"), raw);
        assert!(out.len() < raw.len());
        assert!(out.contains("@@ -1,9 +1,9 @@"));
        assert!(out.contains(" anchor_before"));
        assert!(out.contains("-old_line"));
        assert!(out.contains("+new_line"));
        assert!(out.contains(" anchor_after"));
        assert!(!out.contains("index 1111111..2222222"));
        assert!(!out.contains("ctx1"));
    }

    #[test]
    fn git_stdin_patch_preserves_all_edits() {
        use std::fmt::Write as _;

        let mut raw = String::from(
            "diff --git a/src/lib.rs b/src/lib.rs\nindex abc..def 100644\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,100 +1,101 @@\n",
        );
        let padding = "x".repeat(120);
        for i in 1..=100 {
            writeln!(raw, " unchanged context {i} {padding}").unwrap();
            if i == 50 {
                raw.push_str("+        let added_in_the_middle = 1;\n");
            }
        }
        let out = filter_output(CommandFamily::Git, None, &raw);
        assert_eq!(
            out,
            format!(
                "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,100 +1,101 @@\n unchanged context 50 {padding}\n+        let added_in_the_middle = 1;\n unchanged context 51 {padding}"
            )
        );
        let preamble =
            "commit 0123456789abcdef\nAuthor: Dev <dev@example.com>\n\n    Add a binding\n";
        assert_eq!(
            filter_output(CommandFamily::Git, None, &format!("{preamble}\n{raw}")),
            format!(
                "commit 0123456789abcdef\nAuthor: Dev <dev@example.com>\n    Add a binding\n{out}"
            )
        );
    }

    #[test]
    fn search_context_compacts_prefixes_and_keeps_match_lines() {
        let raw = concat!(
            "C:\\work tree\\a.rs-10- before\r\n",
            "C:\\work tree\\a.rs:11: match\r\n",
            "C:\\work tree\\a.rs-12- after:20: still context\r\n",
            "--\r\n",
            "src/b.rs:15: next match\r\n",
            "src/b.rs-16- more context\r\n",
        );
        assert_eq!(
            filter_output(CommandFamily::Search, None, raw),
            concat!(
                "10- before\n",
                "C:\\work tree\\a.rs:11: match\n",
                "12- after:20: still context\n",
                "--\n",
                "src/b.rs:15: next match\n",
                "16- more context"
            )
        );
        let ambiguous = "src/a.rs-1-before\nsrc/a.rs:2:match\nwarning: output truncated\n";
        assert_eq!(
            filter_output(CommandFamily::Search, None, ambiguous),
            ambiguous
        );
    }

    #[test]
    fn handle_id_validation_rejects_traversal() {
        assert!(validate_handle_id("h-0123456789ab").is_ok());
        assert!(validate_handle_id("../memory").is_err());
        assert!(validate_handle_id("h-../../etc/passwd").is_err());
        assert!(validate_handle_id("memory.db").is_err());
    }

    /// The `Caused by:` chain is where cargo puts the real error (#542); both filters keep every line of it.
    #[test]
    fn cargo_filters_keep_the_caused_by_chain() {
        let manifest = "\
   Compiling serde v1.0.229
error: failed to load manifest for workspace member `C:\\repo\\crates\\core`

Caused by:
  failed to read `C:\\repo\\crates\\core\\Cargo.toml`

Caused by:
  The system cannot find the path specified. (os error 3)
";
        let out = filter_output(CommandFamily::CargoBuild, Some("build"), manifest);
        for want in [
            "error: failed to load manifest",
            "  failed to read `C:\\repo\\crates\\core\\Cargo.toml`",
            "  The system cannot find the path specified. (os error 3)",
        ] {
            assert!(out.contains(want), "{want}: {out}");
        }
        assert_eq!(out.matches("Caused by:").count(), 2, "{out}");

        let crashed = "\
   Compiling footnote v0.1.0
    Finished `test` profile [unoptimized] target(s) in 3.1s
     Running unittests src/lib.rs (target\\debug\\deps\\footnote-1a2b.exe)

running 1 test
error: test failed, to rerun pass `-p footnote --lib`

Caused by:
  process didn't exit successfully: `target\\debug\\deps\\footnote-1a2b.exe` (exit code: 0xc0000005, STATUS_ACCESS_VIOLATION)
     Running unittests src/main.rs (target\\debug\\deps\\footnote-3c4d.exe)
";
        let out = filter_output(CommandFamily::CargoTest, Some("test"), crashed);
        assert!(out.contains("error: test failed, to rerun pass"), "{out}");
        assert!(out.contains("Caused by:"), "{out}");
        assert!(out.contains("(exit code: 0xc0000005"), "{out}");
        assert!(!out.contains("Running unittests"), "{out}");
    }

    /// Cargo goes on draining its parallel jobs after the first blocked build script; the agent needs that first one only.
    #[test]
    fn cargo_output_keeps_the_first_application_control_block_only() {
        let raw = "\
   Compiling proc-macro2 v1.0.107
   Compiling quote v1.0.47
   Compiling serde v1.0.229
error: failed to run custom build command for `proc-macro2 v1.0.107`

Caused by:
  could not execute process `C:\\repo\\target\\debug\\build\\proc-macro2\\build-script-build.exe` (never executed)

Caused by:
  An Application Control policy has blocked this file. (os error 4551)
warning: build failed, waiting for other jobs to finish...
error: failed to run custom build command for `quote v1.0.47`

Caused by:
  could not execute process `C:\\repo\\target\\debug\\build\\quote\\build-script-build.exe` (never executed)

Caused by:
  An Application Control policy has blocked this file. (os error 4551)
error: failed to run custom build command for `serde v1.0.229`

Caused by:
  Une stratégie de contrôle d’application a bloqué ce fichier. (os error 4551)
";
        for family in [CommandFamily::CargoBuild, CommandFamily::CargoTest] {
            let out = filter_output(family, Some("build"), raw);
            assert!(out.starts_with("cargo: 3 crates compiled/checked"), "{out}");
            assert!(
                out.contains("failed to run custom build command for `proc-macro2 v1.0.107`")
                    && out.contains("proc-macro2\\build-script-build.exe"),
                "{out}"
            );
            assert!(
                !out.contains("quote v1.0.47")
                    && !out.contains("serde v1.0.229")
                    && !out.contains("waiting for other jobs"),
                "{out}"
            );
            assert!(
                out.contains("2 more blocked build script(s) left out"),
                "{out}"
            );
        }
        // Output without a block is filtered as before.
        let plain = "   Compiling a v1.0.0\nerror: could not compile `a`\n";
        assert!(
            !filter_output(CommandFamily::CargoBuild, Some("build"), plain)
                .contains("Application Control")
        );
    }
}

/// #328: the test-runner summary never states a number the raw output did not print.
#[cfg(test)]
mod test_count_tests {
    use super::*;

    fn numbers(s: &str) -> Vec<String> {
        s.split(|c: char| !c.is_ascii_digit())
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// The tail of `python -m unittest ... 2>&1 | tail -2`, exactly as the issue reports it.
    #[test]
    fn bare_ok_marker_gets_no_invented_count() {
        let raw = "\nOK\n";
        assert_eq!(filter_test_runner(raw), raw);
        assert_eq!(filter_test_runner("\nOK"), "\nOK");
        let out = filter_output(CommandFamily::TestRunner, Some("unittest"), "\nOK");
        assert_eq!(out, "\nOK");
    }

    #[test]
    fn small_output_passes_through_byte_identical() {
        for raw in [
            "",
            "OK",
            "\nOK\n",
            "ok  \texample.com/a\t0.012s\n",
            "..........\n",
            "5 passed in 0.10s\n",
            "PASS src/a.test.js\r\n",
        ] {
            assert!(raw.len() <= TEST_RUNNER_PASSTHROUGH_BYTES);
            assert_eq!(filter_test_runner(raw), raw, "{raw:?}");
        }
    }

    const UNITTEST_OK: &str = "........................\n----------------------------------------------------------------------\nRan 24 tests in 0.512s\n\nOK\n";
    const PYTEST_Q: &str = "....................................................................... [ 45%]\n....................................................................... [ 91%]\n..........                                                               [100%]\n120 passed in 3.41s\n";
    const GO_TEST: &str = "ok  \texample.com/a\t0.012s\nok  \texample.com/b\t0.340s\nok  \texample.com/c\t(cached)\nok  \texample.com/d\t0.002s\n";
    const GO_V: &str = "=== RUN   TestOne\n--- PASS: TestOne (0.00s)\n=== RUN   TestTwo\n--- PASS: TestTwo (0.00s)\n=== RUN   TestThree\n--- PASS: TestThree (0.00s)\nPASS\nok  \texample.com/a\t0.012s\n";
    const NODE_TEST: &str = "✔ groups by language (4.8ms)\n✔ sorts rows (1.2ms)\n✔ filters rows (0.9ms)\nℹ tests 3\nℹ suites 0\nℹ pass 3\nℹ fail 0\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\nℹ duration_ms 112.4\n";
    const PYTEST_V: &str = "============================= test session starts =============================\nplatform linux -- Python 3.12.1, pytest-8.0.0\ncollected 3 items\n\ntests/test_a.py::test_one PASSED [ 33%]\ntests/test_a.py::test_two PASSED [ 66%]\ntests/test_a.py::test_three PASSED [100%]\n\n============================== 3 passed in 0.02s ===============================\n";
    const UNITTEST_FAIL: &str = "..F.\n======================================================================\nFAIL: test_two (tests.test_a.A)\nTraceback (most recent call last):\n  File \"tests/test_a.py\", line 9, in test_two\nAssertionError: 1 != 2\n\n----------------------------------------------------------------------\nRan 4 tests in 0.003s\n\nFAILED (failures=1)\n";
    const DOTS_ONLY: &str = "..................................................................................................................................................................................................................\n";
    const GO_V_NO_COUNT: &str = "=== RUN   TestOne
--- PASS: TestOne (0.00s)
=== RUN   TestTwo
--- PASS: TestTwo (0.00s)
=== RUN   TestThree
--- PASS: TestThree (0.00s)
=== RUN   TestFour
--- PASS: TestFour (0.00s)
=== RUN   TestFive
--- PASS: TestFive (0.00s)
PASS
";

    fn fixtures() -> Vec<&'static str> {
        vec![
            UNITTEST_OK,
            PYTEST_Q,
            GO_TEST,
            GO_V,
            NODE_TEST,
            PYTEST_V,
            UNITTEST_FAIL,
            DOTS_ONLY,
            GO_V_NO_COUNT,
        ]
    }

    /// Property: every number in the summary appears in the raw output.
    #[test]
    fn every_number_in_a_summary_appears_in_the_input() {
        for raw in fixtures() {
            let out = filter_test_runner(raw);
            let seen = numbers(raw);
            for n in numbers(&out) {
                assert!(
                    seen.contains(&n),
                    "{n} invented\n--- input\n{raw}\n--- output\n{out}"
                );
            }
        }
    }

    /// Real counts survive: unittest `Ran N tests`, pytest `N passed`, node `ℹ pass N`.
    #[test]
    fn counts_the_runner_printed_are_kept() {
        assert!(filter_test_runner(UNITTEST_OK).contains("Ran 24 tests"));
        assert!(filter_test_runner(PYTEST_Q).contains("120 passed"));
        assert!(filter_test_runner(NODE_TEST).contains("ℹ pass 3"));
        assert!(filter_test_runner(PYTEST_V).contains("3 passed"));
        assert!(filter_test_runner(UNITTEST_FAIL).contains("FAILED (failures=1)"));
    }

    /// With passes and no printed count, the summary says `ok` and gives no number.
    #[test]
    fn passes_without_a_printed_count_omit_the_count() {
        assert_eq!(filter_test_runner(DOTS_ONLY), "tests: ok");
        assert_eq!(filter_test_runner(GO_V_NO_COUNT), "tests: ok");
    }

    #[test]
    fn important_line_catches_npm_k8s_http_and_bounded_fail() {
        for pos in [
            "npm ERR! code ERESOLVE",
            "api-pod-88 0/1 CrashLoopBackOff 14 2m",
            "pod/worker OOMKilled exit 137",
            "2026-12-02T21:00:00Z WARN upstream status=502 req_id=err_1",
            "| 112 | idx-112 | FAIL | 4200 |",
            "EACCES: permission denied, open '/etc/secret'",
            "connect ECONNREFUSED 127.0.0.1:5432",
        ] {
            assert!(is_important_line(pos), "expected important: {pos}");
        }
        for neg in [
            "2026-12-02T21:00:00Z INFO failover cluster healthy",
            "all unfailing health checks status=200 ok",
            "added 42 packages in 1.2s",
        ] {
            assert!(!is_important_line(neg), "unexpected false hit: {neg}");
        }
        assert!(has_unnegated_token("CrashLoopBackOff", TokenScope::Level));
        assert!(has_unnegated_token(
            "CreateContainerConfigError",
            TokenScope::Level
        ));
    }

    #[test]
    fn tabular_and_structured_config_preserve_anomalies_and_exclude_code_diffs() {
        let rs_code = (0..60)
            .map(|i| format!("pub fn fn_{i}(x: i64) -> i64 {{\n    x + {i}\n}}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(filter_tabular(&rs_code).is_none());
        assert!(filter_structured_config(&rs_code).is_none());

        let git_diff = "diff --git a/src/lib.rs b/src/lib.rs\n@@ -1,5 +1,5 @@\n".to_string()
            + &(0..80)
                .map(|i| format!("+    step_{i}();"))
                .collect::<Vec<_>>()
                .join("\n");
        assert!(filter_tabular(&git_diff).is_none());
        assert!(filter_structured_config(&git_diff).is_none());
        // TOML starting cleanly at line 1 with `[workspace]` must pass (not be confused with JSON array).
        let toml_manifest = "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.dependencies]\n"
            .to_string()
            + &(0..40)
                .map(|i| {
                    format!(
                        "# Detailed dependency audit note #{i} explaining licensing, platform build flags, and verification details.\ncrate_{i} = \"1.0.{i}\""
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
        let toml_out = filter_structured_config(&toml_manifest).expect("toml should compact");
        assert!(toml_out.contains("[workspace]"));
        assert!(toml_out.contains("crate_39 = \"1.0.39\""));
        assert!(
            filter_structured_config(
                &("[{\"id\": 1},\n".to_string() + &"{\"id\": 2},\n".repeat(120) + "]")
            )
            .is_none()
        );

        // YAML keeps 5-line lists/scripts intact while folding longer >5-line scripts (keeping head 2 + tail 1 + error lines).
        let yaml_cfg = "workflow:\n  name: ci\nstages:\n  - plan\n  - build\n  - test\n  - package\n  - publish\nmr:\n  stage: plan\n  script:\n    - line_a\n    - line_b\n    - line_c\n    - line_d\n    - check-commits\nlong_job:\n  stage: build\n  script:\n"
            .to_string()
            + &(0..12)
                .map(|i| {
                    if i == 7 {
                        "    - fatal_step_marker".to_string()
                    } else {
                        format!(
                            "    - echo \"step number {i} running lengthy command line padding text for yaml compaction\""
                        )
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
            + "\ntail_key: ok\nother_key: ok\n";
        assert!(yaml_cfg.len() < 6 * 1024);
        let padded_yaml = yaml_cfg
            + &(0..120)
                .map(|i| format!("# filler comment line {i} padding beyond 6 KiB\n"))
                .collect::<String>();
        let yaml_out = filter_structured_config(&padded_yaml).expect("large yaml should compact");
        for keep in [
            "publish",
            "check-commits",
            "step number 0",
            "step number 1",
            "fatal_step_marker",
            "step number 11",
        ] {
            assert!(yaml_out.contains(keep), "missing {keep} in yaml_out");
        }
        assert!(yaml_out.contains("script/body lines omitted"));
    }

    #[test]
    fn json_anomaly_fast_paths_match_reference_semantics() {
        // has_unnegated_token: case-insensitivity, punctuation splits, negations, and long tokens.
        for (raw, scope, want) in [
            ("ERROR", TokenScope::Level, true),
            ("Critical Timeout", TokenScope::Message, true),
            ("ERR-500", TokenScope::Level, true),
            ("0 errors", TokenScope::Message, false),
            ("failed=0", TokenScope::Level, false),
            ("no failure recorded", TokenScope::Message, false),
            ("error: false", TokenScope::Message, false),
            ("supercalifragilisticerror", TokenScope::Level, false),
            ("healthy", TokenScope::Level, false),
        ] {
            assert_eq!(has_unnegated_token(raw, scope), want, "{raw:?}");
        }

        // value_is_active_error
        for (val, want) in [
            (json!(null), false),
            (json!(false), false),
            (json!(true), true),
            (json!(0), false),
            (json!(1), true),
            (json!(""), false),
            (json!("  None "), false),
            (json!("N/A"), false),
            (json!("FALSE"), false),
            (json!("ERR-1000"), true),
        ] {
            assert_eq!(value_is_active_error(&val), want, "{val:?}");
        }

        // compact_json_val_with_cap equivalence against reference whitespace collapse + char cut.
        for (raw, cap) in [
            ("  hello   world  ", 11usize),
            ("  hello   world  ", 10usize),
            ("café   crème   brûlée", 12usize),
            ("   \n\t  ", 8usize),
            ("abcdef", 2usize),
        ] {
            let expected = {
                let one: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
                if one.chars().count() > cap {
                    let cut: String = one.chars().take(cap.saturating_sub(3)).collect();
                    format!("\"{cut}...\"")
                } else {
                    format!("\"{one}\"")
                }
            };
            assert_eq!(
                compact_json_val_with_cap(&json!(raw), cap),
                expected,
                "{raw:?} cap={cap}"
            );
        }

        // BoundedCountWriter accepts small siblings and aborts early beyond 512 bytes.
        let small = json!({"env": "prod", "page": 1});
        let mut w_ok = BoundedCountWriter::new(JSON_ENVELOPE_MAX_SIBLING_BYTES, 160);
        serde_json::to_writer(&mut w_ok, &small).unwrap();
        let ok_str = serde_json::to_string(&small).unwrap();
        assert_eq!(w_ok.count(), ok_str.len());
        assert_eq!(String::from_utf8(w_ok.into_preview()).unwrap(), ok_str);

        let large = json!({"blob": "x".repeat(600)});
        let mut w_fail = BoundedCountWriter::new(JSON_ENVELOPE_MAX_SIBLING_BYTES, 160);
        assert!(serde_json::to_writer(&mut w_fail, &large).is_err());
    }

    /// Release in-process microbenchmark harness for LEAN-21 (driven dynamically by `FOOTNOTE_INPROC_BENCH_MANIFEST`).
    #[test]
    #[ignore = "opt-in in-process microbenchmark driven by FOOTNOTE_INPROC_BENCH_MANIFEST"]
    fn bench_filter_inproc_lean21() {
        let Some(manifest_path) = std::env::var_os("FOOTNOTE_INPROC_BENCH_MANIFEST") else {
            return;
        };
        let manifest_raw = std::fs::read_to_string(&manifest_path)
            .expect("FOOTNOTE_INPROC_BENCH_MANIFEST unreadable");
        let entries: Vec<Value> =
            serde_json::from_str(&manifest_raw).expect("valid JSON manifest array");
        let warmup: usize = std::env::var("FOOTNOTE_INPROC_WARMUP")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3);
        let iters: usize = std::env::var("FOOTNOTE_INPROC_ITERS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);

        for entry in entries {
            let name = entry["name"].as_str().expect("entry name");
            let family_str = entry["family"].as_str().unwrap_or("generic");
            let subcmd = entry["subcommand"].as_str();
            let payload_path = entry["path"].as_str().expect("entry path");
            let raw = std::fs::read_to_string(payload_path).expect("payload file");
            let family =
                CommandFamily::parse_override(family_str).unwrap_or(CommandFamily::Generic);

            for _ in 0..warmup {
                std::hint::black_box(filter_output(family, subcmd, &raw));
            }
            let mut times_ms = Vec::with_capacity(iters);
            let mut out_len = 0usize;
            for _ in 0..iters {
                let t0 = std::time::Instant::now();
                let out = filter_output(family, subcmd, &raw);
                let dt = t0.elapsed().as_secs_f64() * 1000.0;
                out_len = out.len();
                std::hint::black_box(out);
                times_ms.push(dt);
            }
            times_ms.sort_by(f64::total_cmp);
            let median_ms = times_ms[iters / 2];
            let p95_idx = ((iters as f64) * 0.95).ceil() as usize;
            let p95_ms = times_ms[p95_idx.saturating_sub(1).min(iters - 1)];
            let min_ms = times_ms[0];
            let max_ms = times_ms[iters - 1];
            let row = serde_json::json!({
                "name": name,
                "family": family_str,
                "warmup": warmup,
                "iters": iters,
                "raw_bytes": raw.len(),
                "out_bytes": out_len,
                "median_ms": median_ms,
                "p95_ms": p95_ms,
                "min_ms": min_ms,
                "max_ms": max_ms,
            });
            println!("LEAN21_INPROC:{row}");
        }
    }

    #[test]
    fn filter_git_diff_preserves_stat_lines_and_trims_patch_context() {
        let stat_raw = " src/run.rs  | 12 +++++++-----\n src/mcp.rs  |  4 ++--\n 2 files changed, 9 insertions(+), 7 deletions(-)";
        let stat_out = filter_git_diff(stat_raw);
        assert!(
            stat_out.contains("src/run.rs  | 12 +++++++-----"),
            "{stat_out}"
        );
        assert!(stat_out.contains("src/mcp.rs  |  4 ++--"), "{stat_out}");
        assert!(stat_out.contains("2 files changed"), "{stat_out}");

        let patch_raw = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,6 +1,6 @@\n ctx1\n ctx2\n ctx3\n-old\n+new\n ctx4\n ctx5";
        let patch_out = filter_git_diff(patch_raw);
        assert!(!patch_out.contains(" ctx1"), "{patch_out}");
        assert!(patch_out.contains(" ctx3"), "{patch_out}");
        assert!(patch_out.contains("-old"), "{patch_out}");
        assert!(patch_out.contains("+new"), "{patch_out}");
        assert!(patch_out.contains(" ctx4"), "{patch_out}");
        assert!(!patch_out.contains(" ctx5"), "{patch_out}");
    }

    #[test]
    fn classify_glab_and_python_script_compaction() {
        let glab_cmd: Vec<String> = ["glab", "mr", "list"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(classify_command(&glab_cmd), CommandFamily::JsonArray);

        let py_cmd: Vec<String> = ["python", "tools/run_noisy_tests.py"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(classify_command(&py_cmd), CommandFamily::TestRunner);

        let mut raw = String::new();
        for i in 0..250 {
            if i == 137 {
                raw.push_str("ASSERTION FAILED: expected 42, got 0\n");
            } else if i % 2 == 0 {
                raw.push_str(&format!(
                    "[OK] check_{i} passed in 1ms with verbose details\n"
                ));
            } else {
                raw.push_str(&format!(
                    "[WARN] check_{i} minor note with verbose details\n"
                ));
            }
        }
        let filtered = filter_output(CommandFamily::TestRunner, None, &raw);
        assert!(
            filtered.contains("ASSERTION FAILED: expected 42, got 0"),
            "{filtered}"
        );
        assert!(
            filtered.len() * 100 < raw.len() * 40,
            "expected >60% savings: {} -> {}",
            raw.len(),
            filtered.len()
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn outline_instead_filters_unnamed_and_other_rows() {
        let symbols = vec![
            serde_json::json!({"lines": [10, 10], "kind": "other", "name": ""}),
            serde_json::json!({"lines": [12, 12], "kind": "other", "name": "param_x"}),
            serde_json::json!({"lines": [15, 15], "kind": "function", "name": "   "}),
            serde_json::json!({"lines": [20, 45], "kind": "function", "name": "encode_batch"}),
            serde_json::json!({"lines": [50, 80], "kind": "class", "name": "Codec"}),
        ];
        let out = format_outline_symbols(&symbols).expect("should keep real symbols");
        assert!(!out.contains(" other "), "unexpected other row: {out}");
        assert!(!out.contains("param_x"), "unexpected param row: {out}");
        assert!(out.contains("20-45 function encode_batch"), "{out}");
        assert!(out.contains("50-80 class Codec"), "{out}");

        let only_junk = vec![
            serde_json::json!({"lines": [1, 1], "kind": "other", "name": ""}),
            serde_json::json!({"lines": [2, 2], "kind": "function", "name": ""}),
        ];
        assert!(format_outline_symbols(&only_junk).is_none());
    }

    #[cfg(feature = "code")]
    #[test]
    fn format_outline_symbols_enforces_byte_cap_on_oversized_first_entry_and_footer() {
        let single_huge = vec![serde_json::json!({
            "lines": [1, 500],
            "kind": "function",
            "name": "very_long_symbol_".to_string() + &"x".repeat(2_500),
        })];
        let out_single = format_outline_symbols(&single_huge).expect("oversized single symbol");
        assert!(
            out_single.len() <= 1_400,
            "single oversized symbol len={}",
            out_single.len()
        );
        assert!(out_single.ends_with("..."), "{out_single}");

        let utf8_huge_with_more = vec![
            serde_json::json!({
                "lines": [1, 500],
                "kind": "function",
                "name": "sym_".to_string() + &"é🚀".repeat(500),
            }),
            serde_json::json!({"lines": [501, 510], "kind": "function", "name": "two"}),
            serde_json::json!({"lines": [511, 520], "kind": "function", "name": "three"}),
            serde_json::json!({"lines": [521, 530], "kind": "function", "name": "four"}),
            serde_json::json!({"lines": [531, 540], "kind": "function", "name": "five"}),
        ];
        let out_utf8 = format_outline_symbols(&utf8_huge_with_more).expect("utf8 oversized symbol");
        assert!(
            out_utf8.len() <= 1_400,
            "utf8 oversized first entry + footer len={}",
            out_utf8.len()
        );
        assert!(out_utf8.contains("... 4 more symbols"), "{out_utf8}");

        let many: Vec<serde_json::Value> = (0..80)
            .map(|i| {
                serde_json::json!({
                    "lines": [i * 10 + 1, i * 10 + 9],
                    "kind": "function",
                    "name": format!("symbol_{i:02}_{}", "z".repeat(40)),
                })
            })
            .collect();
        let out_many = format_outline_symbols(&many).expect("many symbols");
        assert!(
            out_many.len() <= 1_400,
            "many symbols with footer len={}",
            out_many.len()
        );
        assert!(out_many.contains("more symbols"), "{out_many}");
    }

    #[test]
    fn filter_test_runner_compacts_unittest_json_info_and_spinners() {
        let mut raw = String::new();
        raw.push_str("loading\r\x1b[2Kready\n");
        for i in 0..80 {
            raw.push_str(&format!(
                "{{\"level\":30,\"msg\":\"tick {i}\",\"statusCode\":200}}\n"
            ));
        }
        raw.push_str("test_alpha (suite.TestCore) ... ok\n");
        raw.push_str("FAIL: test_beta (suite.TestCore)\n");
        raw.push_str("Traceback (most recent call last):\n");
        raw.push_str("  File \"test_core.py\", line 42, in test_beta\n");
        raw.push_str("AssertionError: expected 1 got 2\n");
        raw.push_str("Ran 2 tests in 0.012s\n");
        raw.push_str("FAILED (failures=1)\n");

        let out = filter_test_runner(&raw);
        assert!(out.contains("FAIL: test_beta"));
        assert!(out.contains("AssertionError: expected 1 got 2"));
        assert!(out.contains("FAILED (failures=1)"));
        assert!(!out.contains("tick 10"));
        assert!(!out.contains("test_alpha (suite.TestCore) ... ok"));
    }

    #[test]
    fn filter_generic_strips_json_info_and_spinner_frames() {
        let mut raw = String::new();
        raw.push_str("step 1\rstep 2\r\x1b[2Kstep 3\n");
        for i in 0..300 {
            raw.push_str(&format!(
                "{{\"level\":\"info\",\"msg\":\"ok {i} padding_for_generic_threshold_bytes\"}}\n"
            ));
        }
        raw.push_str("ERROR: HTTP 500 from upstream\n");
        let out = filter_generic(&raw);
        assert!(out.contains("ERROR: HTTP 500 from upstream"));
        assert!(out.contains("300 info log lines omitted"));
        assert!(!out.contains("ok 12"));
        assert!(!out.contains("step 1"));
    }

    #[test]
    fn filter_generic_strips_json_info_under_threshold() {
        let mut raw = String::new();
        raw.push_str("loading 10%\r\x1b[2Kloading 20%\r\x1b[2Kdone\n");
        for i in 0..80 {
            raw.push_str(&format!("{{\"level\": \"info\", \"seq\": {i}}}\n"));
        }
        raw.push_str("ERROR: HTTP 500 upstream timeout\n");
        assert!(raw.len() <= GENERIC_THRESHOLD_BYTES);
        let out = filter_generic(&raw);
        assert!(out.contains("ERROR: HTTP 500 upstream timeout"));
        assert!(out.contains("80 info log lines omitted"));
        assert!(!out.contains("\"level\": \"info\""));
    }

    #[test]
    fn filter_test_runner_unittest_failed_summary_drops_trailing_json_info_and_keeps_both_tracebacks()
     {
        let mut raw = String::new();
        raw.push_str(
            "======================================================================\n\
             FAIL: test_drift_bps_exact (tests.test_reconciler.TestReconciler.test_drift_bps_exact)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
               File \"tests/test_reconciler.py\", line 21, in test_drift_bps_exact\n\
                 self.assertEqual(compute_drift_bps(10000, 10010), 10)\n\
             AssertionError: 20010 != 10\n\
             \n\
             ======================================================================\n\
             FAIL: test_within_tolerance (tests.test_reconciler.TestReconciler.test_within_tolerance)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
               File \"tests/test_reconciler.py\", line 24, in test_within_tolerance\n\
                 self.assertTrue(is_within_tolerance(10000, 10010, max_bps=15))\n\
             AssertionError: False is not true\n\
             \n\
             ----------------------------------------------------------------------\n\
             Ran 2 tests in 0.001s\n\
             \n\
             FAILED (failures=2)\n",
        );
        for i in 0..80 {
            raw.push_str(&format!(
                "{{\"level\": \"info\", \"seq\": {i}, \"msg\": \"reconciler heartbeat ok\"}}\n"
            ));
        }
        raw.push_str("Summary: 0 errors, 0 warnings\n");

        let out = filter_test_runner(&raw);
        assert!(out.contains("FAIL: test_drift_bps_exact"), "{out}");
        assert!(out.contains("FAIL: test_within_tolerance"), "{out}");
        assert!(out.contains("AssertionError: False is not true"), "{out}");
        assert!(out.contains("FAILED (failures=2)"), "{out}");
        assert!(!out.contains("reconciler heartbeat ok"), "{out}");
        assert!(!out.contains("Summary: 0 errors"), "{out}");
        assert!(
            out.len() < 1_200,
            "expected compact output <1200 B, got {}",
            out.len()
        );
    }

    #[test]
    fn filter_test_runner_compacts_passing_json_info_check_scripts() {
        let mut types_raw = String::new();
        for step in 0..130 {
            types_raw.push_str(&format!(
                "{{\"level\": \"info\", \"check\": \"tools/check_types.py\", \"step\": {step}}}\n"
            ));
        }
        types_raw.push_str("PASS: tools/check_types.py\n");
        assert_eq!(filter_test_runner(&types_raw), "PASS: tools/check_types.py");

        let mut ops_raw = String::new();
        for step in 0..130 {
            ops_raw.push_str(&format!(
                "{{\"level\": \"info\", \"check\": \"tools/check_ops.py\", \"step\": {step}}}\n"
            ));
        }
        ops_raw.push_str("CHECK_OPS_OK\n");
        assert_eq!(filter_test_runner(&ops_raw), "CHECK_OPS_OK");
    }

    #[test]
    fn is_important_line_ignores_benign_zero_counts() {
        assert!(!is_important_line("Build succeeded: 0 errors, 0 warnings."));
        assert!(is_important_line("Found 10 errors in build output."));
        assert!(is_important_line("worker #0 error: connection refused"));
    }

    #[test]
    fn classify_python_test_runner_uses_basename_not_substrings() {
        let v = |args: &[&str]| args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        for generic in [
            &["python", "checkout_helper.py"][..],
            &["python3", "workbench.py"][..],
            &["python", "tests/helper.py"][..],
            &["python", "src/test_utils/build_data.py"][..],
            &["python", "scripts/migrate.py", "--env", "test"][..],
            &["python", "-c", "print('test check')"][..],
            &["uv", "sync"][..],
        ] {
            assert_eq!(
                classify_command(&v(generic)),
                CommandFamily::Generic,
                "expected Generic for {generic:?}"
            );
        }

        for runner in [
            &["python", "-m", "pytest", "-q"][..],
            &["python3", "-m", "unittest", "discover"][..],
            &["python", "tests/test_reconciler.py"][..],
            &["python", "foo_test.py"][..],
            &["python", "tools/check_types.py"][..],
            &["python", "tools/run_noisy_tests.py"][..],
            &["python", "scripts/verify_release.py"][..],
            &["uv", "run", "pytest", "-q"][..],
            &["py", "-3.12", "tools/check_ops.py"][..],
        ] {
            assert_eq!(
                classify_command(&v(runner)),
                CommandFamily::TestRunner,
                "expected TestRunner for {runner:?}"
            );
        }

        for linter in [
            &["python", "-m", "ruff", "check", "."][..],
            &["uv", "run", "mypy", "src"][..],
        ] {
            assert_eq!(
                classify_command(&v(linter)),
                CommandFamily::Linter,
                "expected Linter for {linter:?}"
            );
        }
    }

    #[test]
    fn filter_test_runner_preserves_failure_diagnostics_on_nonzero_exit() {
        let mut raw_custom = String::new();
        for i in 0..80 {
            raw_custom.push_str(&format!("{{\"level\":\"info\",\"step\":{i}}}\n"));
        }
        for step in 1..=12 {
            raw_custom.push_str(&format!(
                "mismatch at step {step} expected alpha got beta\n"
            ));
        }
        let out_custom = filter_output_for_exit(CommandFamily::TestRunner, None, &raw_custom, 1);
        assert_ne!(out_custom, "tests: ok");
        assert!(
            out_custom.contains("mismatch at step 1"),
            "lost first diagnostic on exit 1: {out_custom}"
        );
        assert!(
            out_custom.contains("mismatch at step 12"),
            "lost tail diagnostic on exit 1: {out_custom}"
        );

        let mut raw_only_json = String::new();
        for i in 0..80 {
            raw_only_json.push_str(&format!("{{\"level\":\"info\",\"step\":{i}}}\n"));
        }
        let out_json = filter_output_for_exit(CommandFamily::TestRunner, None, &raw_only_json, 1);
        assert_ne!(out_json, "tests: ok");
        assert!(out_json.contains("\"step\":"), "{out_json}");

        let raw_passing_crash = "test_alpha (suite.TestCore) ... ok\n".repeat(20);
        assert!(raw_passing_crash.len() > TEST_RUNNER_PASSTHROUGH_BYTES);
        let out_pass_crash =
            filter_output_for_exit(CommandFamily::TestRunner, None, &raw_passing_crash, 1);
        assert_ne!(out_pass_crash, "tests: ok");
        assert!(out_pass_crash.contains("test_alpha"), "{out_pass_crash}");

        let mut raw_ok_check = String::new();
        for step in 0..130 {
            raw_ok_check.push_str(&format!(
                "{{\"level\": \"info\", \"check\": \"tools/check_ops.py\", \"step\": {step}}}\n"
            ));
        }
        raw_ok_check.push_str("CHECK_OPS_OK\n");
        assert_eq!(
            filter_output_for_exit(CommandFamily::TestRunner, None, &raw_ok_check, 0),
            "CHECK_OPS_OK"
        );
    }

    #[test]
    fn filter_test_runner_reports_grouped_passing_suites_even_when_tracebacks_exceed_cap() {
        let mut raw = String::new();
        for i in 0..4 {
            raw.push_str(&format!(
                "test_codec_{i} (test_codec.TestCodec.test_codec_{i}) ... ok\n"
            ));
        }
        for i in 0..4 {
            raw.push_str(&format!(
                "test_exp_{i} (test_exporter.TestExporter.test_exp_{i}) ... ok\n"
            ));
        }
        for i in 0..2 {
            raw.push_str(&format!(
                "test_norm_{i} (test_normalizer.TestNormalizer.test_norm_{i}) ... ok\n"
            ));
        }
        for f in 0..20 {
            raw.push_str(&format!(
                "ERROR: test_preexisting_{f} (test_normalizer.TestNormalizer.test_preexisting_{f})\n\
                 ----------------------------------------------------------------------\n\
                 Traceback (most recent call last):\n"
            ));
            for stack in 0..8 {
                raw.push_str(&format!(
                    "  File \"tests/test_normalizer.py\", line {}, in frame_{stack}\n    {}\n",
                    10 + stack,
                    "x".repeat(90)
                ));
            }
            raw.push_str("AssertionError: pre-existing failure\n\n");
        }
        raw.push_str("Ran 13 tests in 0.002s\nFAILED (failures=3)\n");

        let out = filter_output_for_exit(CommandFamily::TestRunner, None, &raw, 1);
        assert!(
            out.contains("[... middle truncated ...]"),
            "expected truncation above 2400B: {out}"
        );
        assert!(
            out.contains("passed (10): test_codec (4), test_exporter (4), test_normalizer (2)"),
            "missing grouped passing summary in tail: {out}"
        );

        assert_eq!(
            extract_passing_suite("tests/test_exporter.py::TestCls::test_ok PASSED [ 25%]"),
            Some("tests/test_exporter.py".into())
        );
        assert_eq!(
            extract_passing_suite("PASS src/foo.test.ts (1.2 s)"),
            Some("src/foo.test.ts".into())
        );
        assert_eq!(
            extract_passing_suite("test mod::sub::case ... ok"),
            Some("mod::sub".into())
        );
        assert_eq!(extract_passing_suite("ok  \tpkg/foo\t0.01s"), None);

        // Ensure `filter_test_runner_with_exit` recognizes `test mod::sub::case ... ok` end-to-end.
        let wrapper_raw = format!(
            "test alpha::one ... ok\n\
             test alpha::two ... ok\n\
             ERROR: broken_step\n\
             {}\n\
             AssertionError: failed\n",
            "x".repeat(200)
        );
        let wrapper_out = filter_output_for_exit(CommandFamily::TestRunner, None, &wrapper_raw, 1);
        assert!(
            wrapper_out.contains("passed (2): alpha (2)"),
            "missing `test mod::...` summary in TestRunner output: {wrapper_out}"
        );
    }

    #[test]
    fn python_src_import_hint_validates_modules_paths_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/ledgerflow")).unwrap();
        std::fs::write(root.join("src/ledgerflow/__init__.py"), "").unwrap();
        std::fs::write(root.join("src/solo_mod.py"), "VALUE = 1\n").unwrap();

        let err = "Traceback:\nModuleNotFoundError: No module named 'ledgerflow.core'\n";
        let hint = python_src_import_hint_with(root, 1, err, None).unwrap();
        assert_eq!(
            hint,
            "footnote hint: 'ledgerflow' lives under src/ — rerun with PYTHONPATH=src"
        );
        assert_eq!(
            format_output_with_hint(err, Some(&hint)),
            format!("{}\n{hint}\n", err.trim_end_matches('\n'))
        );

        let single_err = "ModuleNotFoundError: No module named 'solo_mod'\n";
        assert!(python_src_import_hint_with(root, 1, single_err, None).is_some());

        // Zero exit, already-set PYTHONPATH, missing file, or traversal/unclean module names stay quiet.
        assert_eq!(python_src_import_hint_with(root, 0, err, None), None);
        assert_eq!(
            python_src_import_hint_with(root, 1, err, Some(std::ffi::OsStr::new("src"))),
            None
        );
        assert_eq!(
            python_src_import_hint_with(
                root,
                1,
                "ModuleNotFoundError: No module named '../evil'",
                None
            ),
            None
        );
        assert_eq!(
            python_src_import_hint_with(
                root,
                1,
                "ModuleNotFoundError: No module named 'missing_pkg'",
                None
            ),
            None
        );

        // Symlink/junction under src/ is refused by no_links.
        let link_root = root.join("linked");
        let target = root.join("outside");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("sneaky.py"), "").unwrap();
        std::fs::create_dir_all(&link_root).unwrap();
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&target, link_root.join("src")).is_ok();
        #[cfg(windows)]
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link_root.join("src"))
            .arg(&target)
            .status()
            .is_ok_and(|s| s.success());
        if made {
            assert_eq!(
                python_src_import_hint_with(
                    &link_root,
                    1,
                    "ModuleNotFoundError: No module named 'sneaky'",
                    None
                ),
                None
            );
        }
    }
}

#[cfg(test)]
mod test_python_tracebacks {
    use super::*;

    /// `python -m unittest discover -s tests -v` with 3 failures, shaped like the LEAN-38 H2 run (#610).
    fn unittest_three_failures() -> String {
        let mut raw = String::from(
            "Discovering tests under tests/ with python -m unittest discover 
",
        );
        for i in 0..21 {
            raw.push_str(&format!(
                "test_case_{i} (tests.test_limit_guard.TestLimitGuard.test_case_{i}) ... ok\n"
            ));
        }
        raw.push_str(
            "test_cross_file_limit (tests.test_limit_guard.TestLimitGuard.test_cross_file_limit) ... FAIL\n\
             test_missing_key (tests.test_limit_guard.TestLimitGuard.test_missing_key) ... ERROR\n\
             test_prose_fix (tests.test_prose.TestProse.test_prose_fix) ... FAIL\n\
             \n\
             ======================================================================\n\
             ERROR: test_missing_key (tests.test_limit_guard.TestLimitGuard.test_missing_key)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
             \x20\x20File \"C:\\work\\proj\\tests\\test_limit_guard.py\", line 58, in test_missing_key\n\
             \x20\x20\x20\x20result = guard.check_all(self.payload, limits=self.limits)\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n\
             \x20\x20File \"C:\\work\\proj\\app\\guard.py\", line 112, in check_all\n\
             \x20\x20\x20\x20return [self._check_one(item, limits) for item in payload[\"items\"]]\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20~~~~~~~^^^^^^^^^\n\
             \x20\x20File \"C:\\work\\proj\\app\\guard.py\", line 112, in <listcomp>\n\
             \x20\x20\x20\x20return [self._check_one(item, limits) for item in payload[\"items\"]]\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n\
             \x20\x20File \"C:\\work\\proj\\app\\guard.py\", line 87, in _check_one\n\
             \x20\x20\x20\x20limit = limits[item.kind][item.scope]\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20~~~~~~~~~~~~~~~~^^^^^^^^^^^^^\n\
             KeyError: 'workspace'\n\
             \n\
             ======================================================================\n\
             FAIL: test_cross_file_limit (tests.test_limit_guard.TestLimitGuard.test_cross_file_limit)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
             \x20\x20File \"C:\\work\\proj\\tests\\test_limit_guard.py\", line 41, in test_cross_file_limit\n\
             \x20\x20\x20\x20self.assertEqual(guard.remaining(\"a.py\", \"b.py\"), 3)\n\
             AssertionError: 5 != 3\n\
             \n\
             ======================================================================\n\
             FAIL: test_prose_fix (tests.test_prose.TestProse.test_prose_fix)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
             \x20\x20File \"C:\\work\\proj\\tests\\test_prose.py\", line 23, in test_prose_fix\n\
             \x20\x20\x20\x20self.assertIn(\"durable\", render_summary(self.notes))\n\
             AssertionError: 'durable' not found in 'Notes: 4 items kept, 0 pinned'\n\
             \n\
             ----------------------------------------------------------------------\n\
             Ran 24 tests in 0.031s\n\
             \n\
             FAILED (failures=2, errors=1)\n",
        );
        raw
    }

    #[test]
    fn unittest_three_failures_shrink_by_70_percent_and_keep_every_name_and_message() {
        let raw = unittest_three_failures();
        assert_eq!(raw.len(), 3855, "fixture must match the LEAN-38 size");
        let out = filter_output_for_exit(CommandFamily::TestRunner, None, &raw, 1);
        assert!(
            out.len() * 100 <= raw.len() * 30,
            "expected >=70% reduction, got {} -> {}B:\n{out}",
            raw.len(),
            out.len()
        );
        for must in [
            "ERROR: test_missing_key (tests.test_limit_guard.TestLimitGuard.test_missing_key)",
            "FAIL: test_cross_file_limit (tests.test_limit_guard.TestLimitGuard.test_cross_file_limit)",
            "FAIL: test_prose_fix (tests.test_prose.TestProse.test_prose_fix)",
            "KeyError: 'workspace'",
            "AssertionError: 5 != 3",
            "AssertionError: 'durable' not found in 'Notes: 4 items kept, 0 pinned'",
            "guard.py:87 in _check_one",
            "test_limit_guard.py:41",
            "test_prose.py:23",
            "Ran 24 tests in 0.031s",
            "FAILED (failures=2, errors=1)",
        ] {
            assert!(out.contains(must), "missing {must:?}:\n{out}");
        }
        for gone in [
            "=====",
            "-----",
            "Traceback (most recent call last)",
            "^^^^",
        ] {
            assert!(!out.contains(gone), "kept {gone:?}:\n{out}");
        }
    }

    #[test]
    fn unittest_keeps_project_frame_and_library_frame_but_not_the_rest() {
        let raw = "======================================================================\n\
             ERROR: test_a (tests.test_a.A.test_a)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
             \x20\x20File \"/srv/app/tests/test_a.py\", line 9, in test_a\n\
             \x20\x20\x20\x20run()\n\
             \x20\x20File \"/srv/app/app/core.py\", line 4, in run\n\
             \x20\x20\x20\x20fetch()\n\
             \x20\x20File \"/usr/lib/python3.12/site-packages/requests/api.py\", line 59, in get\n\
             \x20\x20\x20\x20raise Boom\n\
             ValueError: bad url\n\
             \n\
             ----------------------------------------------------------------------\n\
             Ran 1 test in 0.001s\n";
        let out = compact_python_failures(raw);
        assert_eq!(
            out,
            "ERROR: test_a (tests.test_a.A.test_a)\n  /srv/app/app/core.py:4 in run\n  \
             /usr/lib/python3.12/site-packages/requests/api.py:59 in get\nValueError: bad url\n\
             Ran 1 test in 0.001s"
        );
    }

    #[test]
    fn unittest_chained_or_traceback_less_blocks_stay_verbatim() {
        let chained = "ERROR: test_a (t.A.test_a)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n  File \"a.py\", line 1, in f\n    x\nKeyError: 'k'\n\n\
             During handling of the above exception, another exception occurred:\n\n\
             Traceback (most recent call last):\n  File \"a.py\", line 3, in f\n    y\nValueError: v\n\n\
             ----------------------------------------------------------------------\nRan 1 test in 0.1s\n";
        assert_eq!(compact_python_failures(chained), chained);
        let bare = "FAIL: test_b (t.A.test_b)\n\
             ----------------------------------------------------------------------\n\
             AssertionError: odd shape\n\n\
             ----------------------------------------------------------------------\nRan 1 test in 0.1s\n";
        assert_eq!(compact_python_failures(bare), bare);
    }

    #[test]
    fn pytest_tracebacks_shrink_to_id_location_and_e_lines() {
        let mut raw = String::from(
            "============================= test session starts =============================\n\
             platform linux -- Python 3.12.1, pytest-8.0.0\ncollected 3 items\n\n\
             tests/test_a.py .F.                                                      [100%]\n\n\
             =================================== FAILURES ===================================\n\
             ______________________________ test_total_mismatch _____________________________\n\n\
             \x20\x20\x20\x20def test_total_mismatch():\n\
             \x20\x20\x20\x20\x20\x20\x20\x20order = make_order(items=3)\n\
             >       assert order.total() == 30\n\
             E       assert 25 == 30\n\
             E        +  where 25 = <bound method Order.total of <Order 3>>()\n\
             E        +    where <bound method Order.total of <Order 3>> = <Order 3>.total\n\n\
             tests/test_a.py:14: AssertionError\n\
             ----------------------------- Captured stdout call -----------------------------\n",
        );
        for i in 0..12 {
            raw.push_str(&format!("debug line {i} with some captured output text\n"));
        }
        raw.push_str(
            "_______________________________ test_lookup_error ______________________________\n\n\
             >       return cache[key]\n\
             E       KeyError: 'missing'\n\n\
             src/cache.py:31: KeyError\n\
             =========================== short test summary info ============================\n\
             FAILED tests/test_a.py::test_total_mismatch - assert 25 == 30\n\
             FAILED tests/test_a.py::test_lookup_error - KeyError: 'missing'\n\
             ========================= 2 failed, 1 passed in 0.12s ==========================\n",
        );
        let out = filter_output_for_exit(CommandFamily::TestRunner, None, &raw, 1);
        for must in [
            "test_total_mismatch",
            "tests/test_a.py:14: AssertionError",
            "E       assert 25 == 30",
            "test_lookup_error",
            "src/cache.py:31: KeyError",
            "E       KeyError: 'missing'",
            "FAILED tests/test_a.py::test_lookup_error - KeyError: 'missing'",
            "2 failed, 1 passed in 0.12s",
        ] {
            assert!(out.contains(must), "missing {must:?}:\n{out}");
        }
        for gone in ["debug line 3", "make_order", "Captured stdout"] {
            assert!(!out.contains(gone), "kept {gone:?}:\n{out}");
        }
        assert!(
            out.len() * 100 <= raw.len() * 50,
            "{} -> {}",
            raw.len(),
            out.len()
        );
    }

    /// Other runners reach the filter untouched by the Python pass: it must not change their text at all.
    #[test]
    fn non_python_runners_are_not_compacted() {
        let cargo = "running 2 tests\ntest a ... ok\ntest b ... FAILED\n\nfailures:\n\n---- b stdout ----\n\
             thread 'b' panicked at src/lib.rs:9:5:\nassertion `left == right` failed\n  left: 1\n right: 2\n\n\
             failures:\n    b\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored;\n";
        let jest = "FAIL src/grid.test.js\n  ● groups by language\n\n    expect(received).toBe(expected)\n\n\
             Expected: 2\nReceived: 1\n\n      at Object.<anonymous> (src/grid.test.js:12:20)\n\n\
             Tests:       1 failed, 1 passed, 2 total\n";
        let node = "✖ src\\grid.test.js (41.6ms)\n✔ groups by language (4.8ms)\nℹ tests 2\nℹ pass 1\nℹ fail 1\n";
        for raw in [cargo, jest, node] {
            assert!(
                matches!(compact_python_failures(raw), Cow::Borrowed(_)),
                "{raw}"
            );
        }
        let out = filter_test_runner(jest);
        assert!(
            out.contains("FAIL src/grid.test.js") && out.contains("Tests:       1 failed"),
            "{out}"
        );
    }

    #[test]
    fn small_python_failure_output_passes_through_unchanged() {
        let raw = "FAIL: test_a (t.A.test_a)\nTraceback (most recent call last):\n  File \"a.py\", line 1, in f\nAssertionError\n";
        assert!(raw.len() <= TEST_RUNNER_PASSTHROUGH_BYTES);
        assert_eq!(filter_test_runner(raw), raw);
    }
}
