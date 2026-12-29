//! Missed-command detection and incremental session index for `footnote usage --gain`.
use super::delta::{DeltaState, Mark, read_delta};
use super::parsers::{Lax, Parse, has};
use super::report::{par_map, sessions, sources};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct MissedAgg {
    pub(super) calls: u64,
    pub(super) raw_bytes: u64,
    pub(super) max_bytes: u64,
}

#[derive(Default)]
pub(super) struct MissedTotals {
    pub(super) covered: u64,
    pub(super) uncovered: u64,
    pub(super) bytes: u64,
}

/// Sanitize a raw shell invocation into a safe command prefix (binary or `binary subcommand`) with zero
/// arguments, paths, flags, URLs, or payloads retained (#381).
/// Coverage is checked apart, when the report is built (`missed_report`).
pub(super) fn shell_prefix(raw_cmd: &str) -> Option<String> {
    const SUBCOMMAND_BINS: &[&str] = &[
        "git",
        "cargo",
        "gh",
        "npm",
        "pnpm",
        "yarn",
        "bun",
        "docker",
        "kubectl",
        "az",
        "aws",
        "gcloud",
        "wrangler",
        "cf",
        "uv",
        "pip",
        "python",
        "python3",
        "py",
        "go",
        "rustup",
        "footnote",
        "npx",
        "pnpx",
        "bunx",
        "dotnet",
        "helm",
        "terraform",
        "make",
        "just",
    ];
    // Split on top-level command separators to skip leading `cd <dir>` or env-var assignments.
    let mut chosen: Option<Vec<String>> = None;
    for seg in raw_cmd.split([';', '\n']) {
        for part in seg.split("&&") {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            // Take the left-hand side of any pipe; tokenize whitespace safely without storing arg values.
            let before_pipe = trimmed.split('|').next().unwrap_or(trimmed).trim();
            let tokens: Vec<String> = before_pipe
                .split_whitespace()
                .map(|t| t.trim_matches(|c| c == '"' || c == '\''))
                .filter(|t| !t.is_empty())
                .map(String::from)
                .collect();
            let mut idx = 0;
            // Skip POSIX `KEY=VAL`, PowerShell `$env:KEY = ...`, or `env` prefixes.
            while idx < tokens.len() {
                let tok = &tokens[idx];
                if tok.starts_with("$env:")
                    || (tok.contains('=') && !tok.starts_with('-'))
                    || tok == "env"
                    || tok == "sudo"
                    || tok == "time"
                {
                    // If PowerShell `$env:FOO = 'bar'`, also skip `=` and its value.
                    if tok.starts_with("$env:")
                        && tokens.get(idx + 1).is_some_and(|s| s == "=")
                        && idx + 2 < tokens.len()
                    {
                        idx += 3;
                    } else {
                        idx += 1;
                    }
                    continue;
                }
                break;
            }
            if idx >= tokens.len() {
                continue;
            }
            let slice = &tokens[idx..];
            let bin = Path::new(&slice[0])
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&slice[0])
                .to_ascii_lowercase();
            if matches!(
                bin.as_str(),
                "cd" | "pushd" | "set-location" | "export" | "set"
            ) {
                continue;
            }
            chosen = Some(slice.to_vec());
            break;
        }
        if chosen.is_some() {
            break;
        }
    }

    let words = chosen?;
    let raw_bin = words.first()?;
    let bin = Path::new(raw_bin)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(raw_bin.as_str())
        .to_ascii_lowercase();
    if bin.is_empty()
        || bin.len() > 32
        || matches!(
            bin.as_str(),
            "const" | "let" | "var" | "await" | "async" | "function" | "import" | "class" | "try"
        )
        || !bin
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }

    let sub = if SUBCOMMAND_BINS.contains(&bin.as_str()) {
        crate::run::subcommand_of(&words)
            .map(str::to_ascii_lowercase)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 24
                    && s.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                    })
            })
    } else {
        None
    };

    Some(match sub {
        Some(s) => format!("{bin} {s}"),
        None => bin,
    })
}

/// One shell call read from a transcript (#550, #915): the raw facts the `--missed` report needs, kept between runs
/// without storing the raw command line. The rewrite check's answer is computed at parse time and persisted in `covered`.
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub(super) struct MissedCall {
    /// `YYYY-MM-DD` of the line that made the call, empty when the transcript gave no date before it.
    pub(super) day: String,
    pub(super) tool: String,
    pub(super) prefix: String,
    /// The rewrite check's answer, computed at parse time so raw commands are never persisted.
    #[serde(default)]
    pub(super) covered: bool,
    #[serde(default)]
    pub(super) bytes: u64,
}

impl MissedCall {
    pub(super) fn is_covered(&self) -> bool {
        self.covered
    }
}

/// Most calls per transcript kept waiting for a result; past it the oldest makes room, so calls that never get one
/// cannot grow the cache.
const MISSED_MAX_PENDING: usize = 256;

/// What `gain --missed` keeps for one transcript between runs, resumed like the token index (`read_delta`).
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct MissedFileState {
    pub(super) offset: u64,
    pub(super) head: String,
    #[serde(default)]
    pub(super) mtime_secs: Option<i64>,
    #[serde(default)]
    pub(super) mtime_ns: Option<u32>,
    /// True when the previous read stopped inside an oversized line without a newline, so the
    /// next read discards bytes up to and including the next `\n`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) discarding_line: bool,
    /// The last date seen, which dates the calls of later lines that carry none.
    #[serde(default)]
    pub(super) date: String,
    /// Calls whose result is not read yet, by call id.
    #[serde(default)]
    pub(super) pending: BTreeMap<String, MissedCall>,
    /// Calls with their result size.
    #[serde(default)]
    pub(super) calls: Vec<MissedCall>,
}

