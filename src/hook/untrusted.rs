use super::Event;
#[cfg(feature = "library")]
use super::pre_tool::{hook_tool_input_value, hook_tool_name};
#[cfg(feature = "library")]
use super::shell::is_shell_tool;
use super::{Session, Settings};
use crate::usage::transcript::parse_rfc3339;
#[cfg(feature = "library")]
use crate::usage::unwrap_agy_arg_str;
use serde::Deserialize;
use serde_json::Value;
use std::{borrow::Cow, fs, io::Read, path::Path};

/// Lenient borrowed JSON string: borrows unescaped strings without allocating and skips non-strings as `None`.
#[derive(Default)]
struct LenientStr<'a>(Option<Cow<'a, str>>);

impl<'a> LenientStr<'a> {
    fn as_deref(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for LenientStr<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = LenientStr<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("optional string")
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(LenientStr(Some(Cow::Borrowed(v))))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(LenientStr(Some(Cow::Owned(v.to_owned()))))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(LenientStr(Some(Cow::Owned(v))))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LenientStr(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientStr(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientStr(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientStr(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientStr(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(LenientStr(None))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(LenientStr(None))
            }
        }
        d.deserialize_any(V)
    }
}

/// Lenient non-negative integer matching `serde_json::Value::as_u64().unwrap_or(0)`.
#[derive(Default)]
struct LenientU64(u64);

impl<'de> Deserialize<'de> for LenientU64 {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = LenientU64;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("optional u64")
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(LenientU64(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(LenientU64(u64::try_from(v).unwrap_or(0)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LenientU64(0))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientU64(0))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientU64(0))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(LenientU64(0))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(LenientU64(0))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(LenientU64(0))
            }
        }
        d.deserialize_any(V)
    }
}

/// Lenient JSON object wrapper: deserializes `T` on a map and skips any other JSON value as `T::default()`.
#[derive(Default)]
struct LenientObj<T>(T);

impl<'de, T: Default + Deserialize<'de>> Deserialize<'de> for LenientObj<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<T>(std::marker::PhantomData<T>);
        impl<'de, T: Default + Deserialize<'de>> serde::de::Visitor<'de> for V<T> {
            type Value = LenientObj<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("optional object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(LenientObj)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LenientObj(T::default()))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientObj(T::default()))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientObj(T::default()))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientObj(T::default()))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientObj(T::default()))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(LenientObj(T::default()))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(LenientObj(T::default()))
            }
        }
        d.deserialize_any(V(std::marker::PhantomData))
    }
}

#[derive(Default, Deserialize)]
struct TailUsage {
    #[serde(default)]
    input_tokens: LenientU64,
    #[serde(default)]
    cache_read_input_tokens: LenientU64,
    #[serde(default)]
    cache_creation_input_tokens: LenientU64,
}

#[derive(Default)]
struct TailUsageField {
    present: bool,
    usage: TailUsage,
}

impl<'de> Deserialize<'de> for TailUsageField {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let LenientObj(usage) = LenientObj::<TailUsage>::deserialize(d)?;
        Ok(Self {
            present: true,
            usage,
        })
    }
}

#[derive(Default, Deserialize)]
struct TailMessage {
    #[serde(default)]
    usage: TailUsageField,
}

#[derive(Default, Deserialize)]
struct TailLine<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: LenientStr<'a>,
    #[serde(default)]
    input_tokens: LenientU64,
    #[serde(default)]
    cache_read_tokens: LenientU64,
    #[serde(default, borrow)]
    created_at: LenientStr<'a>,
    #[serde(default, borrow)]
    timestamp: LenientStr<'a>,
    #[serde(default)]
    message: LenientObj<TailMessage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TranscriptTail {
    pub(super) tokens: u64,
    pub(super) last_ts_unix: Option<i64>,
}

/// Reads the `[from..len]` byte range of `path` once, clamped to the last `MAX_SCAN` bytes, returning `(len, from, bytes)`.
pub(super) fn read_transcript_from(path: &Path, min_from: u64) -> Option<(u64, u64, Vec<u8>)> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    let from = min_from.min(len).max(len.saturating_sub(MAX_SCAN));
    let mut buf = Vec::with_capacity((len - from) as usize);
    f.seek(SeekFrom::Start(from)).ok()?;
    f.take(len - from).read_to_end(&mut buf).ok()?;
    Some((len, from, buf))
}

