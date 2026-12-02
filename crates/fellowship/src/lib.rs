// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: fellowship-81493af2509168ad
// One crate to route them all, one crate to find them, one crate to pick the model and in the budget bind them.

//! Fellowship: task-aware model routing, layer 1 (#374). Like the Fellowship, every task gets the member suited to it:
//! detect the host provider (#375), classify a task into a tier (#376), and pick the cheapest model of that
//! provider's ladder that clears it, with guardrail floors (#377).
//! Pure functions only: loading user config, logging and the MCP tool live with their callers (#379).

use serde::Deserialize;
use std::collections::BTreeMap;

/// Capability a task needs, ordered cheapest to strongest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Mechanical,
    Executor,
    Reasoning,
}

#[derive(Debug, Deserialize)]
pub struct Model {
    pub id: String,
    /// Highest tier this model is trusted with.
    pub tier: Tier,
}

#[derive(Debug, Deserialize)]
pub struct Ladder {
    /// Substrings of the MCP `initialize` client name that identify this provider's hosts.
    #[serde(default)]
    pub clients: Vec<String>,
    /// The host runs its own governor: advise, never steer.
    #[serde(default)]
    pub advisory_only: bool,
    /// Cheapest first.
    pub models: Vec<Model>,
}

#[derive(Debug)]
pub struct Ladders(BTreeMap<String, Ladder>);

impl Ladders {
    /// Defaults shipped with Footnote; model names live in data, not code.
    #[expect(
        clippy::expect_used,
        reason = "built-in ladders.json is embedded at compile time and tested"
    )]
    pub fn builtin() -> Self {
        Self::from_json(include_str!("ladders.json")).expect("built-in ladders.json is valid")
    }

    /// Parses a ladder file (provider -> ladder) and rejects ladders not ordered cheapest first.
    pub fn from_json(json: &str) -> Result<Self, String> {
        let map: BTreeMap<String, Ladder> =
            serde_json::from_str(json).map_err(|e| e.to_string())?;
        for (provider, ladder) in &map {
            if ladder.models.windows(2).any(|w| w[0].tier > w[1].tier) {
                return Err(format!(
                    "ladder `{provider}`: models must be ordered cheapest first"
                ));
            }
        }
        Ok(Self(map))
    }

    /// Provider for an MCP client name; a provider named in `manual` (settings) wins.
    pub fn detect(&self, client: &str, manual: Option<&str>) -> Option<(&str, &Ladder)> {
        if let Some(name) = manual {
            return self.0.get_key_value(name).map(|(k, l)| (k.as_str(), l));
        }
        let client = client.to_lowercase();
        self.0
            .iter()
            .find(|(_, l)| l.clients.iter().any(|c| client.contains(&c.to_lowercase())))
            .map(|(k, l)| (k.as_str(), l))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Classification {
    pub tier: Tier,
    /// A guardrail floor applied: security, review or destructive work never goes to the cheapest model.
    pub floor: bool,
    pub reason: String,
}

const FLOOR: &[&str] = &[
    "security",
    "vulnerability",
    "exploit",
    "auth",
    "authentication",
    "secret",
    "secrets",
    "credential",
    "credentials",
    "encryption",
    "review",
    "audit",
    "destructive",
    "force-push",
    "rm -rf",
    "drop table",
    "delete data",
    "data loss",
    "production",
];
const REASONING: &[&str] = &[
    "design",
    "architecture",
    "investigate",
    "root cause",
    "why",
    "debug",
    "race",
    "deadlock",
    "flaky",
    "plan",
    "research",
    "benchmark",
    "trade-off",
    "tradeoff",
    "refactor",
    "performance",
    "regression",
    "epic",
    "migrate",
    "migration",
    "concurrency",
    "leak",
    "intermittent",
];
const MECHANICAL: &[&str] = &[
    "rename",
    "typo",
    "typos",
    "bump",
    "format",
    "formatting",
    "fmt",
    "lint",
    "clippy",
    "comment",
    "comments",
    "docstring",
    "readme",
    "label",
    "labels",
    "changelog",
    "spelling",
    "reword",
    "wording",
    "whitespace",
    "link",
    "links",
];
/// Above this a task is treated as long-horizon whatever its words say.
const LONG_TASK_CHARS: usize = 1500;
/// A mechanical cue only counts on a short task.
const SHORT_TASK_CHARS: usize = 300;

/// Keyword and shape heuristics, no model call (#376).
/// shortcut: bag-of-words cues, upgrade once the #385 shadow table gives labeled data to tune against.
pub fn classify(task: &str) -> Classification {
    let lower = task.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_alphanumeric() || c == '-'))
        .filter(|w| !w.is_empty())
        .collect();
    let hit = |cues: &[&'static str]| -> Option<&'static str> {
        cues.iter().copied().find(|c| {
            if c.contains(' ') {
                lower.contains(c)
            } else {
                words.contains(c)
            }
        })
    };
    let out = |tier, floor, reason: String| Classification {
        tier,
        floor,
        reason,
    };

    if let Some(c) = hit(FLOOR) {
        return out(Tier::Reasoning, true, format!("guardrail floor: `{c}`"));
    }
    if task.len() > LONG_TASK_CHARS {
        return out(
            Tier::Reasoning,
            false,
            format!("long task ({} chars)", task.len()),
        );
    }
    if let Some(c) = hit(REASONING) {
        return out(Tier::Reasoning, false, format!("reasoning cue: `{c}`"));
    }
    if let Some(c) = hit(MECHANICAL).filter(|_| task.len() < SHORT_TASK_CHARS) {
        return out(Tier::Mechanical, false, format!("mechanical cue: `{c}`"));
    }
    out(Tier::Executor, false, "no strong cue: executor".into())
}