impl DeltaState for MissedFileState {
    fn mark(&mut self) -> Mark<'_> {
        Mark {
            offset: &mut self.offset,
            head: &mut self.head,
            mtime_secs: &mut self.mtime_secs,
            mtime_ns: &mut self.mtime_ns,
        }
    }
    fn supports_discard(&self) -> bool {
        true
    }
    fn discarding_line(&self) -> bool {
        self.discarding_line
    }
    fn set_discarding_line(&mut self, discarding: bool) {
        self.discarding_line = discarding;
    }
    fn stage(&self) -> Option<Self> {
        Some(self.clone())
    }
}

/// Bumped when `MissedFileState` changes meaning, so every transcript is read again once.
/// 2: commands that are secret, multi-line or over `MISSED_CMD_MAX` are no longer stored, so a format-1 cache holding them is dropped.
/// 3: raw `cmd` is never stored; `covered` is computed at parse time and persisted as a bool, so format-2 caches are dropped (#915).
/// 4: `prefix` reuses `subcommand_of` (skipping value-taking flags and `python -c` code), `footnote run` counts as covered, other `footnote` subcommands are excluded, and `rules_version` invalidates cached coverage on rule changes (#1216).
pub(super) const MISSED_FORMAT: u32 = 4;

/// Version stamp for rewrite and classification rules cached in `MissedIndex.rules_version`.
/// Bump the suffix whenever `would_rewrite`, `subcommand_of`, or coverage handling changes.
pub(super) const MISSED_RULES_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), ":1");

