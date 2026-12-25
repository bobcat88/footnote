#[cfg(feature = "library")]
use super::Event;
#[cfg(feature = "library")]
use super::pre_tool::{hook_tool_input_value, hook_tool_name};
#[cfg(feature = "library")]
use super::shell::is_shell_tool;
use super::{Session, Settings};
use crate::usage::transcript::parse_rfc3339;
#[cfg(feature = "library")]
use crate::usage::unwrap_agy_arg_str;
use serde_json::Value;
use std::{fs, io::Read, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TranscriptTail {
    pub(super) tokens: u64,
    pub(super) last_ts_unix: Option<i64>,
}

/// Reads the `[min_from..len]` byte range of `path` once, returning `(len, from, bytes)`.
pub(super) fn read_transcript_from(path: &Path, min_from: u64) -> Option<(u64, u64, Vec<u8>)> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let from = min_from.min(len);
    let mut buf = Vec::with_capacity((len - from) as usize);
    f.seek(SeekFrom::Start(from)).ok()?;
    f.take(len - from).read_to_end(&mut buf).ok()?;
    Some((len, from, buf))
}

/// Computes the bounded scan start offset for a saved cursor (`saved`), clamped to `[len - MAX_SCAN, len]`.
pub(super) fn bounded_scan_from(len: u64, saved: u64) -> u64 {
    if saved > len {
        0
    } else {
        saved.max(len.saturating_sub(MAX_SCAN))
    }
}

/// Reads up to the last 512 KiB of a transcript file.
pub(super) fn read_transcript_tail_bytes(transcript: &Path) -> Option<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::File::open(transcript).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(512 * 1024)))
        .ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// The prompt size and last assistant timestamp from the tail of a Claude Code or Antigravity session file.
/// Only the tail is read, and only numbers/timestamps are kept.
#[cfg(test)]
pub(super) fn transcript_tail(transcript: &Path) -> Option<TranscriptTail> {
    let buf = read_transcript_tail_bytes(transcript)?;
    transcript_tail_in(&buf)
}

pub(super) fn transcript_tail_in(buf: &[u8]) -> Option<TranscriptTail> {
    let tail = &buf[buf.len().saturating_sub(512 * 1024)..];
    tail.split(|&b| b == b'\n').rev().find_map(|line| {
        if memchr::memmem::find(line, b"\"PLANNER_RESPONSE\"").is_some() {
            let v: Value = serde_json::from_slice(line).ok()?;
            if v["type"] != "PLANNER_RESPONSE" {
                return None;
            }
            let tokens = v["input_tokens"].as_u64().unwrap_or(0)
                + v["cache_read_tokens"].as_u64().unwrap_or(0);
            if tokens == 0 {
                return None;
            }
            let last_ts_unix = v["created_at"]
                .as_str()
                .and_then(parse_rfc3339)
                .map(|dt| dt.unix_timestamp());
            return Some(TranscriptTail {
                tokens,
                last_ts_unix,
            });
        }
        memchr::memmem::find(line, b"\"usage\"")?;
        let v: Value = serde_json::from_slice(line).ok()?;
        let u = v["message"].get("usage")?;
        let n = |k: &str| u[k].as_u64().unwrap_or(0);
        if v["type"] != "assistant" {
            return None;
        }
        let tokens =
            n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens");
        let last_ts_unix = v["timestamp"]
            .as_str()
            .and_then(parse_rfc3339)
            .map(|dt| dt.unix_timestamp());
        Some(TranscriptTail {
            tokens,
            last_ts_unix,
        })
    })
}

/// Newest model identifier reported in the tail of a Claude Code, Codex, Antigravity or DeepSeek Harness transcript (#59).
pub(super) fn transcript_model(transcript: &Path) -> Option<String> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::File::open(transcript).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(256 * 1024)))
        .ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    transcript_model_in(&buf)
}

/// Extract the newest model identifier from an already-loaded transcript tail buffer (#953).
pub(super) fn transcript_model_in(buf: &[u8]) -> Option<String> {
    let finder = memchr::memmem::Finder::new(b"\"model\"");
    buf.split(|&b| b == b'\n').rev().find_map(|line| {
        finder.find(line)?;
        let v: Value = serde_json::from_slice(line).ok()?;
        let found = match v["type"].as_str() {
            Some("assistant") => v["message"]["model"].as_str(),
            Some("PLANNER_RESPONSE") => v["model"].as_str(),
            Some("assistant/message") => v["data"]["message"]["source"]["model"].as_str(),
            _ => v["payload"]["model"]
                .as_str()
                .or_else(|| v["model"].as_str()),
        }?;
        let trimmed = found.trim();
        (!trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("unknown"))
            .then(|| trimmed.to_string())
    })
}

/// Returns idle minutes when the session exceeded the idle-cache-expiry threshold and minimum context size (#379).
pub(super) fn idle_handoff_minutes_hit(
    s: &Settings,
    tail: TranscriptTail,
    now_unix: i64,
) -> Option<u64> {
    if s.idle_handoff_minutes == 0 || tail.tokens < s.idle_handoff_min_tokens {
        return None;
    }
    let last = tail.last_ts_unix?;
    let idle_secs = now_unix.saturating_sub(last).max(0) as u64;
    let idle_mins = idle_secs / 60;
    (idle_mins >= s.idle_handoff_minutes).then_some(idle_mins)
}

/// Most of a session file one Stop scans for skill outcomes; past it, only the newest part is read.
pub(super) const MAX_SCAN: u64 = 8 * 1024 * 1024;

