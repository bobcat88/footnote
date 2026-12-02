//! Host provider detection and model ladders for task-aware routing (#262, epic #261).
//!
//! The provider comes from the MCP `initialize` client name, then the process environment, then the manual setting
//! `routing.provider`. The ladder (model names, cheapest to strongest) is data: `ladders` in `routing.json` in the state
//! folder, for example `{"ladders": {"<provider>": ["<cheapest>", "<next>", "<strongest>"]}}`. No model name lives in code and
//! none ships by default, so an unset ladder is empty. [`pick`] chooses a rung (#264).
use crate::config::product_settings;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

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

/// The ordered ladder (cheapest to strongest) configured for a provider; empty when none is set.
#[must_use]
pub fn ladder(state: &Path, provider: &str) -> Vec<String> {
    let settings = product_settings(state, "routing").unwrap_or(Value::Null);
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

/// Provider and ladder for a host: client name, then `env`, then the manual `routing.provider` (`auto` means none).
#[must_use]
pub fn detect_with(
    state: &Path,
    client_name: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<Route> {
    let (provider, source) = if let Some(p) = client_name.and_then(provider_for_client) {
        (p.to_string(), Source::ClientName)
    } else if let Some(p) = provider_for_env(env) {
        (p.to_string(), Source::Env)
    } else {
        let settings = product_settings(state, "routing").unwrap_or(Value::Null);
        let manual = settings["provider"].as_str().unwrap_or("auto");
        if manual == "auto" || manual.is_empty() {
            return None;
        }
        (manual.to_string(), Source::Manual)
    };
    let ladder = ladder(state, &provider);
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
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        crate::state::ensure_private_dir(parent)?;
    }
    let line = serde_json::to_string(record)?;
    crate::state::append_line(path, &line)?;
    Ok(())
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
}