/// Largest `usage/missed.json` read back; a bigger file is ignored and rebuilt.
pub(super) const MISSED_INDEX_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The `--missed` cache at `path`, or `None` when it is missing, a link, over `max` bytes or unreadable.
pub(super) fn read_missed_index(path: &Path, max: u64) -> Option<MissedIndex> {
    footnote_core::no_links(path).ok()?;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > max {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// `index` as `usage/missed.json` bytes that `read_missed_index` accepts under `max`. Whole transcripts are left out,
/// least recently modified first, until it fits: each is read again next run, the rest stay cached. `None` when even
/// an empty index is over `max`.
fn encode_missed_index(index: &mut MissedIndex, max: u64) -> Option<Vec<u8>> {
    let bytes = serde_json::to_vec(index).ok()?;
    let mut over = (bytes.len() as u64).saturating_sub(max);
    if over == 0 {
        return Some(bytes);
    }
    let mut oldest: Vec<_> = index
        .files
        .iter()
        .map(|(key, st)| (st.mtime_secs, st.mtime_ns, key.clone()))
        .collect();
    oldest.sort();
    for (_, _, key) in oldest {
        if over == 0 {
            break;
        }
        if let Some(st) = index.files.remove(&key) {
            // `"key":state,` as it stood in the map.
            let size = serde_json::to_vec(&key).ok()?.len() + serde_json::to_vec(&st).ok()?.len();
            over = over.saturating_sub(size as u64 + 2);
        }
    }
    let bytes = serde_json::to_vec(index).ok()?;
    (bytes.len() as u64 <= max).then_some(bytes)
}

/// `usage/missed.json`: the `--missed` cache, apart from `usage/index.json` so the token index keeps its format.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct MissedIndex {
    #[serde(default)]
    pub(super) format: u32,
    #[serde(default)]
    pub(super) rules_version: String,
    #[serde(default)]
    pub(super) files: BTreeMap<String, MissedFileState>,
}

pub(super) fn missed_commands(state: &Path, days: u16, first: &str) -> Value {
    missed_with_sources(state, &sources(), days, first, crate::run::would_rewrite).0
}

/// The `--missed` report over `source_list`, and the transcript bytes read for it. Each transcript is read from where the
/// last run stopped, on several threads; `covered` (the hook's rewrite check) is evaluated at parse time and persisted
/// without storing raw commands.
pub(super) fn missed_with_sources(
    state: &Path,
    source_list: &[(&'static str, PathBuf, Parse)],
    days: u16,
    first: &str,
    covered: fn(&str, &str, &str) -> bool,
) -> (Value, u64) {
    missed_with_sources_version(
        state,
        source_list,
        days,
        first,
        covered,
        MISSED_RULES_VERSION,
    )
}

pub(super) fn missed_with_sources_version(
    state: &Path,
    source_list: &[(&'static str, PathBuf, Parse)],
    days: u16,
    first: &str,
    covered: fn(&str, &str, &str) -> bool,
    rules_version: &str,
) -> (Value, u64) {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(
            (u64::from(days) + 2) * 86_400,
        ))
        .unwrap_or(std::time::UNIX_EPOCH);
    let path = state.join("usage").join("missed.json");
    let mut index = read_missed_index(&path, MISSED_INDEX_MAX_BYTES).unwrap_or_default();
    let mut dirty = index.format != MISSED_FORMAT || index.rules_version != rules_version;
    if dirty {
        index = MissedIndex {
            format: MISSED_FORMAT,
            rules_version: rules_version.to_owned(),
            ..Default::default()
        };
    }

    let mut seen = std::collections::BTreeSet::new();
    let mut work = Vec::new();
    for &(agent, ref dir, _) in source_list {
        if !matches!(agent, "claude-code" | "codex" | "antigravity") {
            continue;
        }
        for file in sessions(agent, dir) {
            if let Ok(meta) = std::fs::metadata(&file)
                && let Ok(mtime) = meta.modified()
                && mtime < cutoff
            {
                continue;
            }
            let key = file.to_string_lossy().into_owned();
            if seen.insert(key.clone()) {
                let existing = index.files.remove(&key);
                work.push((key, agent, file, existing));
            }
        }
    }
    // Entries left were removed on disk or are older than the window: dropped, so the cache stays the window's size.
    dirty |= !index.files.is_empty();
    index.files.clear();
    let files_scanned = work.len() as u64;

    let outcomes = par_map(work, |(key, agent, file, existing)| {
        let is_new = existing.is_none();
        let mut st: MissedFileState = existing.unwrap_or_default();
        let read = read_delta(&file, &mut st, |line, st| {
            scan_missed_line(agent, line, st, covered)
        });
        (key, agent, st, read, is_new)
    });
    let mut new_bytes = 0u64;
    let mut by_agent: BTreeMap<&str, MissedTotals> = BTreeMap::new();
    let mut agg: HashMap<String, MissedAgg> = HashMap::new();
    for (key, agent, st, read, is_new) in outcomes {
        let totals = by_agent.entry(agent).or_default();
        match read {
            Ok((bytes, changed)) => {
                new_bytes += bytes;
                dirty |= changed || is_new;
                for c in &st.calls {
                    if !c.day.is_empty() && c.day.as_str() >= first {
                        record_missed(c.prefix.clone(), c.is_covered(), c.bytes, totals, &mut agg);
                    }
                }
                index.files.insert(key, st);
            }
            // Unreadable now (locked, permissions): preserve prior cached calls rather than dropping them.
            Err(_) => {
                if !is_new {
                    for c in &st.calls {
                        if !c.day.is_empty() && c.day.as_str() >= first {
                            record_missed(
                                c.prefix.clone(),
                                c.is_covered(),
                                c.bytes,
                                totals,
                                &mut agg,
                            );
                        }
                    }
                    index.files.insert(key, st);
                }
            }
        }
    }
    // Best effort: without the cache, the next run reads the transcripts again.
    if dirty && let Some(b) = encode_missed_index(&mut index, MISSED_INDEX_MAX_BYTES) {
        let _ = crate::atomic::write_bytes_atomic(&path, &b);
    }
    (
        missed_report(days, first, files_scanned, by_agent, agg),
        new_bytes,
    )
}

pub(super) fn missed_report(
    days: u16,
    first: &str,
    files_scanned: u64,
    by_agent: BTreeMap<&str, MissedTotals>,
    agg: HashMap<String, MissedAgg>,
) -> Value {
    let mut ranked: Vec<(String, MissedAgg)> = agg.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.raw_bytes
            .cmp(&a.1.raw_bytes)
            .then_with(|| b.1.calls.cmp(&a.1.calls))
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked.truncate(20);

    let top_uncovered: Vec<Value> = ranked
        .into_iter()
        .map(|(prefix, m)| {
            json!({
                "prefix": prefix,
                "calls": m.calls,
                "raw_bytes": m.raw_bytes,
                "est_tokens": m.raw_bytes / 4,
                "avg_bytes": m.raw_bytes.checked_div(m.calls).unwrap_or(0),
                "max_bytes": m.max_bytes,
            })
        })
        .collect();

    let covered_calls = by_agent.values().map(|v| v.covered).sum::<u64>();
    let uncovered_calls = by_agent.values().map(|v| v.uncovered).sum::<u64>();
    let uncovered_bytes = by_agent.values().map(|v| v.bytes).sum::<u64>();
    let agents: BTreeMap<_, _> = by_agent
        .into_iter()
        .map(|(agent, v)| {
            (
                agent,
                json!({
                    "total_shell_calls": v.covered + v.uncovered,
                    "covered_calls": v.covered,
                    "uncovered_calls": v.uncovered,
                    "uncovered_bytes": v.bytes,
                }),
            )
        })
        .collect();
    json!({
        "days": days,
        "from": first,
        "files_scanned": files_scanned,
        "total_shell_calls": covered_calls + uncovered_calls,
        "covered_calls": covered_calls,
        "uncovered_calls": uncovered_calls,
        "uncovered_bytes": uncovered_bytes,
        "uncovered_tokens_estimate": uncovered_bytes / 4,
        "by_agent": agents,
        "note": "estimates from completed transcript calls checked by the current hook rules; use hook_decisions for actual rewrites",
        "top_uncovered": top_uncovered,
    })
}

/// What one transcript line holds for the `--missed` report.
#[derive(Default, PartialEq, Debug)]
pub(super) struct MissedLine<'a> {
    /// The line's `YYYY-MM-DD`, when it has one.
    pub(super) date: Option<std::borrow::Cow<'a, str>>,
    pub(super) events: Vec<MissedEvent<'a>>,
}

#[derive(PartialEq, Debug)]
pub(super) enum MissedEvent<'a> {
    /// A shell call.
    Call {
        id: std::borrow::Cow<'a, str>,
        tool: std::borrow::Cow<'a, str>,
        cmd: std::borrow::Cow<'a, str>,
    },
    /// The result of call `id`.
    Result {
        id: std::borrow::Cow<'a, str>,
        bytes: u64,
    },
}

pub(super) fn is_shell_tool(agent: &str, name: &str) -> bool {
    super::shell::is_agent_shell_tool(agent, name)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DateOnly<'a> {
    #[serde(borrow)]
    timestamp: Seen<Lax<'a>>,
    #[serde(borrow)]
    created_at: Seen<Lax<'a>>,
}

#[cfg(test)]
mod date_only_tests {
    use super::*;

    #[test]
    fn non_hint_dates_match_value_reader() {
        let nested = format!(
            r#"{{"timestamp":"2026-01-03T00:00:00Z","payload":{{"items":["{}"]}}}}"#,
            "x".repeat(100_000)
        );
        let cases = [
            r#"{"timestamp":"2026-01-01T00:00:00Z"}"#,
            r#"{"created_at":"2026-01-02T00:00:00Z"}"#,
            r#"{"timestamp":null,"created_at":"2026-01-02T00:00:00Z"}"#,
            r#"{"timestamp":42,"created_at":"2026-01-02T00:00:00Z"}"#,
            r#"{"timestamp":{},"created_at":"2026-01-02T00:00:00Z"}"#,
            r#"{"timestamp":"2026-01-01T00:00:00Z","timestamp":"2026-01-04T00:00:00Z"}"#,
            nested.as_str(),
            r#"["2026-01-01T00:00:00Z",{"timestamp":"ignored"}]"#,
        ];
        for line in cases {
            let v: Value = serde_json::from_str(line).unwrap();
            let expected = v
                .get("timestamp")
                .or_else(|| v.get("created_at"))
                .and_then(Value::as_str)
                .and_then(super::super::parsers::utc_date)
                .unwrap_or_else(|| "previous".into());
            let mut st = MissedFileState {
                date: "previous".into(),
                ..Default::default()
            };
            scan_missed_line("claude-code", line.as_bytes(), &mut st, |_, _, _| false);
            assert_eq!(st.date, expected, "{line:.200}");
        }
        assert!(serde_json::from_str::<DateOnly<'_>>(cases[5]).is_err());
    }
}

/// Read the shell calls and results of one transcript line into `st`. `rules` answers the rewrite check at parse time
/// so raw commands are never cached.
pub(super) fn scan_missed_line(
    agent: &str,
    line: &[u8],
    st: &mut MissedFileState,
    rules: fn(&str, &str, &str) -> bool,
) {
    if line.is_empty() {
        return;
    }
    let has_hint = match agent {
        "claude-code" => has(line, b"\"tool_use\"") || has(line, b"\"tool_result\""),
        "codex" => {
            has(line, b"\"function_call\"")
                || has(line, b"\"function_call_output\"")
                || has(line, b"\"custom_tool_call\"")
                || has(line, b"\"custom_tool_call_output\"")
        }
        "antigravity" => {
            has(line, b"\"tool_calls\"") || (!st.pending.is_empty() && has(line, b"\"GENERIC\""))
        }
        _ => false,
    };
    if !has_hint {
        if line.iter().copied().find(|b| !b.is_ascii_whitespace()) != Some(b'{') {
            return;
        }
        if has(line, b"\"timestamp\"") || has(line, b"\"created_at\"") {
            let day = match serde_json::from_slice::<DateOnly<'_>>(line) {
                Ok(d) => d
                    .timestamp
                    .0
                    .or(d.created_at.0)
                    .and_then(Lax::str)
                    .and_then(|ts| super::parsers::utc_date(&ts)),
                Err(_) => serde_json::from_slice::<Value>(line).ok().and_then(|v| {
                    v.get("timestamp")
                        .or_else(|| v.get("created_at"))
                        .and_then(Value::as_str)
                        .and_then(super::parsers::utc_date)
                }),
            };
            if let Some(day) = day {
                st.date = day;
            }
        }
        return;
    }
    if let Some(l) = missed_line_typed(agent, line) {
        apply_missed_line(st, l, agent, rules);
    } else if let Ok(v) = serde_json::from_slice::<Value>(line) {
        // A shape the typed reader refuses (a repeated key, say): the `Value` reader decides.
        apply_missed_line(st, missed_line_value(agent, &v), agent, rules);
    }
}

pub(super) fn apply_missed_line(
    st: &mut MissedFileState,
    line: MissedLine<'_>,
    agent: &str,
    rules: fn(&str, &str, &str) -> bool,
) {
    if let Some(d) = line.date {
        st.date.clear();
        st.date.push_str(&d);
    }
    for event in line.events {
        match event {
            MissedEvent::Call { id, tool, cmd } => {
                if let Some(prefix) = shell_prefix(&cmd) {
                    let covered = if prefix == "footnote run" {
                        true
                    } else if prefix == "footnote" || prefix.starts_with("footnote ") {
                        continue;
                    } else {
                        rules(&cmd, agent, &tool)
                    };
                    insert_pending(
                        &mut st.pending,
                        id.into_owned(),
                        MissedCall {
                            day: st.date.clone(),
                            tool: tool.into_owned(),
                            prefix,
                            covered,
                            bytes: 0,
                        },
                    );
                }
            }
            MissedEvent::Result { id, bytes } => {
                if let Some(mut call) = st.pending.remove(id.as_ref()) {
                    call.bytes = bytes;
                    st.calls.push(call);
                }
            }
        }
    }
}

/// Add a call waiting for its result, keeping at most `MISSED_MAX_PENDING`. The one evicted has the earliest day, then
/// the shortest and lowest id (Antigravity ids are step numbers); the new call is never the one evicted.
fn insert_pending(pending: &mut BTreeMap<String, MissedCall>, id: String, call: MissedCall) {
    if !pending.contains_key(&id) {
        while pending.len() >= MISSED_MAX_PENDING {
            let Some(oldest) = pending
                .iter()
                .min_by_key(|(id, c)| (&c.day, id.len(), *id))
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            pending.remove(&oldest);
        }
    }
    pending.insert(id, call);
}

/// An Antigravity shell call: its result is the step `step + 1 + i`.
pub(super) fn agy_call<'a>(
    step: u64,
    i: usize,
    tool: std::borrow::Cow<'a, str>,
    raw_cmd: &str,
) -> MissedEvent<'a> {
    // Antigravity transcript args encode string values as JSON string literals (`"\"git status\""`).
    let cmd = serde_json::from_str::<String>(raw_cmd).unwrap_or_else(|_| raw_cmd.to_string());
    MissedEvent::Call {
        id: step
            .saturating_add(1)
            .saturating_add(i as u64)
            .to_string()
            .into(),
        tool,
        cmd: cmd.into(),
    }
}