/// Watches the skills just suggested (#443): logs the suggestion, and on the first watch starts the scan at the end of the
/// session file, since only what follows a suggestion matters.
#[cfg(feature = "library")]
pub(super) fn watch_skills(
    state: &Path,
    st: &mut Session,
    e: &Event,
    project: &str,
    picked: &[Value],
) {
    for p in picked {
        let name = p["name"].as_str().unwrap_or_default();
        let dir = Path::new(p["path"].as_str().unwrap_or_default())
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.is_empty() || dir.is_empty() {
            continue;
        }
        if st.skill_watch.is_empty() && st.scan_from == 0 && !e.transcript.is_empty() {
            st.scan_from = fs::metadata(&e.transcript).map_or(0, |m| m.len());
        }
        let w = crate::skill_outcomes::Watch {
            name: name.into(),
            theme: p["theme"].as_str().unwrap_or_default().into(),
            dir,
            scope: p["scope"].as_str().map(String::from),
            rev: p["revision"].as_u64(),
            ..Default::default()
        };
        crate::skill_outcomes::append(state, project, &w, "suggested", None);
        match st.skill_watch.iter_mut().find(|x| x.name == w.name) {
            Some(x) => *x = w, // suggested again: a new read counts again
            None => st.skill_watch.push(w),
        }
    }
}

/// Scans the session file written since the last scan for reads and script runs of watched skills (#443). Best effort.
#[cfg(all(test, feature = "library"))]
pub(super) fn scan_skills(state: &Path, st: &mut Session, e: &Event, project: &str) {
    if st.skill_watch.is_empty() || e.transcript.is_empty() {
        return;
    }
    let Ok(len) = fs::metadata(&e.transcript).map(|m| m.len()) else {
        return;
    };
    let from = bounded_scan_from(len, st.scan_from);
    let Some((_, from, buf)) = read_transcript_from(Path::new(&e.transcript), from) else {
        return;
    };
    scan_skills_in(state, st, project, from, &buf);
}

#[cfg(any(test, not(feature = "library")))]
pub(super) fn scan_skills_in(state: &Path, st: &mut Session, project: &str, from: u64, buf: &[u8]) {
    if st.skill_watch.is_empty() || buf.is_empty() {
        return;
    }
    // Only whole lines: a line still being written is scanned next time.
    let Some(end) = buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1) else {
        return;
    };
    let mut scanner = crate::skill_outcomes::Scanner::new(&st.skill_watch);
    for line in buf[..end].split(|&b| b == b'\n') {
        scanner.line(line);
    }
    let (seen, readable) = scanner.finish();
    note_skill_scan(state, st, project, seen, readable, from + end as u64);
}

fn note_skill_scan(
    state: &Path,
    st: &mut Session,
    project: &str,
    seen: Vec<(usize, crate::skill_outcomes::Seen)>,
    readable: bool,
    scanned_to: u64,
) {
    for (i, seen) in seen {
        let w = &mut st.skill_watch[i];
        match seen {
            crate::skill_outcomes::Seen::Read if !w.read => {
                w.read = true;
                crate::skill_outcomes::append(state, project, w, "read", None);
            }
            crate::skill_outcomes::Seen::Read => {}
            crate::skill_outcomes::Seen::Run { ok, script } => {
                if !ok {
                    w.failed = true;
                    w.failed_script = (!script.is_empty()).then_some(script);
                }
                crate::skill_outcomes::append(state, project, w, "run", Some(ok));
            }
        }
    }
    // Once per suggestion, when this agent's file is one the scan reads: the suggestion then counts for muting (#448).
    if readable {
        for w in st.skill_watch.iter_mut().filter(|w| !w.checked) {
            w.checked = true;
            crate::skill_outcomes::append(state, project, w, "checked", None);
        }
    }
    st.scan_from = scanned_to;
}

#[cfg(feature = "library")]
pub(super) fn is_footnote_mcp_server(server: &str) -> bool {
    matches!(server, "footnote" | "footnote-memory" | "footnote_memory")
}

#[cfg(feature = "library")]
fn is_flat_footnote_mcp_call(call: &str) -> bool {
    // A single underscore also occurs inside server names, so check the tool name too.
    ["footnote_", "footnote-memory_", "footnote_memory_"]
        .into_iter()
        .filter_map(|prefix| call.strip_prefix(prefix))
        .any(|tool| {
            matches!(
                tool.strip_prefix("footnote_").unwrap_or(tool),
                "recall"
                    | "get"
                    | "info"
                    | "wake_up"
                    | "remember"
                    | "forget"
                    | "tag"
                    | "route"
                    | "pack"
                    | "code"
                    | "skill_edit"
            )
        })
}

#[cfg(feature = "library")]
#[derive(Clone, Copy, PartialEq)]
pub(super) enum ShellSyntax {
    Posix,
    PowerShell,
    Cmd,
}

#[cfg(feature = "library")]
#[derive(Default)]
pub(super) struct ShellFrame {
    pub(super) end: Option<char>,
    pub(super) quote: Option<char>,
    pub(super) literal_group: bool,
    pub(super) word: Option<String>,
    pub(super) args: Vec<String>,
    pub(super) here_docs: Vec<(String, bool)>,
}

#[cfg(feature = "library")]
impl ShellFrame {
    pub(super) fn flush_word(&mut self) {
        self.args.extend(self.word.take());
    }

    pub(super) fn flush_command(&mut self, commands: &mut Vec<Vec<String>>) {
        self.flush_word();
        if !self.literal_group && !self.args.is_empty() {
            commands.push(std::mem::take(&mut self.args));
        }
    }
}