/// Computes the bounded scan start offset for a saved cursor (`saved`), clamped to `[len - MAX_SCAN, len]`.
pub(super) fn bounded_scan_from(len: u64, saved: u64) -> u64 {
    if saved > len {
        len.saturating_sub(MAX_SCAN)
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
    static PLANNER_NEEDLE: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memchr::memmem::Finder::new(b"\"PLANNER_RESPONSE\""));
    static USAGE_NEEDLE: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memchr::memmem::Finder::new(b"\"usage\""));

    let tail = &buf[buf.len().saturating_sub(512 * 1024)..];
    tail.split(|&b| b == b'\n').rev().find_map(|line| {
        if PLANNER_NEEDLE.find(line).is_some() {
            let row: TailLine<'_> = serde_json::from_slice(line).ok()?;
            if row.kind.as_deref() != Some("PLANNER_RESPONSE") {
                return None;
            }
            let tokens = row.input_tokens.0.saturating_add(row.cache_read_tokens.0);
            if tokens == 0 {
                return None;
            }
            let last_ts_unix = row
                .created_at
                .as_deref()
                .and_then(parse_rfc3339)
                .map(|dt| dt.unix_timestamp());
            return Some(TranscriptTail {
                tokens,
                last_ts_unix,
            });
        }
        USAGE_NEEDLE.find(line)?;
        let row: TailLine<'_> = serde_json::from_slice(line).ok()?;
        if !row.message.0.usage.present || row.kind.as_deref() != Some("assistant") {
            return None;
        }
        let u = &row.message.0.usage.usage;
        let tokens = u
            .input_tokens
            .0
            .saturating_add(u.cache_read_input_tokens.0)
            .saturating_add(u.cache_creation_input_tokens.0);
        let last_ts_unix = row
            .timestamp
            .as_deref()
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
    static MODEL_NEEDLE: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memchr::memmem::Finder::new(b"\"model\""));
    buf.split(|&b| b == b'\n').rev().find_map(|line| {
        MODEL_NEEDLE.find(line)?;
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
#[derive(Clone, Copy)]
pub(super) enum HereDocKind {
    Shell,
    Interpreter(&'static str, &'static str),
}

#[cfg(feature = "library")]
#[derive(Default)]
pub(super) struct ShellFrame {
    pub(super) end: Option<char>,
    pub(super) quote: Option<char>,
    pub(super) literal_group: bool,
    pub(super) ps_var_braces: usize,
    pub(super) word: Option<String>,
    pub(super) args: Vec<String>,
    pub(super) here_docs: Vec<(String, bool, Option<HereDocKind>, bool)>,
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
fn is_shell_env_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    })
}

#[cfg(feature = "library")]
fn is_ps_var_name(name: &str) -> bool {
    let Some(name) = name.strip_prefix('$') else {
        return false;
    };
    !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

#[cfg(feature = "library")]
fn is_shell_keyword(word: &str) -> bool {
    matches!(
        word,
        "{" | "!" | "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "try"
    )
}

#[cfg(feature = "library")]
fn here_doc_interpreter(mut args: &[String]) -> Option<HereDocKind> {
    while let Some((word, rest)) = args.split_first() {
        if is_shell_env_assignment(word) || is_shell_keyword(word) {
            args = rest;
            continue;
        }
        let bin = word.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
        let name = bin.strip_suffix(".exe").unwrap_or(&bin);
        match name {
            "env" | "sudo" | "command" | "nohup" | "time" | "timeout" | "xargs" | "exec"
            | "nice" | "wsl" => {
                args = after_shell_options(name, rest)?;
                if name == "timeout" {
                    args = args.get(1..)?;
                }
                continue;
            }
            "sh" | "bash" | "dash" | "zsh" | "ksh" => return Some(HereDocKind::Shell),
            "python" => return Some(HereDocKind::Interpreter("python", "-c")),
            "python3" => return Some(HereDocKind::Interpreter("python3", "-c")),
            "py" => return Some(HereDocKind::Interpreter("py", "-c")),
            "node" => return Some(HereDocKind::Interpreter("node", "-e")),
            "deno" => return Some(HereDocKind::Interpreter("deno", "-e")),
            "bun" => return Some(HereDocKind::Interpreter("bun", "-e")),
            "ruby" => return Some(HereDocKind::Interpreter("ruby", "-e")),
            "perl" => return Some(HereDocKind::Interpreter("perl", "-e")),
            "php" => return Some(HereDocKind::Interpreter("php", "-r")),
            _ => return None,
        }
    }
    None
}

#[cfg(feature = "library")]
const MAX_HEREDOC_DEPTH: u8 = 4;

#[cfg(feature = "library")]
const HEREDOC_DEPTH_MARKER: &str = "\0footnote-heredoc-depth";

#[cfg(feature = "library")]
pub(super) fn split_shell_commands(cmd: &str, syntax: ShellSyntax) -> Vec<Vec<String>> {
    split_shell_commands_inner(cmd, syntax, 0)
}

#[cfg(feature = "library")]
fn split_shell_commands_inner(
    cmd: &str,
    syntax: ShellSyntax,
    here_doc_depth: u8,
) -> Vec<Vec<String>> {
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
            let deferred = frame.args.is_empty();
            let kind = (!deferred)
                .then(|| here_doc_interpreter(&frame.args))
                .flatten();
            frame
                .here_docs
                .push((delimiter.to_owned(), strip_tabs, kind, deferred));
            chars = tail.chars();
        } else if matches!(c, '\n' | '\r') {
            frame.flush_command(&mut commands);
            let last_cmd_idx = commands.len().checked_sub(1);
            if c == '\r' && next == Some('\n') {
                chars.next();
            }
            let mut tail = chars.as_str();
            for (delimiter, strip_tabs, kind, deferred) in frame.here_docs.drain(..) {
                let kind = kind.or_else(|| {
                    deferred
                        .then_some(last_cmd_idx)
                        .flatten()
                        .and_then(|idx| here_doc_interpreter(&commands[idx]))
                });
                let mut body = String::new();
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
                    if kind.is_some() {
                        body.push_str(line);
                        body.push('\n');
                    }
                }
                if let Some(kind) = kind
                    && !body.is_empty()
                {
                    if here_doc_depth >= MAX_HEREDOC_DEPTH {
                        // Fail closed when nested here-docs exceed the parse depth bound.
                        commands.push(vec![HEREDOC_DEPTH_MARKER.to_owned()]);
                    } else {
                        match kind {
                            HereDocKind::Shell => {
                                commands.extend(split_shell_commands_inner(
                                    &body,
                                    ShellSyntax::Posix,
                                    here_doc_depth + 1,
                                ));
                            }
                            HereDocKind::Interpreter(bin, flag) => {
                                commands.push(vec![bin.to_owned(), flag.to_owned(), body]);
                            }
                        }
                    }
                }
            }
            chars = tail.chars();
        } else if syntax == ShellSyntax::PowerShell
            && c == '{'
            && frame.word.as_deref().is_some_and(|w| w.ends_with('$'))
        {
            frame.word.get_or_insert_with(String::new).push(c);
            frame.ps_var_braces += 1;
        } else if syntax == ShellSyntax::PowerShell && c == '}' && frame.ps_var_braces > 0 {
            frame.word.get_or_insert_with(String::new).push(c);
            frame.ps_var_braces -= 1;
        } else if matches!(c, '|' | '&')
            || (c == ';' && syntax != ShellSyntax::Cmd)
            || (syntax == ShellSyntax::PowerShell && matches!(c, '{' | '}'))
        {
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
            | ("footnote", "--db")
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
    let (flags, valued, markers): (&[&str], &[&str], &[&str]) = match bin {
        "python" | "python3" | "py" => (
            &["-c"],
            &["-W", "-X"],
            &[
                "urllib.request",
                "urlopen(",
                "http.client",
                "requests.",
                "httpx.",
                "aiohttp.",
            ],
        ),
        "node" => (&["-e", "--eval", "-p", "--print"], &["-r"], JS_MARKERS),
        "deno" | "bun" => (&["eval", "-e", "--eval"], &["-r"], JS_MARKERS),
        "ruby" => (&["-e"], &["-r"], &["net/http", "net::http", "open-uri"]),
        "perl" => (&["-e", "-E"], &[], &["lwp::", "http::tiny", "www::curl"]),
        "php" => (&["-r"], &[], &["curl_", "fsockopen("]),
        _ => return false,
    };
    let mut index = 0;
    while let Some(arg) = args.get(index) {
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
        if let Some(attached) = flags
            .iter()
            .filter(|f| f.starts_with('-') && !f.starts_with("--") && f.len() == 2)
            .find_map(|f| arg.strip_prefix(f))
        {
            let code = attached.to_ascii_lowercase();
            return code.contains("http://")
                || code.contains("https://")
                || markers.iter().any(|marker| code.contains(marker));
        }
        if valued.contains(&flag) {
            index += if flag == arg { 2 } else { 1 };
            continue;
        }
        if arg == "--" || !arg.starts_with('-') {
            break;
        }
        index += 1;
    }
    false
}

#[cfg(feature = "library")]
pub(super) fn shell_network_source(mut args: &[String], depth: u8) -> Option<String> {
    while let Some((word, rest)) = args.split_first() {
        if word == HEREDOC_DEPTH_MARKER {
            return Some("shell:heredoc".to_string());
        }
        if is_shell_env_assignment(word) || is_shell_keyword(word) {
            args = rest;
            continue;
        }
        if is_ps_var_name(word)
            && rest
                .first()
                .is_some_and(|op| matches!(op.as_str(), "=" | "+="))
        {
            args = &rest[1..];
            continue;
        }
        if let Some((lhs, rhs)) = word.split_once('=')
            && is_ps_var_name(lhs.strip_suffix('+').unwrap_or(lhs))
        {
            if rhs.is_empty() {
                args = rest;
                continue;
            }
            if depth >= 4 {
                return Some("shell:assignment".to_string());
            }
            let mut owned = Vec::with_capacity(rest.len() + 1);
            owned.push(rhs.to_owned());
            owned.extend_from_slice(rest);
            return shell_network_source(&owned, depth + 1);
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
                return Some(format!("shell:{bin}"));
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
            // `footnote fetch <url>` prints a web page (#1004).
            "footnote" => after_shell_options(name, rest)?
                .first()
                .is_some_and(|arg| arg == "fetch"),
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
fn contains_posix_here_doc(cmd: &str) -> bool {
    let mut rest = cmd;
    while let Some(pos) = rest.find("<<") {
        if shell_here_doc(&rest[pos + 1..]).is_some() {
            return true;
        }
        rest = &rest[pos + 2..];
    }
    false
}

#[cfg(feature = "library")]
fn has_ps_assignment(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > start {
                let mut j = end;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'=')
                    || (bytes.get(j) == Some(&b'+') && bytes.get(j + 1) == Some(&b'='))
                {
                    return true;
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    false
}

#[cfg(feature = "library")]
fn looks_like_powershell(cmd: &str) -> bool {
    if contains_posix_here_doc(cmd) {
        return false;
    }
    if has_ps_assignment(cmd) {
        return true;
    }
    let low = cmd.to_ascii_lowercase();
    let bytes = low.as_bytes();
    let is_word_char = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
    for needle in [
        "irm",
        "iwr",
        "invoke-webrequest",
        "invoke-restmethod",
        "start-bitstransfer",
        "-uri",
    ] {
        let mut from = 0;
        while let Some(rel) = low[from..].find(needle) {
            let start = from + rel;
            let end = start + needle.len();
            let before_ok = start == 0 || !is_word_char(bytes[start - 1]);
            let after_ok = end == bytes.len() || !is_word_char(bytes[end]);
            if before_ok && after_ok {
                return true;
            }
            from = start + 1;
        }
    }
    false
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
        return match low.as_str() {
            "powershell" | "pwsh" => shell_network_downloader(c, ShellSyntax::PowerShell, 0),
            "cmd" => shell_network_downloader(c, ShellSyntax::Cmd, 0),
            "bash" => shell_network_downloader(c, ShellSyntax::Posix, 0),
            _ => shell_network_downloader(c, ShellSyntax::Posix, 0).or_else(|| {
                looks_like_powershell(c)
                    .then(|| shell_network_downloader(c, ShellSyntax::PowerShell, 0))
                    .flatten()
            }),
        };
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

/// Lenient JSON array wrapper: deserializes `Vec<T>` on a sequence and skips any other JSON value as empty.
#[cfg(feature = "library")]
struct LenientVec<T>(Vec<T>);

#[cfg(feature = "library")]
impl<T> Default for LenientVec<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

#[cfg(feature = "library")]
impl<'de, T: Deserialize<'de>> Deserialize<'de> for LenientVec<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for V<T> {
            type Value = LenientVec<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("optional array")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(elem) = seq.next_element()? {
                    out.push(elem);
                }
                Ok(LenientVec(out))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(LenientVec(Vec::new()))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientVec(Vec::new()))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientVec(Vec::new()))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientVec(Vec::new()))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientVec(Vec::new()))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(LenientVec(Vec::new()))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(LenientVec(Vec::new()))
            }
        }
        d.deserialize_any(V(std::marker::PhantomData))
    }
}