/// The reference reader, over a whole `Value`; `missed_line_typed` gives the same without building tool output.
pub(super) fn missed_line_value<'v>(agent: &str, v: &'v Value) -> MissedLine<'v> {
    let date = v
        .get("timestamp")
        .or_else(|| v.get("created_at"))
        .and_then(Value::as_str)
        .and_then(super::parsers::utc_date)
        .map(std::borrow::Cow::Owned);
    let mut events = Vec::new();
    match agent {
        "claude-code" => {
            for item in v["message"]["content"].as_array().into_iter().flatten() {
                match item["type"].as_str().unwrap_or("") {
                    "tool_use" => {
                        let name = item["name"].as_str().unwrap_or("");
                        let cmd = item["input"]["command"]
                            .as_str()
                            .or_else(|| item["input"]["CommandLine"].as_str());
                        if is_shell_tool(agent, name)
                            && let (Some(id), Some(cmd)) = (item["id"].as_str(), cmd)
                        {
                            events.push(MissedEvent::Call {
                                id: id.into(),
                                tool: name.into(),
                                cmd: cmd.into(),
                            });
                        }
                    }
                    "tool_result" => {
                        if let Some(id) = item["tool_use_id"].as_str() {
                            events.push(MissedEvent::Result {
                                id: id.into(),
                                bytes: tool_result_bytes(&item["content"]),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        "codex" => {
            let p = &v["payload"];
            match p["type"].as_str().unwrap_or("") {
                "function_call" | "custom_tool_call" => {
                    let name = p["name"].as_str().unwrap_or("");
                    if is_shell_tool(agent, name)
                        && let Some(id) = p["call_id"].as_str()
                        && let Some(cmd) =
                            extract_codex_cmd(p.get("arguments").or_else(|| p.get("input")))
                    {
                        events.push(MissedEvent::Call {
                            id: id.into(),
                            tool: name.into(),
                            cmd: cmd.into(),
                        });
                    }
                }
                "function_call_output" | "custom_tool_call_output" => {
                    if let Some(id) = p["call_id"].as_str() {
                        events.push(MissedEvent::Result {
                            id: id.into(),
                            bytes: tool_result_bytes(&p["output"]),
                        });
                    }
                }
                _ => {}
            }
        }
        "antigravity" => match v["type"].as_str().unwrap_or("") {
            "PLANNER_RESPONSE" => {
                if let Some(step) = v["step_index"].as_u64() {
                    for (i, tc) in v["tool_calls"].as_array().into_iter().flatten().enumerate() {
                        let name = tc["name"].as_str().unwrap_or("");
                        let raw = tc["args"]["CommandLine"]
                            .as_str()
                            .or_else(|| tc["args"]["command"].as_str());
                        if is_shell_tool(agent, name)
                            && let Some(raw) = raw
                        {
                            events.push(agy_call(step, i, name.into(), raw));
                        }
                    }
                }
            }
            "GENERIC" => {
                if let Some(step) = v["step_index"].as_u64() {
                    events.push(MissedEvent::Result {
                        id: step.to_string().into(),
                        bytes: tool_result_bytes(&v["content"]),
                    });
                }
            }
            _ => {}
        },
        _ => {}
    }
    MissedLine { date, events }
}

/// Visitor methods that read every JSON scalar but a string as `Default`.
macro_rules! scalars_as_default {
    () => {
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(Default::default())
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(Default::default())
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(Default::default())
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(Default::default())
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Default::default())
        }
    };
}

pub(super) fn skip_seq<'de, A: serde::de::SeqAccess<'de>>(mut a: A) -> Result<(), A::Error> {
    while a.next_element::<serde::de::IgnoredAny>()?.is_some() {}
    Ok(())
}

pub(super) fn skip_map<'de, A: serde::de::MapAccess<'de>>(mut a: A) -> Result<(), A::Error> {
    while a
        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
        .is_some()
    {}
    Ok(())
}

/// A JSON object read into `T`; any other value counts as absent, the way indexing a `Value` reads it.
pub(super) struct Obj<T>(Option<T>);

impl<T> Default for Obj<T> {
    fn default() -> Self {
        Obj(None)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Obj<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for V<T> {
            type Value = Obj<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            scalars_as_default!();
            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Obj<T>, E> {
                Ok(Obj(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, a: A) -> Result<Obj<T>, A::Error> {
                skip_seq(a).map(|()| Obj(None))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, a: A) -> Result<Obj<T>, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(a))
                    .map(|t| Obj(Some(t)))
            }
        }
        d.deserialize_any(V(std::marker::PhantomData))
    }
}

/// A JSON array; any other value counts as an empty one.
pub(super) struct Arr<T>(Vec<T>);

impl<T> Default for Arr<T> {
    fn default() -> Self {
        Arr(Vec::new())
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Arr<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for V<T> {
            type Value = Arr<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            scalars_as_default!();
            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Arr<T>, E> {
                Ok(Arr::default())
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut a: A) -> Result<Arr<T>, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = a.next_element::<T>()? {
                    items.push(item);
                }
                Ok(Arr(items))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, a: A) -> Result<Arr<T>, A::Error> {
                skip_map(a).map(|()| Arr::default())
            }
        }
        d.deserialize_any(V(std::marker::PhantomData))
    }
}

/// A field as `Value::get` sees it: `Some` whenever the key is there, `null` included.
#[derive(Default)]
pub(super) struct Seen<T>(Option<T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Seen<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        T::deserialize(d).map(|t| Seen(Some(t)))
    }
}

/// Byte lengths read without building the text: a string's length (`StrLen`), the `text` of one result item
/// (`TextLen`), and a tool result, counted as `tool_result_bytes` counts it (`ResultLen`).
#[derive(Default)]
pub(super) struct StrLen(u64);
#[derive(Default)]
pub(super) struct TextLen(u64);
#[derive(Default)]
pub(super) struct ResultLen(u64);

macro_rules! len_deserialize {
    ($ty:ident, $what:literal, |$s:ident| $on_str:expr, |$seq:ident| $on_seq:expr, |$map:ident| $on_map:expr) => {
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> serde::de::Visitor<'de> for V {
                    type Value = $ty;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        f.write_str($what)
                    }
                    scalars_as_default!();
                    fn visit_str<E: serde::de::Error>(self, $s: &str) -> Result<$ty, E> {
                        Ok($on_str)
                    }
                    #[allow(unused_mut)]
                    fn visit_seq<A: serde::de::SeqAccess<'de>>(
                        self,
                        mut $seq: A,
                    ) -> Result<$ty, A::Error> {
                        $on_seq
                    }
                    #[allow(unused_mut)]
                    fn visit_map<A: serde::de::MapAccess<'de>>(
                        self,
                        mut $map: A,
                    ) -> Result<$ty, A::Error> {
                        $on_map
                    }
                }
                d.deserialize_any(V)
            }
        }
    };
}

