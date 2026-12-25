//! Shell command classification: tool names for `err:cmd:<tool>:exit<N>` signatures (#84).
//!
//! Two surfaces read the same tool table ([`TOOLS`]):
//! - the **shell** surface parses a real command line (`normalize_command_tool`);
//! - the **text** surface scans free prose or logs for `<tool> <subcommand>` word pairs
//!   (`extract_text_command_exit_signatures`).
//!
//! The table holds the tools, their subcommands and how each surface treats them. The differences
//! between the surfaces are intentional and live in the table, not in two copies of the matching code:
//! - Shell sees an argument list, so it skips leading flags (`cargo +nightly test`) and reads the
//!   `npm run <script>` name as typed. Text sees only the next word, already lowercased and stripped
//!   of any directory and `.exe`-style suffix.
//! - Prose contains ordinary English, so text needs a listed subcommand for `go`, `gh` and `uv` (the
//!   word "go" alone is not a tool call); shell accepts the bare name.
//! - Text recognises `webpack`; shell does not. Shell also knows the long tail of single tools
//!   (`node`, `make`, `curl`, `tar`, ...) that are too common in prose to treat as commands.
//! - Shell reads `python -m <module>` from the argument list; text reports plain `python`.
//! - Shell unwraps shell wrappers (`bash -c`), `footnote run --` and `uv run`; text never does.

use super::sanitize_sig_part;

pub(super) const CARGO_SUBCMDS: &[&str] = &[
    "build", "test", "clippy", "check", "run", "fmt", "doc", "bench", "install", "publish",
    "update", "nextest", "add", "fetch", "package",
];
pub(super) const GIT_SUBCMDS: &[&str] = &[
    "commit",
    "push",
    "pull",
    "fetch",
    "merge",
    "rebase",
    "checkout",
    "switch",
    "worktree",
    "clone",
    "cherry-pick",
    "bisect",
    "apply",
    "am",
    "stash",
    "tag",
    "status",
    "diff",
];
pub(super) const PM_SUBCMDS: &[&str] = &[
    "test",
    "build",
    "install",
    "ci",
    "publish",
    "lint",
    "exec",
    "add",
    "typecheck",
    "check",
    "dev",
];
pub(super) const GO_SUBCMDS: &[&str] =
    &["test", "build", "vet", "run", "mod", "generate", "install"];
pub(super) const DOCKER_SUBCMDS: &[&str] = &["build", "compose", "run", "push", "pull", "exec"];
pub(super) const GH_SUBCMDS: &[&str] =
    &["pr", "issue", "run", "workflow", "release", "api", "auth"];
pub(super) const UV_SUBCMDS: &[&str] = &["sync", "run", "pip", "venv", "build", "publish", "test"];
pub(super) const DOTNET_SUBCMDS: &[&str] = &["build", "test", "run", "restore", "publish"];

/// Which command surface is being classified.
#[derive(Clone, Copy)]
enum Surface {
    Shell,
    Text,
}

/// How a surface treats a tool.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Recognition {
    /// Not a tool on this surface.
    No,
    /// `<tool>_<subcommand>` with a listed subcommand, otherwise the bare tool name.
    Bare,
    /// `<tool>_<subcommand>` only; without a listed subcommand the words are not a command.
    SubcommandOnly,
}

struct Tool {
    name: &'static str,
    subcommands: &'static [&'static str],
    /// `<tool> run <script>` reports `<tool>_<script>` (package managers).
    run_script: bool,
    shell: Recognition,
    text: Recognition,
}

