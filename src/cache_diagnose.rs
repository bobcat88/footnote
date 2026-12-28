//! `footnote cache-diagnose`: diagnose prompt cache health across local agent transcripts,
//! Footnote Lean telemetry (`usage/lean.jsonl`), and Turn-1 prefix configuration (`audit-prefix`).
//! Never stores or emits prompt or answer text.

use anyhow::Result;
use footnote_core::portable;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

#[cfg(test)]
use crate::usage::read_capped_line;
use crate::usage::{
    FileState, MAX_ZSTD_SESSION_BYTES, Parse, lean_ledger, sessions, sources,
    stream_transcript_lines,
};

const MAX_DIAGNOSE_LINE: usize = 4 * 1024 * 1024;
const HOT_REREAD_TOP_N: usize = 10;

/// Aggregate counters collected across all scanned sessions.
#[derive(Default)]
struct DiagnoseAgg {
    sessions_scanned: u64,
    turns_analyzed: u64,
    total_input: u64,
    total_cache_read: u64,
    total_cache_write: u64,
    unexpected_cold_writes: u64,
    mid_session_invalidations: u64,
    model_switches: u64,
    tool_schema_churn_events: u64,
    prompt_drift_events: u64,
    compaction_rebuild_tokens: u64,
    compaction_rebuild_cost_usd: f64,
    session_prefix_samples: Vec<u64>,
    reread_files: BTreeMap<String, u64>,
    total_reread_events: u64,
    /// Zstandard sessions that decode past the size limit: only their first bytes were analyzed.
    oversized_sessions: u64,
}

impl DiagnoseAgg {
    fn merge(&mut self, other: Self) {
        self.sessions_scanned += other.sessions_scanned;
        self.turns_analyzed += other.turns_analyzed;
        self.total_input += other.total_input;
        self.total_cache_read += other.total_cache_read;
        self.total_cache_write += other.total_cache_write;
        self.unexpected_cold_writes += other.unexpected_cold_writes;
        self.mid_session_invalidations += other.mid_session_invalidations;
        self.model_switches += other.model_switches;
        self.tool_schema_churn_events += other.tool_schema_churn_events;
        self.prompt_drift_events += other.prompt_drift_events;
        self.compaction_rebuild_tokens += other.compaction_rebuild_tokens;
        self.compaction_rebuild_cost_usd += other.compaction_rebuild_cost_usd;
        self.session_prefix_samples
            .extend(other.session_prefix_samples);
        for (k, v) in other.reread_files {
            *self.reread_files.entry(k).or_insert(0) += v;
        }
        self.total_reread_events += other.total_reread_events;
        self.oversized_sessions += other.oversized_sessions;
    }
}

/// Per-session state tracked while streaming transcript lines.
#[derive(Default)]
struct SessionTracker {
    turns: u64,
    started_before_window: bool,
    consecutive_cold_writes: u64,
    prev_cache_read: u64,
    prev_model: Option<String>,
    prev_tools_hash: Option<u64>,
    prev_system_hash: Option<u64>,
    file_reads: HashMap<String, u64>,
}

/// Entry point for `footnote cache-diagnose --days <N> --root <PATH>`.
pub fn run(days: u16, root: &Path) -> Result<Value> {
    let state = crate::state::state_dir()?;
    let home = crate::home::home_dir();
    let source_list = sources();
    diagnose_with_paths(&state, &source_list, root, home.as_deref(), days)
}

