//! Host provider detection and model ladders for task-aware routing (#262, epic #261).
//!
//! The provider comes from the MCP `initialize` client name, then the process environment, then the manual setting
//! `routing.provider`. The ladder (model names, cheapest to strongest) is data: `ladders` in `routing.json` in the state
//! folder, for example `{"ladders": {"<provider>": ["<cheapest>", "<next>", "<strongest>"]}}`. No model name lives in code and
//! none ships by default, so an unset ladder is empty. [`pick`] chooses a rung (#264).
use crate::config::product_settings;
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
};

#[derive(Deserialize)]
struct DecisionLookup<'a> {
    #[serde(borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    decision_id: Cow<'a, str>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RoutingRecord {
    Decision(DecisionRecord),
    Outcome(OutcomeRecord),
}

/// Client-name fragments (lowercase) and the provider each one means.
const HOST_NAMES: &[(&str, &str)] = &[
    ("claude", "anthropic"),
    ("codex", "openai"),
    ("gemini", "google"),
    ("antigravity", "google"),
];
/// Environment variables a host sets in its child processes, and the provider each one means.
const HOST_ENV: &[(&str, &str)] = &[
    ("CLAUDECODE", "anthropic"),
    ("CLAUDE_CODE_ENTRYPOINT", "anthropic"),
    ("CODEX_HOME", "openai"),
    ("CODEX_SANDBOX", "openai"),
    ("GEMINI_CLI", "google"),
];

/// Where the provider came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    ClientName,
    Env,
    Manual,
}

/// The detected provider and its ladder (may be empty).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub provider: String,
    pub source: Source,
    pub ladder: Vec<String>,
}

/// Provider for a client name, matched case-insensitively on name fragments.
#[must_use]
pub fn provider_for_client(name: &str) -> Option<&'static str> {
    let lower = name.to_lowercase();
    HOST_NAMES
        .iter()
        .find(|(frag, _)| lower.contains(frag))
        .map(|(_, p)| *p)
}

/// Provider for an environment, given a lookup so callers and tests need not touch the real one.
#[must_use]
pub fn provider_for_env(get: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    HOST_ENV
        .iter()
        .find(|(var, _)| get(var).is_some_and(|v| !v.is_empty()))
        .map(|(_, p)| *p)
}

fn ladder_from_settings(settings: &Value, provider: &str) -> Vec<String> {
    settings["ladders"][provider]
        .as_array()
        .map(|models| {
            models
                .iter()
                .filter_map(|m| m.as_str().map(str::trim))
                .filter(|m| !m.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The ordered ladder (cheapest to strongest) configured for a provider; empty when none is set.
#[must_use]
pub fn ladder(state: &Path, provider: &str) -> Vec<String> {
    let settings = product_settings(state, "routing").unwrap_or(Value::Null);
    ladder_from_settings(&settings, provider)
}

/// Provider and ladder for a host: client name, then `env`, then the manual `routing.provider` (`auto` means none).
#[must_use]
pub fn detect_with(
    state: &Path,
    client_name: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<Route> {
    let mut settings: Option<Value> = None;
    let (provider, source) = if let Some(p) = client_name.and_then(provider_for_client) {
        (p.to_string(), Source::ClientName)
    } else if let Some(p) = provider_for_env(env) {
        (p.to_string(), Source::Env)
    } else {
        let s = product_settings(state, "routing").unwrap_or(Value::Null);
        let manual = s["provider"].as_str().unwrap_or("auto");
        if manual == "auto" || manual.is_empty() {
            return None;
        }
        let p = manual.to_string();
        settings = Some(s);
        (p, Source::Manual)
    };
    let s = settings.unwrap_or_else(|| product_settings(state, "routing").unwrap_or(Value::Null));
    let ladder = ladder_from_settings(&s, &provider);
    Some(Route {
        provider,
        source,
        ladder,
    })
}

/// [`detect_with`] over the real process environment.
#[must_use]
pub fn detect(state: &Path, client_name: Option<&str>) -> Option<Route> {
    detect_with(state, client_name, |k| std::env::var(k).ok())
}

/// Difficulty of a task, the picker's input. Classifying a task into a tier is #263.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// Rote edits, formatting, lookups: the cheapest rung clears the bar.
    Mechanical,
    /// Well-specified implementation work: the middle of the ladder.
    Executor,
    /// Long-horizon or ambiguous work: the strongest rung.
    Reasoning,
}

/// How the host takes routing advice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Host {
    /// Footnote may choose the model.
    Steerable,
    /// The host runs its own governor (a fixed slot): advice only, never steered.
    Advisory,
}

/// What the task is, beyond its tier. Each flag raises the floor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskFlags {
    pub security: bool,
    pub destructive: bool,
    pub review: bool,
    /// A model the user chose for this task; it is used as is.
    pub pinned: Option<String>,
}

/// Inputs to [`pick`].
#[derive(Clone, Debug)]
pub struct PickRequest<'a> {
    pub route: &'a Route,
    pub tier: Tier,
    pub flags: &'a TaskFlags,
    pub host: Host,
    /// Seat (account or subscription) to run on; passed through. Choosing the least-loaded seat is #270.
    pub seat: Option<&'a str>,
}

/// The picker's answer. `model` is `None` when the host must keep its own choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    pub provider: String,
    pub model: Option<String>,
    pub seat: Option<String>,
    /// One line saying why.
    pub reason: String,
}

