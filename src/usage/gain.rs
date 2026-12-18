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
pub(super) struct HookTotals {
    pub(super) rewrites: u64,
    pub(super) passes: u64,
    pub(super) errors: u64,
    pub(super) pass_reasons: BTreeMap<String, u64>,
}

/// The fields of one hook-decision row that `hook_decisions` reads (see [`LedgerRow`]).
#[derive(Deserialize)]
pub(super) struct HookRow {
    #[serde(default)]
    pub(super) t: Value,
    #[serde(default)]
    pub(super) agent: Value,
    #[serde(default)]
    pub(super) decision: Value,
    #[serde(default)]
    pub(super) reason: Value,
}

pub(super) fn hook_decisions(state: &Path, first: &str) -> Value {
    let path = state.join("usage").join(crate::run::LEAN_HOOK_LOG);
    let mut by_agent: BTreeMap<String, HookTotals> = BTreeMap::new();
    let mut by_reason = BTreeMap::new();
    for path in [path.with_extension("jsonl.old"), path] {
        let Ok(log) = footnote_core::no_links(&path)
            .and_then(|()| footnote_core::bounded_read(&path))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
        else {
            continue;
        };
        for row in log.lines().filter_map(ledger_row::<HookRow>) {
            if !ledger_date_of(&row.t).is_some_and(|day| day.as_str() >= first) {
                continue;
            }
            let Some(agent) = row.agent.as_str() else {
                continue;
            };
            let total = by_agent.entry(agent.into()).or_default();
            match row.decision.as_str() {
                Some("rewrite") => total.rewrites += 1,
                Some("pass") => {
                    total.passes += 1;
                    if let Some(reason) = row.reason.as_str() {
                        *total.pass_reasons.entry(reason.into()).or_default() += 1;
                        *by_reason.entry(reason.to_owned()).or_insert(0u64) += 1;
                    }
                }
                Some("error") => total.errors += 1,
                _ => {}
            }
        }
    }
    let agents: BTreeMap<_, _> = by_agent
        .into_iter()
        .map(|(agent, v)| {
            let calls = v.rewrites + v.passes + v.errors;
            (
                agent,
                json!({
                    "calls": calls, "rewrites": v.rewrites, "passes": v.passes, "errors": v.errors,
                    "rewrite_rate": if calls == 0 { 0.0 } else { v.rewrites as f64 / calls as f64 },
                    "pass_reasons": v.pass_reasons,
                }),
            )
        })
        .collect();
    let mut ranked: Vec<_> = by_reason.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let reasons: Vec<_> = ranked
        .into_iter()
        .map(|(reason, calls)| {
            json!({
                "reason": reason, "calls": calls,
            })
        })
        .collect();
    json!({
        "source": "actual hook calls (usage/lean-hooks.jsonl)",
        "by_agent": agents,
        "top_pass_reasons": reasons,
    })
}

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
        words
            .iter()
            .skip(1)
            .find(|w| !w.starts_with('-'))
            .map(|w| w.to_ascii_lowercase())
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

/// One shell call read from a transcript (#550): the raw facts the `--missed` report needs, kept between runs so the
/// report applies the current hook rules again without reading the transcript. `cmd` is kept only because the rewrite
/// check needs the whole call, and only when `cacheable_cmd` allows it; it stays in the local cache and never enters the
/// report. A command that is not kept carries the rewrite check's answer from parse time in `covered` instead.
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub(super) struct MissedCall {
    /// `YYYY-MM-DD` of the line that made the call, empty when the transcript gave no date before it.
    pub(super) day: String,
    pub(super) tool: String,
    pub(super) prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cmd: Option<String>,
    /// The rewrite check's answer, set only when `cmd` is not kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) covered: Option<bool>,
    #[serde(default)]
    pub(super) bytes: u64,
}

/// Longest command `usage/missed.json` keeps verbatim.
pub(super) const MISSED_CMD_MAX: usize = 1024;

/// Whether `cmd` may be written to `usage/missed.json`: one short line with no credential the secret scan finds.
/// Multi-line commands (heredocs carrying file contents) and long ones are left out whole, not cut.
pub(super) fn cacheable_cmd(cmd: &str) -> bool {
    cmd.len() <= MISSED_CMD_MAX && !cmd.contains(['\n', '\r']) && !crate::run::contains_secrets(cmd)
}

impl MissedCall {
    pub(super) fn is_covered(&self, agent: &str, rules: fn(&str, &str, &str) -> bool) -> bool {
        self.covered.unwrap_or_else(|| {
            self.cmd
                .as_deref()
                .is_some_and(|cmd| rules(cmd, agent, &self.tool))
        })
    }
}