/// Core diagnostic pipeline parameterized by `state`, `source_list`, `root`, and `home` for testing.
pub(crate) fn diagnose_with_paths(
    state: &Path,
    source_list: &[(&'static str, PathBuf, Parse)],
    root: &Path,
    home: Option<&Path>,
    days: u16,
) -> Result<Value> {
    #[cfg(test)]
    let _litellm = crate::usage::LITELLM_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::usage::set_litellm_active(
        crate::usage::load_litellm_cache_with_hash_in(state).map(|(c, _)| c),
    );

    let first = (time::OffsetDateTime::now_utc().date()
        - time::Duration::days(i64::from(days) - 1))
    .to_string();
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(
            u64::from(days).saturating_add(2).saturating_mul(86_400),
        ))
        .unwrap_or(std::time::UNIX_EPOCH);

    let mut seen_files = BTreeSet::new();
    let mut work: Vec<(PathBuf, Parse)> = Vec::new();

    for &(agent, ref dir, parse) in source_list {
        for file in sessions(agent, dir) {
            if let Ok(meta) = std::fs::metadata(&file)
                && let Ok(mtime) = meta.modified()
                && mtime < cutoff
            {
                continue;
            }
            let key = portable(&file);
            if !seen_files.insert(key) {
                continue;
            }
            work.push((file, parse));
        }
    }

    let mut agg = DiagnoseAgg::default();
    for partial in crate::usage::par_map(work, |(file, parse)| {
        let mut local = DiagnoseAgg::default();
        analyze_session_file(&file, parse, &first, &mut local);
        local
    }) {
        agg.merge(partial);
    }

    let prefix_info = home
        .and_then(|h| crate::audit_prefix::run_with_home(root, h, "all", false, 1).ok())
        .unwrap_or_else(|| json!({}));
    let measured_prefix_tokens = prefix_info["totals"]["measured_prefix_tokens_est"]
        .as_u64()
        .unwrap_or(0);
    let mcp_servers = prefix_info["totals"]["mcp_servers"].as_u64().unwrap_or(0);

    let ledger = lean_ledger(state, &first);
    let saved_tokens = ledger["total_saved_tokens_estimate"].as_u64().unwrap_or(0);
    let handle_misses = ledger["shell"]["handles_retrieved"].as_u64().unwrap_or(0);

    let prompt_total = agg.total_input + agg.total_cache_read + agg.total_cache_write;
    let cache_hit_ratio = if prompt_total > 0 {
        ((agg.total_cache_read as f64 / prompt_total as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    };

    let estimated_per_compaction_tokens = if !agg.session_prefix_samples.is_empty() {
        let mut sorted = agg.session_prefix_samples.clone();
        sorted.sort_unstable();
        sorted[sorted.len() / 2]
    } else {
        measured_prefix_tokens
    };

    let mut top_rereads: Vec<(String, u64)> =
        std::mem::take(&mut agg.reread_files).into_iter().collect();
    top_rereads.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let unique_files_reread = top_rereads.len() as u64;
    let top_files_json: Vec<Value> = top_rereads
        .into_iter()
        .take(HOT_REREAD_TOP_N)
        .map(|(path, extra_reads)| json!({ "path": path, "extra_reads": extra_reads }))
        .collect();

    let recommendations = build_recommendations(
        &agg,
        cache_hit_ratio,
        measured_prefix_tokens,
        mcp_servers,
        handle_misses,
    );
    let status = if agg.sessions_scanned == 0 {
        "no_transcripts"
    } else if cache_hit_ratio >= 0.75
        && agg.mid_session_invalidations == 0
        && agg.unexpected_cold_writes == 0
    {
        "healthy"
    } else {
        "attention_needed"
    };
    let summary = format_summary(
        agg.sessions_scanned,
        agg.turns_analyzed,
        cache_hit_ratio,
        agg.unexpected_cold_writes,
        agg.mid_session_invalidations,
        agg.total_reread_events,
    );

    Ok(json!({
        "status": status,
        "days": days,
        "from": first,
        "sessions_scanned": agg.sessions_scanned,
        "oversized_sessions": agg.oversized_sessions,
        "turns_analyzed": agg.turns_analyzed,
        "cache_health": {
            "cache_hit_ratio": cache_hit_ratio,
            "total_prompt_tokens": prompt_total,
            "cache_read_tokens": agg.total_cache_read,
            "cache_write_tokens": agg.total_cache_write,
            "uncached_input_tokens": agg.total_input,
            "unexpected_cold_writes": agg.unexpected_cold_writes,
            "mid_session_invalidations": agg.mid_session_invalidations,
        },
        "prefix_instability": {
            "model_switches": agg.model_switches,
            "tool_schema_churn_events": agg.tool_schema_churn_events,
            "prompt_drift_events": agg.prompt_drift_events,
            "measured_prefix_tokens_est": measured_prefix_tokens,
            "mcp_servers": mcp_servers,
        },
        "hot_rereads": {
            "total_reread_events": agg.total_reread_events,
            "unique_files_reread": unique_files_reread,
            "top_files": top_files_json,
        },
        "compaction_rebuild": {
            "observed_events": agg.mid_session_invalidations,
            "observed_rebuild_tokens": agg.compaction_rebuild_tokens,
            "observed_rebuild_cost_usd": (agg.compaction_rebuild_cost_usd * 10_000.0).round() / 10_000.0,
            "estimated_per_compaction_tokens": estimated_per_compaction_tokens,
        },
        "lean_telemetry": {
            "total_saved_tokens_estimate": saved_tokens,
            "handle_misses": handle_misses,
        },
        "recommendations": recommendations,
        "summary": summary,
    }))
}

fn analyze_session_file(path: &Path, parse: Parse, first: &str, agg: &mut DiagnoseAgg) {
    let mut st = FileState::default();
    let mut tracker = SessionTracker::default();
    let mut session_counted = false;
    let Ok(truncated) =
        stream_transcript_lines(path, MAX_ZSTD_SESSION_BYTES, MAX_DIAGNOSE_LINE, |raw| {
            analyze_session_line(
                raw,
                parse,
                first,
                &mut st,
                &mut tracker,
                &mut session_counted,
                agg,
            );
        })
    else {
        return;
    };
    finish_session_tracker(tracker, agg);
    if truncated {
        agg.oversized_sessions += 1;
    }
}

fn analyze_session_line(
    raw: &[u8],
    parse: Parse,
    first: &str,
    st: &mut FileState,
    tracker: &mut SessionTracker,
    session_counted: &mut bool,
    agg: &mut DiagnoseAgg,
) {
    let trimmed = trim_line_end(raw);
    if trimmed.is_empty() {
        return;
    }

    let parsed = parse(trimmed, st);
    if let Some((ref date, _, _)) = parsed {
        if !date.is_empty() && date.as_str() < first {
            tracker.started_before_window = true;
            return;
        }
    } else if line_date_before(trimmed, first) {
        tracker.started_before_window = true;
        return;
    }

    if let Some(v) = parse_json_if_relevant(trimmed) {
        inspect_line_signals(&v, tracker, agg);
    }

    let Some((_, model, tokens)) = parsed else {
        return;
    };
    if !*session_counted {
        agg.sessions_scanned += 1;
        *session_counted = true;
    }

    tracker.turns += 1;
    agg.turns_analyzed += 1;

    let cache_write = tokens.cache_write_5m + tokens.cache_write_1h;
    agg.total_input += tokens.input;
    agg.total_cache_read += tokens.cache_read;
    agg.total_cache_write += cache_write;

    if tracker.turns == 1 && !tracker.started_before_window {
        let prefix_est = tokens.cache_read + cache_write + tokens.input;
        if prefix_est > 0 {
            agg.session_prefix_samples.push(prefix_est);
        }
    }

    if let Some(prev) = tracker.prev_model.as_deref()
        && prev != model
    {
        agg.model_switches += 1;
    }
    tracker.prev_model = Some(model);

    let is_cold_write = cache_write > 0
        && (tokens.cache_read == 0
            || tokens
                .cache_read
                .checked_mul(10)
                .is_some_and(|scaled| scaled < cache_write));
    if is_cold_write {
        tracker.consecutive_cold_writes += 1;
        if tracker.consecutive_cold_writes >= 2 {
            agg.unexpected_cold_writes += 1;
        }
    } else {
        tracker.consecutive_cold_writes = 0;
    }

    let is_mid_invalidation = tracker.prev_cache_read > 1000
        && tokens
            .cache_read
            .checked_mul(2)
            .is_some_and(|scaled| scaled < tracker.prev_cache_read)
        && (cache_write > 0
            || tokens
                .input
                .checked_mul(2)
                .is_none_or(|scaled| scaled > tracker.prev_cache_read));
    if is_mid_invalidation {
        agg.mid_session_invalidations += 1;
        agg.compaction_rebuild_tokens += cache_write + tokens.input;
        agg.compaction_rebuild_cost_usd += tokens.cost_cache_write + tokens.cost_input;
    }
    tracker.prev_cache_read = tokens.cache_read;
}

fn finish_session_tracker(tracker: SessionTracker, agg: &mut DiagnoseAgg) {
    for (file_path, count) in tracker.file_reads {
        if count >= 2 {
            let extra = count - 1;
            agg.total_reread_events += extra;
            *agg.reread_files.entry(file_path).or_insert(0) += extra;
        }
    }
}

fn line_date_before(line: &[u8], first: &str) -> bool {
    for needle in [b"\"timestamp\"".as_slice(), b"\"created_at\"".as_slice()] {
        if let Some(pos) = line.windows(needle.len()).position(|w| w == needle) {
            let mut rest = &line[pos + needle.len()..];
            while let Some((&b, r)) = rest.split_first() {
                if matches!(b, b' ' | b'\t') {
                    rest = r;
                } else {
                    break;
                }
            }
            if let Some(after_colon) = rest.strip_prefix(b":") {
                let mut r = after_colon;
                while let Some((&b, next)) = r.split_first() {
                    if matches!(b, b' ' | b'\t') {
                        r = next;
                    } else {
                        break;
                    }
                }
                if let Some(quoted) = r.strip_prefix(b"\"")
                    && let Some(end) = quoted.iter().position(|&b| b == b'"')
                    && let Ok(ts) = std::str::from_utf8(&quoted[..end])
                {
                    let date = time::OffsetDateTime::parse(
                        ts,
                        &time::format_description::well_known::Rfc3339,
                    )
                    .ok()
                    .map(|dt| dt.to_offset(time::UtcOffset::UTC).date().to_string())
                    .or_else(|| {
                        ts.get(..10)
                            .filter(|d| {
                                d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-'
                            })
                            .map(str::to_string)
                    });
                    if let Some(date) = date {
                        return date.as_str() < first;
                    }
                }
            }
        }
    }
    const TIME_NEEDLE: &[u8] = b"\"time\"";
    if let Some(pos) = line
        .windows(TIME_NEEDLE.len())
        .position(|w| w == TIME_NEEDLE)
    {
        let mut rest = &line[pos + TIME_NEEDLE.len()..];
        while let Some((&b, r)) = rest.split_first() {
            if matches!(b, b' ' | b'\t') {
                rest = r;
            } else {
                break;
            }
        }
        if let Some(after_colon) = rest.strip_prefix(b":") {
            let mut r = after_colon;
            while let Some((&b, next)) = r.split_first() {
                if matches!(b, b' ' | b'\t') {
                    r = next;
                } else {
                    break;
                }
            }
            let digits_end = r.iter().take_while(|b| b.is_ascii_digit()).count();
            if digits_end > 0
                && let Ok(ms_str) = std::str::from_utf8(&r[..digits_end])
                && let Ok(ms) = ms_str.parse::<i64>()
                && let Ok(dt) = time::OffsetDateTime::from_unix_timestamp(ms / 1000)
            {
                return dt.date().to_string().as_str() < first;
            }
        }
    }
    false
}

fn trim_line_end(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r') {
        end -= 1;
    }
    &bytes[..end]
}

fn parse_json_if_relevant(line: &[u8]) -> Option<Value> {
    let has_tool = line
        .windows(6)
        .any(|w| w == b"\"read\"" || w == b"\"Read\"" || w == b"\"tool\"")
        || line.windows(7).any(|w| w == b"\"tools\"")
        || line.windows(8).any(|w| w == b"\"system\"")
        || line.windows(10).any(|w| w == b"\"tool_use\"")
        || line.windows(11).any(|w| {
            w == b"\"read_file\""
                || w == b"\"view_file\""
                || w == b"\"open_file\""
                || w == b"\"tool_call\""
        });
    if !has_tool {
        return None;
    }
    serde_json::from_slice(line).ok()
}

fn inspect_line_signals(v: &Value, tracker: &mut SessionTracker, agg: &mut DiagnoseAgg) {
    if let Some(tools) = v.get("tools").and_then(Value::as_array) {
        let h = hash_tool_names(tools);
        if let Some(prev) = tracker.prev_tools_hash
            && prev != h
        {
            agg.tool_schema_churn_events += 1;
        }
        tracker.prev_tools_hash = Some(h);
    }

    if let Some(sys) = v.get("system") {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        hash_json_value(sys, &mut hasher);
        let hash = hasher.finish();
        if let Some(prev) = tracker.prev_system_hash
            && prev != hash
        {
            agg.prompt_drift_events += 1;
        }
        tracker.prev_system_hash = Some(hash);
    }

    collect_read_paths(v, &mut tracker.file_reads);
}

fn hash_json_value(v: &Value, hasher: &mut std::collections::hash_map::DefaultHasher) {
    std::mem::discriminant(v).hash(hasher);
    match v {
        Value::Null => {}
        Value::Bool(b) => b.hash(hasher),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                0u8.hash(hasher);
                u.hash(hasher);
            } else if let Some(i) = n.as_i64() {
                1u8.hash(hasher);
                i.hash(hasher);
            } else if let Some(f) = n.as_f64() {
                2u8.hash(hasher);
                f.to_bits().hash(hasher);
            }
        }
        Value::String(s) => s.hash(hasher),
        Value::Array(arr) => {
            arr.len().hash(hasher);
            for item in arr {
                hash_json_value(item, hasher);
            }
        }
        Value::Object(map) => {
            map.len().hash(hasher);
            for (k, val) in map {
                k.hash(hasher);
                hash_json_value(val, hasher);
            }
        }
    }
}

