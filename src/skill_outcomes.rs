//! What agents do with suggested skills (#443): whether they read the `SKILL.md`, and whether the skill's scripts pass.
//! The prompt hook watches each skill it suggests; at Stop it scans only the part of the session file written since its
//! last scan and appends events to `<state>/memory-hook/skill-outcomes.jsonl`. Rows hold the skill's name and theme, the
//! project and the event, never a prompt, path or command. Free: no tokens, no model. Session files read: Claude Code
//! (JSONL tool calls) and Codex (rollout JSONL, #471); any other agent's file logs nothing.
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

/// Past this size the older half of the log is dropped, as for `activity.jsonl`.
pub const MAX_LOG: u64 = 512 * 1024;

/// A skill suggested in this session, watched in the session file.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Watch {
    pub name: String,
    pub theme: String,
    /// The skill's folder (the one holding its `SKILL.md`).
    pub dir: String,
    /// Already counted as read since it was last suggested.
    #[serde(default)]
    pub read: bool,
    /// One of its scripts failed since it was last suggested: with `read`, the evidence for a skill edit request (#446).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
    /// The last of its scripts that failed, as a path inside `scripts/`: the edit request names it (#470). Session state
    /// only, never logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_script: Option<String>,
    /// Served from the agent layer (#444): its scope and revision, logged so a revision's trial can count them (#447).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<u64>,
    /// A scan since its suggestion could read this session's file, so a missing read means it was not read (#448).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checked: bool,
}

fn has(line: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(line, needle).is_some()
}

/// A Codex rollout line holding a finished shell command (#471).
const CODEX_COMMAND: &[u8] = b"\"type\":\"CommandExecution\"";

#[derive(Deserialize)]
struct AgyKindProbe<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: Option<Cow<'a, str>>,
}

/// Whether a slice of a session file is one `scan` can read (Claude Code JSONL, Codex rollout with shell commands, or
/// Antigravity ACP `PLANNER_RESPONSE` transcript): only then does a suggestion without a logged read mean the agent
/// skipped the skill (#448). Other agents' files never count against a skill.
#[cfg(test)]
pub fn readable(chunk: &[u8]) -> bool {
    chunk.split(|&b| b == b'\n').any(readable_line)
}

fn readable_line(l: &[u8]) -> bool {
    (has(l, b"\"type\":\"assistant\"") && has(l, b"\"message\":{"))
        || (has(l, CODEX_COMMAND) && has(l, b"\"item_completed\""))
        || (has(l, b"\"PLANNER_RESPONSE\"")
            && serde_json::from_slice::<AgyKindProbe<'_>>(l)
                .is_ok_and(|v| v.kind.as_deref() == Some("PLANNER_RESPONSE")))
}

/// What a watched skill went through, in session-file order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    Read,
    /// `script`: the path inside the skill's `scripts/` folder, as the command wrote it.
    Run {
        ok: bool,
        script: String,
    },
}

pub fn log_path(state: &Path) -> PathBuf {
    state.join("memory-hook").join("skill-outcomes.jsonl")
}

/// One parsed row from `skill-outcomes.jsonl`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct OutcomeRow {
    #[serde(default)]
    pub(crate) t: u64,
    #[serde(default)]
    pub(crate) project: String,
    #[serde(default)]
    pub(crate) skill: String,
    #[serde(default)]
    pub(crate) event: String,
    #[serde(default)]
    pub(crate) ok: Option<bool>,
    #[serde(default)]
    pub(crate) scope: Option<String>,
    #[serde(default)]
    pub(crate) rev: Option<u64>,
}

/// Reads and parses `skill-outcomes.jsonl` once, skipping malformed lines and symlinked logs.
pub(crate) fn load_rows(state: &Path) -> Vec<OutcomeRow> {
    let path = log_path(state);
    let Ok(bytes) =
        footnote_core::no_links(&path).and_then(|()| footnote_core::bounded_read(&path))
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .filter_map(|l| serde_json::from_str::<OutcomeRow>(l).ok())
        .collect()
}

fn norm(s: &str) -> String {
    s.replace('\\', "/").to_lowercase()
}

/// The skill's folder as written in paths and commands (absolute normalized, and its last component), with the
/// strings matched against them built once per scan, not once per command.
struct Key {
    /// `<dir>/skill.md`
    skill_md: String,
    /// `<folder>/skill.md`
    folder_md: String,
    /// `<dir>/scripts/`
    scripts: String,
    /// `<folder>/scripts/`
    folder_scripts: String,
    folder: String,
    /// The skill's own folder, as the watch wrote it.
    raw_dir: PathBuf,
    /// Whether it has no `scripts/` directory, looked up the first time it is needed (one `stat` per scan).
    no_scripts: OnceCell<bool>,
}

impl Key {
    fn no_scripts(&self) -> bool {
        *self
            .no_scripts
            .get_or_init(|| !self.raw_dir.join("scripts").is_dir())
    }
}

fn keys(w: &Watch) -> Key {
    let dir = norm(&w.dir).trim_end_matches('/').to_string();
    let folder = dir.rsplit('/').next().unwrap_or_default().to_string();
    Key {
        skill_md: format!("{dir}/skill.md"),
        folder_md: format!("{folder}/skill.md"),
        scripts: format!("{dir}/scripts/"),
        folder_scripts: format!("{folder}/scripts/"),
        folder,
        raw_dir: PathBuf::from(&w.dir),
        no_scripts: OnceCell::new(),
    }
}

fn is_delim(b: u8) -> bool {
    matches!(
        b,
        b'/' | b'\\' | b' ' | b'\t' | b'"' | b'\'' | b'`' | b'=' | b';' | b'|' | b'&' | b'('
    )
}

fn contains_delimited(haystack: &str, needle: &str) -> bool {
    haystack
        .match_indices(needle)
        .any(|(i, _)| i == 0 || is_delim(haystack.as_bytes()[i - 1]))
}