/// Cheapest model in the route's ladder that clears the tier bar, subject to the guardrail floors. Pure: no I/O.
///
/// Assumption: the ladder is ordered cheapest to strongest and has no price field, so rung order stands for both cost
/// and capability. The bar is a rung index over `n` rungs: `Mechanical` 0, `Executor` `n / 2`, `Reasoning` `n - 1`.
/// Security, destructive and review work never take rung 0, so their bar is at least rung 1 (with a one-rung ladder
/// that rung is all there is, and the reason says so). A pinned model wins over the ladder. An advisory host is never
/// steered, not even by a pin: `model` is `None`. An empty ladder gives `None` as well.
#[must_use]
pub fn pick(req: &PickRequest) -> Pick {
    let route = req.route;
    let done = |model: Option<String>, reason: String| Pick {
        provider: route.provider.clone(),
        model,
        seat: req.seat.map(str::to_string),
        reason,
    };
    if req.host == Host::Advisory {
        return done(
            None,
            "advisory host: it governs its own model, no override".into(),
        );
    }
    if let Some(model) = req
        .flags
        .pinned
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        return done(Some(model.to_string()), "pinned by the user".into());
    }
    let n = route.ladder.len();
    if n == 0 {
        return done(None, format!("no ladder configured for {}", route.provider));
    }
    let mut bar = match req.tier {
        Tier::Mechanical => 0,
        Tier::Executor => n / 2,
        Tier::Reasoning => n - 1,
    };
    let floors: Vec<&str> = [
        (req.flags.security, "security"),
        (req.flags.destructive, "destructive"),
        (req.flags.review, "review"),
    ]
    .iter()
    .filter_map(|(on, name)| on.then_some(*name))
    .collect();
    if !floors.is_empty() {
        bar = bar.max(1).min(n - 1);
    }
    let model = route.ladder[bar].clone();
    let reason = if floors.is_empty() {
        format!("{:?} tier: rung {} of {n}", req.tier, bar + 1)
    } else if n == 1 {
        format!("{} floor, but the ladder has one rung", floors.join("+"))
    } else {
        format!(
            "{} floor: never the cheapest, rung {} of {n}",
            floors.join("+"),
            bar + 1
        )
    };
    done(Some(model), reason)
}

/// Whether `routing.json` marks `provider` (or all routing) as `advisory_only: true`.
#[must_use]
pub fn advisory_only(state: &Path, provider: &str) -> bool {
    let settings = product_settings(state, "routing").unwrap_or(Value::Null);
    if settings["advisory_only"].as_bool() == Some(true) {
        return true;
    }
    settings["providers"][provider]["advisory_only"].as_bool() == Some(true)
}

/// One shadow-routing decision row in `routing.jsonl` (#266).
/// Never stores raw task text; only `task_sha256` and `task_len`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub kind: String,
    pub decision_id: String,
    pub ts_ms: u64,
    pub session: Option<String>,
    pub client: Option<String>,
    pub task_sha256: String,
    pub task_len: usize,
    pub provider: Option<String>,
    pub provider_source: Option<Source>,
    pub tier: Tier,
    pub floor: bool,
    pub advisory: bool,
    pub chosen_model: Option<String>,
    pub used_model: Option<String>,
    pub seat: Option<String>,
    pub reason: String,
    pub shadow: bool,
}

pub fn new_decision_id() -> Result<String> {
    crate::state::random_hex(8)
}

pub fn append_decision(path: &Path, record: &DecisionRecord) -> Result<()> {
    crate::state::append_record(path, record)
}