/// What `gain --missed` keeps for one transcript between runs, resumed like the token index (`read_delta`).
#[derive(Default, Serialize, Deserialize)]
pub(super) struct MissedFileState {
    pub(super) offset: u64,
    pub(super) head: String,
    #[serde(default)]
    pub(super) mtime_secs: Option<i64>,
    #[serde(default)]
    pub(super) mtime_ns: Option<u32>,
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
}

/// Bumped when `MissedFileState` changes meaning, so every transcript is read again once. 2: commands that are secret,
/// multi-line or over `MISSED_CMD_MAX` are no longer stored, so a format-1 cache holding them is dropped.
pub(super) const MISSED_FORMAT: u32 = 2;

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

/// `usage/missed.json`: the `--missed` cache, apart from `usage/index.json` so the token index keeps its format.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct MissedIndex {
    #[serde(default)]
    pub(super) format: u32,
    #[serde(default)]
    pub(super) files: BTreeMap<String, MissedFileState>,
}

pub(super) fn missed_commands(state: &Path, days: u16, first: &str) -> Value {
    missed_with_sources(state, &sources(), days, first, crate::run::would_rewrite).0
}

/// The `--missed` report over `source_list`, and the transcript bytes read for it. Each transcript is read from where the
/// last run stopped, on several threads; `covered` (the hook's rewrite check) is applied to the cached calls here, so a
/// change of hook rules needs no new read.
pub(super) fn missed_with_sources(
    state: &Path,
    source_list: &[(&'static str, PathBuf, Parse)],
    days: u16,
    first: &str,
    covered: fn(&str, &str, &str) -> bool,
) -> (Value, u64) {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(
            (u64::from(days) + 2) * 86_400,
        ))
        .unwrap_or(std::time::UNIX_EPOCH);
    let path = state.join("usage").join("missed.json");
    let mut index = read_missed_index(&path, MISSED_INDEX_MAX_BYTES).unwrap_or_default();
    let mut dirty = index.format != MISSED_FORMAT;
    if dirty {
        index = MissedIndex {
            format: MISSED_FORMAT,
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
                        let is_covered = c.is_covered(agent, covered);
                        record_missed(c.prefix.clone(), is_covered, c.bytes, totals, &mut agg);
                    }
                }
                index.files.insert(key, st);
            }
            // Unreadable now (locked, permissions): preserve prior cached calls rather than dropping them.
            Err(_) => {
                if !is_new {
                    for c in &st.calls {
                        if !c.day.is_empty() && c.day.as_str() >= first {
                            let is_covered = c.is_covered(agent, covered);
                            record_missed(c.prefix.clone(), is_covered, c.bytes, totals, &mut agg);
                        }
                    }
                    index.files.insert(key, st);
                }
            }
        }
    }
    if dirty {
        // Best effort: without the cache, the next run reads the transcripts again.
        let _ = serde_json::to_vec(&index)
            .map_err(anyhow::Error::from)
            .and_then(|b| crate::atomic::write_bytes_atomic(&path, &b));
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
    let name = name.to_ascii_lowercase();
    match agent {
        "claude-code" => matches!(
            name.as_str(),
            "bash" | "powershell" | "shell" | "run_command" | "terminal"
        ),
        "codex" => matches!(
            name.as_str(),
            "exec" | "exec_command" | "shell" | "shell_command" | "bash" | "run_command"
        ),
        "antigravity" => matches!(
            name.as_str(),
            "run_command" | "run_shell_command" | "bash" | "shell"
        ),
        _ => false,
    }
}