fn reads_skill(path: &str, k: &Key) -> bool {
    path == k.skill_md
        || path.strip_suffix(&k.folder_md).is_some_and(|prefix| {
            prefix.is_empty() || is_delim(prefix.as_bytes()[prefix.len() - 1])
        })
}

/// The script a (normalized) command runs from the skill, as the path after `scripts/`, in the command's own case when
/// lowering kept the byte offsets (`slashed` is the command with `/` separators only).
fn runs_script(cmd: &str, slashed: &str, k: &Key) -> Option<String> {
    let start = cmd
        .match_indices(k.scripts.as_str())
        .map(|(i, _)| i + k.scripts.len())
        .next()
        .or_else(|| {
            cmd.match_indices(k.folder_scripts.as_str())
                .find(|&(i, _)| i == 0 || is_delim(cmd.as_bytes()[i - 1]))
                .map(|(i, _)| i + k.folder_scripts.len())
        })?;
    let source = if slashed
        .get(..start)
        .is_some_and(|prefix| prefix.to_lowercase() == cmd[..start])
        && slashed.get(start..).is_some()
    {
        slashed
    } else {
        cmd
    };
    let rest = source.get(start..).unwrap_or_default();
    let end = rest
        .find(|c: char| c.is_whitespace() || "\"'`;|&)".contains(c))
        .unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

/// What a shell command does to the watched skills.
#[derive(Debug, PartialEq, Eq)]
enum Touch {
    Read(usize),
    Script(usize, String),
}

/// Reads of watched skills' `SKILL.md` in a shell command, then the first watched skill whose script it runs.
fn touches(raw: &str, keys: &[Key]) -> Vec<Touch> {
    let slashed = raw.replace('\\', "/");
    let cmd = slashed.to_lowercase();
    let mut out = vec![];
    for (i, k) in keys.iter().enumerate() {
        if cmd.contains(&k.skill_md) || contains_delimited(&cmd, &k.folder_md) {
            out.push(Touch::Read(i));
        } else if let Some(script) = runs_script(&cmd, &slashed, k) {
            out.push(Touch::Script(i, script));
            break;
        }
    }
    out
}

#[derive(Deserialize)]
struct CodexLine<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    payload: Option<CodexPayload<'a>>,
}

/// A finished shell command in a Codex rollout line: its command line, and whether it passed (`None` when it
/// never reached an exit code, such as a declined command). Codex writes one `item_completed` event per command, holding
/// the argv and the exit code together, so no call has to be paired with its result.
fn codex_command(line: &[u8]) -> Option<(String, Option<bool>)> {
    if !has(line, b"\"CommandExecution\"") {
        return None;
    }
    let v: CodexLine<'_> = serde_json::from_slice(line).ok()?;
    if v.kind.as_deref() != Some("event_msg") {
        return None;
    }
    let p = v.payload?;
    if p.kind.as_deref() != Some("item_completed") {
        return None;
    }
    let item = p.item?;
    if item.kind.as_deref() != Some("CommandExecution") {
        return None;
    }
    let cmd = match item.command? {
        CommandValue::Str(s) => s.into_owned(),
        CommandValue::Args(argv) => argv.iter().map(Cow::as_ref).collect::<Vec<_>>().join(" "),
    };
    let ok = item
        .exit_code
        .map(|code| code == 0 && item.status.as_deref() != Some("failed"));
    Some((cmd, ok))
}

fn is_nonzero_exit(text: &str) -> bool {
    parse_exit_code_prefix(text).is_some_and(|code| !code.starts_with('0'))
}

/// A tool result that failed: flagged as an error, or a shell result that starts with a non-zero exit code.
fn failed_part(is_error: Option<bool>, content: Option<&ResultContent<'_>>) -> bool {
    if is_error == Some(true) {
        return true;
    }
    match content {
        Some(ResultContent::Str(s)) => is_nonzero_exit(s),
        Some(ResultContent::Blocks(parts)) => parts
            .iter()
            .filter_map(|p| p.text.as_deref())
            .any(is_nonzero_exit),
        Some(ResultContent::Other(_)) | None => false,
    }
}

use crate::usage::transcript::{
    ClaudeMessage, ClaudeMsgContent, CodexPayload, CommandValue, ResultContent,
    parse_exit_code_prefix,
};
use crate::usage::unwrap_agy_arg_str;

/// Determine pass (`Some(true)`), failure (`Some(false)`), or background/unknown (`None`) on an Antigravity `GENERIC`
/// tool output step.
fn agy_run_status(content: &str) -> Option<bool> {
    if content.contains("Tool is running as a background task") {
        return None;
    }
    for line in content.lines() {
        let t = line.trim();
        for prefix in ["Command exited with code ", "Exit code "] {
            if let Some(rest) = t.strip_prefix(prefix) {
                let sign_len = usize::from(rest.starts_with('-'));
                let digit_len = rest[sign_len..]
                    .bytes()
                    .take_while(u8::is_ascii_digit)
                    .count();
                if digit_len > 0
                    && let Ok(code) = rest[..sign_len + digit_len].parse::<i64>()
                {
                    return Some(code == 0);
                }
            }
        }
    }
    Some(!content.contains("Encountered error in tool execution:"))
}

fn contains_skill_slug(cmd: &str, folder: &str) -> bool {
    if folder.len() < 3 {
        return false;
    }
    let cmd_bytes = cmd.as_bytes();
    let needle = folder.as_bytes();
    let finder = memchr::memmem::Finder::new(needle);
    let mut from = 0;
    // Every start offset counts, overlapping ones included, as with a sliding window.
    while let Some(at) = finder.find(&cmd_bytes[from..]) {
        let idx = from + at;
        from = idx + 1;
        let prev_ok =
            idx == 0 || !(cmd_bytes[idx - 1].is_ascii_alphanumeric() || cmd_bytes[idx - 1] == b'_');
        let next_idx = idx + needle.len();
        let next_ok = next_idx == cmd_bytes.len()
            || !(cmd_bytes[next_idx].is_ascii_alphanumeric() || cmd_bytes[next_idx] == b'_');
        if prev_ok && next_ok {
            return true;
        }
    }
    false
}