len_deserialize!(
    StrLen,
    "any JSON value",
    |s| StrLen(s.len() as u64),
    |a| skip_seq(a).map(|()| StrLen(0)),
    |a| skip_map(a).map(|()| StrLen(0))
);
len_deserialize!(
    TextLen,
    "any JSON value",
    |_s| TextLen(0),
    |a| skip_seq(a).map(|()| TextLen(0)),
    |a| {
        let mut n = 0;
        while let Some(key) = a.next_key::<Lax<'_>>()? {
            if matches!(&key, Lax::Str(k) if k == "text") {
                n = a.next_value::<StrLen>()?.0; // a repeated key: the last one wins, as in `Value`
            } else {
                a.next_value::<serde::de::IgnoredAny>()?;
            }
        }
        Ok(TextLen(n))
    }
);
len_deserialize!(
    ResultLen,
    "any JSON value",
    |s| ResultLen(s.len() as u64),
    |a| {
        let mut n = 0u64;
        while let Some(item) = a.next_element::<TextLen>()? {
            n += item.0;
        }
        Ok(ResultLen(n))
    },
    |a| skip_map(a).map(|()| ResultLen(0))
);

/// The fields of one transcript line that the `--missed` readers use, for all three agents. Everything else, the tool
/// output included, is skipped by the parser without being built (#550).
#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct MissedRaw<'a> {
    #[serde(borrow)]
    pub(super) timestamp: Seen<Lax<'a>>,
    #[serde(borrow)]
    pub(super) created_at: Seen<Lax<'a>>,
    #[serde(borrow, rename = "type")]
    pub(super) kind: Lax<'a>,
    /// Claude Code.
    #[serde(borrow)]
    pub(super) message: Obj<MissedClaudeMessage<'a>>,
    /// Codex.
    #[serde(borrow)]
    pub(super) payload: Obj<MissedCodexPayload<'a>>,
    /// Antigravity.
    #[serde(borrow)]
    pub(super) step_index: Lax<'a>,
    #[serde(borrow)]
    pub(super) tool_calls: Arr<Obj<MissedAgyCall<'a>>>,
    pub(super) content: ResultLen,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct MissedClaudeMessage<'a> {
    #[serde(borrow)]
    pub(super) content: Arr<Obj<MissedClaudeItem<'a>>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct MissedClaudeItem<'a> {
    #[serde(borrow, rename = "type")]
    pub(super) kind: Lax<'a>,
    #[serde(borrow)]
    pub(super) name: Lax<'a>,
    #[serde(borrow)]
    pub(super) id: Lax<'a>,
    #[serde(borrow)]
    pub(super) input: Obj<MissedArgs<'a>>,
    #[serde(borrow)]
    pub(super) tool_use_id: Lax<'a>,
    pub(super) content: ResultLen,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct MissedArgs<'a> {
    #[serde(borrow)]
    pub(super) command: Lax<'a>,
    #[serde(borrow, rename = "CommandLine")]
    pub(super) command_line: Lax<'a>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct MissedCodexPayload<'a> {
    #[serde(borrow, rename = "type")]
    pub(super) kind: Lax<'a>,
    #[serde(borrow)]
    pub(super) name: Lax<'a>,
    #[serde(borrow)]
    pub(super) call_id: Lax<'a>,
    pub(super) arguments: Seen<Value>,
    pub(super) input: Seen<Value>,
    pub(super) output: ResultLen,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct MissedAgyCall<'a> {
    #[serde(borrow)]
    pub(super) name: Lax<'a>,
    #[serde(borrow)]
    pub(super) args: Obj<MissedArgs<'a>>,
}

/// The typed reader: `None` when the line is not JSON or has a shape it refuses (a repeated key), for the `Value`
/// reader to decide.
pub(super) fn missed_line_typed<'a>(agent: &str, line: &'a [u8]) -> Option<MissedLine<'a>> {
    use std::borrow::Cow;
    let Obj(raw) = serde_json::from_slice::<Obj<MissedRaw<'a>>>(line).ok()?;
    let Some(l) = raw else {
        return Some(MissedLine::default());
    };
    let date = l
        .timestamp
        .0
        .or(l.created_at.0)
        .and_then(Lax::str)
        .and_then(|ts| super::parsers::utc_date(ts.as_ref()))
        .map(Cow::Owned);
    let mut events = Vec::new();
    match agent {
        "claude-code" => {
            let items = l.message.0.map(|m| m.content.0).unwrap_or_default();
            for item in items.into_iter().filter_map(|i| i.0) {
                match item.kind.str().as_deref() {
                    Some("tool_use") => {
                        let name = item.name.str().unwrap_or_default();
                        let cmd = item
                            .input
                            .0
                            .and_then(|a| a.command.str().or_else(|| a.command_line.str()));
                        if is_shell_tool(agent, &name)
                            && let (Some(id), Some(cmd)) = (item.id.str(), cmd)
                        {
                            events.push(MissedEvent::Call {
                                id,
                                tool: name,
                                cmd,
                            });
                        }
                    }
                    Some("tool_result") => {
                        if let Some(id) = item.tool_use_id.str() {
                            events.push(MissedEvent::Result {
                                id,
                                bytes: item.content.0,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        "codex" => {
            if let Some(p) = l.payload.0 {
                match p.kind.str().as_deref() {
                    Some("function_call" | "custom_tool_call") => {
                        let name = p.name.str().unwrap_or_default();
                        if is_shell_tool(agent, &name)
                            && let Some(id) = p.call_id.str()
                            && let Some(cmd) =
                                extract_codex_cmd(p.arguments.0.as_ref().or(p.input.0.as_ref()))
                        {
                            events.push(MissedEvent::Call {
                                id,
                                tool: name,
                                cmd: cmd.into(),
                            });
                        }
                    }
                    Some("function_call_output" | "custom_tool_call_output") => {
                        if let Some(id) = p.call_id.str() {
                            events.push(MissedEvent::Result {
                                id,
                                bytes: p.output.0,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        "antigravity" => match (l.kind.str().as_deref(), l.step_index) {
            (Some("PLANNER_RESPONSE"), Lax::Num(step)) => {
                for (i, tc) in l.tool_calls.0.into_iter().enumerate() {
                    let Some(tc) = tc.0 else {
                        continue;
                    };
                    let name = tc.name.str().unwrap_or_default();
                    let raw = tc
                        .args
                        .0
                        .and_then(|a| a.command_line.str().or_else(|| a.command.str()));
                    if is_shell_tool(agent, &name)
                        && let Some(raw) = raw
                    {
                        events.push(agy_call(step, i, name, &raw));
                    }
                }
            }
            (Some("GENERIC"), Lax::Num(step)) => events.push(MissedEvent::Result {
                id: step.to_string().into(),
                bytes: l.content.0,
            }),
            _ => {}
        },
        _ => {}
    }
    Some(MissedLine { date, events })
}

pub(super) use super::transcript::{extract_codex_cmd, tool_result_bytes};

pub(super) fn record_missed(
    prefix: String,
    covered: bool,
    bytes: u64,
    totals: &mut MissedTotals,
    agg: &mut HashMap<String, MissedAgg>,
) {
    if covered {
        totals.covered += 1;
        return;
    }
    totals.uncovered += 1;
    totals.bytes += bytes;
    let e = agg.entry(prefix).or_default();
    e.calls += 1;
    e.raw_bytes += bytes;
    if bytes > e.max_bytes {
        e.max_bytes = bytes;
    }
}

#[cfg(test)]
mod bound_tests {
    use super::*;

    fn call(date: Option<&'static str>, id: &str) -> MissedLine<'static> {
        MissedLine {
            date: date.map(Into::into),
            events: vec![MissedEvent::Call {
                id: id.to_owned().into(),
                tool: "Bash".into(),
                cmd: "git status".into(),
            }],
        }
    }

    #[test]
    fn pending_calls_are_capped_and_the_oldest_makes_room() {
        let mut st = MissedFileState::default();
        for i in 1..=MISSED_MAX_PENDING + 10 {
            let line = call(Some("2026-12-25"), &i.to_string());
            apply_missed_line(&mut st, line, "antigravity", |_, _, _| false);
        }
        assert_eq!(st.pending.len(), MISSED_MAX_PENDING);
        assert!(!st.pending.contains_key("10"));
        assert!(st.pending.contains_key("11"));

        // An earlier day goes first, whatever its id; the new call stays even when it sorts first.
        st.pending.get_mut("100").unwrap().day = "2026-12-01".into();
        apply_missed_line(&mut st, call(None, "0"), "antigravity", |_, _, _| false);
        assert_eq!(st.pending.len(), MISSED_MAX_PENDING);
        assert!(!st.pending.contains_key("100"));
        assert!(st.pending.contains_key("0") && st.pending.contains_key("11"));
    }

    #[test]
    fn oversized_index_drops_oldest_transcripts_and_stays_loadable() {
        let mut index = MissedIndex {
            format: MISSED_FORMAT,
            ..Default::default()
        };
        for (key, mtime) in [("a-new", 30), ("b-old", 10), ("c-mid", 20)] {
            let st = MissedFileState {
                mtime_secs: Some(mtime),
                head: "h".repeat(1000),
                ..Default::default()
            };
            index.files.insert(key.into(), st);
        }
        let full = serde_json::to_vec(&index).unwrap().len() as u64;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missed.json");
        let mut write = |max: u64| {
            let bytes = encode_missed_index(&mut index, max).unwrap();
            std::fs::write(&path, bytes).unwrap();
            let read = read_missed_index(&path, max).expect("written index loads");
            read.files.into_keys().collect::<Vec<_>>()
        };
        assert_eq!(write(full), ["a-new", "b-old", "c-mid"]);
        assert_eq!(write(full - 1), ["a-new", "c-mid"]);
        assert_eq!(write(1500), ["a-new"]);
        assert!(write(100).is_empty());
        assert!(encode_missed_index(&mut index, 1).is_none());
    }

    #[test]
    fn shell_prefix_skips_value_flags_and_python_inline_code() {
        assert_eq!(
            shell_prefix("kubectl -n billing_prod get pods").as_deref(),
            Some("kubectl get")
        );
        assert_eq!(
            shell_prefix("git -C x status").as_deref(),
            Some("git status")
        );
        assert_eq!(
            shell_prefix("python -c secret_val").as_deref(),
            Some("python")
        );
        assert_eq!(
            shell_prefix("python3 -W ignore -c secret_val arg").as_deref(),
            Some("python3")
        );
        assert_eq!(
            shell_prefix("aws --profile prod s3 ls").as_deref(),
            Some("aws s3")
        );
        assert_eq!(
            shell_prefix("docker -H tcp://host:2375 ps").as_deref(),
            Some("docker ps")
        );
        assert_eq!(
            shell_prefix("gh -R org/repo pr list").as_deref(),
            Some("gh pr")
        );
        assert_eq!(
            shell_prefix("footnote run -- cargo test").as_deref(),
            Some("footnote run")
        );
    }

    #[test]
    fn footnote_run_is_covered_and_other_footnote_subcommands_are_excluded() {
        let mut st = MissedFileState::default();
        let line = MissedLine {
            date: Some("2026-12-25".into()),
            events: vec![
                MissedEvent::Call {
                    id: "1".into(),
                    tool: "Bash".into(),
                    cmd: "footnote run -- cargo test".into(),
                },
                MissedEvent::Result {
                    id: "1".into(),
                    bytes: 120,
                },
                MissedEvent::Call {
                    id: "2".into(),
                    tool: "Bash".into(),
                    cmd: "footnote status".into(),
                },
                MissedEvent::Result {
                    id: "2".into(),
                    bytes: 80,
                },
                MissedEvent::Call {
                    id: "3".into(),
                    tool: "Bash".into(),
                    cmd: "footnote remember note".into(),
                },
                MissedEvent::Result {
                    id: "3".into(),
                    bytes: 40,
                },
                MissedEvent::Call {
                    id: "4".into(),
                    tool: "Bash".into(),
                    cmd: "footnote --help".into(),
                },
                MissedEvent::Result {
                    id: "4".into(),
                    bytes: 20,
                },
            ],
        };
        apply_missed_line(&mut st, line, "claude-code", |_, _, _| false);
        assert_eq!(st.calls.len(), 1);
        assert_eq!(st.calls[0].prefix, "footnote run");
        assert!(st.calls[0].is_covered());
        assert_eq!(st.calls[0].bytes, 120);
    }

    #[test]
    fn changing_rules_version_invalidates_cached_covered_entries() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let proj = home.path().join("projects/demo");
        std::fs::create_dir_all(&proj).unwrap();
        let today = time::OffsetDateTime::now_utc().date().to_string();
        let ts = format!("{today}T08:00:00Z");
        let body = json!({"type": "assistant", "timestamp": ts, "message": {"content": [
            {"type": "tool_use", "id": "a", "name": "Bash", "input": {"command": "git status"}}]}})
        .to_string()
            + "\n"
            + &json!({"type": "user", "timestamp": ts, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "a", "content": "xyz"}]}})
            .to_string()
            + "\n";
        std::fs::write(proj.join("session.jsonl"), &body).unwrap();
        let sources = [(
            "claude-code",
            home.path().join("projects"),
            super::super::parsers::claude_line as Parse,
        )];
        let uncover: fn(&str, &str, &str) -> bool = |_, _, _| false;
        let cover: fn(&str, &str, &str) -> bool = |_, _, _| true;

        let (v1, read1) =
            missed_with_sources_version(state.path(), &sources, 7, &today, uncover, "rules-v1");
        assert_eq!(read1, body.len() as u64);
        assert_eq!(v1["covered_calls"], 0);
        assert_eq!(v1["uncovered_calls"], 1);

        // Same version: warm cache, no re-read even if rule fn changes.
        let (warm, read_warm) =
            missed_with_sources_version(state.path(), &sources, 7, &today, cover, "rules-v1");
        assert_eq!(read_warm, 0);
        assert_eq!(warm["covered_calls"], 0);

        // New rules version: invalidates cache and recomputes `covered`.
        let (v2, read2) =
            missed_with_sources_version(state.path(), &sources, 7, &today, cover, "rules-v2");
        assert_eq!(read2, body.len() as u64);
        assert_eq!(v2["covered_calls"], 1);
        assert_eq!(v2["uncovered_calls"], 0);

        let cache = read_missed_index(
            &state.path().join("usage/missed.json"),
            MISSED_INDEX_MAX_BYTES,
        )
        .unwrap();
        assert_eq!(cache.format, MISSED_FORMAT);
        assert_eq!(cache.rules_version, "rules-v2");
    }

    #[test]
    fn missed_file_state_discards_oversized_line_and_stages_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("longline.jsonl");
        let long = "x".repeat(40);
        std::fs::write(&path, &long).unwrap();

        let mut st = MissedFileState::default();
        assert!(st.supports_discard());
        assert!(!st.discarding_line());
        let default_json = serde_json::to_string(&st).unwrap();
        assert!(!default_json.contains("discarding_line"));

        let legacy: MissedFileState = serde_json::from_str(r#"{"offset":0,"head":""}"#).unwrap();
        assert!(!legacy.discarding_line);

        let mut lines = Vec::new();
        let (b1, c1) = super::super::delta::read_delta_with_limit(&path, &mut st, 16, 8, |l, _| {
            lines.push(String::from_utf8_lossy(l).into_owned());
        })
        .unwrap();
        let (b2, c2) = super::super::delta::read_delta_with_limit(&path, &mut st, 16, 8, |l, _| {
            lines.push(String::from_utf8_lossy(l).into_owned());
        })
        .unwrap();
        let (b3, c3) = super::super::delta::read_delta_with_limit(&path, &mut st, 16, 8, |l, _| {
            lines.push(String::from_utf8_lossy(l).into_owned());
        })
        .unwrap();
        assert_eq!((b1, b2, b3), (16, 16, 8));
        assert!(c1 && c2 && c3);
        assert_eq!(st.offset, 40);
        assert!(st.discarding_line);
        assert!(lines.is_empty());

        // `stage()` returns an independent clone so incremental errors cannot mutate caller state.
        let mut staged = st.stage().expect("MissedFileState supports staging");
        assert_eq!(staged.offset, st.offset);
        assert_eq!(staged.head, st.head);
        assert_eq!(staged.discarding_line, st.discarding_line);
        staged.offset = 999;
        staged.discarding_line = false;
        staged.date = "2099-01-01".into();
        assert_eq!(st.offset, 40);
        assert!(st.discarding_line);
        assert!(st.date.is_empty());

        // Persisting retains `discarding_line`; appending suffix + `\n` + valid line skips suffix.
        let encoded = serde_json::to_vec(&st).unwrap();
        let mut reloaded: MissedFileState = serde_json::from_slice(&encoded).unwrap();
        assert!(reloaded.discarding_line);
        let appended = format!("{long}suffix\n{{\"ok\":1}}\n");
        std::fs::write(&path, &appended).unwrap();
        let (b4, c4) =
            super::super::delta::read_delta_with_limit(&path, &mut reloaded, 16, 8, |l, _| {
                lines.push(String::from_utf8_lossy(l).into_owned());
            })
            .unwrap();
        assert_eq!(b4, 16);
        assert!(c4);
        assert_eq!(reloaded.offset, appended.len() as u64);
        assert!(!reloaded.discarding_line);
        assert_eq!(lines, vec![r#"{"ok":1}"#]);
    }
}