impl Tool {
    /// A tool with subcommands. Shell always accepts the bare name; `text` says how prose is treated.
    const fn with_subcommands(
        name: &'static str,
        subcommands: &'static [&'static str],
        text: Recognition,
    ) -> Self {
        Self {
            name,
            subcommands,
            run_script: false,
            shell: Recognition::Bare,
            text,
        }
    }

    /// A package manager: subcommands plus `run <script>`, bare name on both surfaces.
    const fn package_manager(name: &'static str) -> Self {
        Self {
            name,
            subcommands: PM_SUBCMDS,
            run_script: true,
            shell: Recognition::Bare,
            text: Recognition::Bare,
        }
    }

    /// A tool with no subcommands, known to both surfaces.
    const fn both(name: &'static str) -> Self {
        Self::single(name, Recognition::Bare, Recognition::Bare)
    }

    /// A tool known to the shell surface only.
    const fn shell_only(name: &'static str) -> Self {
        Self::single(name, Recognition::Bare, Recognition::No)
    }

    /// A tool known to the text surface only.
    const fn text_only(name: &'static str) -> Self {
        Self::single(name, Recognition::No, Recognition::Bare)
    }

    const fn single(name: &'static str, shell: Recognition, text: Recognition) -> Self {
        Self {
            name,
            subcommands: &[],
            run_script: false,
            shell,
            text,
        }
    }

    fn recognition(&self, surface: Surface) -> Recognition {
        match surface {
            Surface::Shell => self.shell,
            Surface::Text => self.text,
        }
    }
}

const TOOLS: &[Tool] = &[
    Tool::with_subcommands("cargo", CARGO_SUBCMDS, Recognition::Bare),
    Tool::with_subcommands("git", GIT_SUBCMDS, Recognition::Bare),
    Tool::with_subcommands("docker", DOCKER_SUBCMDS, Recognition::Bare),
    Tool::with_subcommands("dotnet", DOTNET_SUBCMDS, Recognition::Bare),
    Tool::with_subcommands("go", GO_SUBCMDS, Recognition::SubcommandOnly),
    Tool::with_subcommands("gh", GH_SUBCMDS, Recognition::SubcommandOnly),
    Tool::with_subcommands("uv", UV_SUBCMDS, Recognition::SubcommandOnly),
    Tool::package_manager("npm"),
    Tool::package_manager("pnpm"),
    Tool::package_manager("yarn"),
    Tool::package_manager("bun"),
    // `python` on the shell surface is resolved by `python_tool` (it reads `-m <module>`) before the
    // table lookup; the entry makes the text surface recognise the bare name.
    Tool::both("python"),
    Tool::both("rustc"),
    Tool::both("pytest"),
    Tool::both("jest"),
    Tool::both("vitest"),
    Tool::both("tsc"),
    Tool::both("eslint"),
    Tool::both("ruff"),
    Tool::both("mypy"),
    Tool::both("cmake"),
    Tool::both("ninja"),
    Tool::both("msbuild"),
    Tool::both("wrangler"),
    Tool::both("gradle"),
    Tool::both("mvn"),
    Tool::both("kubectl"),
    Tool::both("terraform"),
    Tool::text_only("webpack"),
    Tool::shell_only("rustfmt"),
    Tool::shell_only("mocha"),
    Tool::shell_only("prettier"),
    Tool::shell_only("biome"),
    Tool::shell_only("flake8"),
    Tool::shell_only("black"),
    Tool::shell_only("pip"),
    Tool::shell_only("node"),
    Tool::shell_only("deno"),
    Tool::shell_only("make"),
    Tool::shell_only("gcc"),
    Tool::shell_only("clang"),
    Tool::shell_only("g++"),
    Tool::shell_only("javac"),
    Tool::shell_only("cf"),
    Tool::shell_only("sqlite3"),
    Tool::shell_only("psql"),
    Tool::shell_only("mysql"),
    Tool::shell_only("curl"),
    Tool::shell_only("ssh"),
    Tool::shell_only("scp"),
    Tool::shell_only("rsync"),
    Tool::shell_only("tar"),
    Tool::shell_only("footnote"),
];

fn find_tool(bin: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == bin)
}

/// The listed subcommand spelled like `word` (case-insensitive), in its table spelling.
fn find_subcommand(subs: &'static [&'static str], word: &str) -> Option<&'static str> {
    subs.iter().copied().find(|s| s.eq_ignore_ascii_case(word))
}