/// Trust-ordered signal explaining how an outcome's `resolved` status was determined (#267).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedSignal {
    TestsGreen,
    BuildGreen,
    NoReprompt,
    NoEscalation,
    TestsFailed,
    BuildFailed,
    Escalated,
    Reprompted,
}

/// Confidence level of an outcome signal (#267).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    High,
    Low,
}

/// Inputs used to derive [`OutcomeSignal`] in trust order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignalInputs {
    pub tests_passed: Option<bool>,
    pub build_passed: Option<bool>,
    pub user_reprompted: Option<bool>,
    pub escalated: bool,
}

/// Resolved status and its provenance signal/confidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeSignal {
    pub resolved: bool,
    pub signal: ResolvedSignal,
    pub confidence: Confidence,
    pub low_confidence: bool,
}

/// Derive [`OutcomeSignal`] in trust order: tests > build > escalation/reprompt.
/// Classes without a test or build signal are always marked low confidence.
#[must_use]
pub fn resolve_outcome(inputs: &SignalInputs) -> OutcomeSignal {
    if let Some(passed) = inputs.tests_passed {
        return OutcomeSignal {
            resolved: passed,
            signal: if passed {
                ResolvedSignal::TestsGreen
            } else {
                ResolvedSignal::TestsFailed
            },
            confidence: Confidence::High,
            low_confidence: false,
        };
    }
    if let Some(passed) = inputs.build_passed {
        return OutcomeSignal {
            resolved: passed,
            signal: if passed {
                ResolvedSignal::BuildGreen
            } else {
                ResolvedSignal::BuildFailed
            },
            confidence: Confidence::High,
            low_confidence: false,
        };
    }
    let (resolved, signal) = if inputs.escalated {
        (false, ResolvedSignal::Escalated)
    } else if inputs.user_reprompted == Some(true) {
        (false, ResolvedSignal::Reprompted)
    } else if inputs.user_reprompted == Some(false) {
        (true, ResolvedSignal::NoReprompt)
    } else {
        (true, ResolvedSignal::NoEscalation)
    };
    OutcomeSignal {
        resolved,
        signal,
        confidence: Confidence::Low,
        low_confidence: true,
    }
}

/// Billed cost and token usage reported by the host/provider. Never estimated or synthesized.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BilledCost {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_burn: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_unit: Option<String>,
}

impl BilledCost {
    /// Validate billed cost and quota fields without synthesizing or estimating values.
    pub fn validate(&self) -> Result<()> {
        if let Some(c) = self.billed_cost_usd {
            ensure!(
                c.is_finite() && c >= 0.0,
                "billed_cost_usd must be finite and non-negative"
            );
        }
        if let Some(q) = self.quota_burn {
            ensure!(
                q.is_finite() && q >= 0.0,
                "quota_burn must be finite and non-negative"
            );
        }
        if let Some(unit) = self.quota_unit.as_deref() {
            let trimmed = unit.trim();
            ensure!(
                !trimmed.is_empty() && trimmed.chars().count() <= 64,
                "quota_unit must be non-empty and at most 64 characters"
            );
        }
        Ok(())
    }
}

/// Outcome log record linked to a [`DecisionRecord`] by `decision_id` (#267).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutcomeRecord {
    pub kind: String,
    pub decision_id: String,
    pub ts_ms: u64,
    pub model_used: Option<String>,
    pub task_class: Option<String>,
    pub turns: u32,
    pub retries: u32,
    pub escalations: u32,
    pub escalated_to: Option<String>,
    pub billed: BilledCost,
    pub cost_source: String,
    pub resolved: bool,
    pub signal: ResolvedSignal,
    pub confidence: Confidence,
    pub low_confidence: bool,
}

/// Return `true` if `path` contains a `"decision"` record with `decision_id`.
pub fn decision_exists(path: &Path, decision_id: &str) -> Result<bool> {
    crate::no_links(path)?;
    if !path.exists() {
        return Ok(false);
    }
    let mut file = File::open(path)?;
    file.lock_shared()?;
    decision_exists_locked(&mut file, decision_id)
}

