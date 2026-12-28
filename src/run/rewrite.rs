use super::*;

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
pub(super) fn format_exe_for_shell(exe: &Path, shell: Shell) -> String {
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
pub(super) const CLAUDE_WINDOWS_BASH_MAX_LEN: usize = 8_000;

/// A rewrite stays well below that limit, so adding `footnote run -- ` never turns a command that runs into one that fails.
pub(super) const REWRITE_MAX_LEN: usize = 7_000;

/// The length a command takes once the agent's shell quotes it: each `'` grows to about six characters there.
pub(super) fn quoted_len(cmd: &str) -> usize {
    cmd.len() + 5 * cmd.matches('\'').count()
}

/// Why a Bash command from Claude Code on Windows is too long to run, or `None` when it fits.
pub(super) fn too_long_for_claude_windows_bash(
    cmd: &str,
    agent: &str,
    tool: &str,
) -> Option<String> {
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

pub(super) fn rewrite_points(
    cmd: &str,
    shell: Shell,
) -> Result<Vec<(usize, RunFlags)>, &'static str> {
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
pub(super) fn has_shell_escape_or_ansi_quote(cmd: &str) -> bool {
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
pub(super) fn is_safe_env_prefix(word: &str) -> bool {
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
pub(super) fn stage_is_read_only(stage: &str) -> bool {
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
pub(super) fn has_short_flag(args: &[&str], needle: char) -> bool {
    args.iter().any(|a| {
        if !a.starts_with('-') || a.starts_with("--") || a.len() < 2 {
            return false;
        }
        let cluster = a[1..].split('=').next().unwrap_or("");
        cluster.contains(needle)
    })
}

#[cfg(all(feature = "memory", feature = "code"))]
pub(super) fn argv_is_read_only(argv: &[&str]) -> bool {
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
                let flags = &rest[1..1 + dash_pos];
                let mut i = 0;
                while let Some(&f) = flags.get(i) {
                    if f == "--max-bytes" {
                        let Some(val) = flags.get(i + 1) else {
                            return false;
                        };
                        if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                            return false;
                        }
                        i += 2;
                    } else if let Some(val) = f.strip_prefix("--max-bytes=") {
                        if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                            return false;
                        }
                        i += 1;
                    } else if f.starts_with('-') {
                        i += 1;
                    } else {
                        return false;
                    }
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
/// Flags that make a test or lint run write to tracked files or leave a report behind, matched exactly.
#[cfg(all(feature = "memory", feature = "code"))]
const MUTATING_FLAGS: &[&str] = &[
    "-i",
    "-o",
    "-w",
    "--unsafe-fixes",
    "--add-noqa",
    "--watch",
    "--cache-clear",
];
/// Flag prefixes with the same effect (`--fix`, `--fix-only`, `--output=...`, `--junit-xml`, `--cov-report=html`).
#[cfg(all(feature = "memory", feature = "code"))]
const MUTATING_FLAG_PREFIXES: &[&str] = &[
    "--fix",
    "--output",
    "--junit",
    "--html",
    "--xml",
    "--cov-report",
    "--report",
    "--write",
    "--in-place",
];

#[cfg(all(feature = "memory", feature = "code"))]
pub(super) fn check_args_are_read_only(args: &[&str]) -> bool {
    !args.iter().any(|a| {
        MUTATING_FLAGS.contains(a) || MUTATING_FLAG_PREFIXES.iter().any(|p| a.starts_with(p))
    })
}

/// `python -m unittest|pytest|mypy|flake8|ruff check ...` and `python tools/lint_check.py ...`.
#[cfg(all(feature = "memory", feature = "code"))]
pub(super) fn python_check_is_read_only(rest: &[&str]) -> bool {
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
pub(super) fn uniq_is_read_only(args: &[&str]) -> bool {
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
pub(super) fn git_is_read_only(args: &[&str]) -> bool {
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

pub(super) fn render_rewrite(cmd: &str, bin_cmd: &str, inserts: Vec<(usize, RunFlags)>) -> String {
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
pub(super) struct RunFlags {
    /// Output piped into `tail` or `-Last`: the closing note would take one of the last lines.
    no_footer: bool,
    /// Stderr sent elsewhere (`2>/dev/null`, `2>err.txt`): it must not be merged into what the agent reads.
    raw_stderr: bool,
    /// Byte offset after the last command word where an explicit `.` path should be inserted.
    append_dot_at: Option<usize>,
}

/// Whether a part starts with the word that closes a bash loop, `if` or `case`.
pub(super) fn closes_compound(part: &str) -> bool {
    matches!(part.split_whitespace().next(), Some("done" | "fi" | "esac"))
}

/// One top-level part of a command line: the bytes between `&&`, `||`, `;` and newlines, with the offsets of its `|`
/// pipes, where its output goes, and whether it holds a group or input redirect (`opaque`), which leaves it alone.
pub(super) struct LinePart {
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
pub(super) fn line_parts(cmd: &str) -> Option<Vec<LinePart>> {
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
                        if matches!(b[i], b'\'' | b'"') {
                            return None;
                        }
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
pub(super) fn part_rewrite_point(
    cmd: &str,
    part: &LinePart,
    shell: Shell,
) -> Option<(usize, RunFlags)> {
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
pub(super) fn rg_needs_explicit_dot(argv: &[String]) -> bool {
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
pub(super) fn git_waits_on_user(argv: &[String]) -> bool {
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
/// Short `-w` and `-f` flags are checked per command so valued or non-watch flags (such as `npm -w pkg ci`,
/// `pnpm -w add x`, `docker build -f Dockerfile .`, `kubectl get -f manifest.yaml`, or `make -f Makefile`)
/// are not mistaken for watchers or log followers.
pub(super) fn keeps_running(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    let rest = &argv[1..];
    if rest.iter().any(|a| {
        matches!(
            a.to_ascii_lowercase().as_str(),
            "dev"
                | "serve"
                | "start"
                | "preview"
                | "watch"
                | "--watch"
                | "--follow"
                | "--web"
                | "-it"
        )
    }) {
        return true;
    }

    let bin = Path::new(first)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bin = bin.as_str();
    let sub = subcommand_of(argv).map(str::to_ascii_lowercase);
    let sub = sub.as_deref();

    if has_watch_short_flag(bin, sub, rest) {
        return true;
    }

    match (bin, sub) {
        ("tail", _) => has_follow_flag(rest, true),
        ("journalctl", _) => has_follow_flag(rest, false),
        ("docker" | "podman" | "nerdctl" | "kubectl", Some("logs")) => rest
            .iter()
            .position(|a| a.eq_ignore_ascii_case("logs"))
            .is_some_and(|i| has_follow_flag(&rest[i + 1..], false)),
        ("docker" | "podman" | "nerdctl", Some("compose")) => docker_compose_subcommand(rest)
            .is_some_and(|(compose_sub, after)| {
                compose_sub.eq_ignore_ascii_case("logs") && has_follow_flag(&rest[after..], false)
            }),
        _ => false,
    }
}

fn has_watch_short_flag(bin: &str, sub: Option<&str>, args: &[String]) -> bool {
    // Package managers use `-w` for workspaces (valued in npm, boolean `--workspace-root` in pnpm).
    // npm only forwards `-w` after `--`; pnpm, yarn, and bun also forward flags placed after a script name.
    if matches!(bin, "npm" | "pnpm" | "yarn" | "bun") {
        if args
            .iter()
            .position(|a| a == "--")
            .is_some_and(|dash_dash| args[dash_dash + 1..].iter().any(|a| a == "-w"))
        {
            return true;
        }
        if bin == "npm" {
            return false;
        }
        let Some(sub) = sub else {
            return false;
        };
        let Some(sub_idx) = args.iter().position(|a| a.eq_ignore_ascii_case(sub)) else {
            return false;
        };
        let after_sub = &args[sub_idx + 1..];
        return match sub {
            "run" | "run-script" | "exec" | "dlx" | "x" => after_sub
                .iter()
                .skip_while(|a| a.starts_with('-'))
                .skip(1)
                .any(|a| a == "-w"),
            "build" | "lint" => after_sub.iter().any(|a| a == "-w"),
            _ => false,
        };
    }
    if matches!(
        bin,
        "make"
            | "just"
            | "python"
            | "python3"
            | "py"
            | "docker"
            | "podman"
            | "nerdctl"
            | "go"
            | "cargo"
            | "git"
            | "gh"
            | "find"
            | "fd"
            | "tree"
            | "du"
            | "uv"
            | "pip"
            | "pip3"
            | "dotnet"
            | "mvn"
            | "mvnw"
            | "gradle"
            | "gradlew"
    ) {
        return false;
    }
    args.iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "-w")
}

fn has_follow_flag(args: &[String], accept_upper_f: bool) -> bool {
    args.iter().take_while(|a| a.as_str() != "--").any(|a| {
        if a == "-f" || (accept_upper_f && a == "-F") {
            return true;
        }
        a.starts_with('-')
            && !a.starts_with("--")
            && a.len() > 2
            && a[1..].bytes().all(|b| b.is_ascii_alphabetic())
            && (a[1..].contains('f') || (accept_upper_f && a[1..].contains('F')))
    })
}

/// Returns the `docker compose` subcommand and the index immediately after it in `args`.
fn docker_compose_subcommand(args: &[String]) -> Option<(&str, usize)> {
    const COMPOSE_VALUED_FLAGS: &[&str] = &[
        "-f",
        "--file",
        "-p",
        "--project-name",
        "--profile",
        "--project-directory",
        "--env-file",
        "--ansi",
        "--progress",
        "--parallel",
    ];
    let mut i = args
        .iter()
        .position(|a| a.eq_ignore_ascii_case("compose"))?
        + 1;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            return None;
        }
        if COMPOSE_VALUED_FLAGS.contains(&a) {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return Some((a, i + 1));
    }
    None
}

/// Binaries whose every run is worth the generic filter.
const ALWAYS_WRAPPED: &[&str] = &[
    "find", "fd", "tree", "du", "make", "mvn", "mvnw", "gradle", "gradlew",
];
/// Binaries worth wrapping only for these subcommands.
const WRAPPED_SUBCOMMANDS: &[(&str, &[&str])] = &[
    ("cargo", &["fmt", "install", "update", "fetch", "tree"]),
    ("uv", &["sync", "lock", "add", "remove", "pip"]),
    ("pip", &["install", "list"]),
    ("pip3", &["install", "list"]),
    ("dotnet", &["build", "test", "restore", "format"]),
    ("go", &["build", "vet", "mod"]),
    ("docker", &["build", "ps", "images", "logs", "pull"]),
    ("kubectl", &["get", "describe", "logs"]),
];
/// `npm`, `pnpm`, `yarn` and `bun` subcommands worth wrapping outright.
const PACKAGE_MANAGER_WRAPPED: &[&str] = &[
    "ci", "install", "i", "add", "build", "lint", "audit", "outdated", "ls", "list",
];
/// `npm`, `pnpm`, `yarn` and `bun` subcommands that run another tool, worth wrapping when it names a build word.
const PACKAGE_MANAGER_RUNNERS: &[&str] = &["run", "run-script", "exec", "dlx", "x"];
/// `gh` subcommands that print little or open something.
const GH_UNWRAPPED: &[&str] = &[
    "auth",
    "browse",
    "codespace",
    "extension",
    "alias",
    "config",
];
/// Words that make an `npx` or package-manager run a build, test or install.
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

/// Commands outside the dedicated filters that still print enough to be worth the generic filter (long output is cut
/// to its head, tail and error lines, with the full text kept behind a handle). Everything else is left alone.
pub(super) fn worth_wrapping(argv: &[String]) -> bool {
    let bin = Path::new(&argv[0])
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let sub = subcommand_of(argv).map(str::to_ascii_lowercase);
    if keeps_running(argv) {
        return false;
    }
    let sub_in = |list: &[&str]| sub.as_deref().is_some_and(|s| list.contains(&s));
    let names_build = || {
        argv[1..]
            .iter()
            .any(|a| BUILD_WORDS.contains(&a.to_ascii_lowercase().as_str()))
    };
    let bin = bin.as_str();
    if ALWAYS_WRAPPED.contains(&bin) {
        return true;
    }
    if let Some((_, subs)) = WRAPPED_SUBCOMMANDS.iter().find(|(b, _)| *b == bin) {
        return sub_in(subs);
    }
    match bin {
        "npx" | "pnpx" | "bunx" => names_build(),
        "npm" | "pnpm" | "yarn" | "bun" => {
            sub_in(PACKAGE_MANAGER_WRAPPED) || (sub_in(PACKAGE_MANAGER_RUNNERS) && names_build())
        }
        "gh" => {
            !sub_in(GH_UNWRAPPED)
                && !argv[1..]
                    .iter()
                    .any(|a| a == "-q" || a.starts_with("--jq") || a.starts_with("--template"))
        }
        _ => false,
    }
}

/// Whether a pipeline stage only keeps the first or last lines: `head`/`tail` with at most a line count, or PowerShell
/// `Select-Object -First/-Last N`. `Some(true)` when it keeps the last ones, `None` for any other stage.
pub(super) fn trims_lines(stage: &str) -> Option<bool> {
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

pub(super) fn is_env_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Words of a simple command with the byte span `(start, end, unquoted_word)` where each starts and ends.
pub(super) fn word_spans(s: &str) -> Option<Vec<(usize, usize, String)>> {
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
    let words: Vec<String> = word_spans(s)?
        .into_iter()
        .map(|(_, _, word)| word)
        .filter(|word| !word.is_empty())
        .collect();
    (!words.is_empty()).then_some(words)
}

#[cfg(test)]
mod tests {
    use super::line_parts;

    #[test]
    fn line_parts_fails_closed_on_quoted_redirect_targets() {
        assert!(line_parts("git status > 'a;cargo test;echo '").is_none());
        assert!(line_parts(r#"git status > "a;cargo test""#).is_none());
        assert!(line_parts("git status >foo'bar;baz'").is_none());
        assert!(line_parts("git status > out.txt").is_some());
    }
}