/// Command field value for taint scanning without materializing a `serde_json::Value` tree.
#[cfg(feature = "library")]
#[derive(Default)]
enum TaintCmd<'a> {
    #[default]
    Missing,
    Null,
    Str(Cow<'a, str>),
    Array(Vec<Cow<'a, str>>),
    Other,
}

#[cfg(feature = "library")]
fn deserialize_str_array<'de, A: serde::de::SeqAccess<'de>>(
    mut seq: A,
) -> Result<Option<Vec<Cow<'de, str>>>, A::Error> {
    let mut args = Vec::new();
    while let Some(item) = seq.next_element::<LenientStr<'de>>()? {
        match item.0 {
            Some(s) => args.push(s),
            None => {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                return Ok(None);
            }
        }
    }
    Ok(Some(args))
}

#[cfg(feature = "library")]
impl<'de: 'a, 'a> Deserialize<'de> for TaintCmd<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = TaintCmd<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("command string or argv array")
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(TaintCmd::Null)
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(TaintCmd::Str(Cow::Borrowed(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(TaintCmd::Str(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(TaintCmd::Str(Cow::Owned(v)))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<Self::Value, A::Error> {
                Ok(deserialize_str_array(seq)?.map_or(TaintCmd::Other, TaintCmd::Array))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(TaintCmd::Other)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(TaintCmd::Other)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(TaintCmd::Other)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(TaintCmd::Other)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(TaintCmd::Other)
            }
        }
        d.deserialize_any(V)
    }
}

/// Only the 7 input keys `untrusted_call_input` inspects; all other keys and large payloads are skipped zero-alloc.
#[cfg(feature = "library")]
#[derive(Default, Deserialize)]
struct TaintInputFields<'a> {
    #[serde(default, borrow)]
    command: TaintCmd<'a>,
    #[serde(default, borrow, rename = "CommandLine")]
    command_line: TaintCmd<'a>,
    #[serde(default, borrow)]
    cmd: TaintCmd<'a>,
    #[serde(default, borrow)]
    script: TaintCmd<'a>,
    #[serde(default, borrow)]
    input: TaintCmd<'a>,
    #[serde(default, borrow, rename = "ServerName")]
    server_name: LenientStr<'a>,
    #[serde(default, borrow, rename = "ToolName")]
    tool_name: LenientStr<'a>,
}

#[cfg(feature = "library")]
#[derive(Default)]
enum TaintInput<'a> {
    #[default]
    Null,
    Str(Cow<'a, str>),
    Array(Vec<Cow<'a, str>>),
    Object(Box<TaintInputFields<'a>>),
    Other,
}

#[cfg(feature = "library")]
impl<'de: 'a, 'a> Deserialize<'de> for TaintInput<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = TaintInput<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("tool input")
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(TaintInput::Null)
            }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(TaintInput::Str(Cow::Borrowed(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(TaintInput::Str(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(TaintInput::Str(Cow::Owned(v)))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<Self::Value, A::Error> {
                Ok(deserialize_str_array(seq)?.map_or(TaintInput::Other, TaintInput::Array))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                TaintInputFields::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(|fields| TaintInput::Object(Box::new(fields)))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(TaintInput::Other)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(TaintInput::Other)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(TaintInput::Other)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(TaintInput::Other)
            }
        }
        d.deserialize_any(V)
    }
}

#[cfg(feature = "library")]
#[derive(Default, Deserialize)]
struct TaintItem<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: LenientStr<'a>,
    #[serde(default, borrow)]
    command: TaintCmd<'a>,
    #[serde(default, borrow)]
    server: LenientStr<'a>,
    #[serde(default, borrow)]
    tool: LenientStr<'a>,
}

#[cfg(feature = "library")]
#[derive(Default, Deserialize)]
struct TaintPayload<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: LenientStr<'a>,
    #[serde(default, borrow)]
    name: LenientStr<'a>,
    #[serde(default, borrow)]
    item: LenientObj<TaintItem<'a>>,
    #[serde(default, borrow)]
    arguments: TaintInput<'a>,
    #[serde(default, borrow)]
    input: TaintInput<'a>,
}

#[cfg(feature = "library")]
#[derive(Default, Deserialize)]
struct TaintPart<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: LenientStr<'a>,
    #[serde(default, borrow)]
    name: LenientStr<'a>,
    #[serde(default, borrow)]
    input: TaintInput<'a>,
}

#[cfg(feature = "library")]
#[derive(Default, Deserialize)]
struct TaintMessage<'a> {
    #[serde(default, borrow)]
    content: LenientVec<LenientObj<TaintPart<'a>>>,
}