/// The tool identifier for `tool` on `surface`, given the subcommand and `run <script>` name the
/// surface found. Shared by both surfaces, so a rule change lands in one place.
fn classify(
    tool: &Tool,
    surface: Surface,
    subcommand: Option<&'static str>,
    run_script: Option<&str>,
) -> Option<String> {
    let recognition = tool.recognition(surface);
    if recognition == Recognition::No {
        return None;
    }
    if tool.run_script
        && let Some(script) = run_script.and_then(sanitize_sig_part)
    {
        return Some(format!("{}_{script}", tool.name));
    }
    match subcommand {
        Some(sub) => Some(format!("{}_{}", tool.name, sub.replace('-', "_"))),
        None if recognition == Recognition::SubcommandOnly => None,
        None => Some(tool.name.replace('+', "pp")),
    }
}

/// How a character relates to shell quoting.
enum Quoting {
    /// Opens a quoted run.
    Open,
    /// Closes the quoted run.
    Close,
    /// A backslash inside double quotes and the character it escapes.
    Escaped(char),
    /// Any other character inside quotes.
    Inside,
    /// A character outside any quotes.
    Outside,
}

/// Advance the quote state over `c` (shared by segment splitting and tokenizing).
fn quote_step(
    quote: &mut Option<char>,
    c: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Quoting {
    if let Some(q) = *quote {
        if c == q {
            *quote = None;
            Quoting::Close
        } else if c == '\\'
            && q == '"'
            && let Some(next) = chars.next()
        {
            Quoting::Escaped(next)
        } else {
            Quoting::Inside
        }
    } else if c == '"' || c == '\'' {
        *quote = Some(c);
        Quoting::Open
    } else {
        Quoting::Outside
    }
}

/// Split a command line on unquoted `;`, `&&` and `||`, keeping each segment's quotes.
fn split_shell_segments(cmd: &str) -> Vec<String> {
    fn end_segment(segments: &mut Vec<String>, cur: &mut String) {
        if cur.trim().is_empty() {
            cur.clear();
        } else {
            segments.push(std::mem::take(cur));
        }
    }
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        match quote_step(&mut quote, c, &mut chars) {
            Quoting::Open | Quoting::Close | Quoting::Inside => cur.push(c),
            Quoting::Escaped(next) => {
                cur.push(c);
                cur.push(next);
            }
            Quoting::Outside => match c {
                ';' => end_segment(&mut segments, &mut cur),
                '&' | '|' if chars.peek() == Some(&c) => {
                    chars.next();
                    end_segment(&mut segments, &mut cur);
                }
                _ => cur.push(c),
            },
        }
    }
    if !cur.trim().is_empty() {
        segments.push(cur);
    }
    segments
}