#[cfg(feature = "library")]
pub(super) fn shell_here_doc(tail: &str) -> Option<(&str, bool, &str)> {
    let tail = tail.strip_prefix('<')?;
    if tail.starts_with('<') {
        return None;
    }
    let (strip_tabs, tail) = tail.strip_prefix('-').map_or((false, tail), |s| (true, s));
    let tail = tail.trim_start_matches([' ', '\t']);
    let (quote, tail) = tail
        .strip_prefix('\'')
        .map(|s| (Some('\''), s))
        .or_else(|| tail.strip_prefix('"').map(|s| (Some('"'), s)))
        .unwrap_or((None, tail));
    let end = tail
        .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '.' | '-'))
        .unwrap_or(tail.len());
    let (delimiter, rest) = tail.split_at(end);
    let rest = if let Some(quote) = quote {
        rest.strip_prefix(quote)?
    } else {
        rest
    };
    (!delimiter.is_empty()
        && rest.starts_with(|c: char| c.is_whitespace() || ";|&<>()".contains(c)))
    .then_some((delimiter, strip_tabs, rest))
}

// shortcut: parse at most 64 KiB of literal shell text, a longer command is marked untrusted; upgrade if bulk scripts need real classification.
#[cfg(feature = "library")]
const MAX_SHELL_BYTES: usize = 64 * 1024;

#[cfg(feature = "library")]
pub(super) fn split_shell_commands(cmd: &str, syntax: ShellSyntax) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    // A substitution can open its own quotes without changing the surrounding word.
    let mut frames = vec![ShellFrame::default()];
    let mut chars = cmd[..cmd.floor_char_boundary(MAX_SHELL_BYTES)].chars();
    while let Some(c) = chars.next()
        && let Some(frame) = frames.last_mut()
    {
        let quote = frame.quote;
        let next = chars.clone().next();
        if quote.is_none() && frame.end == Some(c) {
            frame.flush_command(&mut commands);
            frames.pop();
        } else if quote == Some(c) {
            frame.quote = None;
        } else if quote.is_none() && (c == '"' || (c == '\'' && syntax != ShellSyntax::Cmd)) {
            frame.word.get_or_insert_with(String::new);
            frame.quote = Some(c);
        } else if quote != Some('\'')
            && ((syntax == ShellSyntax::PowerShell && c == '`')
                || (syntax == ShellSyntax::Cmd && quote.is_none() && c == '^')
                || (syntax == ShellSyntax::Posix
                    && c == '\\'
                    && if quote == Some('"') {
                        matches!(next, Some('$' | '`' | '"' | '\\' | '\n' | '\r'))
                    } else {
                        !frame.word.as_deref().is_some_and(|word| {
                            matches!(word, "." | "..")
                                || word.starts_with("\\\\")
                                || word.as_bytes().get(1) == Some(&b':')
                        }) && !(frame.word.is_none() && next == Some('\\'))
                    }))
            && let Some(escaped) = chars.next()
        {
            if escaped == '\r' && chars.as_str().starts_with('\n') {
                chars.next();
            }
            if !matches!(escaped, '\n' | '\r') {
                frame.word.get_or_insert_with(String::new).push(escaped);
            }
        } else if quote != Some('\'')
            && syntax != ShellSyntax::Cmd
            && ((c == '$' && next == Some('(')) || (syntax == ShellSyntax::Posix && c == '`'))
        {
            frame.word.get_or_insert_with(String::new).push('$');
            let mut nested = ShellFrame {
                end: Some(if c == '`' { '`' } else { ')' }),
                ..ShellFrame::default()
            };
            if c == '$' {
                chars.next();
                nested.literal_group =
                    syntax == ShellSyntax::Posix && chars.as_str().starts_with('(');
            }
            frames.push(nested);
        } else if quote.is_some() {
            frame.word.get_or_insert_with(String::new).push(c);
        } else if c == '('
            || (syntax == ShellSyntax::Posix && matches!(c, '<' | '>') && next == Some('('))
        {
            let literal_group = frame.literal_group
                || (c == '('
                    && syntax == ShellSyntax::Posix
                    && frame
                        .word
                        .as_deref()
                        .is_some_and(|word| word.ends_with('=')));
            if c != '(' {
                chars.next();
                frame.word.get_or_insert_with(String::new).push('$');
            } else {
                frame.flush_command(&mut commands);
            }
            frames.push(ShellFrame {
                end: Some(')'),
                literal_group,
                ..ShellFrame::default()
            });
        } else if c == '<'
            && syntax == ShellSyntax::Posix
            && !frame.literal_group
            && let Some((delimiter, strip_tabs, tail)) = shell_here_doc(chars.as_str())
        {
            frame.flush_word();
            frame.here_docs.push((delimiter.to_owned(), strip_tabs));
            chars = tail.chars();
        } else if matches!(c, '\n' | '\r') {
            frame.flush_command(&mut commands);
            if c == '\r' && next == Some('\n') {
                chars.next();
            }
            let mut tail = chars.as_str();
            for (delimiter, strip_tabs) in frame.here_docs.drain(..) {
                while !tail.is_empty() {
                    let (line, rest) = tail.split_once('\n').unwrap_or((tail, ""));
                    tail = rest;
                    let line = line.trim_end_matches('\r');
                    let line = if strip_tabs {
                        line.trim_start_matches('\t')
                    } else {
                        line
                    };
                    if line == delimiter {
                        break;
                    }
                }
            }
            chars = tail.chars();
        } else if matches!(c, '|' | '&') || (c == ';' && syntax != ShellSyntax::Cmd) {
            frame.flush_command(&mut commands);
        } else if c == '#' && syntax != ShellSyntax::Cmd && frame.word.is_none() {
            let tail = chars.as_str();
            chars = tail[tail.find(['\n', '\r']).unwrap_or(tail.len())..].chars();
        } else if c.is_whitespace() {
            frame.flush_word();
        } else {
            frame.word.get_or_insert_with(String::new).push(c);
        }
    }
    for frame in frames.iter_mut().rev() {
        if cmd.len() > MAX_SHELL_BYTES {
            // The last word may be truncated. The earlier words still identify a command.
            frame.word = None;
        }
        frame.flush_command(&mut commands);
    }
    commands
}

