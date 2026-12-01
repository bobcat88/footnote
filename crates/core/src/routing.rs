//! Host provider detection and model ladders for task-aware routing (#262, epic #261).
//!
//! The provider comes from the MCP `initialize` client name, then the process environment, then the manual setting
//! `routing.provider`. The ladder (model names, cheapest to strongest) is data: `ladders` in `routing.json` in the state
//! folder, for example `{"ladders": {"<provider>": ["<cheapest>", "<next>", "<strongest>"]}}`. No model name lives in code and
//! none ships by default, so an unset ladder is empty. Picking a model from the ladder is #264.
use crate::config::product_settings;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}