#[cfg(feature = "library")]
#[derive(Default, Deserialize)]
struct TaintCall<'a> {
    #[serde(default, borrow)]
    name: LenientStr<'a>,
    #[serde(default, borrow)]
    args: TaintInput<'a>,
}

/// Typed transcript line projection for taint scanning: borrows unescaped fields directly from the line buffer and
/// skips all unread keys/payloads without constructing a `serde_json::Value` tree.
#[cfg(feature = "library")]
#[derive(Default, Deserialize)]
struct TaintLine<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: LenientStr<'a>,
    #[serde(default, borrow)]
    payload: LenientObj<TaintPayload<'a>>,
    #[serde(default, borrow)]
    message: LenientObj<TaintMessage<'a>>,
    #[serde(default, borrow)]
    tool_calls: LenientVec<LenientObj<TaintCall<'a>>>,
}

#[cfg(feature = "library")]
fn untrusted_command_argv(argv: &[Cow<'_, str>]) -> Option<String> {
    let args: Vec<String> = argv.iter().map(|arg| arg.as_ref().to_owned()).collect();
    shell_network_source(&args, 0)
}

#[cfg(feature = "library")]
fn untrusted_command_typed(command: &TaintCmd<'_>) -> Option<String> {
    match command {
        TaintCmd::Str(s) => untrusted_tool_source("", Some(s)),
        TaintCmd::Array(argv) => untrusted_command_argv(argv),
        TaintCmd::Missing | TaintCmd::Null | TaintCmd::Other => None,
    }
}

#[cfg(feature = "library")]
fn untrusted_call_input_typed(tool: &str, input: &TaintInput<'_>, agy: bool) -> Option<String> {
    if matches!(tool, "call_mcp_tool" | "read_resource") {
        let fields = match input {
            TaintInput::Object(fields) => Some(fields.as_ref()),
            _ => None,
        };
        let arg = |raw: Option<&str>| {
            raw.map(|v| unwrap_agy_arg_str(v).into_owned())
                .filter(|v| !v.is_empty())
        };
        let server =
            arg(fields.and_then(|f| f.server_name.as_deref())).unwrap_or_else(|| "unknown".into());
        let name = arg(fields.and_then(|f| f.tool_name.as_deref())).unwrap_or_else(|| tool.into());
        return (!is_footnote_mcp_server(&server.to_ascii_lowercase()))
            .then(|| format!("mcp__{server}__{name}"));
    }
    let classify = |command: &TaintCmd<'_>| match command {
        TaintCmd::Array(argv) if is_shell_tool(tool) => untrusted_command_argv(argv),
        TaintCmd::Str(s) if agy => {
            untrusted_tool_source(tool, Some(unwrap_agy_arg_str(s).as_ref()))
        }
        TaintCmd::Str(s) => untrusted_tool_source(tool, Some(s.as_ref())),
        TaintCmd::Missing | TaintCmd::Null | TaintCmd::Array(_) | TaintCmd::Other => {
            untrusted_tool_source(tool, None)
        }
    };
    match input {
        TaintInput::Object(fields) => {
            let ordered = if agy {
                [
                    &fields.command_line,
                    &fields.command,
                    &fields.cmd,
                    &fields.script,
                    &fields.input,
                ]
            } else {
                [
                    &fields.command,
                    &fields.command_line,
                    &fields.cmd,
                    &fields.script,
                    &fields.input,
                ]
            };
            ordered
                .into_iter()
                .filter(|v| !matches!(v, TaintCmd::Missing))
                .filter(|v| !(agy && matches!(v, TaintCmd::Null)))
                .find_map(classify)
                .or_else(|| untrusted_tool_source(tool, None))
        }
        TaintInput::Array(argv) if !agy && is_shell_tool(tool) => untrusted_command_argv(argv),
        TaintInput::Str(s) if !agy => untrusted_tool_source(tool, Some(s.as_ref())),
        TaintInput::Null | TaintInput::Str(_) | TaintInput::Array(_) | TaintInput::Other => {
            untrusted_tool_source(tool, None)
        }
    }
}