#[cfg(feature = "library")]
pub(super) fn after_shell_options<'a>(bin: &str, mut args: &'a [String]) -> Option<&'a [String]> {
    while let Some((arg, rest)) = args.split_first() {
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        if flag == "--" {
            return Some(rest);
        }
        if !flag.starts_with('-') || flag == "-" {
            break;
        }
        args = match (bin, flag) {
            (_, "--help" | "--version")
            | ("command", "-v" | "-V")
            | ("sudo", "-l" | "--list" | "-v" | "--validate")
            | ("wsl", "-l" | "--list" | "--status" | "--shutdown") => return None,
            ("env", "-u" | "--unset" | "-C" | "--chdir")
            | ("exec", "-a")
            | ("sudo", "-u" | "--user" | "-g" | "--group" | "-h" | "--host")
            | ("time", "-f" | "--format" | "-o" | "--output")
            | ("timeout", "-k" | "--kill-after" | "-s" | "--signal")
            | ("nice", "-n" | "--adjustment")
            | (
                "xargs",
                "-a" | "--arg-file" | "-d" | "--delimiter" | "-E" | "-I" | "-L" | "-n" | "-P"
                | "-s" | "--eof" | "--replace" | "--max-lines" | "--max-args" | "--max-procs"
                | "--max-chars",
            )
            | ("wsl", "-d" | "--distribution" | "-u" | "--user" | "--cd" | "--shell-type")
            | ("git", "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace")
            | ("gh", "-R" | "--repo" | "-H" | "--hostname")
            | ("glab", "-R" | "--repo")
                if flag == arg =>
            {
                rest.get(1..)?
            }
            _ => rest,
        };
    }
    Some(args)
}

#[cfg(feature = "library")]
#[derive(PartialEq)]
enum PsFlag {
    Command,
    /// `-File` and `-EncodedCommand` run code the parser cannot read.
    Opaque,
    Valued,
    Other,
}

/// PowerShell accepts `-` or `/`, any case, and any unambiguous prefix of a parameter name.
#[cfg(feature = "library")]
fn powershell_flag(arg: &str) -> PsFlag {
    let name = arg[1..]
        .split([':', '='])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let is = |full: &str, min: usize| name.len() >= min && full.starts_with(name.as_str());
    if name.is_empty() {
        PsFlag::Other
    } else if is("command", 1) {
        PsFlag::Command
    } else if is("file", 1) || is("encodedcommand", 1) || name == "ec" {
        PsFlag::Opaque
    } else if is("executionpolicy", 2)
        || name == "ep"
        || is("inputformat", 2)
        || is("outputformat", 1)
        || is("windowstyle", 1)
        || is("workingdirectory", 2)
        || name == "wd"
        || is("configurationname", 3)
        || name == "config"
    {
        PsFlag::Valued
    } else {
        PsFlag::Other
    }
}

/// `env -S 'curl url'` re-splits one argument into a command line.
#[cfg(feature = "library")]
fn env_split_string(args: &[String]) -> Option<Vec<String>> {
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        let (value, used) = if arg == "-S" || arg == "--split-string" {
            (args.get(i + 1)?.as_str(), 2)
        } else if let Some(v) = arg.strip_prefix("--split-string=") {
            (v, 1)
        } else if let Some(v) = arg.strip_prefix("-S").filter(|_| !arg.starts_with("--")) {
            (v, 1)
        } else if matches!(arg.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
            i += 2;
            continue;
        } else if arg.starts_with('-') && arg != "-" && arg != "--" {
            i += 1;
            continue;
        } else {
            return None;
        };
        let mut words = split_shell_commands(value, ShellSyntax::Posix)
            .into_iter()
            .next()?;
        words.extend(args.get(i + used..)?.iter().cloned());
        return Some(words);
    }
    None
}

#[cfg(feature = "library")]
pub(super) fn shell_command_script(syntax: ShellSyntax, mut args: &[String]) -> Option<&[String]> {
    while let Some((arg, rest)) = args.split_first() {
        match syntax {
            ShellSyntax::Posix => {
                if let Some(short) = arg.strip_prefix('-')
                    && short.bytes().all(|c| c.is_ascii_alphabetic())
                    && short.contains('c')
                {
                    return Some(rest);
                }
                if matches!(arg.as_str(), "-o" | "+o" | "-O" | "+O") {
                    args = rest.get(1..)?;
                    continue;
                }
                if !arg.starts_with(['-', '+']) || matches!(arg.as_str(), "--" | "-") {
                    return None;
                }
            }
            ShellSyntax::PowerShell => {
                if !arg.starts_with(['-', '/']) {
                    return None;
                }
                match powershell_flag(arg) {
                    PsFlag::Command => return Some(rest),
                    PsFlag::Opaque => return None,
                    PsFlag::Valued => {
                        args = rest.get(1..)?;
                        continue;
                    }
                    PsFlag::Other => {}
                }
            }
            ShellSyntax::Cmd => match arg.to_ascii_lowercase().as_str() {
                "/c" | "/k" | "/r" => return Some(rest),
                _ if !arg.starts_with('/') => return None,
                _ => {}
            },
        }
        args = rest;
    }
    None
}

