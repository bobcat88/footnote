//! The option catalogue: every key with its default, allowed values, gain and cost.
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::path::Path;

/// Default handoff lifetime in hours (`memory.handoff_ttl_hours`).
pub const DEFAULT_HANDOFF_TTL_HOURS: u64 = 48;
/// Default lifetime of a session note in days (`memory.session_ttl_days`).
pub const DEFAULT_SESSION_TTL_DAYS: u64 = 14;
/// Default age window in days for compact-mode project fallback notes (`memory.compact_fallback_days`; 0 disables fallback).
pub const DEFAULT_COMPACT_FALLBACK_DAYS: u64 = 0;

/// How long handoffs and session notes stay in recall (#312). The one definition shared by the memory crate, the health
/// check and `memory-clean`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryTtl {
    pub handoff_hours: u64,
    pub session_days: u64,
}

impl Default for MemoryTtl {
    fn default() -> Self {
        Self {
            handoff_hours: DEFAULT_HANDOFF_TTL_HOURS,
            session_days: DEFAULT_SESSION_TTL_DAYS,
        }
    }
}

#[non_exhaustive]
pub struct OptionSpec {
    pub key: &'static str,
    pub default: Value,
    /// Inclusive range for integer options; `None` for booleans and string choices.
    pub range: Option<(u64, u64)>,
    /// Allowed string choices; `None` for booleans and integers.
    pub choices: Option<&'static [&'static str]>,
    pub gain: &'static str,
    pub cost: &'static str,
}

static CATALOGUE: std::sync::LazyLock<Vec<OptionSpec>> = std::sync::LazyLock::new(build_catalogue);

/// Every option, built once per process.
#[must_use]
pub fn catalogue() -> &'static [OptionSpec] {
    CATALOGUE.as_slice()
}

fn option(key: &'static str, default: Value, gain: &'static str, cost: &'static str) -> OptionSpec {
    OptionSpec {
        key,
        default,
        range: None,
        choices: None,
        gain,
        cost,
    }
}

fn bool_opt(key: &'static str, on: bool, gain: &'static str, cost: &'static str) -> OptionSpec {
    option(key, on.into(), gain, cost)
}

/// A directory path; the empty default means Footnote's own location.
fn dir_opt(key: &'static str, gain: &'static str, cost: &'static str) -> OptionSpec {
    option(key, "".into(), gain, cost)
}

/// `range` is inclusive.
fn int_opt(
    key: &'static str,
    default: u64,
    range: (u64, u64),
    gain: &'static str,
    cost: &'static str,
) -> OptionSpec {
    OptionSpec {
        range: Some(range),
        ..option(key, default.into(), gain, cost)
    }
}

fn choice_opt(
    key: &'static str,
    default: &'static str,
    choices: &'static [&'static str],
    gain: &'static str,
    cost: &'static str,
) -> OptionSpec {
    OptionSpec {
        choices: Some(choices),
        ..option(key, default.into(), gain, cost)
    }
}