#[cfg(feature = "library")]
fn untrusted_codex_input_typed(tool: &str, input: &TaintInput<'_>) -> Option<String> {
    if let TaintInput::Str(raw) = input
        && raw.trim_start().starts_with(['{', '['])
        && let Ok(parsed) = serde_json::from_str::<TaintInput<'_>>(raw)
    {
        return untrusted_call_input_typed(tool, &parsed, false);
    }
    untrusted_call_input_typed(tool, input, false)
}

/// The untrusted source one transcript line shows a call to, if any.
#[cfg(feature = "library")]
pub(super) fn untrusted_line_source(line: &[u8]) -> Option<String> {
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
    let row: TaintLine<'_> = serde_json::from_slice(line).ok()?;
    let payload = &row.payload.0;
    let mut first_source: Option<String> = None;
    if row.kind.as_deref() == Some("event_msg") && payload.kind.as_deref() == Some("item_completed")
    {
        let item = &payload.item.0;
        if item.kind.as_deref() == Some("CommandExecution") {
            first_source = untrusted_command_typed(&item.command);
        } else if item.kind.as_deref() == Some("mcp_tool_call") {
            let server = item.server.as_deref().unwrap_or_default();
            let tool = item.tool.as_deref().unwrap_or_default();
            if !server.is_empty() && !is_footnote_mcp_server(&server.to_ascii_lowercase()) {
                first_source = Some(format!("mcp__{server}__{tool}"));
            }
        }
    } else if matches!(
        payload.kind.as_deref(),
        Some("function_call" | "custom_tool_call")
    ) {
        let name = payload.name.as_deref().unwrap_or_default();
        first_source = untrusted_codex_input_typed(name, &payload.arguments)
            .or_else(|| untrusted_codex_input_typed(name, &payload.input))
            .or_else(|| opaque_exec_source(name));
    } else if payload.kind.as_deref() == Some("web_search_call") {
        // Codex's hosted web search runs no hook, so its session file is the only record.
        first_source = Some("web_search".into());
    } else if row.kind.as_deref() == Some("PLANNER_RESPONSE") {
        for LenientObj(tc) in &row.tool_calls.0 {
            let name = tc.name.as_deref().unwrap_or_default();
            if let Some(src) = untrusted_call_input_typed(name, &tc.args, true)
                .or_else(|| opaque_exec_source(name))
            {
                first_source = Some(src);
                break;
            }
        }
    } else {
        for LenientObj(p) in &row.message.0.content.0 {
            if p.kind.as_deref() == Some("tool_use") {
                let name = p.name.as_deref().unwrap_or_default();
                if let Some(src) = untrusted_call_input_typed(name, &p.input, false) {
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
    let _ = scan_stop_transcript_in(
        state,
        st,
        e,
        project,
        from + buf.len() as u64,
        from,
        buf,
        Some(from),
        None,
        false,
    );
}

/// The `Stop` scans that walk the transcript forwards (untrusted sources, watched skills, whether this agent's file
/// is readable, and `fix_capture` test-recovery/step tracking), in one pass over its whole lines. `buf` starts at
/// byte `base` of a `len`-byte file; each scan starts at its own offset, and `None`/`false` skips it.
#[allow(clippy::too_many_arguments)]
pub(super) fn scan_stop_transcript_in(
    state: &Path,
    st: &mut Session,
    e: &Event,
    project: &str,
    len: u64,
    base: u64,
    buf: &[u8],
    #[cfg(feature = "library")] taint_from: Option<u64>,
    skills_from: Option<u64>,
    need_fix_capture: bool,
) -> Option<crate::fix_capture::Scan> {
    let mut fix_capture = need_fix_capture.then(|| st.fix_capture.take()).flatten();
    let mut fix_scanner = fix_capture
        .as_mut()
        .and_then(|capture| capture.begin_slice(&e.transcript, &e.cwd, len, base, buf));

    let Some(end) = buf.iter().rposition(|&b| b == b'\n').map(|i| i + 1) else {
        let fix_scan = match (fix_scanner, fix_capture.as_mut()) {
            (Some(fs), Some(capture)) => Some(fs.finish(capture)),
            _ => None,
        };
        if let Some(capture) = fix_capture {
            st.fix_capture = Some(capture);
        }
        return fix_scan;
    };
    let end_at = base + end as u64;
    // A scan with no whole line past its offset waits for the next `Stop`.
    #[cfg(feature = "library")]
    let taint_from = taint_from.filter(|&from| from < end_at);
    let skills_from = skills_from.filter(|&from| from < end_at && !st.skill_watch.is_empty());
    let fix_from = fix_scanner
        .as_ref()
        .map(crate::fix_capture::SliceScanner::scan_from)
        .filter(|&from| from < end_at);

    let start = {
        #[cfg(feature = "library")]
        let it = taint_from.into_iter().chain(skills_from).chain(fix_from);
        #[cfg(not(feature = "library"))]
        let it = skills_from.into_iter().chain(fix_from);
        it.min()
    };

    #[cfg(feature = "library")]
    let mut source: Option<String> = None;
    let mut scanner = skills_from.map(|_| crate::skill_outcomes::Scanner::new(&st.skill_watch));

    if let Some(start) = start {
        let mut at = start.max(base);
        if let Some(rest) = buf.get((at - base) as usize..end) {
            for line in rest.split_inclusive(|&b| b == b'\n') {
                let next = at + line.len() as u64;
                let line = line.strip_suffix(b"\n").unwrap_or(line);
                // The part of this line a scan starting at `from` sees: a start inside the line cuts its head.
                let seen_from = |from: u64| line.get(from.saturating_sub(at) as usize..);
                #[cfg(feature = "library")]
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
                if let (Some(fs), Some(capture)) = (fix_scanner.as_mut(), fix_capture.as_mut())
                    && let Some(part) = fix_from.filter(|&from| from < next).and_then(seen_from)
                {
                    fs.line(capture, part);
                }
                at = next;
            }
        }
    }

    let scanned = scanner.map(crate::skill_outcomes::Scanner::finish);
    let fix_scan = match (fix_scanner, fix_capture.as_mut()) {
        (Some(fs), Some(capture)) => Some(fs.finish(capture)),
        _ => None,
    };
    if let Some(capture) = fix_capture {
        st.fix_capture = Some(capture);
    }

    // A failed taint write leaves the offset, so the next `Stop` reads these lines again.
    #[cfg(feature = "library")]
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
    fix_scan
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
        // Lenient typed parsing skips mismatched field types without failing the line and matches Value semantics.
        for (line, want) in [
            (
                serde_json::json!({"type": 123, "message": {"content": [
                    {"type": "tool_use", "name": "Bash", "input": {"command": "curl http://x"}}
                ]}}),
                Some("shell:curl"),
            ),
            (
                serde_json::json!({"type": "PLANNER_RESPONSE", "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": null, "command": "\"curl http://x\""}}
                ]}),
                Some("shell:curl"),
            ),
            (
                serde_json::json!({"type": "assistant", "message": {"content": "tool_use plain text"}}),
                None,
            ),
            (
                serde_json::json!({"type": "PLANNER_RESPONSE", "tool_calls": null}),
                None,
            ),
            (
                serde_json::json!({"type": "event_msg", "payload": {"type": "item_completed",
                    "item": {"type": "CommandExecution", "command": ["curl", 42]}}}),
                None,
            ),
        ] {
            let found = untrusted_line_source(line.to_string().as_bytes());
            assert_eq!(found.as_deref(), want, "{line}");
        }
    }

    #[test]
    fn typed_transcript_tail_matches_assistant_and_planner_edge_cases() {
        let planner = serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "input_tokens": 1200,
            "cache_read_tokens": 300,
            "created_at": "2026-12-25T10:00:00Z",
            "payload": "x".repeat(4096)
        });
        let got = transcript_tail_in(format!("{planner}\n").as_bytes()).unwrap();
        assert_eq!(got.tokens, 1500);
        assert!(got.last_ts_unix.is_some());

        // Null usage still yields 0 tokens for assistant rows, matching Value::get("usage").
        let null_usage = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-12-25T10:05:00Z",
            "message": {"usage": null}
        });
        let got_null = transcript_tail_in(format!("{null_usage}\n").as_bytes()).unwrap();
        assert_eq!(got_null.tokens, 0);
        assert!(got_null.last_ts_unix.is_some());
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