/// Lightweight signal for scriptless skills (`SKILL.md` only, no `scripts/` directory): if the skill was read and a
/// shell command names its folder slug, treat that command as a run of the skill.
fn scriptless_touch(
    raw_cmd: &str,
    watches: &[Watch],
    read_in_slice: &[bool],
    keys: &[Key],
) -> Option<usize> {
    let cmd = raw_cmd.replace('\\', "/").to_lowercase();
    for (i, w) in watches.iter().enumerate() {
        if !(w.read || read_in_slice.get(i).copied().unwrap_or(false)) {
            continue;
        }
        if !keys[i].no_scripts() {
            continue;
        }
        if contains_skill_slug(&cmd, &keys[i].folder) {
            return Some(i);
        }
    }
    None
}

/// Counts a read of watch `i`: the caller gets a `Seen::Read`, and a later scriptless command in the slice may count
/// as its run.
fn mark_read(i: usize, read_in_slice: &mut [bool], out: &mut Vec<(usize, Seen)>) {
    read_in_slice[i] = true;
    out.push((i, Seen::Read));
}

/// What one shell command does to the watched skills, the same in every session format: each `SKILL.md` it reads is
/// recorded at once, and the run it starts is returned for the caller to settle with the command's result. That run
/// is the first watched skill whose script it runs (`touches` stops there) or, only when the command touches no
/// watched skill at all, the read scriptless skill it names, with an empty script.
#[must_use]
fn classify_command(
    cmd: &str,
    watches: &[Watch],
    keys: &[Key],
    read_in_slice: &mut [bool],
    out: &mut Vec<(usize, Seen)>,
) -> Option<(usize, String)> {
    let touched = touches(cmd, keys);
    if touched.is_empty() {
        return scriptless_touch(cmd, watches, read_in_slice, keys).map(|i| (i, String::new()));
    }
    for t in touched {
        match t {
            Touch::Read(i) => mark_read(i, read_in_slice, out),
            Touch::Script(i, script) => return Some((i, script)),
        }
    }
    None
}

/// What `scan` carries from one line of the session file to the next.
struct ScanState {
    /// Per watch: read before this slice (`Watch::read`) or earlier in it, which a scriptless run needs.
    read_in_slice: Vec<bool>,
    /// Claude Code: runs waiting for their `tool_result`, by `tool_use` id.
    running: HashMap<String, (usize, String)>,
    /// Antigravity: one slot per tool call in call order, taken oldest first by the `GENERIC` result rows.
    agy_pending: VecDeque<Option<(usize, String)>>,
    out: Vec<(usize, Seen)>,
}

impl ScanState {
    fn new(watches: &[Watch]) -> Self {
        Self {
            read_in_slice: watches.iter().map(|w| w.read).collect(),
            running: HashMap::new(),
            agy_pending: VecDeque::new(),
            out: vec![],
        }
    }

    /// A file-read tool call (Claude Code `Read`, Antigravity `read_file` or `view_file`): a read of the watched
    /// skill whose `SKILL.md` the path is, if any.
    fn read_path(&mut self, raw_path: &str, keys: &[Key]) {
        let path = norm(raw_path);
        if let Some(i) = keys.iter().position(|k| reads_skill(&path, k)) {
            mark_read(i, &mut self.read_in_slice, &mut self.out);
        }
    }

    /// `classify_command` on this scan's reads and output.
    fn command(&mut self, cmd: &str, watches: &[Watch], keys: &[Key]) -> Option<(usize, String)> {
        classify_command(cmd, watches, keys, &mut self.read_in_slice, &mut self.out)
    }
}

/// A Codex `CommandExecution` row: the command and its exit code are on one line, so its run is recorded at once, or
/// dropped when the command never reached an exit code. Returns whether the line was one.
fn scan_codex_line(line: &[u8], watches: &[Watch], keys: &[Key], st: &mut ScanState) -> bool {
    let Some((cmd, ok)) = codex_command(line) else {
        return false;
    };
    // Classified whatever the exit code: a read counts even when the command never finished.
    let run = st.command(&cmd, watches, keys);
    if let (Some((i, script)), Some(ok)) = (run, ok) {
        st.out.push((i, Seen::Run { ok, script }));
    }
    true
}

/// The first of `names` that is a string in an Antigravity tool call's `args`, unwrapped; empty when none is.

#[derive(Deserialize, Default)]
struct AgyArgs<'a> {
    #[serde(default, borrow, rename = "Path")]
    path: Option<Cow<'a, str>>,
    #[serde(default, borrow, rename = "AbsolutePath")]
    absolute_path: Option<Cow<'a, str>>,
    #[serde(default, borrow, rename = "CommandLine")]
    command_line: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    command: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct AgyToolCall<'a> {
    #[serde(default, borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    args: Option<AgyArgs<'a>>,
}

#[derive(Deserialize)]
struct AgyLine<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    tool_calls: Option<Vec<AgyToolCall<'a>>>,
    #[serde(default, borrow)]
    content: Option<ResultContent<'a>>,
}