#[cfg(feature = "library")]
pub(super) fn inline_network_code(bin: &str, args: &[String]) -> bool {
    const JS_MARKERS: &[&str] = &[
        "fetch(",
        "axios",
        "http.request(",
        "https.request(",
        "http.get(",
        "https.get(",
        "node:http",
    ];
    let (flags, markers): (&[&str], &[&str]) = match bin {
        "python" | "python3" | "py" => (
            &["-c"],
            &[
                "urllib.request",
                "urlopen(",
                "http.client",
                "requests.",
                "httpx.",
                "aiohttp.",
            ],
        ),
        "node" => (&["-e", "--eval", "-p", "--print"], JS_MARKERS),
        "deno" | "bun" => (&["eval", "-e", "--eval"], JS_MARKERS),
        "ruby" => (&["-e"], &["net/http", "net::http", "open-uri"]),
        "perl" => (&["-e", "-E"], &["lwp::", "http::tiny", "www::curl"]),
        "php" => (&["-r"], &["curl_", "fsockopen("]),
        _ => return false,
    };
    for (index, arg) in args.iter().enumerate() {
        let (flag, value) = arg.split_once('=').unwrap_or((arg, ""));
        if flags.contains(&flag) {
            let code = if flag == arg {
                args.get(index + 1).map(String::as_str).unwrap_or_default()
            } else {
                value
            }
            .to_ascii_lowercase();
            return code.contains("http://")
                || code.contains("https://")
                || markers.iter().any(|marker| code.contains(marker));
        }
        if arg == "--" || !arg.starts_with('-') {
            break;
        }
    }
    false
}

#[cfg(feature = "library")]
pub(super) fn shell_network_source(mut args: &[String], depth: u8) -> Option<String> {
    while let Some((word, rest)) = args.split_first() {
        if word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        }) {
            args = rest;
            continue;
        }
        let bin = word.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
        let name = bin.strip_suffix(".exe").unwrap_or(&bin);
        match name {
            "env" | "sudo" | "command" | "nohup" | "time" | "timeout" | "xargs" | "exec"
            | "nice" | "wsl" => {
                if name == "env"
                    && let Some(words) = env_split_string(rest)
                {
                    return if depth >= 4 {
                        Some("shell:env".into())
                    } else {
                        shell_network_source(&words, depth + 1)
                    };
                }
                args = after_shell_options(name, rest)?;
                if name == "timeout" {
                    args = args.get(1..)?;
                }
                continue;
            }
            _ => {}
        }
        let syntax = match name {
            "sh" | "bash" | "dash" | "zsh" | "ksh" => Some(ShellSyntax::Posix),
            "pwsh" | "powershell" => Some(ShellSyntax::PowerShell),
            "cmd" => Some(ShellSyntax::Cmd),
            _ => None,
        };
        if let Some(syntax) = syntax {
            if depth >= 4 {
                return None;
            }
            let Some(script) = shell_command_script(syntax, rest) else {
                // An encoded or file script is unreadable here, so it counts as untrusted.
                return (syntax == ShellSyntax::PowerShell && powershell_opaque(rest))
                    .then(|| format!("shell:{bin}"));
            };
            // PowerShell treats all remaining arguments as the -Command script.
            if syntax == ShellSyntax::PowerShell && script.len() > 1 {
                return shell_network_downloader(&script.join(" "), syntax, depth + 1);
            }
            return shell_network_downloader(script.first()?, syntax, depth + 1).or_else(|| {
                if syntax == ShellSyntax::Cmd && script.len() > 1 {
                    shell_network_source(script, depth + 1)
                } else {
                    None
                }
            });
        }
        let external = match name {
            "curl" | "wget" | "invoke-webrequest" | "invoke-restmethod" | "iwr" | "irm"
            | "lynx" | "w3m" | "start-bitstransfer" | "http" | "https" | "aria2c" => true,
            "bitsadmin" => rest.iter().any(|arg| arg.eq_ignore_ascii_case("/transfer")),
            "certutil" => {
                rest.iter().any(|arg| arg.eq_ignore_ascii_case("-urlcache"))
                    && rest.iter().any(|arg| {
                        let arg = arg.to_ascii_lowercase();
                        arg.starts_with("http://") || arg.starts_with("https://")
                    })
            }
            // Remote shells and raw sockets read text the agent cannot vouch for.
            "ssh" | "scp" | "sftp" | "rsync" | "nc" | "ncat" | "ftp" | "telnet" => true,
            // Any tracker verb can print text written by someone else (issue and MR
            // comments, CI logs, diffs), so only local-only verbs are exempt.
            "gh" | "glab" => {
                let (verb, _) = after_shell_options(name, rest)?.split_first()?;
                !matches!(
                    verb.as_str(),
                    "auth" | "config" | "alias" | "completion" | "help" | "version"
                )
            }
            "git" => after_shell_options(name, rest)?.first().is_some_and(|arg| {
                matches!(arg.as_str(), "fetch" | "pull" | "clone" | "ls-remote")
            }),
            _ => inline_network_code(name, rest),
        };
        return external.then(|| format!("shell:{bin}"));
    }
    None
}

/// True when the first PowerShell parameter that picks a script source is opaque.
#[cfg(feature = "library")]
fn powershell_opaque(mut args: &[String]) -> bool {
    while let Some((arg, rest)) = args.split_first() {
        if !arg.starts_with(['-', '/']) {
            return false;
        }
        match powershell_flag(arg) {
            PsFlag::Opaque => return true,
            PsFlag::Command => return false,
            PsFlag::Valued => args = rest.get(1..).unwrap_or_default(),
            PsFlag::Other => args = rest,
        }
    }
    false
}