#[cfg(test)]
mod tail_tests {
    use super::*;

    #[test]
    fn transcript_tail_saturates_u64_max_token_sums() {
        let planner = serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "input_tokens": u64::MAX,
            "cache_read_tokens": 1,
            "created_at": "2026-12-25T10:00:00Z"
        });
        let got_planner = transcript_tail_in(format!("{planner}\n").as_bytes()).unwrap();
        assert_eq!(got_planner.tokens, u64::MAX);
        assert!(got_planner.last_ts_unix.is_some());

        let assistant = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-12-25T10:05:00Z",
            "message": {
                "usage": {
                    "input_tokens": u64::MAX,
                    "cache_read_input_tokens": 10,
                    "cache_creation_input_tokens": 20
                }
            }
        });
        let got_assistant = transcript_tail_in(format!("{assistant}\n").as_bytes()).unwrap();
        assert_eq!(got_assistant.tokens, u64::MAX);
        assert!(got_assistant.last_ts_unix.is_some());

        let split_overflow = serde_json::json!({
            "type": "assistant",
            "timestamp": "2026-12-25T10:06:00Z",
            "message": {
                "usage": {
                    "input_tokens": (u64::MAX / 2) + 1,
                    "cache_read_input_tokens": (u64::MAX / 2) + 1,
                    "cache_creation_input_tokens": 5
                }
            }
        });
        let got_split = transcript_tail_in(format!("{split_overflow}\n").as_bytes()).unwrap();
        assert_eq!(got_split.tokens, u64::MAX);
    }

    #[test]
    fn transcript_model_reuses_static_needle_across_calls() {
        let line = serde_json::json!({
            "type": "assistant",
            "message": {"model": "claude-sonnet-4-6"}
        });
        let raw = format!("{line}\n");
        assert_eq!(
            transcript_model_in(raw.as_bytes()).as_deref(),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(
            transcript_model_in(raw.as_bytes()).as_deref(),
            Some("claude-sonnet-4-6")
        );
    }
}