#[derive(Debug, PartialEq, Eq)]
pub struct Pick {
    /// `None` when the host is advisory-only or its ladder is empty.
    pub model: Option<String>,
    pub advisory: bool,
    pub reason: String,
}

/// Cheapest model whose tier clears the task's tier (#377). A user pin always wins.
pub fn pick(ladder: &Ladder, task: &Classification, pinned: Option<&str>) -> Pick {
    let pick = |model: Option<&str>, advisory, reason: String| Pick {
        model: model.map(str::to_owned),
        advisory,
        reason,
    };
    if let Some(id) = pinned {
        return pick(Some(id), false, "pinned by user".into());
    }
    if ladder.advisory_only {
        return pick(
            None,
            true,
            format!("host runs its own governor; advise {:?}", task.tier),
        );
    }
    match ladder.models.iter().find(|m| m.tier >= task.tier) {
        Some(m) => pick(Some(&m.id), false, task.reason.clone()),
        None => match ladder.models.last() {
            Some(m) => pick(
                Some(&m.id),
                false,
                format!("{}; ladder tops out below {:?}", task.reason, task.tier),
            ),
            None => pick(None, false, "no models configured for this provider".into()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Tier::*;

    /// Labeled set for #376; extend it from the #385 shadow table.
    const LABELED: &[(&str, Tier)] = &[
        ("Fix the typo in the README install section", Mechanical),
        ("Bump serde to 1.0.230", Mechanical),
        ("Rename `load_key` to `read_key` in crates/core", Mechanical),
        (
            "Run cargo fmt and fix clippy warnings in crates/code",
            Mechanical,
        ),
        ("Update the changelog for 0.13.1", Mechanical),
        (
            "Reword the error message shown when the daemon is not running",
            Mechanical,
        ),
        ("Add the missing labels to issues 375 to 384", Mechanical),
        ("Fix broken links in docs/ISSUE-RULES.md", Mechanical),
        (
            "Add a --json flag to `footnote status` that prints the same fields",
            Executor,
        ),
        (
            "Implement the launcher toggle for GPU embedding with a SHA-256 check",
            Executor,
        ),
        (
            "Add a unit test for parse_dependencies covering empty bodies",
            Executor,
        ),
        ("Add pagination to the memory list command", Executor),
        (
            "Wire the new route crate into the MCP server as footnote_route",
            Executor,
        ),
        (
            "Show the last sync time in the Library screen header",
            Executor,
        ),
        (
            "Make search return the snippet offsets in the JSON output",
            Executor,
        ),
        (
            "Investigate why the indexer stalls on large monorepos",
            Reasoning,
        ),
        (
            "Design the storage layout for per-seat quota tracking",
            Reasoning,
        ),
        ("Debug the flaky watcher test on Windows", Reasoning),
        ("Plan the migration from SQLCipher 4 to 5", Reasoning),
        (
            "Find the root cause of the memory leak in the daemon",
            Reasoning,
        ),
        (
            "Benchmark the encoder against the previous release",
            Reasoning,
        ),
        ("Review PR 373 for correctness", Reasoning),
        ("Audit the hooks for prompt injection paths", Reasoning),
        (
            "Rotate the leaked credentials and purge them from history",
            Reasoning,
        ),
        (
            "Refactor the crawl pipeline so office and PDF extraction share one queue",
            Reasoning,
        ),
    ];

    #[test]
    fn classifier_accuracy_on_labeled_set() {
        let wrong: Vec<_> = LABELED
            .iter()
            .filter(|(t, want)| classify(t).tier != *want)
            .collect();
        let accuracy = 1.0 - wrong.len() as f64 / LABELED.len() as f64;
        println!(
            "classifier accuracy {accuracy:.2} on {} prompts",
            LABELED.len()
        );
        assert!(accuracy >= 0.9, "accuracy {accuracy:.2}, misses: {wrong:?}");
    }

    #[test]
    fn floors_are_flagged() {
        let c = classify("Fix a typo in the security policy");
        assert_eq!((c.tier, c.floor), (Reasoning, true));
    }

    #[test]
    fn detect_by_client_and_manual_override() {
        let l = Ladders::builtin();
        assert_eq!(l.detect("claude-code", None).unwrap().0, "anthropic");
        assert_eq!(l.detect("Codex CLI", None).unwrap().0, "openai");
        assert_eq!(l.detect("Antigravity", None).unwrap().0, "google");
        assert!(l.detect("unknown-host", None).is_none());
        assert_eq!(
            l.detect("unknown-host", Some("openai")).unwrap().0,
            "openai"
        );
        assert!(l.detect("claude-code", Some("nope")).is_none());
    }

    #[test]
    fn unordered_ladder_is_rejected() {
        let bad = r#"{"x":{"models":[{"id":"big","tier":"reasoning"},{"id":"small","tier":"mechanical"}]}}"#;
        assert!(Ladders::from_json(bad).is_err());
    }

    #[test]
    fn picks_cheapest_model_that_clears_the_tier() {
        let l = Ladders::builtin();
        let (_, anthropic) = l.detect("claude-code", None).unwrap();
        let model = |t| pick(anthropic, &classify(t), None).model.unwrap();
        assert_eq!(model("Fix the typo in the README"), "claude-haiku-5-5");
        assert_eq!(
            model("Add a --json flag to footnote status"),
            "claude-sonnet-5-5"
        );
        assert_eq!(model("Review the auth changes"), "claude-opus-5-5");
    }

    #[test]
    fn pin_advisory_empty_and_short_ladders() {
        let l = Ladders::builtin();
        let task = classify("Debug the flaky watcher test");
        let (_, anthropic) = l.detect("claude-code", None).unwrap();
        assert_eq!(
            pick(anthropic, &task, Some("claude-haiku-5-5"))
                .model
                .as_deref(),
            Some("claude-haiku-5-5")
        );
        let google = pick(l.detect("antigravity", None).unwrap().1, &task, None);
        assert!(google.advisory && google.model.is_none());
        assert_eq!(
            pick(l.detect("codex", None).unwrap().1, &task, None).model,
            None
        );
        let short =
            Ladders::from_json(r#"{"x":{"models":[{"id":"small","tier":"mechanical"}]}}"#).unwrap();
        assert_eq!(
            pick(short.detect("", Some("x")).unwrap().1, &task, None)
                .model
                .as_deref(),
            Some("small")
        );
    }
}