/// What one Antigravity tool call leaves in the result queue: the run its `GENERIC` row will settle, or `None` for a
/// file read, a command that starts no watched run, or any other tool.
fn agy_tool_call(
    tc: &AgyToolCall<'_>,
    watches: &[Watch],
    keys: &[Key],
    st: &mut ScanState,
) -> Option<(usize, String)> {
    let args = tc.args.as_ref();
    match tc.name.as_deref().unwrap_or_default() {
        "read_file" | "view_file" => {
            let p = args
                .and_then(|a| a.path.as_deref().or(a.absolute_path.as_deref()))
                .map(unwrap_agy_arg_str)
                .unwrap_or_default();
            st.read_path(&p, keys);
            None
        }
        name if matches!(
            crate::usage::canonical_shell_tool(name),
            Some("run_command" | "run_terminal" | "pwsh" | "cmd")
        ) =>
        {
            let cmd = args
                .and_then(|a| a.command_line.as_deref().or(a.command.as_deref()))
                .map(unwrap_agy_arg_str)
                .unwrap_or_default();
            st.command(&cmd, watches, keys)
        }
        _ => None,
    }
}

/// An Antigravity transcript row: a `PLANNER_RESPONSE` queues one slot per tool call, and a `GENERIC` row is the
/// result of the oldest queued call. Returns whether the line was one of the two.
fn scan_agy_line(line: &[u8], watches: &[Watch], keys: &[Key], st: &mut ScanState) -> bool {
    let planner = has(line, b"\"PLANNER_RESPONSE\"");
    let generic = has(line, b"\"GENERIC\"");
    if !planner && !generic {
        return false;
    }
    let Ok(v) = serde_json::from_slice::<AgyLine<'_>>(line) else {
        return false;
    };
    if planner && v.kind.as_deref() == Some("PLANNER_RESPONSE") {
        if let Some(calls) = v.tool_calls.as_ref() {
            for tc in calls {
                let slot = agy_tool_call(tc, watches, keys, st);
                st.agy_pending.push_back(slot);
            }
        }
        true
    } else if generic && v.kind.as_deref() == Some("GENERIC") {
        if let Some(Some((i, script))) = st.agy_pending.pop_front() {
            let ok = match v.content.as_ref() {
                Some(ResultContent::Str(s)) => agy_run_status(s),
                Some(ResultContent::Blocks(parts)) => parts
                    .iter()
                    .filter_map(|p| p.text.as_deref().and_then(agy_run_status))
                    .next(),
                Some(ResultContent::Other(_)) | None => None,
            };
            if let Some(ok) = ok {
                st.out.push((i, Seen::Run { ok, script }));
            }
        }
        true
    } else {
        false
    }
}

#[derive(Deserialize)]
struct ClaudeOutcomeLine<'a> {
    #[serde(default, borrow)]
    message: Option<ClaudeMessage<'a>>,
}

/// A Claude Code message row: a `tool_use` part records a read or holds a run under its id, and the `tool_result`
/// part with that id settles it.
fn scan_claude_line(line: &[u8], watches: &[Watch], keys: &[Key], st: &mut ScanState) {
    if !has(line, b"\"tool_use\"") && !has(line, b"\"tool_result\"") {
        return;
    }
    let Ok(v) = serde_json::from_slice::<ClaudeOutcomeLine<'_>>(line) else {
        return;
    };
    let Some(ClaudeMsgContent::Parts(parts)) = v.message.as_ref().and_then(|m| m.content.as_ref())
    else {
        return;
    };
    for p in parts {
        match p.kind.as_deref() {
            Some("tool_use") => {
                let input = p.input.as_ref();
                if p.name.as_deref() == Some("Read") {
                    st.read_path(
                        input
                            .and_then(|i| i.file_path.as_deref())
                            .unwrap_or_default(),
                        keys,
                    );
                } else if let Some(cmd) =
                    input.and_then(|i| i.command.as_deref().or(i.command_line.as_deref()))
                {
                    // Classified even without an id: a shell read needs none.
                    let run = st.command(cmd, watches, keys);
                    if let (Some(run), Some(id)) = (run, p.id.as_deref()) {
                        st.running.insert(id.to_string(), run);
                    }
                }
            }
            Some("tool_result") => {
                if let Some((i, script)) = p
                    .tool_use_id
                    .as_deref()
                    .and_then(|id| st.running.remove(id))
                {
                    let ok = !failed_part(p.is_error, p.content.as_ref());
                    st.out.push((i, Seen::Run { ok, script }));
                }
            }
            _ => {}
        }
    }
}

/// Reads and script runs of the watched skills in a slice of a session file (Claude Code JSONL, Codex rollout, or
/// Antigravity ACP `transcript.jsonl`), as `(watch index, what)`. Only tool names, the read path, the command and the
/// result's error flag or exit code are looked at; nothing is kept.
#[cfg(test)]
pub fn scan(chunk: &[u8], watches: &[Watch]) -> Vec<(usize, Seen)> {
    let mut scanner = Scanner::new(watches);
    for line in chunk.split(|&b| b == b'\n') {
        scanner.line(line);
    }
    scanner.finish().0
}

/// `scan` and `readable` fed one line at a time, so a caller already walking the file needs no second pass.
pub(crate) struct Scanner<'a> {
    watches: &'a [Watch],
    keys: Vec<Key>,
    st: ScanState,
    readable: bool,
}

impl<'a> Scanner<'a> {
    pub(crate) fn new(watches: &'a [Watch]) -> Self {
        Self {
            watches,
            keys: watches.iter().map(keys).collect(),
            st: ScanState::new(watches),
            readable: false,
        }
    }

    pub(crate) fn line(&mut self, line: &[u8]) {
        let (watches, keys, st) = (self.watches, &self.keys, &mut self.st);
        if !scan_codex_line(line, watches, keys, st) && !scan_agy_line(line, watches, keys, st) {
            scan_claude_line(line, watches, keys, st);
        }
        self.readable = self.readable || readable_line(line);
    }

    /// What the lines showed, and whether any of them was one `scan` can read.
    pub(crate) fn finish(self) -> (Vec<(usize, Seen)>, bool) {
        (self.st.out, self.readable)
    }
}