/// Split one segment into whitespace-separated words, removing quotes and double-quote escapes.
fn tokenize_shell(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = seg.chars().peekable();
    while let Some(c) = chars.next() {
        match quote_step(&mut quote, c, &mut chars) {
            Quoting::Open | Quoting::Close => {}
            Quoting::Escaped(next) => cur.push(next),
            Quoting::Inside => cur.push(c),
            Quoting::Outside if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            Quoting::Outside => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub(super) fn normalize_bin_name(raw: &str) -> String {
    let mut out = String::new();
    normalize_bin_name_into(raw, &mut out);
    out
}

/// `normalize_bin_name` into a reusable buffer (cleared first), so scanning a long log allocates
/// only while the buffer grows.
pub(super) fn normalize_bin_name_into(raw: &str, out: &mut String) {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    out.clear();
    out.push_str(base);
    out.make_ascii_lowercase();
    let keep = [".exe", ".cmd", ".bat", ".ps1"]
        .iter()
        .find_map(|ext| out.strip_suffix(ext))
        .map_or(out.len(), str::len);
    out.truncate(keep);
    let alias = if out == "py" || out == "python3" || out.starts_with("python3.") {
        "python"
    } else if out == "pip3" {
        "pip"
    } else if out == "nodejs" {
        "node"
    } else {
        return;
    };
    out.clear();
    out.push_str(alias);
}

/// The first argument that is not a flag, when it is one of `subs`.
fn first_subcmd(args: &[String], subs: &'static [&'static str]) -> Option<&'static str> {
    let arg = args
        .iter()
        .find(|a| !(a.starts_with('-') || a.starts_with('+')))?;
    find_subcommand(subs, arg)
}

/// `python -m <module>` is `pytest` for pytest and `python_<module>` otherwise; plain `python` when no
/// usable module follows.
fn python_tool(args: &[String]) -> String {
    if let Some(pos) = args.iter().position(|a| a == "-m")
        && let Some(module) = args.get(pos + 1)
        && let Some(m) = sanitize_sig_part(module)
    {
        return if m == "pytest" {
            "pytest".to_string()
        } else {
            format!("python_{m}")
        };
    }
    "python".to_string()
}

fn normalize_segment_tool(seg: &str, depth: usize) -> Option<String> {
    if depth > 2 {
        return None;
    }
    let tokens = tokenize_shell(seg);
    if tokens.is_empty() {
        return None;
    }
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let low = t.to_ascii_lowercase();
        // Skip env assignments (`FOO=bar`, `$env:FOO=...`) and transparent wrappers.
        if t.starts_with("$env:") || (t.contains('=') && !t.starts_with('-')) {
            // PowerShell `$env:VAR = 'val'` has separate `=` and value tokens.
            if t.starts_with("$env:") && tokens.get(i + 1).is_some_and(|n| n == "=") {
                i += 3;
            } else {
                i += 1;
            }
            continue;
        }
        if matches!(
            low.as_str(),
            "sudo" | "env" | "time" | "nice" | "nohup" | "npx"
        ) {
            i += 1;
            continue;
        }
        break;
    }
    let bin = normalize_bin_name(tokens.get(i)?);
    let args = &tokens[i + 1..];

    // Skip non-tool directory/env setup builtins.
    if matches!(
        bin.as_str(),
        "cd" | "set-location"
            | "sl"
            | "pushd"
            | "popd"
            | "export"
            | "set"
            | "unset"
            | "echo"
            | "write-output"
            | "true"
            | "false"
            | "sleep"
            | "start-sleep"
    ) {
        return None;
    }

    // Unwrap shell wrappers (`pwsh -Command "..."`, `bash -c "..."`, `cmd /c "..."`).
    if matches!(
        bin.as_str(),
        "bash" | "sh" | "zsh" | "pwsh" | "powershell" | "cmd"
    ) {
        for (idx, arg) in args.iter().enumerate() {
            let low = arg.to_ascii_lowercase();
            if matches!(low.as_str(), "-c" | "/c" | "-command")
                && let Some(inner) = args.get(idx + 1)
            {
                return normalize_command_tool_inner(inner, depth + 1);
            }
        }
        return None;
    }

    // Unwrap `footnote run -- <cmd>` and `uv run <cmd>`.
    if bin == "footnote"
        && args.first().is_some_and(|a| a == "run")
        && let Some(sep) = args.iter().position(|a| a == "--")
        && let Some(rest) = args.get(sep + 1..)
        && !rest.is_empty()
    {
        return normalize_segment_tool(&rest.join(" "), depth + 1);
    }
    if bin == "uv" && args.first().is_some_and(|a| a == "run") && args.len() > 1 {
        let rest = &args[1..];
        if let Some(inner) = normalize_segment_tool(&rest.join(" "), depth + 1) {
            return Some(inner);
        }
    }

    if bin == "python" {
        return Some(python_tool(args));
    }
    let tool = find_tool(&bin)?;
    let run_script = args
        .first()
        .filter(|a| a.eq_ignore_ascii_case("run"))
        .and_then(|_| args.get(1))
        .map(String::as_str);
    classify(
        tool,
        Surface::Shell,
        first_subcmd(args, tool.subcommands),
        run_script,
    )
}