fn build_catalogue() -> Vec<OptionSpec> {
    vec![
        bool_opt(
            "memory.enabled",
            true,
            "Agents receive your memories and are asked to save new ones",
            "Off: the hook does nothing at once, no agent restart; `footnote uninstall --memory` removes it for good",
        ),
        bool_opt(
            "library.enabled",
            true,
            "Agents can search your indexed document corpora through Footnote's tools",
            "Off: corpus tools leave agents' tool lists and calls are refused at once; your indexes are kept",
        ),
        bool_opt(
            "library.embed_paused",
            false,
            "Pause background document embedding after the current batch without losing progress",
            "On: new and queued libraries stay keyword-only until you resume",
        ),
        choice_opt(
            "library.embed_effort",
            "medium",
            &["low", "medium", "high"],
            "How much of the CPU background document embedding uses: low (1–2 cores), medium (half the physical cores) or high (every physical core but one Performance core)",
            "Higher: embedding finishes sooner and uses more CPU while it runs",
        ),
        bool_opt(
            "library.embed_gpu",
            false,
            "Embed Library documents on a discrete Vulkan GPU (~6x faster bulk indexing; queries stay on the CPU)",
            "Downloads ggml-vulkan.dll (~42 MB) once; the GPU is shared with games and video while a Library embeds",
        ),
        choice_opt(
            "library.reranker",
            "",
            &["", "bge-reranker-v2-m3", "mmarco-mminilm-l12"],
            "Optional installed cross-encoder reranker applied to top hybrid hits; empty disables reranking",
            "Adds reranker download/RAM and per-query scoring time; off by default",
        ),
        bool_opt(
            "library.auto_docs",
            true,
            "Offer to fetch and index library documentation in the background once a project's code is indexed",
            "Off: never offers or fetches library docs automatically after code-index; existing cached docs stay",
        ),
        bool_opt(
            "library.crawler_enabled",
            true,
            "Allow Footnote to crawl documentation websites and refresh cached web docs",
            "Off: blocks all outbound doc crawling, refreshes and auto-docs network fetches; local folder indexing, search and Footnote corpus/bundle imports keep working offline",
        ),
        dir_opt(
            "library.corpora_dir",
            "Store locally indexed folder corpora in a chosen directory (empty uses <state>/corpora/)",
            "Must be an absolute directory path without .. or symlinks/reparse points; company policy can lock this folder",
        ),
        bool_opt(
            "code.enabled",
            true,
            "Agents can look up definitions, callers and callees with footnote_code",
            "Off: footnote_code leaves agents' tool lists and calls are refused at once; your code graphs are kept",
        ),
        bool_opt(
            "memory.resident",
            true,
            "Recall by meaning on each prompt, not only by keyword",
            "A background process keeps the models in RAM until idle_seconds pass; about 280 MB on Windows and 300 MB on Linux with the default pair (BENCHMARKS.md INF-35, #403); some companies forbid resident processes. Recall@3 on real memories 0.91 against keyword 0.77, +13 ms per prompt at p95",
        ),
        bool_opt(
            "memory.infer_tags",
            false,
            "Recall ranks only memories sharing a tag named in the prompt (plus untagged ones): fewer unrelated candidates",
            "A memory tagged without the word the prompt uses is left out; off by default",
        ),
        bool_opt(
            "memory.follow_up_recall",
            false,
            "Claude Code follow-ups can recover project memories about the command mentioned in the previous reply",
            "Reads a bounded tail of the local transcript when direct recall leaves room for project memories; the reply is used only to extract a command topic",
        ),
        choice_opt(
            "memory.startup_pack",
            "compact",
            &["compact", "full"],
            "Start with the latest handoff, marked project context, binding preferences and optional recent project fallback (memory.compact_fallback_days)",
            "Full restores broad startup recall and can add unrelated memories to every new session",
        ),
        int_opt(
            "memory.compact_fallback_days",
            DEFAULT_COMPACT_FALLBACK_DAYS,
            (0, 90),
            "Days a recent short unanchored project fact or fix stays eligible for the compact startup pack (max 2 notes, <= 300 bytes each; 0: off, strictly curated context only)",
            "Higher: older uncurated notes can appear at session start without the project-context tag; 0 disables fallback notes so compact mode loads only handoff, binding preferences and marked project-context",
        ),
        bool_opt(
            "memory.skills",
            false,
            "Each prompt may get up to 2 skills from the themes you indexed (`footnote skills index`), extracting the task sentence (skipping pasted logs and code) and matching by meaning (`dense_cosine >= 0.65` when resident models are loaded) or 40% topic-word coverage otherwise",
            "Held-out at 100 skills: 88.9% right lexical / 94.4% right hybrid, 2.8% wrong, 0% on plain prompts (BENCHMARKS.md); a few ms per theme per prompt",
        ),
        bool_opt(
            "memory.skill_rewrite",
            false,
            "Agents may change the skills you reuse to fit your projects: they get `footnote_skill_edit`, and after a skill's script fails they are asked once whether the skill itself was wrong. Worth it when the same skills come back session after session",
            "Each change request costs one more agent turn, about as much as sending a third of the session's context once as fresh input (see `BENCHMARKS.md`). Later sessions read a changed skill again, and a change that does worse is rolled back. Changes to a skill's scripts wait for your review",
        ),
        int_opt(
            "memory.skill_trial_uses",
            5,
            (2, 50),
            "Higher: an agent's skill edit is judged on more suggestions before it is kept or rolled back",
            "Higher: a worse edit is served longer before the rollback. At any size this catches clear regressions only; it is not a statistical test",
        ),
        int_opt(
            "memory.clean_days",
            7,
            (0, 90),
            "An agent you already use (Claude Code with Haiku, else Codex) retires stale project memories every this many days, so recall stops serving finished work; `footnote memory-restore` undoes any of it (0: off)",
            "Each run sends up to 400 project memories (not your conversations) to that agent's model once, on your subscription: about 40k input tokens at most",
        ),
        bool_opt(
            "memory.clean_merge",
            true,
            "The scheduled cleaning also merges near-duplicate project memories of one scope into one memory that keeps their tags and code anchors, so recall and the session-start pack stop repeating a fact; `footnote memory-restore` undoes a merge whole",
            "One more tool-free model call per run on the same agent (Claude Code with Haiku or Codex), sending only clusters of near-duplicate project memories, each in full; never global or personal memories. `footnote memory-clean --merge --dry-run` lists the proposals first",
        ),
        int_opt(
            "memory.handoff_ttl_hours",
            DEFAULT_HANDOFF_TTL_HOURS,
            (1, 8_760),
            "Shorter: a handoff leaves recall sooner, so a new session is not steered by old work. Counted from the moment it was saved",
            "Shorter: a handoff nobody picked up within this many hours is no longer offered; it stays as history and `footnote memory-restore` brings it back",
        ),
        int_opt(
            "memory.session_ttl_days",
            DEFAULT_SESSION_TTL_DAYS,
            (1, 365),
            "Shorter: session notes (what happened in one session) leave recall sooner, so current memories are not crowded out",
            "Shorter: older session notes are retired; they stay as history and `footnote memory-restore` brings them back",
        ),
        int_opt(
            "memory.idle_seconds",
            1800,
            (60, 86_400),
            "Longer: fewer model reloads (about a second each)",
            "Longer: the models stay in RAM longer",
        ),
        int_opt(
            "memory.every_turns",
            10,
            (1, 1000),
            "Lower: more is remembered",
            "Lower: more agent tokens spent on save requests",
        ),
        int_opt(
            "memory.every_steps",
            25,
            (0, 100_000),
            "Lower: a session that does a lot of work in few prompts, such as a delegated task, is also asked to save what it learned (0: ask by prompts only)",
            "Lower: more agent tokens spent on save requests; at most one request per finished turn, and a request resets both counters",
        ),
        int_opt(
            "memory.recall_limit",
            4,
            (1, 20),
            "Higher: more memories offered per prompt",
            "Higher: more tokens per prompt and more noise",
        ),
        int_opt(
            "memory.handoff_tokens",
            140_000,
            (0, 2_000_000),
            "Lower: shorter sessions; every call re-reads the whole context, so a long one costs most (0: never ask)",
            "Lower: more often asked to save a handoff and clear the session",
        ),
        int_opt(
            "memory.stop_defer_tokens",
            70_000,
            (0, 2_000_000),
            "Lower: defers periodic mid-session Stop save prompts once context exceeds this token count, avoiding expensive re-reads (0: never defer)",
            "Lower: relies more on handoff or end-of-session saves in large contexts",
        ),
        int_opt(
            "memory.idle_handoff_minutes",
            55,
            (0, 1_440),
            "Catches 1-hour prompt-cache expiry before paying repeated cold cache writes on a resumed session (0: never ask)",
            "Asks for a handoff when resuming a large session after a long break",
        ),
        int_opt(
            "memory.idle_handoff_min_tokens",
            60_000,
            (0, 2_000_000),
            "Skips idle-expiry handoff on small sessions where a cold cache write is cheap",
            "Higher: larger resumed sessions pay a cold cache write before handing off",
        ),
        int_opt(
            "memory.diff_slice_lines",
            400,
            (0, 50_000),
            "Once per session, when the uncommitted diff exceeds this line count (excluding lockfiles and generated files), suggests checking and committing the slice before continuing (0: off)",
            "Adds one short reminder line on the prompt that crosses the threshold",
        ),
        bool_opt(
            "memory.activity",
            true,
            "The Activity screen shows which memories reached your agents and when",
            "A local log of memory ids, projects and times (memory-hook/activity.jsonl, capped at 512 KB); never what you asked",
        ),
        bool_opt(
            "memory.lean_rules",
            false,
            "Injects Footnote's Lean B write-less rules (code ladder, never-cut list, diff-sized edits, prose level) once at SessionStart",
            "Adds ~500 tokens to the cached session prefix; opt-in and off by default (BENCHMARKS.md)",
        ),
        choice_opt(
            "memory.lean_prose",
            "lite",
            &["off", "lite", "full", "ultra"],
            "Reply prose level when memory.lean_rules is on (off = code rules only; lite, full or ultra for chat replies; always off for docs, commits, PR bodies and user-facing text)",
            "Stronger compression shortens chat replies only (output is a small share of billed cost); never applied to durable text",
        ),
        bool_opt(
            "memory.prose_lint",
            false,
            "After editing README.md, CHANGELOG.md, or docs/*.md, runs footnote prose-lint in-process and surfaces up to 5 error/warn findings with line:col spans and revision verbs; silent when clean or on code edits",
            "Off by default; adds < 5 ms per edited Markdown doc and never blocks edits",
        ),
        bool_opt(
            "memory.prose_lint_against",
            false,
            "When memory.prose_lint is on, also compares the edited Markdown doc against its pre-edit snapshot or git HEAD to flag dropped numbers, inline code, URLs, identifiers, or flipped negations",
            "Off by default; reconstructs pre-edit text in memory when available, or reads git HEAD once on full overwrites",
        ),
        bool_opt(
            "memory.observer",
            false,
            "When a session ends, a model you run reads its conversation once and saves up to 5 discoveries the agent did not, through the same review rules as its own saves. After turning it on, run `footnote install --memory` to register the end-of-session hook (Claude Code, Codex)",
            "Off by default. One local model call per session (default: an OpenAI-compatible server at 127.0.0.1:11434; set observer_endpoint and observer_model in memory.json); at most 32 KiB of conversation and 60 s by default. No agent tokens",
        ),
        bool_opt(
            "memory.observer_allow_remote",
            false,
            "Lets the observer use a model on another machine: the HTTPS host named in observer_remote_host in memory.json, and no other",
            "The session's conversation text then leaves this machine. Credentials it detects are masked, but other private content is sent",
        ),
        bool_opt(
            "usage.lean_log",
            true,
            "Measure Lean output savings and see rewrite rates and pass reasons by agent in footnote gain",
            "Local rotating usage ledgers store sizes and hook decisions. Commands, arguments and tool payloads are excluded",
        ),
        bool_opt(
            "memory.metrics",
            false,
            "Timings of each hook step, for reviews and support",
            "A local file, metrics.jsonl in the state folder; nothing leaves the machine",
        ),
        bool_opt(
            "launcher.quick_palette_hotkey",
            false,
            "Press Ctrl+Shift+Space from anywhere on Windows to open Footnote's quick-search and memory capture palette",
            "Registers a global Ctrl+Shift+Space shortcut while Footnote runs in the tray; off by default so it never overrides another app's shortcut",
        ),
        choice_opt(
            "routing.provider",
            "auto",
            // Kept in step with the provider table (`ladders.json` in footnote-fellowship) by a test.
            &["auto", "anthropic", "google", "openai"],
            "Names the model provider of your agent host when Footnote cannot tell from the host's name or environment, so its model ladder (`ladders` in routing.json) applies",
            "A host that is detected keeps its detected provider; auto means no provider for an unknown host",
        ),
        bool_opt(
            "launcher.update_check",
            true,
            "The Launcher tells you when a newer Footnote release is out: one request to GitLab's releases at start and every six hours",
            "One HTTPS request to gitlab.com that sends nothing about you or your data; off means you check by hand with the update button or `footnote update --check`",
        ),
    ]
}

