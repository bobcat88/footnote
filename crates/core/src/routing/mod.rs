//! Host provider detection and model ladders for task-aware routing (#262, epic #261).
//!
//! The provider comes from the MCP `initialize` client name, then the process environment, then the manual setting
//! `routing.provider`. The ladder (model names, cheapest to strongest) is data: `ladders` in `routing.json` in the state
//! folder, for example `{"ladders": {"<provider>": ["<cheapest>", "<next>", "<strongest>"]}}`. No model name lives in code and
//! none ships by default, so an unset ladder is empty. [`pick`] chooses a rung (#264). `Tier`, detection precedence and
//! `pick` are owned by `footnote-fellowship` (#415) and re-exported here.
//!
//! # The routing log is bounded (#469)
//!
//! `routing.jsonl` holds decision and outcome records, one JSON object per line. It keeps two generations: the
//! live `routing.jsonl` and one backup, `routing.jsonl.1`. An append that finds the live file at
//! [`MAX_LOG_BYTES`] (16 MiB) or more first renames it to `routing.jsonl.1`, replacing the previous backup, and
//! then starts a new live file. Each file stays under `MAX_LOG_BYTES` plus one record, and records older than
//! the backup are dropped.
//!
//! Every reader sees both generations. [`decision_exists`] and [`append_outcome`] search the live file and then
//! the backup, newest line first, so an outcome that arrives after a rotation still finds its decision.
//! [`read_linked_outcomes`] reads the backup and then the live file, oldest first, and joins outcomes to
//! decisions across the two. Once a second rotation has dropped a decision, a new outcome for it is refused as
//! unknown, and an outcome already written stays in the log unjoined.
//!
//! All of this runs under `routing.jsonl.lock`, a lock file that is never renamed: shared for readers, exclusive
//! for appends and the rotation. The two data files are opened only while that lock is held and closed before
//! it is released, so no Footnote process has either file open during the rename. On Windows a program outside
//! Footnote can still block the rename; the append then goes ahead and the next append tries again. Links are
//! refused for all three paths, and every reader skips a line longer than 4 MiB.
use crate::config::product_settings_arc;
use anyhow::Result;
pub use footnote_fellowship::routing_classify::{
    self, DetailedClassification, TaskShape, classify_text, classify_with_shape,
};
pub use footnote_fellowship::routing_estimator::{
    self, Basis, Decision, Estimator, PairStats, pick_with_estimator,
};
pub use footnote_fellowship::routing_explore::{
    self, ExploreBudget, ExploreConfig, ExploreDecision, ExploreState, ExploreTaskContext,
    pick_with_exploration,
};
pub use footnote_fellowship::{
    Classification, Host, Ladders, Pick, PickRequest, Route, Source, TaskFlags, Tier, classify,
    pick,
};
use serde_json::Value;
use std::{borrow::Cow, path::Path};

mod estimator;
mod log;
mod records;
#[cfg(test)]
mod tests;

#[expect(deprecated, reason = "public until the next breaking release")]
pub use estimator::estimator_samples;
pub use estimator::read_estimator;
pub use log::{
    MAX_LOG_BYTES, append_decision, append_outcome, decision_exists, read_linked_outcomes,
};
pub use records::{
    BilledCost, Confidence, DecisionRecord, OutcomeRecord, OutcomeSignal, ResolvedSignal,
    SignalInputs, new_decision_id, resolve_outcome,
};

/// Environment variables a host sets in its child processes, and the provider each one means.
const HOST_ENV: &[(&str, &str)] = &[
    ("CLAUDECODE", "anthropic"),
    ("CLAUDE_CODE_ENTRYPOINT", "anthropic"),
    ("CODEX_HOME", "openai"),
    ("CODEX_SANDBOX", "openai"),
    ("GEMINI_CLI", "google"),
];

/// The provider a host's environment names.
#[must_use]
pub fn provider_for_env(get: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    HOST_ENV
        .iter()
        .find(|(var, _)| get(var).is_some_and(|v| !v.is_empty()))
        .map(|(_, p)| *p)
}

fn normalize_provider(provider: &str) -> Cow<'_, str> {
    let trimmed = provider.trim();
    if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(trimmed.to_ascii_lowercase())
    } else {
        Cow::Borrowed(trimmed)
    }
}

fn routing_settings_from(
    policy: Result<impl std::borrow::Borrow<serde_json::Map<String, Value>>>,
    settings: impl FnOnce() -> Result<std::sync::Arc<Value>>,
) -> Result<std::sync::Arc<Value>> {
    let policy = policy?;
    match settings() {
        Ok(s) => Ok(s),
        // Preserve policy-locked `routing.*` values (e.g. `routing.provider`, `routing.ladders`)
        // when only the user's `routing.json` fails to load; policy errors already returned above.
        Err(_) => {
            let mut forced = serde_json::Map::new();
            crate::config::overlay_policy(&mut forced, policy.borrow(), "routing");
            Ok(std::sync::Arc::new(Value::Object(forced)))
        }
    }
}