fn hash_tool_names(tools: &[Value]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    tools.len().hash(&mut hasher);
    for t in tools {
        let name = t
            .get("name")
            .or_else(|| t.get("function").and_then(|f| f.get("name")))
            .and_then(Value::as_str)
            .unwrap_or("");
        name.hash(&mut hasher);
    }
    hasher.finish()
}

fn collect_read_paths(v: &Value, file_reads: &mut HashMap<String, u64>) {
    if let Some(obj) = v.as_object() {
        let tool_name = obj
            .get("name")
            .or_else(|| obj.get("tool_name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if matches!(
            tool_name,
            "Read" | "read_file" | "view_file" | "open_file" | "read"
        ) {
            let input = obj
                .get("input")
                .or_else(|| obj.get("arguments"))
                .or_else(|| obj.get("args"));
            if let Some(path) = input.and_then(extract_path_arg) {
                *file_reads.entry(path).or_insert(0) += 1;
            }
        }
        for val in obj.values() {
            if val.is_object() || val.is_array() {
                collect_read_paths(val, file_reads);
            }
        }
    } else if let Some(arr) = v.as_array() {
        for item in arr {
            if item.is_object() || item.is_array() {
                collect_read_paths(item, file_reads);
            }
        }
    }
}

fn extract_path_arg(v: &Value) -> Option<String> {
    if let Some(obj) = v.as_object() {
        for key in ["file_path", "path", "Path", "AbsolutePath", "target_file"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return Some(portable(Path::new(s)));
            }
        }
    } else if let Some(raw) = v.as_str()
        && let Ok(parsed) = serde_json::from_str::<Value>(raw)
    {
        return extract_path_arg(&parsed);
    }
    None
}