#[must_use]
pub(super) fn spec(key: &str) -> Option<&'static OptionSpec> {
    catalogue().iter().find(|o| o.key == key)
}

/// `spec`, or the error the command line shows for an unknown key.
pub(super) fn required_spec(key: &str) -> Result<&'static OptionSpec> {
    spec(key).with_context(|| format!("unknown option `{key}`; `footnote options` lists them"))
}

/// Validate a parsed JSON value against a catalogued option's type, numeric range, and allowed choices.
pub(super) fn validate_option_value(o: &OptionSpec, value: &Value) -> Result<()> {
    if let Some(choices) = o.choices {
        match value.as_str() {
            Some(s) if choices.contains(&s) => Ok(()),
            _ => bail!("`{}` takes one of: {}", o.key, choices.join(", ")),
        }
    } else if let Some((lo, hi)) = o.range {
        match value.as_u64() {
            Some(n) if (lo..=hi).contains(&n) => Ok(()),
            _ => bail!("`{}` takes a whole number from {lo} to {hi}", o.key),
        }
    } else if o.default.is_string() {
        if value.is_string() {
            Ok(())
        } else {
            bail!("`{}` takes a string", o.key);
        }
    } else if value.is_boolean() {
        Ok(())
    } else {
        bail!("`{}` takes true or false", o.key);
    }
}

/// Validate a directory-path option (empty resets to the default location; non-empty must be an absolute directory
/// without `..`, URLs, control characters, or symlinks/reparse points).
pub fn validate_dir_option(key: &str, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.chars().any(char::is_control) || trimmed.contains("://") {
        bail!("`{key}` must be a local directory path");
    }
    let p = Path::new(trimmed);
    if crate::state::has_parent_dir(p) {
        bail!("`{key}` cannot contain `..`");
    }
    if !p.is_absolute() {
        bail!("`{key}` must be an absolute directory path");
    }
    crate::no_links(p)?;
    if p.exists() && !std::fs::metadata(p)?.is_dir() {
        bail!("`{key}` must point to a directory, not a file");
    }
    Ok(trimmed.to_string())
}