fn normalize_command_tool_inner(cmd: &str, depth: usize) -> Option<String> {
    let segments = split_shell_segments(cmd);
    for seg in segments.iter().rev() {
        if let Some(tool) = normalize_segment_tool(seg, depth) {
            return Some(tool);
        }
    }
    None
}

/// Normalize a shell command line into a canonical tool identifier (e.g. `cargo_test`, `pytest`,
/// `git_push`, `npm_build`) suitable for `err:cmd:<tool>:exit<N>` signatures (#84).
#[must_use]
pub fn normalize_command_tool(cmd: &str) -> Option<String> {
    normalize_command_tool_inner(cmd, 0)
}

const EXIT_CODE_MARKERS: [&str; 13] = [
    "exit code ",
    "exit code:",
    "exit_code=",
    "exit_code:",
    "exit status ",
    "exit status:",
    "exited with code ",
    "exited with status ",
    "exited with ",
    "returncode ",
    "returncode=",
    "return code ",
    "return code:",
];

#[expect(
    clippy::expect_used,
    reason = "static exit code marker list is infallible"
)]
fn exit_code_automaton() -> &'static aho_corasick::AhoCorasick {
    static AC: std::sync::OnceLock<aho_corasick::AhoCorasick> = std::sync::OnceLock::new();
    AC.get_or_init(|| {
        aho_corasick::AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .match_kind(aho_corasick::MatchKind::Standard)
            .build(EXIT_CODE_MARKERS)
            .expect("static exit code markers build")
    })
}

fn parse_nonzero_exit_num(after: &str) -> Option<i64> {
    let trimmed =
        after.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '=' | '('));
    let digits_len = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 || digits_len > 5 {
        return None;
    }
    let next_char = trimmed[digits_len..].chars().next();
    if next_char.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let code: i64 = trimmed[..digits_len].parse().ok()?;
    (1..=65_535).contains(&code).then_some(code)
}

/// Extract a non-zero exit code from command output or memory prose (e.g. `exit code 101`,
/// `exited with status 128`, `returncode 2`).
#[must_use]
pub fn extract_exit_code_from_text(text: &str) -> Option<i64> {
    let mut slots = [None; EXIT_CODE_MARKERS.len()];
    for m in exit_code_automaton().find_overlapping_iter(text) {
        let idx = m.pattern().as_usize();
        if slots[idx].is_none()
            && let Some(code) = parse_nonzero_exit_num(&text[m.end()..])
        {
            if idx == 0 {
                return Some(code);
            }
            slots[idx] = Some(code);
        }
    }
    slots.into_iter().flatten().next()
}

pub(super) fn extract_text_command_exit_signatures(
    text: &str,
    out: &mut Vec<String>,
) -> Option<i64> {
    let code = extract_exit_code_from_text(text)?;
    // Stream the words through a three-word window of reusable buffers instead of collecting a
    // `Vec<String>` for the whole log.
    let mut words = text
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '`' | '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';' | ':'
                )
        })
        .filter(|w| !w.is_empty());
    let mut win: [String; 3] = Default::default();
    let mut have = [false; 3];
    for (slot, present) in win.iter_mut().zip(&mut have) {
        let Some(raw) = words.next() else { break };
        normalize_bin_name_into(raw, slot);
        *present = true;
    }
    while have[0] {
        let next = have[1].then(|| win[1].as_str());
        let next2 = have[2].then(|| win[2].as_str());
        let matched = find_tool(&win[0]).and_then(|tool| {
            let sub = next.and_then(|n| find_subcommand(tool.subcommands, n));
            let run_script = if next == Some("run") { next2 } else { None };
            classify(tool, Surface::Text, sub, run_script)
        });
        if let Some(tool) = matched {
            out.push(format!("err:cmd:{tool}:exit{code}"));
        }
        win.rotate_left(1);
        have.rotate_left(1);
        match words.next() {
            Some(raw) => {
                normalize_bin_name_into(raw, &mut win[2]);
                have[2] = true;
            }
            None => have[2] = false,
        }
    }
    Some(code)
}