fn ladder_from_settings(settings: &Value, provider: &str) -> Vec<String> {
    let provider = normalize_provider(provider);
    settings["ladders"][provider.as_ref()]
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

fn ladder_from(
    policy: Result<impl std::borrow::Borrow<serde_json::Map<String, Value>>>,
    settings: impl FnOnce() -> Result<std::sync::Arc<Value>>,
    provider: &str,
) -> Vec<String> {
    let Ok(settings) = routing_settings_from(policy, settings) else {
        return Vec::new();
    };
    ladder_from_settings(&settings, provider)
}

/// The ordered ladder (cheapest to strongest) configured for a provider; empty when none is set.
#[must_use]
pub fn ladder(state: &Path, provider: &str) -> Vec<String> {
    ladder_from(
        crate::config::policy_arc(),
        || product_settings_arc(state, "routing"),
        provider,
    )
}

fn estimator_shadow_enabled_from(
    policy: Result<impl std::borrow::Borrow<serde_json::Map<String, Value>>>,
    env: Option<&str>,
    user: impl FnOnce() -> bool,
) -> bool {
    let env = env.map(str::trim).and_then(|raw| {
        if raw == "1" || raw.eq_ignore_ascii_case("true") {
            Some(true)
        } else if raw == "0" || raw.eq_ignore_ascii_case("false") {
            Some(false)
        } else {
            None
        }
    });
    crate::config::policy_env_user_switch(policy, "routing.estimator_shadow", env, user)
}

/// Whether `footnote_route` should evaluate the Layer 2 cost-per-resolved-task estimator in shadow mode (#268)
/// and log `would_switch_to` without changing the active pick. Opt-in: defaults to `false`.
/// Precedence: company policy lock on `routing.estimator_shadow` (failing closed to `false` on error), then
/// `FOOTNOTE_ROUTING_ESTIMATOR_SHADOW` env (`1`/`true` or `0`/`false`), then `routing.json`'s
/// `estimator_shadow` boolean.
#[must_use]
pub fn estimator_shadow_enabled(
    state: Option<&Path>,
    env: impl Fn(&str) -> Option<String>,
) -> bool {
    estimator_shadow_enabled_from(
        crate::config::policy_arc(),
        env("FOOTNOTE_ROUTING_ESTIMATOR_SHADOW").as_deref(),
        || {
            state
                .and_then(|s| product_settings_arc(s, "routing").ok())
                .and_then(|v| v["estimator_shadow"].as_bool())
                .unwrap_or(false)
        },
    )
}

fn detect_with_from(
    policy: Result<impl std::borrow::Borrow<serde_json::Map<String, Value>>>,
    settings: impl FnOnce() -> Result<std::sync::Arc<Value>>,
    client_name: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<Route> {
    let settings = routing_settings_from(policy, settings).ok()?;
    let manual = settings["provider"].as_str().map(normalize_provider);
    let detected =
        Ladders::shared().detect(client_name, || provider_for_env(env), manual.as_deref())?;
    let provider = normalize_provider(&detected.provider).into_owned();
    let ladder = ladder_from_settings(&settings, &provider);
    Some(Route {
        provider,
        source: detected.source,
        ladder,
    })
}

/// Provider and ladder for a host: client name, then `env`, then the manual `routing.provider` (`auto` means none).
/// The precedence lives in [`Ladders::detect`]; this adds the ladder from `routing.json`.
#[must_use]
pub fn detect_with(
    state: &Path,
    client_name: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<Route> {
    detect_with_from(
        crate::config::policy_arc(),
        || product_settings_arc(state, "routing"),
        client_name,
        env,
    )
}

/// The route for a `footnote_route` call, with the built-in ladder where the user set none. An `explicit` provider (the
/// tool's `provider` argument) wins over detection. Without a `state` folder only the client name is used.
#[must_use]
pub fn resolve_route(
    state: Option<&Path>,
    client_name: Option<&str>,
    explicit: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<Route> {
    let ladders = Ladders::shared();
    let mut route = if let Some(provider) = explicit {
        let provider = normalize_provider(provider).into_owned();
        Route {
            ladder: state.map(|s| ladder(s, &provider)).unwrap_or_default(),
            provider,
            source: Source::Manual,
        }
    } else if let Some(s) = state {
        detect_with(s, client_name, env)?
    } else {
        let d = ladders.detect(client_name, || None, None)?;
        Route {
            provider: d.provider,
            source: d.source,
            ladder: Vec::new(),
        }
    };
    if route.ladder.is_empty()
        && let Some(l) = ladders.get(&route.provider)
    {
        route.ladder = l.rungs();
    }
    Some(route)
}

/// How the host takes routing advice: built-in `advisory_only` ladders, or `routing.json` ([`advisory_only`]).
#[must_use]
pub fn host_for(state: Option<&Path>, provider: &str) -> Host {
    let provider = normalize_provider(provider);
    let builtin = Ladders::shared()
        .get(provider.as_ref())
        .is_some_and(|l| l.advisory_only);
    if builtin || state.is_some_and(|s| advisory_only(s, provider.as_ref())) {
        Host::Advisory
    } else {
        Host::Steerable
    }
}

/// [`detect_with`] over the real process environment.
#[must_use]
pub fn detect(state: &Path, client_name: Option<&str>) -> Option<Route> {
    detect_with(state, client_name, |k| std::env::var(k).ok())
}

fn advisory_only_from(
    policy: Result<impl std::borrow::Borrow<serde_json::Map<String, Value>>>,
    settings: impl FnOnce() -> Result<std::sync::Arc<Value>>,
    provider: &str,
) -> bool {
    let Ok(policy) = policy else {
        return true;
    };
    if policy
        .borrow()
        .get("routing.advisory_only")
        .and_then(|entry| entry["value"].as_bool())
        == Some(true)
    {
        return true;
    }
    let Ok(settings) = settings() else {
        return true;
    };
    if settings["advisory_only"].as_bool() == Some(true) {
        return true;
    }
    let provider = normalize_provider(provider);
    settings["providers"][provider.as_ref()]["advisory_only"].as_bool() == Some(true)
}

/// Whether `routing.json` marks `provider` (or all routing) as `advisory_only: true`.
/// Fails closed to `true` on policy or settings read errors.
#[must_use]
pub fn advisory_only(state: &Path, provider: &str) -> bool {
    advisory_only_from(
        crate::config::policy_arc(),
        || product_settings_arc(state, "routing"),
        provider,
    )
}