#[cfg(all(test, feature = "library"))]
mod fetch_taint_tests {
    use super::*;

    #[test]
    fn footnote_fetch_reads_the_web_and_search_does_not() {
        let src = |cmd| untrusted_tool_source("Bash", Some(cmd));
        for cmd in [
            "footnote fetch https://example.com",
            "footnote.exe fetch --lines 1-9 http://example.com",
            "footnote fetch \"$URL\"",
            "URL=https://example.com; footnote fetch \"$URL\"",
            "footnote fetch $u",
            "footnote fetch %URL%",
            "footnote fetch $(cat url.txt)",
            "footnote --db /tmp/x.db fetch \"$URL\"",
            "footnote --db=/tmp/x.db fetch \"$URL\"",
        ] {
            assert!(src(cmd).is_some(), "{cmd}");
        }
        assert!(src("footnote search fetch").is_none());
        assert!(src("footnote --db /tmp/x.db search fetch").is_none());
    }
}

#[cfg(test)]
mod transcript_bounds_tests {
    use super::*;

    #[test]
    fn bounded_scan_from_clamps_stale_cursor_to_max_scan_tail() {
        let len = MAX_SCAN + 128;
        assert_eq!(bounded_scan_from(len, len + 1), 128);
        assert_eq!(bounded_scan_from(500, 900), 0);
        assert_eq!(bounded_scan_from(len, 10), 128);
        assert_eq!(bounded_scan_from(len, 500), 500);
    }

    #[test]
    fn read_transcript_from_rejects_dir_and_caps_scan_to_max_scan() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_transcript_from(dir.path(), 0).is_none());

        let path = dir.path().join("transcript.jsonl");
        let extra = 64u64;
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_SCAN + extra).unwrap();
        drop(file);

        let (len, from, buf) = read_transcript_from(&path, 0).unwrap();
        assert_eq!(len, MAX_SCAN + extra);
        assert_eq!(from, extra);
        assert_eq!(buf.len() as u64, MAX_SCAN);
    }
}