fn append_inner(
    state: &Path,
    project: &str,
    w: &Watch,
    event: &str,
    ok: Option<bool>,
) -> Result<()> {
    let path = log_path(state);
    let lock_path = path.with_extension("lock");
    footnote_core::no_links(&path)?;
    footnote_core::no_links(&lock_path)?;
    if let Some(dir) = path.parent() {
        footnote_core::state::ensure_private_dir(dir)?;
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock.lock()?;
    // A link swapped in during the wait must not redirect the writes below.
    footnote_core::no_links(&path)?;
    footnote_core::no_links(&lock_path)?;
    if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG) {
        let text = String::from_utf8_lossy(&footnote_core::bounded_read(&path)?).into_owned();
        let lines: Vec<&str> = text.lines().collect();
        let trimmed = lines[lines.len() / 2..].join("\n") + "\n";
        crate::atomic::write_bytes_atomic(&path, trimmed.as_bytes())?;
    }
    let t = footnote_core::now_ms();
    let mut row =
        json!({"t": t, "project": project, "skill": w.name, "theme": w.theme, "event": event});
    if let Some(ok) = ok {
        row["ok"] = json!(ok);
    }
    if let (Some(scope), Some(rev)) = (&w.scope, w.rev) {
        row["scope"] = json!(scope);
        row["rev"] = json!(rev);
    }
    footnote_core::state::append_line(&path, &row.to_string())?;
    lock.unlock()?;
    Ok(())
}

/// Appends one event row, dropping the older half of the log past `MAX_LOG`. Best effort.
pub fn append(state: &Path, project: &str, w: &Watch, event: &str, ok: Option<bool>) {
    let _ = append_inner(state, project, w, event, ok);
}

