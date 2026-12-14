// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: fellowship-81493af2509168ad
// One crate to route them all, one crate to find them, one crate to pick the model and in the budget bind them.

//! Fellowship: task-aware model routing, layer 1 (#374). Like the Fellowship, every task gets the member suited to it:
//! detect the host provider (#375), classify a task into a tier (#376), and pick the cheapest model of that
//! provider's ladder that clears it, with guardrail floors (#377).
//! Pure functions only: loading user config, logging and the MCP tool live with their callers (#379).
//!
//! This crate is the one owner of [`Tier`], the provider/client table (`ladders.json`), [`Ladders::detect`] and [`pick`]
//! (#415); `footnote-core` re-exports them and adds the settings file, the environment table and the decision log.
//!
//! The contract, in order:
//! 1. Detection: the MCP client name, then the host environment, then the manual `routing.provider` setting.
//! 2. [`pick`]: an advisory host is never steered (checked before a pin), then a pinned model wins, then the ladder.
//! 3. The tier bar is a rung index over `n` rungs: `Mechanical` 0, `Executor` `n / 2`, `Reasoning` `n - 1`.
//! 4. Guardrail floors (security, destructive, review) never take the cheapest rung: `bar.max(1).min(n - 1)`. A higher
//!    tier keeps its rung; a one-rung ladder keeps rung 0. [`classify`] raises a floor hit to `Reasoning`
//!    and reports `floor`; [`pick`] clamps an explicit tier carrying a floor flag.
//!
//! Layer 2 (#268) lives in [`routing_estimator`]: expected cost per resolved task per `(task_class, model)`, used only
//! where a pair has enough outcome data and never for a floor; everywhere else [`pick`] decides.

pub mod routing_estimator;

use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::OnceLock};

/// Capability a task needs, ordered cheapest to strongest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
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

    /// The built-in ladders, parsed once.
    pub fn shared() -> &'static Self {
        static BUILTIN: OnceLock<Ladders> = OnceLock::new();
        BUILTIN.get_or_init(Self::builtin)
    }

    /// The provider names, sorted.
    pub fn providers(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// The ladder of a provider, by exact name.
    pub fn get(&self, provider: &str) -> Option<&Ladder> {
        self.0.get(provider)
    }

    /// Provider whose `clients` fragments appear (case-insensitively) in an MCP client name.
    pub fn provider_for_client(&self, client: &str) -> Option<&str> {
        let client = client.to_lowercase();
        self.0
            .iter()
            .find(|(_, l)| l.clients.iter().any(|c| client.contains(&c.to_lowercase())))
            .map(|(k, _)| k.as_str())
    }

    /// Provider of a host: client name, then `env_provider` (what the process environment says), then the manual
    /// setting (`auto` or empty means none). A manual provider need not be in the table: its ladder is the user's.
    pub fn detect(
        &self,
        client: Option<&str>,
        env_provider: impl FnOnce() -> Option<&'static str>,
        manual: Option<&str>,
    ) -> Option<Detected> {
        let found = |provider: &str, source| Detected {
            provider: provider.to_string(),
            source,
        };
        if let Some(p) = client.and_then(|c| self.provider_for_client(c)) {
            return Some(found(p, Source::ClientName));
        }
        if let Some(p) = env_provider() {
            return Some(found(p, Source::Env));
        }
        manual
            .filter(|m| *m != "auto" && !m.is_empty())
            .map(|m| found(m, Source::Manual))
    }
}

/// Where the provider came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    ClientName,
    Env,
    Manual,
}

/// A detected provider and how it was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Detected {
    pub provider: String,
    pub source: Source,
}