/// Read the shell calls and results of one transcript line into `st`. `rules` answers the rewrite check now for a
/// command the cache does not keep.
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
        if (has(line, b"\"timestamp\"") || has(line, b"\"created_at\""))
            && let Ok(v) = serde_json::from_slice::<Value>(line)
            && let Some(ts) = v
                .get("timestamp")
                .or_else(|| v.get("created_at"))
                .and_then(Value::as_str)
            && let Some(day) = super::parsers::utc_date(ts)
        {
            st.date.clear();
            st.date.push_str(&day);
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
                    let (cmd, covered) = if cacheable_cmd(&cmd) {
                        (Some(cmd.into_owned()), None)
                    } else {
                        (None, Some(rules(&cmd, agent, &tool)))
                    };
                    st.pending.insert(
                        id.into_owned(),
                        MissedCall {
                            day: st.date.clone(),
                            tool: tool.into_owned(),
                            prefix,
                            cmd,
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

pub(super) fn tool_result_bytes(v: &Value) -> u64 {
    match v {
        Value::String(s) => s.len() as u64,
        Value::Array(items) => items
            .iter()
            .map(|it| {
                it.get("text")
                    .and_then(Value::as_str)
                    .map_or(0, |s| s.len() as u64)
            })
            .sum(),
        _ => 0,
    }
}

pub(super) fn extract_codex_cmd(raw: Option<&Value>) -> Option<String> {
    let v = raw?;
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.starts_with('{')
            && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
        {
            return extract_codex_cmd(Some(&parsed));
        }
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(obj) = v.as_object() {
        for key in ["cmd", "command", "CommandLine"] {
            if let Some(val) = obj.get(key) {
                if let Some(s) = val.as_str() {
                    return Some(s.to_string());
                }
                if let Some(arr) = val.as_array() {
                    let joined: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                    if !joined.is_empty() {
                        return Some(joined.join(" "));
                    }
                }
            }
        }
    }
    None
}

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

/// The fields of one usage-ledger row that the reports read. Each keeps `Value` semantics (`as_u64().unwrap_or(0)` and
/// so on), so a field of an unexpected type reads as it did from a whole-row `Value`; the keys no report reads are
/// skipped while parsing instead of being built into a map.
#[derive(Deserialize)]
pub(super) struct LedgerRow {
    #[serde(default)]
    pub(super) t: Value,
    #[serde(default)]
    pub(super) tool: Value,
    #[serde(default)]
    pub(super) before: Value,
    #[serde(default)]
    pub(super) after: Value,
    #[serde(default)]
    pub(super) stored: Value,
    #[serde(default)]
    pub(super) family: Value,
    #[serde(default)]
    pub(super) miss: Value,
}

/// Parse a ledger line as a JSON object (a bare array would otherwise match the struct as a sequence).
pub(super) fn ledger_row<'a, T: Deserialize<'a>>(line: &'a str) -> Option<T> {
    line.trim_start()
        .starts_with('{')
        .then(|| serde_json::from_str(line).ok())
        .flatten()
}

pub(super) fn ledger_date_of(t: &Value) -> Option<String> {
    t.as_i64()
        .and_then(|ms| time::OffsetDateTime::from_unix_timestamp(ms / 1000).ok())
        .map(|t| t.date().to_string())
}

pub(crate) fn lean_ledger(state: &Path, first: &str) -> Value {
    let dir = state.join("usage");
    let texts: Vec<String> = ["lean.jsonl.old", "lean.jsonl"]
        .iter()
        .filter_map(|file| std::fs::read_to_string(dir.join(file)).ok())
        .collect();
    lean_ledger_from_lines(texts.iter().flat_map(|text| text.lines()), first)
}

pub(super) fn lean_ledger_from_lines<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    first: &str,
) -> Value {
    // MCP search trimming: date -> (calls, before, after)
    let mut mcp_by_day: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    // Shell (`footnote run`): date -> (commands, before, after, stored, retrieved)
    let mut sh_by_day: BTreeMap<String, (u64, u64, u64, u64, u64)> = BTreeMap::new();
    // Shell per command family: family -> (commands, before, after)
    let mut sh_by_family: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();

    for raw in lines {
        let Some(v) = ledger_row::<LedgerRow>(raw) else {
            continue;
        };
        let date = ledger_date_of(&v.t);
        let Some(date) = date.filter(|d| d.as_str() >= first) else {
            continue;
        };
        match v.tool.as_str().unwrap_or("") {
            "run" => {
                let before = v.before.as_u64().unwrap_or(0);
                let after = v.after.as_u64().unwrap_or(0);
                let stored = u64::from(v.stored.as_bool().unwrap_or(false));
                let e = sh_by_day.entry(date).or_default();
                e.0 += 1;
                e.1 += before;
                e.2 += after;
                e.3 += stored;
                let fam = v.family.as_str().unwrap_or("generic").to_string();
                let f = sh_by_family.entry(fam).or_default();
                f.0 += 1;
                f.1 += before;
                f.2 += after;
            }
            "output" => {
                if v.miss.as_bool().unwrap_or(true) {
                    let e = sh_by_day.entry(date).or_default();
                    e.4 += 1;
                }
            }
            _ => {
                let e = mcp_by_day.entry(date).or_default();
                e.0 += 1;
                e.1 += v.before.as_u64().unwrap_or(0);
                e.2 += v.after.as_u64().unwrap_or(0);
            }
        }
    }

    let (sh_cmds, sh_before, sh_after, sh_stored, sh_retrieved) = sh_by_day
        .values()
        .fold((0u64, 0u64, 0u64, 0u64, 0u64), |a, d| {
            (a.0 + d.0, a.1 + d.1, a.2 + d.2, a.3 + d.3, a.4 + d.4)
        });
    let sh_saved = sh_before.saturating_sub(sh_after);
    let sh_share = if sh_before > 0 {
        ((sh_saved as f64 / sh_before as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    };
    let miss_rate = if sh_stored > 0 {
        ((sh_retrieved as f64 / sh_stored as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    };

    let (mcp_calls, mcp_before, mcp_after) = mcp_by_day
        .values()
        .fold((0u64, 0u64, 0u64), |a, d| (a.0 + d.0, a.1 + d.1, a.2 + d.2));
    let mcp_saved = mcp_before.saturating_sub(mcp_after);
    let total_saved = sh_saved + mcp_saved;

    let by_family: Vec<Value> = sh_by_family
        .into_iter()
        .map(|(family, (commands, before, after))| {
            let saved = before.saturating_sub(after);
            let share = if before > 0 {
                ((saved as f64 / before as f64) * 1000.0).round() / 1000.0
            } else {
                0.0
            };
            json!({
                "family": family,
                "commands": commands,
                "before_bytes": before,
                "after_bytes": after,
                "saved_bytes": saved,
                "saved_tokens_estimate": saved / 4,
                "saved_share": share,
            })
        })
        .collect();

    let shell_days: Vec<Value> = sh_by_day
        .into_iter()
        .map(|(d, (commands, before, after, stored, retrieved))| {
            json!({
                "date": d,
                "commands": commands,
                "before_bytes": before,
                "after_bytes": after,
                "saved_bytes": before.saturating_sub(after),
                "handles_stored": stored,
                "handles_retrieved": retrieved,
            })
        })
        .collect();

    let mcp_days: Vec<Value> = mcp_by_day
        .into_iter()
        .map(|(d, (c, b, a))| json!({"date": d, "calls": c, "before_bytes": b, "after_bytes": a}))
        .collect();

    json!({
        "shell": {
            "source": "Footnote Lean shell output filters (`footnote run`, usage/lean.jsonl)",
            "commands": sh_cmds,
            "before_bytes": sh_before,
            "after_bytes": sh_after,
            "saved_bytes": sh_saved,
            "saved_tokens_estimate": sh_saved / 4,
            "saved_share": sh_share,
            "handles_stored": sh_stored,
            "handles_retrieved": sh_retrieved,
            "miss_rate": miss_rate,
            "by_family": by_family,
            "by_day": shell_days,
        },
        "footnote": {
            "source": "Footnote's lean search results, measured on each agent call (usage.lean_log)",
            "calls": mcp_calls,
            "before_bytes": mcp_before,
            "after_bytes": mcp_after,
            "saved_bytes": mcp_saved,
            "saved_tokens_estimate": mcp_saved / 4,
            "by_day": mcp_days,
        },
        "total_saved_bytes": total_saved,
        "total_saved_tokens_estimate": total_saved / 4,
    })
}

#[cfg(test)]
mod w4b_gain_tests {
    use super::*;

    #[test]
    fn gain_missed_tracks_non_tool_line_timestamps_and_skips_undated_calls() {
        let mut st = MissedFileState::default();
        // A non-tool user line carrying the session timestamp.
        let user_line = json!({
            "type": "user",
            "timestamp": "2026-12-18T00:30:00+02:00",
            "message": {"content": "run tests"}
        })
        .to_string();
        scan_missed_line("claude-code", user_line.as_bytes(), &mut st, |_, _, _| {
            false
        });

        // Tool call line without its own timestamp.
        let call_line = json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "call-1",
                    "name": "Bash",
                    "input": {"command": "git status"}
                }]
            }
        })
        .to_string();
        scan_missed_line("claude-code", call_line.as_bytes(), &mut st, |_, _, _| {
            false
        });

        let res_line = json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call-1",
                    "content": "clean"
                }]
            }
        })
        .to_string();
        scan_missed_line("claude-code", res_line.as_bytes(), &mut st, |_, _, _| false);

        assert_eq!(st.calls.len(), 1);
        assert_eq!(
            st.calls[0].day, "2026-12-17",
            "non-tool line RFC 3339 timestamp should be tracked and converted to UTC date"
        );
    }
}