/// `footnote skills stats`: per skill, how often it was suggested, read, and how its scripts ran.
pub fn stats(state: &Path) -> Result<Value> {
    let log = log_path(state);
    let text = footnote_core::no_links(&log)
        .and_then(|()| footnote_core::bounded_read(&log))
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let mut by: Map<String, Value> = Map::new();
    for v in text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        let Some(name) = v["skill"].as_str() else {
            continue;
        };
        let row = by.entry(name).or_insert_with(|| {
            json!({"skill": name, "theme": v["theme"], "suggested": 0, "read": 0, "runs": 0, "failures": 0})
        });
        let bump = |row: &mut Value, k: &str| row[k] = json!(row[k].as_u64().unwrap_or(0) + 1);
        match v["event"].as_str() {
            Some("suggested") => bump(row, "suggested"),
            Some("read") => bump(row, "read"),
            Some("run") => {
                bump(row, "runs");
                if v["ok"] == false {
                    bump(row, "failures");
                }
            }
            _ => {}
        }
    }
    let mut skills: Vec<Value> = by.into_iter().map(|(_, v)| v).collect();
    skills.sort_by(|a, b| {
        b["suggested"]
            .as_u64()
            .cmp(&a["suggested"].as_u64())
            .then_with(|| a["skill"].as_str().cmp(&b["skill"].as_str()))
    });
    Ok(json!({"skills": skills}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::transcript::ClaudePart;

    fn watch(dir: &str) -> Watch {
        Watch {
            name: "debug-and-test".into(),
            theme: "dev".into(),
            dir: dir.into(),
            ..Default::default()
        }
    }

    fn run(ok: bool, script: &str) -> Seen {
        Seen::Run {
            ok,
            script: script.into(),
        }
    }

    fn line(v: Value) -> String {
        v.to_string() + "\n"
    }

    fn tool_use(id: &str, name: &str, input: Value) -> String {
        line(
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}),
        )
    }

    fn tool_result(id: &str, is_error: bool, text: &str) -> String {
        line(
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "is_error": is_error, "content": text}]}}),
        )
    }

    #[test]
    fn has_finds_a_needle_at_the_edges_and_when_overlapping() {
        assert!(has(b"abc", b"abc"));
        assert!(has(b"abcdef", b"abc") && has(b"abcdef", b"def"));
        assert!(has(b"aaab", b"aab"));
        assert!(!has(b"ab", b"abc") && !has(b"", b"a"));
        assert!(!has(b"\"type\": \"assistant\"", b"\"type\":\"assistant\""));
    }

    #[test]
    fn a_skill_slug_counts_at_any_overlapping_offset() {
        assert!(contains_skill_slug("xa-a-a", "a-a"));
        assert!(contains_skill_slug("run debug-and-test", "debug-and-test"));
        assert!(!contains_skill_slug(
            "run xdebug-and-tests",
            "debug-and-test"
        ));
        assert!(!contains_skill_slug("aa", "aaa"));
    }

    #[test]
    fn a_read_scriptless_skill_is_run_by_naming_its_folder_and_one_with_scripts_is_not() {
        let t = tempfile::tempdir().unwrap();
        let bare = t.path().join("bare-skill");
        let full = t.path().join("full-skill");
        fs::create_dir_all(&bare).unwrap();
        fs::create_dir_all(full.join("scripts")).unwrap();
        let w = [
            Watch {
                read: true,
                ..watch(bare.to_str().unwrap())
            },
            Watch {
                read: true,
                ..watch(full.to_str().unwrap())
            },
        ];
        let chunk = [
            tool_use(
                "a",
                "Bash",
                json!({"command": "echo bare-skill; echo full-skill"}),
            ),
            tool_result("a", false, "ok"),
            tool_use("b", "Bash", json!({"command": "echo bare-skill"})),
            tool_result("b", true, "Exit code 1"),
        ]
        .concat();
        assert_eq!(
            scan(chunk.as_bytes(), &w),
            vec![(0, run(true, "")), (0, run(false, ""))]
        );
    }

    #[test]
    fn reads_and_script_runs_are_found_with_their_result() {
        let w = [watch(r"C:\Skills\debug-and-test")];
        let chunk = [
            tool_use(
                "a",
                "Read",
                json!({"file_path": "C:/skills/debug-and-test/SKILL.md"}),
            ),
            tool_use(
                "b",
                "Bash",
                json!({"command": "node skills/debug-and-test/scripts/red-green/red-green.mjs"}),
            ),
            tool_result("b", true, "Exit code 1\nfailed"),
            tool_use(
                "c",
                "PowerShell",
                json!({"command": r"node C:\Skills\debug-and-test\scripts\leftover-check.mjs"}),
            ),
            tool_result("c", false, "ok"),
            tool_use("d", "Bash", json!({"command": "cargo test"})),
            tool_result("d", true, "Exit code 101"),
        ]
        .concat();
        assert_eq!(
            scan(chunk.as_bytes(), &w),
            vec![
                (0, Seen::Read),
                (0, run(false, "red-green/red-green.mjs")),
                (0, run(true, "leftover-check.mjs"))
            ]
        );
    }

    #[test]
    fn a_shell_read_counts_and_a_run_without_its_result_does_not() {
        let w = [watch("/home/u/skills/debug-and-test")];
        let chunk = [
            tool_use(
                "a",
                "Bash",
                json!({"command": "cat /home/u/skills/debug-and-test/SKILL.md"}),
            ),
            tool_use(
                "b",
                "Bash",
                json!({"command": "python debug-and-test/scripts/x.py"}),
            ),
        ]
        .concat();
        assert_eq!(scan(chunk.as_bytes(), &w), vec![(0, Seen::Read)]);
    }

    fn codex_command_line(id: &str, argv: Value, status: &str, exit_code: Value) -> String {
        line(
            json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {
            "type": "CommandExecution", "id": id, "command": argv, "status": status, "exit_code": exit_code}}}),
        )
    }

    #[test]
    fn codex_rollouts_give_reads_and_script_runs_with_their_exit_code() {
        let w = [watch(r"C:\Skills\debug-and-test")];
        let chunk = [
            line(json!({"type": "turn_context", "payload": {"model": "gpt-5.5"}})),
            codex_command_line(
                "1",
                json!([
                    "pwsh.exe",
                    "-Command",
                    "Get-Content C:/Skills/debug-and-test/SKILL.md"
                ]),
                "completed",
                json!(0),
            ),
            codex_command_line(
                "2",
                json!(["bash", "-lc", "node debug-and-test/scripts/check.mjs"]),
                "completed",
                json!(0),
            ),
            codex_command_line(
                "3",
                json!(r"node C:\Skills\debug-and-test\scripts\check.mjs"),
                "failed",
                json!(1),
            ),
            // Declined or killed: no exit code, so no run is counted.
            codex_command_line(
                "4",
                json!(["node", "C:/Skills/debug-and-test/scripts/check.mjs"]),
                "declined",
                Value::Null,
            ),
            codex_command_line("5", json!(["cargo", "test"]), "failed", json!(101)),
        ]
        .concat();
        assert!(readable(chunk.as_bytes()));
        assert_eq!(
            scan(chunk.as_bytes(), &w),
            vec![
                (0, Seen::Read),
                (0, run(true, "check.mjs")),
                (0, run(false, "check.mjs"))
            ]
        );
    }

    #[test]
    fn only_known_session_formats_are_readable() {
        let codex_chat_only = [
            line(json!({"type": "turn_context", "payload": {"model": "gpt-5.5"}})),
            line(json!({"type": "response_item", "payload": {"type": "message", "role": "assistant"}})),
        ]
        .concat();
        assert!(!readable(codex_chat_only.as_bytes()));
        let gemini = line(
            json!({"role": "model", "parts": [{"functionCall": {"name": "run_shell_command"}}]}),
        );
        assert!(!readable(gemini.as_bytes()));
        assert!(readable(
            tool_use("a", "Read", json!({"file_path": "x"})).as_bytes()
        ));
    }

    #[test]
    fn exit_codes_in_results_decide_failure() {
        let is_failed = |v: Value| {
            let s = v.to_string();
            let p: ClaudePart<'_> = serde_json::from_str(&s).unwrap();
            failed_part(p.is_error, p.content.as_ref())
        };
        assert!(is_failed(json!({"content": "Exit code 2\nboom"})));
        assert!(!is_failed(json!({"content": "Exit code 0"})));
        assert!(is_failed(json!({"is_error": true, "content": "x"})));
        assert!(is_failed(
            json!({"content": [{"type": "text", "text": "Exit code 1"}]})
        ));
        assert!(!is_failed(json!({"content": "all good"})));
    }

    #[test]
    fn stats_add_up_events() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("memory-hook")).unwrap();
        let w = watch("/s/debug-and-test");
        append(t.path(), "p", &w, "suggested", None);
        append(t.path(), "p", &w, "suggested", None);
        append(t.path(), "p", &w, "read", None);
        append(t.path(), "p", &w, "run", Some(false));
        append(t.path(), "p", &w, "run", Some(true));
        let s = stats(t.path()).unwrap();
        assert_eq!(
            s["skills"][0],
            json!({"skill": "debug-and-test", "theme": "dev", "suggested": 2, "read": 1, "runs": 2, "failures": 1})
        );
    }

    #[test]
    fn antigravity_transcripts_and_scriptless_skills_record_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let scriptless_dir = dir.path().join("deploy-cf");
        fs::create_dir_all(&scriptless_dir).unwrap();
        let w = [
            watch(r"C:\Skills\debug-and-test"),
            Watch {
                name: "deploy-cf".into(),
                theme: "agents".into(),
                dir: scriptless_dir.to_string_lossy().into_owned(),
                ..Default::default()
            },
        ];
        let chunk = [
            line(json!({
                "type": "PLANNER_RESPONSE",
                "model": "gemini-4-neon",
                "tool_calls": [
                    {"name": "read_file", "args": {"Path": "\"C:\\\\Skills\\\\debug-and-test\\\\SKILL.md\""}},
                    {"name": "run_command", "args": {"CommandLine": "\"node C:/Skills/debug-and-test/scripts/check.mjs\""}},
                    {"name": "mcp_t3-code_read_issue", "args": {"key": "\"126\""}},
                    {"name": "view_file", "args": {"AbsolutePath": serde_json::to_string(&scriptless_dir.join("SKILL.md").to_string_lossy().as_ref()).unwrap()}},
                    {"name": "run_command", "args": {"CommandLine": "\"deploy-cf --dry-run\""}},
                    {"name": "run_command", "args": {"CommandLine": "\"cargo test\""}}
                ]
            })),
            line(json!({"type": "GENERIC", "content": "Showing lines 1-10"})),
            line(json!({"type": "GENERIC", "content": "Command exited with code 1\nboom"})),
            line(json!({"type": "GENERIC", "content": "{\"issue\": 126}"})),
            line(json!({"type": "GENERIC", "content": "Showing SKILL.md"})),
            line(json!({"type": "GENERIC", "content": "Command exited with code 2\ndeploy-cf failed"})),
            line(json!({"type": "GENERIC", "content": "Command exited with code 101"})),
        ]
        .concat();
        assert!(readable(chunk.as_bytes()));
        assert_eq!(
            scan(chunk.as_bytes(), &w),
            vec![
                (0, Seen::Read),
                (1, Seen::Read),
                (0, run(false, "check.mjs")),
                (1, run(false, "")),
            ]
        );
    }

    #[test]
    fn an_antigravity_command_holds_only_the_first_watched_script_it_runs() {
        let w = [watch("/s/alpha"), watch("/s/beta")];
        let chunk = [
            line(json!({
                "type": "PLANNER_RESPONSE",
                "model": "gemini-4-neon",
                "tool_calls": [
                    // Two watched scripts: only the first watch's is held, in one slot.
                    {"name": "run_command", "args": {"CommandLine": "\"node alpha/scripts/a.mjs && node beta/scripts/b.mjs\""}},
                    // A read of one skill, then a script of the next: the read counts at once, the script is held.
                    {"name": "run_command", "args": {"CommandLine": "\"cat /s/alpha/SKILL.md; node beta/scripts/c.mjs\""}}
                ]
            })),
            line(json!({"type": "GENERIC", "content": "Command exited with code 1\nboom"})),
            line(json!({"type": "GENERIC", "content": "Command exited with code 0"})),
        ]
        .concat();
        assert_eq!(
            scan(chunk.as_bytes(), &w),
            vec![
                (0, Seen::Read),
                (0, run(false, "a.mjs")),
                (1, run(true, "c.mjs")),
            ]
        );
    }

    #[test]
    fn a_shell_read_of_a_scriptless_skill_is_not_also_its_run() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("alpha");
        fs::create_dir_all(&dir).unwrap();
        let w = [watch(dir.to_str().unwrap())];
        let chunk = [
            tool_use("a", "Bash", json!({"command": "cat ./alpha/SKILL.md"})),
            tool_result("a", false, "ok"),
        ]
        .concat();
        assert_eq!(scan(chunk.as_bytes(), &w), vec![(0, Seen::Read)]);
    }

    #[test]
    fn runs_script_handles_unicode_lowercase_byte_offset_shift() {
        let w = [watch("/s/alpha")];
        let ks: Vec<Key> = w.iter().map(keys).collect();
        // U+212A (3 bytes -> "k", 1 byte) before `scripts/` + two U+0130 (2 bytes -> 3 bytes each) after
        // keeps `slashed.len() == cmd.len()` while shifting byte offsets before `scripts/`.
        let shifted = "\u{212a}/alpha/scripts/Run.sh \u{0130}\u{0130}";
        let cmd = shifted.to_lowercase();
        assert_eq!(shifted.len(), cmd.len());
        assert_eq!(
            runs_script(&cmd, shifted, &ks[0]).as_deref(),
            Some("run.sh")
        );

        // A length-changing char only AFTER `scripts/` still preserves the script's original case.
        let after_only = "alpha/scripts/Run.sh \u{0130}";
        let cmd_after = after_only.to_lowercase();
        assert_ne!(after_only.len(), cmd_after.len());
        assert_eq!(
            runs_script(&cmd_after, after_only, &ks[0]).as_deref(),
            Some("Run.sh")
        );
    }

    #[test]
    fn concurrent_append_survives_single_atomic_trim() {
        const FILLER: usize = 600;
        const WRITERS: usize = 6;
        const PER_WRITER: usize = 25;
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let path = log_path(state);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let filler: String = (0..FILLER)
            .map(|i| {
                format!(
                    "{{\"t\":{i},\"project\":\"p\",\"skill\":\"filler\",\"theme\":\"t\",\"event\":\"suggested\",\"pad\":\"{}\"}}\n",
                    "x".repeat(1000)
                )
            })
            .collect();
        fs::write(&path, filler).unwrap();

        let w = watch("/s/alpha");
        let barrier = std::sync::Barrier::new(WRITERS);
        std::thread::scope(|scope| {
            for _ in 0..WRITERS {
                let (barrier, w) = (&barrier, &w);
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..PER_WRITER {
                        append(state, "p", w, "read", None);
                    }
                });
            }
        });

        let text = fs::read_to_string(&path).unwrap();
        let rows: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let appended = rows
            .iter()
            .filter(|r| r["skill"] == "debug-and-test")
            .count();
        let filler_left = rows.iter().filter(|r| r["skill"] == "filler").count();
        assert_eq!(appended, WRITERS * PER_WRITER, "an appended row was lost");
        assert_eq!(filler_left, FILLER / 2, "log trimmed more than once");
    }

    #[test]
    fn w4b_skill_outcomes_whitespace_command_line_blocks_array_and_delimited_folder() {
        let t = tempfile::tempdir().unwrap();
        let skill_dir = t.path().join("my-skill");
        fs::create_dir_all(skill_dir.join("scripts")).unwrap();
        let skill_dir_str = skill_dir.to_string_lossy().replace('\\', "/");
        let w = watch(&skill_dir_str);
        let watches = [w.clone()];
        let keys_arr = [keys(&w)];
        let mut st = ScanState::new(&watches);

        // 1. Spaced JSON in Antigravity PLANNER_RESPONSE + array GENERIC content
        let planner = json!({
            "type": "PLANNER_RESPONSE",
            "tool_calls": [{
                "name": "run_command",
                "args": {"CommandLine": format!("\"bash {skill_dir_str}/scripts/run.sh\"")}
            }]
        })
        .to_string();
        let planner_spaced = planner.replacen(":", ": ", 3);
        assert!(scan_agy_line(
            planner_spaced.as_bytes(),
            &watches,
            &keys_arr,
            &mut st
        ));
        let generic = br#"{"type": "GENERIC", "content": [{"type": "text", "text": "Command exited with code 1"}]}"#;
        assert!(scan_agy_line(generic, &watches, &keys_arr, &mut st));
        assert!(
            matches!(st.out.last(), Some((_, Seen::Run { ok: false, .. }))),
            "array GENERIC content and spaced PLANNER_RESPONSE must be parsed"
        );

        // 2. Claude CommandLine + multi-block failed()
        let call = json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "c1",
                    "name": "Bash",
                    "input": {"CommandLine": format!("bash {skill_dir_str}/scripts/check.sh")}
                }]
            }
        })
        .to_string();
        scan_claude_line(call.as_bytes(), &watches, &keys_arr, &mut st);
        let res = br#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"c1","content":[{"type":"text","text":"running..."},{"type":"text","text":"Exit code 1\nboom"}]}]}}"#;
        scan_claude_line(res, &watches, &keys_arr, &mut st);
        assert!(
            matches!(st.out.last(), Some((_, Seen::Run { ok: false, .. }))),
            "CommandLine and non-zero exit in block 1 must be detected"
        );

        // 3. folder_scripts must not match `other-my-skill/scripts/run.sh`
        assert!(
            runs_script(
                "bash other-my-skill/scripts/run.sh",
                "bash other-my-skill/scripts/run.sh",
                &keys_arr[0]
            )
            .is_none(),
            "folder_scripts must require a leading path/token delimiter"
        );
    }

    #[test]
    fn agy_run_status_handles_negative_exit_codes() {
        assert_eq!(agy_run_status("Command exited with code -1"), Some(false));
        assert_eq!(
            agy_run_status("Command exited with code -1073741510\naborted"),
            Some(false)
        );
        assert_eq!(agy_run_status("Exit code -2"), Some(false));
        assert_eq!(agy_run_status("Command exited with code -0"), Some(true));
        assert_eq!(agy_run_status("Command exited with code 0"), Some(true));
        assert_eq!(agy_run_status("Command exited with code 1"), Some(false));
        // A bare '-' with no digits is ignored rather than parsed as zero.
        assert_eq!(agy_run_status("Command exited with code -\nok"), Some(true));
    }

    #[test]
    fn readable_accepts_spaced_agy_planner_response() {
        assert!(readable(
            br#"{"type": "PLANNER_RESPONSE", "model": "gemini-4-neon", "tool_calls": []}"#
        ));
        assert!(readable(
            br#"{"type" : "PLANNER_RESPONSE", "tool_calls": []}"#
        ));
        assert!(readable(br#"{"type":"PLANNER_RESPONSE","model":"m"}"#));
        // Mentioning PLANNER_RESPONSE inside another event's string must not match.
        assert!(!readable(
            br#"{"role": "model", "text": "\"type\": \"PLANNER_RESPONSE\", \"model\": \"x\""}"#
        ));
    }

    #[test]
    fn folder_scripts_matches_relative_and_alternate_prefix_but_rejects_suffix_collision() {
        let w = [watch("/home/u/skills/my-skill")];
        let k = keys(&w[0]);
        assert_eq!(k.folder_scripts, "my-skill/scripts/");
        assert_eq!(
            runs_script("my-skill/scripts/run.sh", "my-skill/scripts/run.sh", &k).as_deref(),
            Some("run.sh")
        );
        assert_eq!(
            runs_script(
                "node /alt/prefix/my-skill/scripts/check.mjs",
                "node /alt/prefix/my-skill/scripts/check.mjs",
                &k
            )
            .as_deref(),
            Some("check.mjs")
        );
        assert_eq!(
            runs_script(
                "node xmy-skill/scripts/run.sh",
                "node xmy-skill/scripts/run.sh",
                &k
            ),
            None
        );
    }

    #[test]
    fn folder_md_matches_relative_and_alternate_prefix_but_rejects_suffix_collision() {
        let w = [watch("/home/u/skills/my-skill")];
        let ks = [keys(&w[0])];
        assert_eq!(ks[0].folder_md, "my-skill/skill.md");
        assert_eq!(touches("cat my-skill/SKILL.md", &ks), vec![Touch::Read(0)]);
        assert_eq!(
            touches("cat /alt/my-skill/SKILL.md", &ks),
            vec![Touch::Read(0)]
        );
        assert!(touches("cat xmy-skill/SKILL.md", &ks).is_empty());
        assert!(reads_skill("my-skill/skill.md", &ks[0]));
        assert!(reads_skill("/alt/my-skill/skill.md", &ks[0]));
        assert!(!reads_skill("xmy-skill/skill.md", &ks[0]));
    }
}