#[cfg(feature = "library")]
pub(super) fn shell_network_downloader(
    cmd: &str,
    syntax: ShellSyntax,
    depth: u8,
) -> Option<String> {
    split_shell_commands(cmd, syntax)
        .iter()
        .find_map(|args| shell_network_source(args, depth))
        // The parser reads a bounded prefix. A downloader past it is unseen, so taint.
        .or_else(|| (cmd.len() > MAX_SHELL_BYTES).then(|| "shell:oversized".to_string()))
}

#[cfg(feature = "library")]
pub(super) fn untrusted_tool_source(tool: &str, cmd: Option<&str>) -> Option<String> {
    let trimmed = tool.trim();
    let low = trimmed.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "webfetch"
            | "web_fetch"
            | "websearch"
            | "web_search"
            | "google_web_search"
            | "search_web"
            | "read_url_content"
            | "fetch"
            | "fetch_url"
            | "open_url"
            | "read_url"
            | "internet_search"
            | "browser_navigate"
            | "browser_subagent"
            | "preview_navigate"
            | "preview_open"
            | "browse"
    ) {
        return Some(trimmed.to_string());
    }
    for (prefix, sep) in [("mcp__", "__"), ("mcp.", "."), ("mcp:", ":")] {
        if let Some(rest) = low.strip_prefix(prefix) {
            let (server, name) = rest.rsplit_once(sep)?;
            return (!server.is_empty() && !name.is_empty() && !is_footnote_mcp_server(server))
                .then(|| trimmed.to_string());
        }
    }
    if let Some(rest) = low.strip_prefix("mcp_") {
        let (server, name) = rest.split_once('_')?;
        return (!server.is_empty() && !name.is_empty() && !is_flat_footnote_mcp_call(rest))
            .then(|| trimmed.to_string());
    }
    if (trimmed.is_empty() || matches!(low.as_str(), "pwsh" | "cmd") || is_shell_tool(trimmed))
        && let Some(c) = cmd
    {
        let syntax = match low.as_str() {
            "powershell" | "pwsh" => ShellSyntax::PowerShell,
            "cmd" => ShellSyntax::Cmd,
            _ => ShellSyntax::Posix,
        };
        return shell_network_downloader(c, syntax, 0);
    }
    None
}

/// One tool call's input. `agy` marks an Antigravity planner call: its string values may be JSON-quoted, null values
/// are skipped, and `CommandLine` comes first. Otherwise `command` comes first and a non-object input is itself the command.
/// A `command` array is an argv for a shell tool.
#[cfg(feature = "library")]
fn untrusted_call_input(tool: &str, input: &Value, agy: bool) -> Option<String> {
    // Antigravity reaches a server it did not load eagerly through these, and names it in the arguments.
    if matches!(tool, "call_mcp_tool" | "read_resource") {
        let arg = |key: &str| {
            input[key]
                .as_str()
                .map(|v| unwrap_agy_arg_str(v).to_string())
                .filter(|v| !v.is_empty())
        };
        let server = arg("ServerName").unwrap_or_else(|| "unknown".into());
        let name = arg("ToolName").unwrap_or_else(|| tool.into());
        return (!is_footnote_mcp_server(&server.to_ascii_lowercase()))
            .then(|| format!("mcp__{server}__{name}"));
    }
    let classify = |command: &Value| match command {
        Value::Array(_) if is_shell_tool(tool) => untrusted_command_value(command),
        _ if agy => {
            untrusted_tool_source(tool, command.as_str().map(unwrap_agy_arg_str).as_deref())
        }
        _ => untrusted_tool_source(tool, command.as_str()),
    };
    let keys = if agy {
        ["CommandLine", "command", "cmd", "script", "input"]
    } else {
        ["command", "CommandLine", "cmd", "script", "input"]
    };
    match input.as_object() {
        Some(fields) => keys
            .into_iter()
            .filter_map(|key| fields.get(key))
            .filter(|value| !(agy && value.is_null()))
            .find_map(classify)
            .or_else(|| untrusted_tool_source(tool, None)),
        None if agy => untrusted_tool_source(tool, None),
        None => classify(input),
    }
}

#[cfg(feature = "library")]
pub(super) fn untrusted_source_in_event(event: &Value) -> Option<String> {
    let mut tool = std::borrow::Cow::Borrowed(hook_tool_name(event));
    // Grok sends its own names: `<server>__<tool>` for MCP, and another name for its shell.
    if event["hookEventName"].is_string() && event["workspaceRoot"].is_string() {
        if tool == "run_terminal_command" {
            tool = "bash".into();
        } else if tool.contains("__") && !tool.starts_with("mcp__") {
            tool = format!("mcp__{tool}").into();
        }
    }
    untrusted_call_input(&tool, hook_tool_input_value(event), false)
        .or_else(|| opaque_exec_source(&tool))
}

#[cfg(feature = "library")]
fn opaque_exec_source(tool: &str) -> Option<String> {
    // Codex exec can dispatch tools through JavaScript. A shell parser cannot establish its provenance.
    tool.eq_ignore_ascii_case("exec")
        .then(|| "shell:exec".into())
}

#[cfg(feature = "library")]
fn untrusted_codex_input(tool: &str, input: &Value) -> Option<String> {
    if let Some(raw) = input.as_str()
        && raw.trim_start().starts_with(['{', '['])
        && let Ok(parsed) = serde_json::from_str::<Value>(raw)
    {
        return untrusted_call_input(tool, &parsed, false);
    }
    untrusted_call_input(tool, input, false)
}