fn build_recommendations(
    agg: &DiagnoseAgg,
    cache_hit_ratio: f64,
    measured_prefix_tokens: u64,
    mcp_servers: u64,
    handle_misses: u64,
) -> Vec<String> {
    let mut recs = Vec::new();
    if agg.sessions_scanned == 0 {
        recs.push(
            "No agent session transcripts were found in the selected window; run an agent session or widen `--days`."
                .into(),
        );
        return recs;
    }
    if agg.unexpected_cold_writes > 0 || cache_hit_ratio < 0.70 {
        recs.push(format!(
            "Cache hit ratio is {:.1}% with {} consecutive cold write(s); stabilize Turn-1 instructions and avoid dynamic system-prompt timestamps.",
            cache_hit_ratio * 100.0,
            agg.unexpected_cold_writes
        ));
    }
    if agg.mid_session_invalidations > 0
        || agg.tool_schema_churn_events > 0
        || agg.model_switches > 0
    {
        recs.push(format!(
            "Detected {} mid-session cache invalidation(s), {} tool-schema churn event(s), and {} model switch(es); keep tool sets and model pinned per session.",
            agg.mid_session_invalidations,
            agg.tool_schema_churn_events,
            agg.model_switches
        ));
    }
    if agg.total_reread_events >= 2 {
        recs.push(format!(
            "{} hot file reread(s) observed in-session; use targeted line-range reads or Footnote Code/Memory lookups instead of re-reading full files.",
            agg.total_reread_events
        ));
    }
    if measured_prefix_tokens > 8_000 || mcp_servers > 5 {
        recs.push(format!(
            "Turn-1 prefix is ~{} tokens across {} MCP server(s); run `footnote audit-prefix --probe-mcp` to trim unused tools/rules.",
            measured_prefix_tokens, mcp_servers
        ));
    }
    if handle_misses > 0 {
        recs.push(format!(
            "{} Lean handle re-retrieval miss(es) logged in `usage/lean.jsonl`; prefer targeted `--grep` on `footnote output`.",
            handle_misses
        ));
    }
    if recs.is_empty() {
        recs.push(
            "Prompt cache health looks solid; no immediate prefix or reread issues detected."
                .into(),
        );
    }
    recs.truncate(5);
    recs
}