impl Ladder {
    /// Model ids, cheapest first.
    pub fn rungs(&self) -> Vec<String> {
        self.models.iter().map(|m| m.id.clone()).collect()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Classification {
    pub tier: Tier,
    /// A guardrail floor applied: security, review or destructive work is raised to `Reasoning` here, and [`pick`] also
    /// keeps flagged work off the cheapest rung when the tier is set explicitly.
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
    let out = |tier, floor: bool, reason: String| Classification {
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

/// The detected provider and its ladder (may be empty).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub provider: String,
    pub source: Source,
    pub ladder: Vec<String>,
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
    fn floors_are_flagged_and_raised_to_reasoning() {
        let c = classify("Fix a typo in the security policy");
        assert_eq!((c.tier, c.floor), (Reasoning, true));
        assert!(c.reason.contains("guardrail floor"));
    }

    #[test]
    fn contract_detection_is_client_then_env_then_manual() {
        let l = Ladders::builtin();
        let det = |c: Option<&str>, env: Option<&'static str>, m: Option<&str>| {
            l.detect(c, || env, m).map(|d| (d.provider, d.source))
        };
        let got = |p: &str, s| Some((p.to_string(), s));
        assert_eq!(
            det(Some("claude-code"), Some("openai"), Some("google")),
            got("anthropic", Source::ClientName)
        );
        assert_eq!(
            det(Some("Codex CLI"), None, None),
            got("openai", Source::ClientName)
        );
        assert_eq!(
            det(Some("Antigravity"), None, None),
            got("google", Source::ClientName)
        );
        assert_eq!(
            det(Some("mystery"), Some("openai"), Some("google")),
            got("openai", Source::Env)
        );
        assert_eq!(
            det(None, None, Some("google")),
            got("google", Source::Manual)
        );
        // A manual provider outside the table is kept: its ladder is the user's.
        assert_eq!(det(None, None, Some("acme")), got("acme", Source::Manual));
        assert_eq!(det(Some("unknown-host"), None, Some("auto")), None);
        assert_eq!(det(Some("unknown-host"), None, Some("")), None);
        assert_eq!(det(None, None, None), None);
    }

    #[test]
    fn unordered_ladder_is_rejected() {
        let bad = r#"{"x":{"models":[{"id":"big","tier":"reasoning"},{"id":"small","tier":"mechanical"}]}}"#;
        assert!(Ladders::from_json(bad).is_err());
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

    fn floor(security: bool, destructive: bool, review: bool) -> TaskFlags {
        TaskFlags {
            security,
            destructive,
            review,
            pinned: None,
        }
    }

    fn model(r: &Route, tier: Tier, flags: &TaskFlags) -> Option<String> {
        run(r, tier, flags, Host::Steerable).model
    }

    #[test]
    fn contract_tier_bar_is_a_rung_index() {
        let f = TaskFlags::default();
        for (ladder, want) in [
            (vec!["a", "b", "c"], ["a", "b", "c"]),
            (vec!["a", "b"], ["a", "b", "b"]),
            (vec!["a"], ["a", "a", "a"]),
        ] {
            let r = route(&ladder);
            for (tier, want) in [Mechanical, Executor, Reasoning].into_iter().zip(want) {
                assert_eq!(model(&r, tier, &f).as_deref(), Some(want));
            }
        }
        let five = route(&["a", "b", "c", "d", "e"]);
        assert_eq!(model(&five, Executor, &f).as_deref(), Some("c"));
    }

    #[test]
    fn contract_advisory_host_beats_a_pin() {
        let r = route(&["lo", "mid", "hi"]);
        let f = TaskFlags {
            pinned: Some("mine".into()),
            ..floor(true, false, false)
        };
        let p = run(&r, Reasoning, &f, Host::Advisory);
        assert_eq!(p.model, None);
        assert_eq!(
            p.reason,
            "advisory host: it governs its own model, no override"
        );
        assert_eq!(p.seat.as_deref(), Some("s1"));
    }

    #[test]
    fn contract_pin_wins_on_a_steerable_host_and_is_trimmed() {
        let r = route(&["lo", "mid", "hi"]);
        let pin = |m: &str| TaskFlags {
            pinned: Some(m.into()),
            ..floor(true, false, false)
        };
        let p = run(&r, Mechanical, &pin(" mine "), Host::Steerable);
        assert_eq!(
            (p.model.as_deref(), p.reason.as_str()),
            (Some("mine"), "pinned by the user")
        );
        // A blank pin is no pin.
        assert_eq!(model(&r, Mechanical, &pin("  ")).as_deref(), Some("mid"));
        // A pin works with an empty ladder too.
        assert_eq!(
            model(&route(&[]), Mechanical, &pin("mine")).as_deref(),
            Some("mine")
        );
    }

    #[test]
    fn contract_floor_lifts_mechanical_to_rung_one_and_keeps_reasoning_on_top() {
        let r = route(&["lo", "mid", "hi"]);
        for f in [
            floor(true, false, false),
            floor(false, true, false),
            floor(false, false, true),
        ] {
            let p = run(&r, Mechanical, &f, Host::Steerable);
            assert_eq!(p.model.as_deref(), Some("mid"));
            assert!(
                p.reason.ends_with("floor: never the cheapest, rung 2 of 3"),
                "{}",
                p.reason
            );
            assert_eq!(model(&r, Executor, &f).as_deref(), Some("mid"));
            assert_eq!(model(&r, Reasoning, &f).as_deref(), Some("hi"));
        }
        let p = run(&r, Mechanical, &floor(true, true, false), Host::Steerable);
        assert_eq!(
            p.reason,
            "security+destructive floor: never the cheapest, rung 2 of 3"
        );
        let two = route(&["lo", "hi"]);
        assert_eq!(
            model(&two, Mechanical, &floor(true, false, false)).as_deref(),
            Some("hi")
        );
    }

    #[test]
    fn contract_floor_on_a_one_rung_ladder_keeps_rung_zero() {
        let r = route(&["only"]);
        let p = run(&r, Mechanical, &floor(true, false, false), Host::Steerable);
        assert_eq!(p.model.as_deref(), Some("only"));
        assert_eq!(p.reason, "security floor, but the ladder has one rung");
    }

    #[test]
    fn contract_empty_ladder_gives_no_override() {
        let r = route(&[]);
        let p = run(&r, Reasoning, &TaskFlags::default(), Host::Steerable);
        assert_eq!(
            (p.model, p.reason.as_str()),
            (None, "no ladder configured for p")
        );
    }

    #[test]
    fn classified_floor_picks_the_top_rung() {
        let r = route(&["lo", "mid", "hi"]);
        let c = classify("Fix a typo in the security policy");
        let f = floor(c.floor, false, false);
        assert_eq!(model(&r, c.tier, &f).as_deref(), Some("hi"));
    }

    #[test]
    fn provider_table_is_the_single_source() {
        let l = Ladders::shared();
        assert_eq!(
            l.providers().collect::<Vec<_>>(),
            ["anthropic", "google", "openai"]
        );
        assert!(l.get("google").unwrap().advisory_only);
        assert!(l.providers().all(|p| !l.get(p).unwrap().clients.is_empty()));
        assert_eq!(
            l.get("anthropic").unwrap().rungs(),
            ["claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"]
        );
    }
}