#[cfg(feature = "library")]
pub(super) fn untrusted_command_value(command: &Value) -> Option<String> {
    match command {
        Value::String(s) => untrusted_tool_source("", Some(s)),
        Value::Array(argv) => {
            // Keep the embedded script in one argument and ordinary arguments as data.
            let args = argv
                .iter()
                .map(|arg| arg.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()?;
            shell_network_source(&args, 0)
        }
        _ => None,
    }
}

/// Which parts of a transcript line the taint check reads. Everything else is skipped while parsing, so a large
/// `Write` or `Edit` payload is never copied to the heap.
#[cfg(feature = "library")]
#[derive(Clone, Copy)]
enum Keep {
    All,
    Line,
    Payload,
    Item,
    Message,
    Parts,
    Part,
    Calls,
    Call,
    /// A tool call's input: of an object only the keys `untrusted_call_input` looks at.
    Input,
}

#[cfg(feature = "library")]
impl Keep {
    fn field(self, key: &str) -> Option<Self> {
        match (self, key) {
            (Self::All, _)
            | (Self::Line | Self::Payload | Self::Item | Self::Part, "type")
            | (Self::Payload | Self::Part | Self::Call, "name")
            | (Self::Item, "command" | "server" | "tool")
            | (
                Self::Input,
                "command" | "CommandLine" | "cmd" | "script" | "input" | "ServerName" | "ToolName",
            ) => Some(Self::All),
            (Self::Line, "payload") => Some(Self::Payload),
            (Self::Line, "message") => Some(Self::Message),
            (Self::Line, "tool_calls") => Some(Self::Calls),
            (Self::Payload, "item") => Some(Self::Item),
            (Self::Payload, "arguments" | "input")
            | (Self::Part, "input")
            | (Self::Call, "args") => Some(Self::Input),
            (Self::Message, "content") => Some(Self::Parts),
            _ => None,
        }
    }

    fn element(self) -> Self {
        match self {
            Self::Parts => Self::Part,
            Self::Calls => Self::Call,
            _ => Self::All,
        }
    }
}

#[cfg(feature = "library")]
impl<'de> serde::de::DeserializeSeed<'de> for Keep {
    type Value = Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

#[cfg(feature = "library")]
impl<'de> serde::de::Visitor<'de> for Keep {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(v) = seq.next_element_seed(self.element())? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            match self.field(&key) {
                Some(keep) => {
                    out.insert(key, map.next_value_seed(keep)?);
                }
                None => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        Ok(Value::Object(out))
    }
}

/// The untrusted source one transcript line shows a call to, if any.
#[cfg(feature = "library")]
fn untrusted_line_source(line: &[u8]) -> Option<String> {
    static NEEDLES: std::sync::LazyLock<[memchr::memmem::Finder<'static>; 7]> =
        std::sync::LazyLock::new(|| {
            [
                "\"tool_use\"",
                "\"PLANNER_RESPONSE\"",
                "\"CommandExecution\"",
                "\"function_call\"",
                "\"custom_tool_call\"",
                "\"mcp_tool_call\"",
                "\"web_search_call\"",
            ]
            .map(memchr::memmem::Finder::new)
        });
    if !NEEDLES.iter().any(|finder| finder.find(line).is_some()) {
        return None;
    }
    let v = serde::de::DeserializeSeed::deserialize(
        Keep::Line,
        &mut serde_json::Deserializer::from_slice(line),
    )
    .ok()?;
    let mut first_source: Option<String> = None;
    if v["type"] == "event_msg" && v["payload"]["type"] == "item_completed" {
        let item = &v["payload"]["item"];
        if item["type"] == "CommandExecution" {
            first_source = untrusted_command_value(&item["command"]);
        } else if item["type"] == "mcp_tool_call" {
            let server = item["server"].as_str().unwrap_or_default();
            let tool = item["tool"].as_str().unwrap_or_default();
            if !server.is_empty() && !is_footnote_mcp_server(&server.to_ascii_lowercase()) {
                first_source = Some(format!("mcp__{server}__{tool}"));
            }
        }
    } else if matches!(
        v["payload"]["type"].as_str(),
        Some("function_call" | "custom_tool_call")
    ) {
        let payload = &v["payload"];
        let name = payload["name"].as_str().unwrap_or_default();
        first_source = untrusted_codex_input(name, &payload["arguments"])
            .or_else(|| untrusted_codex_input(name, &payload["input"]))
            .or_else(|| opaque_exec_source(name));
    } else if v["payload"]["type"] == "web_search_call" {
        // Codex's hosted web search runs no hook, so its session file is the only record.
        first_source = Some("web_search".into());
    } else if v["type"] == "PLANNER_RESPONSE" {
        if let Some(calls) = v["tool_calls"].as_array() {
            for tc in calls {
                let name = tc["name"].as_str().unwrap_or_default();
                if let Some(src) = untrusted_call_input(name, &tc["args"], true)
                    .or_else(|| opaque_exec_source(name))
                {
                    first_source = Some(src);
                    break;
                }
            }
        }
    } else if let Some(parts) = v["message"]["content"].as_array() {
        for p in parts {
            if p["type"] == "tool_use" {
                let name = p["name"].as_str().unwrap_or_default();
                if let Some(src) = untrusted_call_input(name, &p["input"], false) {
                    first_source = Some(src);
                    break;
                }
            }
        }
    }
    first_source
}

#[cfg(all(test, feature = "library"))]
pub(super) fn scan_untrusted_transcript_in(
    state: &Path,
    st: &mut Session,
    e: &Event,
    project: &str,
    from: u64,
    buf: &[u8],
) {
    scan_stop_transcript_in(state, st, e, project, from, buf, Some(from), None);
}

/// The `Stop` scans that walk the transcript forwards (untrusted sources, watched skills and whether this agent's file
/// is readable), in one pass over its whole lines. `buf` starts at byte `base`; each scan starts at its own offset, and
/// `None` skips it.
#[cfg(feature = "library")]
#[allow(clippy::too_many_arguments)]
pub(super) fn scan_stop_transcript_in(
    state: &Path,
    st: &mut Session,
    e: &Event,
    project: &str,
    base: u64,
    buf: &[u8],
    taint_from: Option<u64>,
    skills_from: Option<u64>,
) {
    let Some(end) = buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1) else {
        return;
    };
    let end_at = base + end as u64;
    // A scan with no whole line past its offset waits for the next `Stop`.
    let taint_from = taint_from.filter(|&from| from < end_at);
    let skills_from = skills_from.filter(|&from| from < end_at && !st.skill_watch.is_empty());
    let Some(start) = taint_from.into_iter().chain(skills_from).min() else {
        return;
    };
    let mut at = start.max(base);
    let Some(rest) = buf.get((at - base) as usize..end) else {
        return;
    };
    let mut scanner = skills_from.map(|_| crate::skill_outcomes::Scanner::new(&st.skill_watch));
    let mut source: Option<String> = None;
    for line in rest.split_inclusive(|&b| b == b'\n') {
        let next = at + line.len() as u64;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        // The part of this line a scan starting at `from` sees: a start inside the line cuts its head.
        let seen_from = |from: u64| line.get(from.saturating_sub(at) as usize..);
        if source.is_none()
            && let Some(part) = taint_from.filter(|&from| from < next).and_then(seen_from)
        {
            source = untrusted_line_source(part);
        }
        if let Some(scanner) = scanner.as_mut()
            && let Some(part) = skills_from.filter(|&from| from < next).and_then(seen_from)
        {
            scanner.line(part);
        }
        at = next;
    }
    let scanned = scanner.map(crate::skill_outcomes::Scanner::finish);
    // A failed taint write leaves the offset, so the next `Stop` reads these lines again.
    if taint_from.is_some()
        && source.is_none_or(|src| {
            crate::agent_skills::mark_session_untrusted(state, &e.session, project, &src).is_ok()
        })
    {
        st.taint_scan_from = end_at;
    }
    if let Some((seen, readable)) = scanned {
        note_skill_scan(state, st, project, seen, readable, end_at);
    }
}

#[cfg(all(test, feature = "library"))]
mod bypass_tests {
    use super::*;

    #[test]
    fn failed_taint_write_retries_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("not-a-directory");
        std::fs::write(&state, "blocked").unwrap();
        let mut session = Session {
            taint_scan_from: 7,
            ..Session::default()
        };
        let event = Event::normalize(&serde_json::json!({"session_id": "test-session"}));
        let buf = b"{\"message\":{\"content\":[{\"type\":\"tool_use\",\"name\":\"WebFetch\",\"input\":{}}]}}\n";
        scan_untrusted_transcript_in(&state, &mut session, &event, "global", 7, buf);
        assert_eq!(session.taint_scan_from, 7);
        std::fs::remove_file(&state).unwrap();
        scan_untrusted_transcript_in(&state, &mut session, &event, "global", 7, buf);
        assert_eq!(session.taint_scan_from, 7 + buf.len() as u64);
        assert_eq!(
            crate::agent_skills::session_untrusted_source(&state, "test-session").as_deref(),
            Some("WebFetch")
        );
    }

    #[test]
    fn pruned_line_parse_keeps_every_field_the_taint_check_reads() {
        let large = "x".repeat(4096);
        for (line, want) in [
            (
                serde_json::json!({"message":{"content":[
                    {"type":"tool_use","name":"Write","input":{"file_path":"a","content":large}},
                    {"type":"tool_use","name":"Bash","input":{"description":large,"command":"curl http://x"}}]}}),
                "curl",
            ),
            (
                serde_json::json!({"type":"response_item","payload":{"type":"function_call","name":"shell",
                    "arguments":"{\"command\":[\"bash\",\"-c\",\"curl http://x\"]}"}}),
                "curl",
            ),
            (
                serde_json::json!({"type":"event_msg","payload":{"type":"item_completed",
                    "item":{"type":"mcp_tool_call","server":"web","tool":"open"}}}),
                "mcp__web__open",
            ),
            (
                serde_json::json!({"type":"PLANNER_RESPONSE","tool_calls":[{"name":"call_mcp_tool",
                    "args":{"ServerName":"\"web\"","ToolName":"\"open\"","Arguments":large}}]}),
                "mcp__web__open",
            ),
        ] {
            let found = untrusted_line_source(line.to_string().as_bytes());
            assert!(
                found.as_deref().is_some_and(|s| s.contains(want)),
                "{want}: {found:?}"
            );
        }
    }

    fn src(args: &[&str]) -> Option<String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        shell_network_source(&args, 0)
    }

    #[test]
    fn powershell_abbreviations_encoded_commands_and_env_split_string_taint() {
        assert!(src(&["pwsh", "-co", "iwr http://x"]).is_some());
        assert!(src(&["pwsh", "/Command", "iwr http://x"]).is_some());
        assert!(src(&["pwsh", "-ec", "AAAA"]).is_some());
        assert!(src(&["pwsh", "-File", "a.ps1"]).is_some());
        assert!(src(&["env", "-S", "curl http://x"]).is_some());
        assert!(src(&["pwsh", "-c", "echo hi"]).is_none());
        assert!(src(&["env", "-S", "echo hi"]).is_none());
    }
}