fn format_summary(
    sessions: u64,
    turns: u64,
    hit_ratio: f64,
    cold_writes: u64,
    invalidations: u64,
    rereads: u64,
) -> String {
    if sessions == 0 {
        return "No transcripts found in window; cache diagnostics are empty.".into();
    }
    format!(
        "{sessions} session(s), {turns} turn(s): {:.1}% cache hit ratio, {cold_writes} cold-write streak(s), {invalidations} mid-session invalidation(s), {rereads} hot file reread(s).",
        hit_ratio * 100.0
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn diagnose_handles_zero_transcripts_gracefully() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();

        let out = diagnose_with_paths(&state, &[], &root, Some(&home), 7).unwrap();
        assert_eq!(out["status"], "no_transcripts");
        assert_eq!(out["sessions_scanned"], 0);
        assert_eq!(out["turns_analyzed"], 0);
        assert_eq!(out["cache_health"]["cache_hit_ratio"], 0.0);
        assert!(!out["recommendations"].as_array().unwrap().is_empty());
    }

    #[test]
    fn diagnose_detects_cold_writes_invalidations_churn_and_hot_rereads() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        let claude_proj = home.join(".claude/projects/demo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&claude_proj).unwrap();

        let today = time::OffsetDateTime::now_utc().date().to_string();
        let ts = format!("{today}T10:00:00Z");
        let lines = vec![
            // Turn 1: cold write
            json!({
                "type": "assistant",
                "timestamp": ts,
                "requestId": "r1",
                "tools": [{"name": "Read"}, {"name": "Bash"}],
                "message": {
                    "id": "m1",
                    "model": "claude-sonnet-4-6",
                    "usage": {
                        "input_tokens": 100,
                        "output_tokens": 50,
                        "cache_creation_input_tokens": 10000,
                        "cache_read_input_tokens": 0
                    },
                    "content": [{"type": "tool_use", "name": "Read", "input": {"file_path": "/repo/src/lib.rs"}}]
                }
            }),
            // Turn 2: consecutive cold write + hot reread of same file
            json!({
                "type": "assistant",
                "timestamp": ts,
                "requestId": "r2",
                "tools": [{"name": "Read"}, {"name": "Bash"}],
                "message": {
                    "id": "m2",
                    "model": "claude-sonnet-4-6",
                    "usage": {
                        "input_tokens": 120,
                        "output_tokens": 60,
                        "cache_creation_input_tokens": 10200,
                        "cache_read_input_tokens": 0
                    },
                    "content": [{"type": "tool_use", "name": "Read", "input": {"file_path": "/repo/src/lib.rs"}}]
                }
            }),
            // Turn 3: warm cache hit
            json!({
                "type": "assistant",
                "timestamp": ts,
                "requestId": "r3",
                "tools": [{"name": "Read"}, {"name": "Bash"}],
                "message": {
                    "id": "m3",
                    "model": "claude-sonnet-4-6",
                    "usage": {
                        "input_tokens": 50,
                        "output_tokens": 40,
                        "cache_creation_input_tokens": 200,
                        "cache_read_input_tokens": 10200
                    }
                }
            }),
            // Turn 4: mid-session prefix invalidation (tool schema churn + model switch + cache_read drop)
            json!({
                "type": "assistant",
                "timestamp": ts,
                "requestId": "r4",
                "tools": [{"name": "Read"}, {"name": "Bash"}, {"name": "Write"}],
                "message": {
                    "id": "m4",
                    "model": "claude-opus-4-6",
                    "usage": {
                        "input_tokens": 80,
                        "output_tokens": 30,
                        "cache_creation_input_tokens": 9000,
                        "cache_read_input_tokens": 500
                    }
                }
            }),
        ];
        let body: String = lines.into_iter().map(|l| format!("{l}\n")).collect();
        fs::write(claude_proj.join("session.jsonl"), body).unwrap();

        let source_list = vec![(
            "claude-code",
            home.join(".claude/projects"),
            crate::usage::claude_line as Parse,
        )];
        let out = diagnose_with_paths(&state, &source_list, &root, Some(&home), 7).unwrap();

        assert_eq!(out["status"], "attention_needed");
        assert_eq!(out["sessions_scanned"], 1);
        assert_eq!(out["turns_analyzed"], 4);
        assert_eq!(out["cache_health"]["unexpected_cold_writes"], 1);
        assert_eq!(out["cache_health"]["mid_session_invalidations"], 1);
        assert_eq!(out["prefix_instability"]["model_switches"], 1);
        assert_eq!(out["prefix_instability"]["tool_schema_churn_events"], 1);
        assert_eq!(out["hot_rereads"]["total_reread_events"], 1);
        assert_eq!(out["hot_rereads"]["unique_files_reread"], 1);
        assert!(
            out["compaction_rebuild"]["observed_rebuild_tokens"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert!(!out["recommendations"].as_array().unwrap().is_empty());
    }

    #[test]
    fn diagnose_supports_zstd_date_filter_and_same_length_system_drift() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        let claude_proj = home.join(".claude/projects/demo");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&claude_proj).unwrap();

        let today = time::OffsetDateTime::now_utc().date().to_string();
        let ts = format!("{today}T10:00:00Z");
        let old_ts = "2020-01-01T10:00:00Z";
        let lines = vec![
            // Out-of-window line with tool/system signals must be ignored by date filter.
            json!({
                "type": "assistant",
                "timestamp": old_ts,
                "requestId": "old",
                "tools": [{"name": "Read"}],
                "system": "old-system-prompt",
                "message": {
                    "id": "m0",
                    "model": "claude-sonnet-4-6",
                    "usage": {"input_tokens": 50, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 100}
                }
            }),
            json!({
                "type": "assistant",
                "timestamp": ts,
                "requestId": "r1",
                "tools": [{"name": "Read"}],
                "system": "Now: 10:00:00",
                "message": {
                    "id": "m1",
                    "model": "claude-sonnet-4-6",
                    "usage": {"input_tokens": 10, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 1000}
                }
            }),
            // Same-length timestamp change in system prompt must count as prompt drift.
            json!({
                "type": "assistant",
                "timestamp": ts,
                "requestId": "r2",
                "tools": [{"name": "Read"}],
                "system": "Now: 10:00:01",
                "message": {
                    "id": "m2",
                    "model": "claude-sonnet-4-6",
                    "usage": {"input_tokens": 10, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 1000}
                }
            }),
        ];
        let body: String = lines.into_iter().map(|l| format!("{l}\n")).collect();
        let compressed = zstd::encode_all(body.as_bytes(), 0).unwrap();
        fs::write(claude_proj.join("session.jsonl.zstd"), compressed).unwrap();

        let source_list = vec![(
            "claude-code",
            home.join(".claude/projects"),
            crate::usage::claude_line as Parse,
        )];
        let out = diagnose_with_paths(&state, &source_list, &root, Some(&home), 7).unwrap();
        assert_eq!(out["sessions_scanned"], 1);
        assert_eq!(out["turns_analyzed"], 2);
        assert_eq!(out["prefix_instability"]["prompt_drift_events"], 1);
        assert_eq!(out["prefix_instability"]["tool_schema_churn_events"], 0);
    }

    #[test]
    fn read_capped_line_skips_oversized_lines_without_buffering() {
        let mut data = Vec::new();
        data.extend_from_slice(b"first\n");
        data.extend(std::iter::repeat_n(b'x', 128));
        data.push(b'\n');
        data.extend_from_slice(b"last\n");

        let mut reader = std::io::BufReader::new(data.as_slice());
        let mut buf = Vec::new();
        assert!(read_capped_line(&mut reader, &mut buf, 16).unwrap());
        assert_eq!(buf, b"first");
        assert!(read_capped_line(&mut reader, &mut buf, 16).unwrap());
        assert_eq!(buf, b"last");
        assert!(!read_capped_line(&mut reader, &mut buf, 16).unwrap());
    }

    #[test]
    fn diagnose_reads_shell_handles_retrieved_and_handles_multiday_and_spaced_dates() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let home = t.path().join("home");
        let root = t.path().join("repo");
        fs::create_dir_all(state.join("usage")).unwrap();
        fs::create_dir_all(&root).unwrap();
        let claude_proj = home.join(".claude/projects/p");
        fs::create_dir_all(&claude_proj).unwrap();

        let today = time::OffsetDateTime::now_utc().date().to_string();
        let old = (time::OffsetDateTime::now_utc().date() - time::Duration::days(30)).to_string();
        // Seed lean.jsonl with a handle retrieval (`tool: "output"`).
        let lean_row = json!({
            "t": footnote_core::now_ms(),
            "tool": "output",
            "handle": "h-1234",
            "miss": true,
            "before": 0,
            "after": 200
        });
        fs::write(state.join("usage/lean.jsonl"), format!("{lean_row}\n")).unwrap();

        // Multi-day session: turn 1 was 30 days ago (outside 7d window), turn 2 is today with 99_999 cached tokens.
        let lines = [
            json!({
                "type": "assistant",
                "timestamp": format!("{old}T12:00:00Z"),
                "message": {
                    "id": "m1",
                    "model": "claude-sonnet-4-5",
                    "usage": {"input_tokens": 100, "cache_creation_input_tokens": 1000, "cache_read_input_tokens": 0}
                }
            }),
            json!({
                "type": "assistant",
                "timestamp": format!("{today}T12:00:00Z"),
                "message": {
                    "id": "m2",
                    "model": "claude-sonnet-4-5",
                    "usage": {"input_tokens": 10, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 99_999}
                }
            }),
        ];
        let body: String = lines.into_iter().map(|l| format!("{l}\n")).collect();
        fs::write(claude_proj.join("session.jsonl"), body).unwrap();

        let source_list = vec![(
            "claude-code",
            home.join(".claude/projects"),
            crate::usage::claude_line as Parse,
        )];
        let out = diagnose_with_paths(&state, &source_list, &root, Some(&home), 7).unwrap();
        assert_eq!(out["lean_telemetry"]["handle_misses"], 1);
        assert_ne!(
            out["compaction_rebuild"]["estimated_per_compaction_tokens"], 100_009,
            "mid-session turn after pre-window turn must not be treated as Turn-1 prefix"
        );
        assert!(line_date_before(
            format!(r#"{{"timestamp": "{old}T12:00:00Z"}}"#).as_bytes(),
            &today
        ));
        assert!(line_date_before(
            format!(r#"{{"created_at": "{old}T12:00:00Z"}}"#).as_bytes(),
            &today
        ));
    }

    #[test]
    fn diagnose_loads_synced_litellm_prices() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let home = t.path().join("home");
        let root = t.path().join("repo");
        let usage = state.join("usage");
        let claude_proj = home.join(".claude/projects/p");
        fs::create_dir_all(&usage).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&claude_proj).unwrap();

        let catalog = json!({
            "synced_at": "2026-12-28",
            "models": {
                "custom-diagnose-model-xyz": {
                    "input": 10.0,
                    "write_5m": 10.0,
                    "write_1h": 10.0,
                    "read": 1.0,
                    "output": 20.0
                }
            }
        });
        fs::write(usage.join("litellm_prices.json"), catalog.to_string()).unwrap();

        let today = time::OffsetDateTime::now_utc().date().to_string();
        let lines = [
            json!({
                "type": "assistant",
                "timestamp": format!("{today}T10:00:00Z"),
                "requestId": "r1",
                "message": {
                    "id": "m1",
                    "model": "custom-diagnose-model-xyz",
                    "usage": {
                        "input_tokens": 0,
                        "output_tokens": 0,
                        "cache_creation_input_tokens": 0,
                        "cache_read_input_tokens": 10_000
                    }
                }
            }),
            json!({
                "type": "assistant",
                "timestamp": format!("{today}T10:01:00Z"),
                "requestId": "r2",
                "message": {
                    "id": "m2",
                    "model": "custom-diagnose-model-xyz",
                    "usage": {
                        "input_tokens": 1_000,
                        "output_tokens": 0,
                        "cache_creation_input_tokens": 9_000,
                        "cache_read_input_tokens": 100
                    }
                }
            }),
        ];
        let body: String = lines.into_iter().map(|l| format!("{l}\n")).collect();
        fs::write(claude_proj.join("session.jsonl"), body).unwrap();

        let source_list = vec![(
            "claude-code",
            home.join(".claude/projects"),
            crate::usage::claude_line as Parse,
        )];
        let out = diagnose_with_paths(&state, &source_list, &root, Some(&home), 7).unwrap();
        assert_eq!(out["compaction_rebuild"]["observed_events"], 1);
        assert_eq!(out["compaction_rebuild"]["observed_rebuild_tokens"], 10_000);
        // (1_000 input + 9_000 write_5m) @ $10 / 1M = $0.10
        let cost = out["compaction_rebuild"]["observed_rebuild_cost_usd"]
            .as_f64()
            .unwrap();
        assert!(
            (cost - 0.1).abs() < 1e-4,
            "expected ~$0.10 rebuild cost, got {cost}"
        );
    }
}