fn decision_exists_locked(file: &mut File, decision_id: &str) -> Result<bool> {
    const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
    let mut pos = file.metadata()?.len();
    let mut reversed_line = Vec::new();
    let mut oversized = false;
    let mut window = [0_u8; 8192];
    while pos > 0 {
        let start = pos.saturating_sub(window.len() as u64);
        let len = (pos - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut window[..len])?;
        for &byte in window[..len].iter().rev() {
            if byte == b'\n' {
                if !oversized {
                    reversed_line.reverse();
                    if matches_lookup(&reversed_line, decision_id) {
                        return Ok(true);
                    }
                }
                reversed_line.clear();
                oversized = false;
            } else if !oversized {
                if reversed_line.len() >= MAX_LINE_BYTES {
                    oversized = true;
                    reversed_line.clear();
                } else {
                    reversed_line.push(byte);
                }
            }
        }
        pos = start;
    }
    if oversized {
        return Ok(false);
    }
    reversed_line.reverse();
    Ok(matches_lookup(&reversed_line, decision_id))
}

fn matches_lookup(line: &[u8], decision_id: &str) -> bool {
    // A record carrying this id has it verbatim in the line (writers use serde_json, which escapes no plain id
    // character), so a line without the id bytes is rejected before the UTF-8 check and the JSON parse.
    if !decision_id.is_empty()
        && decision_id
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
        && !contains_bytes(line, decision_id.as_bytes())
    {
        return false;
    }
    let Ok(line) = std::str::from_utf8(line) else {
        return false;
    };
    serde_json::from_str::<DecisionLookup<'_>>(line)
        .ok()
        .is_some_and(|v| v.kind == "decision" && v.decision_id == decision_id)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some(&first) = needle.first() else {
        return true;
    };
    let mut rest = haystack;
    while let Some(at) = rest.iter().position(|&b| b == first) {
        rest = &rest[at..];
        if rest.starts_with(needle) {
            return true;
        }
        rest = &rest[1..];
    }
    false
}

/// Append an [`OutcomeRecord`] to `path`, failing closed if `decision_id` is not present.
pub fn append_outcome(path: &Path, record: &OutcomeRecord) -> Result<()> {
    ensure!(
        !record.decision_id.trim().is_empty(),
        "decision_id must not be empty"
    );
    ensure!(
        record.kind == "outcome",
        "outcome record kind must be 'outcome'"
    );
    ensure!(
        record.cost_source == "billed",
        "outcome record cost_source must be 'billed'"
    );
    record.billed.validate()?;
    crate::no_links(path)?;
    let mut file = match OpenOptions::new().read(true).append(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!(
                "unknown decision_id `{}`; no matching decision in routing log",
                record.decision_id
            )
        }
        Err(err) => return Err(err.into()),
    };
    file.lock()?;
    if !decision_exists_locked(&mut file, &record.decision_id)? {
        bail!(
            "unknown decision_id `{}`; no matching decision in routing log",
            record.decision_id
        );
    }
    crate::state::append_record_locked(&mut file, record)
}

/// Read `routing.jsonl` and join each [`DecisionRecord`] with its linked [`OutcomeRecord`]s.
pub fn read_linked_outcomes(path: &Path) -> Result<Vec<(DecisionRecord, Vec<OutcomeRecord>)>> {
    crate::no_links(path)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = File::open(path)?;
    file.lock_shared()?;
    const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
    let mut reader = BufReader::new(file);
    let mut decisions: Vec<DecisionRecord> = Vec::new();
    let mut outcomes: HashMap<String, Vec<OutcomeRecord>> = HashMap::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = (&mut reader)
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.len() > MAX_LINE_BYTES {
            if !buf.ends_with(b"\n") {
                crate::state::discard_until_newline(&mut reader)?;
            }
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<RoutingRecord>(trimmed) else {
            continue;
        };
        match record {
            RoutingRecord::Decision(d) if d.kind == "decision" => decisions.push(d),
            RoutingRecord::Outcome(o) if o.kind == "outcome" => {
                outcomes.entry(o.decision_id.clone()).or_default().push(o);
            }
            _ => {}
        }
    }
    let mut joined = Vec::with_capacity(decisions.len());
    for d in decisions {
        let matched = outcomes.get(&d.decision_id).cloned().unwrap_or_default();
        joined.push((d, matched));
    }
    Ok(joined)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn state_with(json: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("routing.json"), json).unwrap();
        dir
    }

    #[test]
    fn routing_detect_known_client_name() {
        let dir = state_with(r#"{"ladders": {"anthropic": ["m1", "m2"]}}"#);
        let r = detect_with(dir.path(), Some("Claude-Code"), no_env).unwrap();
        assert_eq!(r.provider, "anthropic");
        assert_eq!(r.source, Source::ClientName);
        assert_eq!(r.ladder, ["m1", "m2"]);
        let r = detect_with(dir.path(), Some("codex-mcp-client"), no_env).unwrap();
        assert_eq!((r.provider.as_str(), r.ladder.len()), ("openai", 0));
    }

    #[test]
    fn routing_detect_env_fallback() {
        let dir = state_with("{}");
        let env = |k: &str| (k == "CODEX_HOME").then(|| "/x".to_string());
        let r = detect_with(dir.path(), Some("mystery"), env).unwrap();
        assert_eq!((r.provider.as_str(), r.source), ("openai", Source::Env));
        // A known client name wins over the environment.
        let r = detect_with(dir.path(), Some("gemini-cli"), env).unwrap();
        assert_eq!(r.provider, "google");
    }

    #[test]
    fn routing_detect_unknown_host_uses_manual_setting() {
        let dir = state_with(r#"{"provider": "google", "ladders": {"google": ["a"]}}"#);
        let r = detect_with(dir.path(), Some("mystery"), no_env).unwrap();
        assert_eq!((r.provider.as_str(), r.source), ("google", Source::Manual));
        assert_eq!(r.ladder, ["a"]);
        let auto = state_with(r#"{"provider": "auto"}"#);
        assert!(detect_with(auto.path(), None, no_env).is_none());
        let empty = tempfile::tempdir().unwrap();
        assert!(detect_with(empty.path(), None, no_env).is_none());
    }

    #[test]
    fn routing_detect_ladder_read_from_config() {
        let dir = state_with(r#"{"ladders": {"openai": ["lo", " ", 3, "hi"]}}"#);
        assert_eq!(ladder(dir.path(), "openai"), ["lo", "hi"]);
        assert!(ladder(dir.path(), "anthropic").is_empty());
        let bad = state_with("not json");
        assert!(ladder(bad.path(), "openai").is_empty());
    }

    fn route(ladder: &[&str]) -> Route {
        Route {
            provider: "p".into(),
            source: Source::Manual,
            ladder: ladder.iter().map(|m| (*m).to_string()).collect(),
        }
    }

    fn run(r: &Route, tier: Tier, flags: &TaskFlags, host: Host) -> Pick {
        pick(&PickRequest {
            route: r,
            tier,
            flags,
            host,
            seat: Some("s1"),
        })
    }

    #[test]
    fn routing_pick_cheapest_that_clears_the_bar() {
        let r = route(&["lo", "mid", "hi"]);
        let f = TaskFlags::default();
        let m = |t| run(&r, t, &f, Host::Steerable).model.unwrap();
        assert_eq!(m(Tier::Mechanical), "lo");
        assert_eq!(m(Tier::Executor), "mid");
        assert_eq!(m(Tier::Reasoning), "hi");
        let p = run(&r, Tier::Mechanical, &f, Host::Steerable);
        assert_eq!((p.provider.as_str(), p.seat.as_deref()), ("p", Some("s1")));
        assert!(!p.reason.contains('\n'));
    }

    #[test]
    fn routing_pick_security_never_cheapest() {
        let r = route(&["lo", "mid", "hi"]);
        let f = TaskFlags {
            security: true,
            ..TaskFlags::default()
        };
        assert_eq!(
            run(&r, Tier::Mechanical, &f, Host::Steerable)
                .model
                .unwrap(),
            "mid"
        );
    }

    #[test]
    fn routing_pick_destructive_never_cheapest() {
        let r = route(&["lo", "mid", "hi"]);
        let f = TaskFlags {
            destructive: true,
            ..TaskFlags::default()
        };
        assert_eq!(
            run(&r, Tier::Mechanical, &f, Host::Steerable)
                .model
                .unwrap(),
            "mid"
        );
    }

    #[test]
    fn routing_pick_review_never_cheapest() {
        let r = route(&["lo", "mid", "hi"]);
        let f = TaskFlags {
            review: true,
            ..TaskFlags::default()
        };
        let p = run(&r, Tier::Mechanical, &f, Host::Steerable);
        assert_eq!(p.model.unwrap(), "mid");
        assert!(p.reason.contains("review"));
        // A tier above the floor is not lowered by it.
        assert_eq!(
            run(&r, Tier::Reasoning, &f, Host::Steerable).model.unwrap(),
            "hi"
        );
    }

    #[test]
    fn routing_pick_pinned_uses_the_pinned_model() {
        let r = route(&["lo", "mid", "hi"]);
        let f = TaskFlags {
            pinned: Some("mine".into()),
            ..TaskFlags::default()
        };
        let p = run(&r, Tier::Mechanical, &f, Host::Steerable);
        assert_eq!(p.model.as_deref(), Some("mine"));
    }

    #[test]
    fn routing_pick_advisory_host_is_never_steered() {
        let r = route(&["lo", "mid", "hi"]);
        let f = TaskFlags {
            pinned: Some("mine".into()),
            security: true,
            ..TaskFlags::default()
        };
        for tier in [Tier::Mechanical, Tier::Executor, Tier::Reasoning] {
            let p = run(&r, tier, &f, Host::Advisory);
            assert_eq!(p.model, None);
            assert!(p.reason.contains("advisory"));
        }
    }

    #[test]
    fn routing_pick_empty_ladder_gives_no_override() {
        let p = run(
            &route(&[]),
            Tier::Reasoning,
            &TaskFlags::default(),
            Host::Steerable,
        );
        assert_eq!(p.model, None);
    }

    #[test]
    fn routing_decision_record_roundtrips_and_appends() {
        let tmp = tempfile::tempdir().unwrap();
        let path = crate::state::routing_log_path_in(tmp.path());
        let id = new_decision_id().unwrap();
        assert_eq!(id.len(), 16);
        let rec = DecisionRecord {
            kind: "decision".into(),
            decision_id: id,
            ts_ms: 1_700_000_000_000,
            session: Some("sess-1".into()),
            client: Some("claude-code".into()),
            task_sha256: "abc".into(),
            task_len: 12,
            provider: Some("anthropic".into()),
            provider_source: Some(Source::ClientName),
            tier: Tier::Mechanical,
            floor: false,
            advisory: false,
            chosen_model: Some("claude-haiku-4-5".into()),
            used_model: Some("claude-sonnet-4-5".into()),
            seat: Some("work".into()),
            reason: "Mechanical tier: rung 1 of 3".into(),
            shadow: true,
        };
        append_decision(&path, &rec).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: DecisionRecord = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(parsed, rec);
        assert!(raw.contains("\"tier\":\"mechanical\""));
        assert!(raw.contains("\"provider_source\":\"clientname\""));
    }

    #[test]
    fn routing_outcome_signal_trust_order_and_low_confidence() {
        let s1 = resolve_outcome(&SignalInputs {
            tests_passed: Some(true),
            build_passed: Some(false),
            user_reprompted: Some(true),
            escalated: true,
        });
        assert_eq!(
            s1,
            OutcomeSignal {
                resolved: true,
                signal: ResolvedSignal::TestsGreen,
                confidence: Confidence::High,
                low_confidence: false,
            }
        );

        let s2 = resolve_outcome(&SignalInputs {
            tests_passed: Some(false),
            build_passed: Some(true),
            user_reprompted: Some(false),
            escalated: false,
        });
        assert_eq!(
            s2,
            OutcomeSignal {
                resolved: false,
                signal: ResolvedSignal::TestsFailed,
                confidence: Confidence::High,
                low_confidence: false,
            }
        );

        let s3 = resolve_outcome(&SignalInputs {
            tests_passed: None,
            build_passed: Some(true),
            user_reprompted: Some(true),
            escalated: true,
        });
        assert_eq!(
            s3,
            OutcomeSignal {
                resolved: true,
                signal: ResolvedSignal::BuildGreen,
                confidence: Confidence::High,
                low_confidence: false,
            }
        );

        let s4 = resolve_outcome(&SignalInputs {
            tests_passed: None,
            build_passed: Some(false),
            user_reprompted: Some(false),
            escalated: false,
        });
        assert_eq!(
            s4,
            OutcomeSignal {
                resolved: false,
                signal: ResolvedSignal::BuildFailed,
                confidence: Confidence::High,
                low_confidence: false,
            }
        );

        let s5 = resolve_outcome(&SignalInputs {
            tests_passed: None,
            build_passed: None,
            user_reprompted: Some(false),
            escalated: true,
        });
        assert_eq!(
            s5,
            OutcomeSignal {
                resolved: false,
                signal: ResolvedSignal::Escalated,
                confidence: Confidence::Low,
                low_confidence: true,
            }
        );

        let s6 = resolve_outcome(&SignalInputs {
            tests_passed: None,
            build_passed: None,
            user_reprompted: Some(true),
            escalated: false,
        });
        assert_eq!(
            s6,
            OutcomeSignal {
                resolved: false,
                signal: ResolvedSignal::Reprompted,
                confidence: Confidence::Low,
                low_confidence: true,
            }
        );

        let s7 = resolve_outcome(&SignalInputs {
            tests_passed: None,
            build_passed: None,
            user_reprompted: Some(false),
            escalated: false,
        });
        assert_eq!(
            s7,
            OutcomeSignal {
                resolved: true,
                signal: ResolvedSignal::NoReprompt,
                confidence: Confidence::Low,
                low_confidence: true,
            }
        );

        let s8 = resolve_outcome(&SignalInputs::default());
        assert_eq!(
            s8,
            OutcomeSignal {
                resolved: true,
                signal: ResolvedSignal::NoEscalation,
                confidence: Confidence::Low,
                low_confidence: true,
            }
        );
    }

    #[test]
    fn routing_outcome_billed_cost_validation() {
        let valid = BilledCost {
            billed_cost_usd: Some(0.042),
            billed_input_tokens: Some(1200),
            billed_output_tokens: Some(350),
            billed_cache_read_tokens: Some(500),
            billed_cache_write_tokens: Some(100),
            quota_burn: Some(1.5),
            quota_unit: Some("credits".into()),
        };
        assert!(valid.validate().is_ok());

        // Tokens alone never synthesize billed_cost_usd.
        let tokens_only = BilledCost {
            billed_input_tokens: Some(1000),
            billed_output_tokens: Some(500),
            ..Default::default()
        };
        assert!(tokens_only.validate().is_ok());
        assert_eq!(tokens_only.billed_cost_usd, None);

        let neg_cost = BilledCost {
            billed_cost_usd: Some(-0.01),
            ..Default::default()
        };
        assert!(neg_cost.validate().is_err());

        let nan_cost = BilledCost {
            billed_cost_usd: Some(f64::NAN),
            ..Default::default()
        };
        assert!(nan_cost.validate().is_err());

        let neg_quota = BilledCost {
            quota_burn: Some(-1.0),
            ..Default::default()
        };
        assert!(neg_quota.validate().is_err());

        let empty_unit = BilledCost {
            quota_unit: Some("   ".into()),
            ..Default::default()
        };
        assert!(empty_unit.validate().is_err());
    }

    #[test]
    fn routing_outcome_links_to_decision_and_fails_on_unknown_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        let id = new_decision_id().unwrap();
        let rec = DecisionRecord {
            kind: "decision".into(),
            decision_id: id.clone(),
            ts_ms: 1_700_000_000_000,
            session: Some("s1".into()),
            client: Some("claude-code".into()),
            task_sha256: "abc".into(),
            task_len: 10,
            provider: Some("anthropic".into()),
            provider_source: Some(Source::ClientName),
            tier: Tier::Mechanical,
            floor: false,
            advisory: false,
            chosen_model: Some("claude-haiku-4-5".into()),
            used_model: None,
            seat: Some("work".into()),
            reason: "Mechanical tier".into(),
            shadow: true,
        };
        append_decision(&path, &rec).unwrap();

        let unknown = OutcomeRecord {
            kind: "outcome".into(),
            decision_id: "unknown-id".into(),
            ts_ms: 1_700_000_001_000,
            model_used: Some("claude-haiku-4-5".into()),
            task_class: Some("mechanical".into()),
            turns: 1,
            retries: 0,
            escalations: 0,
            escalated_to: None,
            billed: BilledCost::default(),
            cost_source: "billed".into(),
            resolved: true,
            signal: ResolvedSignal::TestsGreen,
            confidence: Confidence::High,
            low_confidence: false,
        };
        assert!(append_outcome(&path, &unknown).is_err());

        let retry_outcome = OutcomeRecord {
            decision_id: id.clone(),
            turns: 1,
            retries: 1,
            resolved: false,
            signal: ResolvedSignal::TestsFailed,
            confidence: Confidence::High,
            low_confidence: false,
            ..unknown.clone()
        };
        let resolved_outcome = OutcomeRecord {
            decision_id: id.clone(),
            ts_ms: 1_700_000_002_000,
            turns: 2,
            retries: 1,
            billed: BilledCost {
                billed_cost_usd: Some(0.015),
                ..Default::default()
            },
            resolved: true,
            signal: ResolvedSignal::TestsGreen,
            confidence: Confidence::High,
            low_confidence: false,
            ..unknown
        };
        let missing = path.with_file_name("missing.jsonl");
        assert!(append_outcome(&missing, &retry_outcome).is_err());
        assert!(!missing.exists());

        append_outcome(&path, &retry_outcome).unwrap();
        append_outcome(&path, &resolved_outcome).unwrap();

        let linked = read_linked_outcomes(&path).unwrap();
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].0.decision_id, id);
        assert_eq!(linked[0].1.len(), 2);
        assert_eq!(linked[0].1[0], retry_outcome);
        assert_eq!(linked[0].1[1], resolved_outcome);
        append_decision(&path, &rec).unwrap();
        let linked = read_linked_outcomes(&path).unwrap();
        assert_eq!(linked.len(), 2);
        assert!(linked.iter().all(|(_, outcomes)| outcomes.len() == 2));
    }

    #[test]
    fn routing_decision_exists_scans_large_tail_across_utf8_window_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        let target = r#"{"kind":"decision","decision_id":"tail"}"#;
        let mut prefix = r#"{"kind":"other","pad":""#.to_string();
        prefix.push_str(&"a".repeat(128));
        let utf8_start = prefix.len();
        prefix.push('é');
        prefix.push_str(r#""}"#);
        prefix.push('\n');
        prefix.push_str(&"x\n".repeat(32_000));
        let remaining_mod = (prefix.len() - (utf8_start + 1) + target.len() + 2) % 8192;
        prefix.push_str(&"p".repeat((8192 - remaining_mod) % 8192));
        prefix.push('\n');
        prefix.push_str(target);
        prefix.push('\n');
        assert!(prefix.len() > 64 * 1024);
        assert_eq!((prefix.len() - (utf8_start + 1)) % 8192, 0);
        std::fs::write(&path, prefix).unwrap();

        assert!(decision_exists(&path, "tail").unwrap());
        assert!(!decision_exists(&path, "missing").unwrap());
    }

    #[test]
    fn detect_with_manual_provider_and_ladder() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        std::fs::write(
            state.join("routing.json"),
            r#"{"provider": "anthropic", "ladders": {"anthropic": ["haiku", "sonnet", "opus"]}}"#,
        )
        .unwrap();

        let route = detect_with(state, None, |_| None).expect("manual route");
        assert_eq!(route.provider, "anthropic");
        assert_eq!(route.source, Source::Manual);
        assert_eq!(route.ladder, vec!["haiku", "sonnet", "opus"]);
    }

    #[test]
    fn decision_exists_and_read_linked_outcomes_skip_overlong_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&path).unwrap();
            let overlong = format!(
                "{{\"kind\":\"decision\",\"decision_id\":\"overlong\",\"pad\":\"{}\"}}\n",
                "a".repeat(4 * 1024 * 1024 + 64)
            );
            f.write_all(overlong.as_bytes()).unwrap();
            let d = DecisionRecord {
                kind: "decision".into(),
                decision_id: "d-ok".into(),
                ts_ms: 1,
                session: None,
                client: None,
                task_sha256: "00".into(),
                task_len: 1,
                provider: None,
                provider_source: None,
                tier: Tier::Executor,
                floor: false,
                advisory: false,
                chosen_model: None,
                used_model: None,
                seat: None,
                reason: "test".into(),
                shadow: false,
            };
            f.write_all(serde_json::to_string(&d).unwrap().as_bytes())
                .unwrap();
            f.write_all(b"\n").unwrap();
        }
        assert!(!decision_exists(&path, "overlong").unwrap());
        assert!(decision_exists(&path, "d-ok").unwrap());
        let linked = read_linked_outcomes(&path).unwrap();
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].0.decision_id, "d-ok");
    }

    #[test]
    fn decision_lookup_skips_parse_for_lines_without_the_id() {
        assert!(contains_bytes(b"abc", b""));
        assert!(contains_bytes(b"xxabcxx", b"abc"));
        assert!(contains_bytes(b"aabc", b"abc"));
        assert!(!contains_bytes(b"ab", b"abc"));
        assert!(!contains_bytes(b"", b"a"));
        let line = br#"{"kind":"decision","decision_id":"d-abc12"}"#;
        assert!(matches_lookup(line, "d-abc12"));
        assert!(!matches_lookup(line, "d-abc1"));
        assert!(!matches_lookup(line, "d-zzz"));
        // an id with characters JSON may escape is never pre-filtered
        let escaped = br#"{"kind":"decision","decision_id":"a\"b"}"#;
        assert!(matches_lookup(escaped, "a\"b"));
    }
}
