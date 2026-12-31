//! Agent memory event orchestration. The agent itself writes memories through MCP.
mod budget;
mod daemon;
mod delivery;
mod git;
mod impact_memory;
#[cfg(feature = "code")]
pub(crate) mod index_offer;
mod observer;
mod post_tool;
mod pre_tool;
mod prose_lint;
mod shell;
mod signal;
mod untrusted;
mod workspace;

#[cfg(test)]
mod tests;

pub(crate) use self::daemon::{
    spawn_background, spawn_memory_backfill_if_needed, start_resident_daemon,
};
pub(crate) use self::delivery::{load_shared_delivery, record_mcp_shown};
pub(crate) use self::git::{RepoCheck, check_repo, git, git_has_untrusted_filter, project_of};

use self::budget::{
    AllocatedTurn, FULL_RECALL_CHARS, MemoryFitPolicy, MemoryLineStyle, POINTER_RECALL_CHARS,
    PROMPT_TURN_BUDGET_BYTES, PushDecision, PushOrPullContext, SESSION_START_BINDING_BUDGET_BYTES,
    SESSION_START_BUDGET_BYTES, TurnAllocator, TurnSection, branch_cue_score, build_recall_query,
    extract_task_signals, is_micro_prompt, passes_floors, recall_relevance_prob,
    render_lean_rules_for, startup_memory_score,
};
use self::daemon::{embed_if_behind, embed_in_background, follow_up_hits, recall};
#[cfg(feature = "library")]
use self::daemon::{recall_and_skills_pipelined, suggest_skills};
use self::delivery::{
    SharedDeliverySync, TurnIntent, load_session, safe_session_id, save_session_ending_turn,
    save_session_preserving_delivery, session_path,
};
use self::git::{
    Repo, changed_hint, fix_commits_since, handoff_context_of_repo, primary_root_of_repo,
    project_of_repo, read_repo, stop_git_status_for_repo,
};
pub(crate) use self::git::{handoff_context_of, handoff_key};
#[cfg(feature = "code")]
use self::post_tool::code_sync_after_tool_with_settings;
use self::post_tool::{BRANCH_CUE_LIMIT, collect_branch_cue_candidates, handle_post_tool_failure};
use self::pre_tool::handle_pre_tool_use;
#[cfg(feature = "library")]
use self::untrusted::watch_skills;
use self::untrusted::{
    bounded_scan_from, idle_handoff_minutes_hit, read_transcript_from, read_transcript_tail_bytes,
    scan_stop_transcript_in, transcript_model, transcript_model_in, transcript_tail_in,
};
#[cfg(feature = "code")]
use self::workspace::{
    WORKSPACE_CAPABILITIES_SCORE, probe_cold_workspace_orientation_with_repo,
    probe_workspace_capabilities_with_code,
};

use crate::session_context::Delivery;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const SAVE: &str = r#"Footnote memory: before you stop, save what is worth remembering from the recent conversation with the footnote_remember tool (MCP server footnote-memory). Keep each memory concise (<= 450 characters, since recall clips past 500): one self-contained sentence that makes sense alone in a year, with absolute dates (today is {today}).
- kind: "preference" (how the user likes to work or be answered), "fact" (a decision, convention, constraint, release or date), or "fix" (a problem, its cause and what fixed it, in one sentence). Avoid "session" recaps here unless explicitly handing off unfinished multi-session work.
- scope: "{project}" by default (anything about this project, including project preferences); "user" only when it would still hold in an unrelated project; "personal" only for private-life data (money, employment, health — owner-only, waits for review). observed_at: "{today}".
- Name the subject (person, project or component) explicitly. Include only the stack, platform/version, triggering condition or exception needed to interpret the fact, and only when supported by the conversation. "Tested on Linux" does not mean "Linux only"; leave unknown details out. Prefer a short self-contained fact over copied context or keyword lists.
- Keep exceptions explicit ("usually X; for Y prefers Z"). To correct an outdated memory, pass its id in "supersedes".
- tags: 1 to 5 short lowercase words for the stack, platform, component or state ("rust", "windows", "daemon", "bugfix", "resolved"), only when the conversation supports them; footnote_tag adds or removes tags on an existing memory.
- Skip git-log style recaps, commit/PR summaries, file-change lists, what is already remembered or readable in code/git history, and temporary task state.
Then tell the user in one short line what you saved (count and ids), or that nothing was worth keeping. Then stop."#;
/// The short form of [`SAVE`] for a session that stated something lasting before the periodic save is due (#1273).
const SIGNAL_SAVE: &str = r#"Footnote memory: the user stated a lasting decision, rule, correction or deferred requirement. If it is worth keeping and not already remembered, save it with footnote_remember (MCP server footnote-memory): one self-contained sentence (<= 450 characters), kind "preference" or "fact", scope "{project}" ("user" only if it holds in unrelated projects), observed_at "{today}". Then tell the user in one short line what you saved, or that nothing was worth keeping. Then stop."#;
/// At this many memories waiting for review (#207), the session start reminds the user, so the queue is never missed.
const REVIEW_AT: i64 = 5;

/// Keep repository labels to one token and outside the prompt's markup and delimiters.
fn is_prompt_name(name: &str, extra: &[u8]) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b) || extra.contains(&b))
}
/// Asked once per session when the agent read a suggested skill and one of its steps or scripts failed (#446).
/// `{target}` names the failing step/script (#470) so the fix stays scoped cleanly.
const SKILL_EDIT: &str = r#"Footnote: you read the skill "{name}" ({path}) and {failure} failed. Decide whether the skill itself was wrong or missed a step, not your own code or input. If it was, fix it with footnote_skill_edit (MCP server footnote-memory): change only {target}, and add nothing unrelated to this failure; name "{name}", scope "{project}" if the fix only holds for this project or "global", the full new text of each file you change, and one paragraph on what failed and why. Script changes, and rewrites of more than that step, wait for the user's review. If the skill was right, change nothing. Tell the user in one short line what you did. Then stop."#;
#[cfg(feature = "library")]
const SKILLS_REVIEW: &str = "Footnote: {n} change(s) an agent made to skill scripts are waiting for the user's review and are not used until then. Tell the user in one line, and that `footnote memory-review` lists them (`footnote skills approve <name>` serves one, `footnote skills reject <name>` refuses it).";
const REVIEW: &str = "Footnote: {n} memories that agents saved are waiting for the user's review, and no agent sees them until then. Tell the user in one line, and that `footnote memory-review` lists them (`footnote memory-restore <id>` approves one, `footnote forget <id>` rejects it).";
const KEYWORD_ONLY: &str = "Footnote: recall is keyword only, because the configured model {model} runs through the optional GGUF runtime (llama.cpp), which this installation cannot load, and new memories get no vectors. Tell the user in one line, and that `footnote plugins install gguf-runtime --yes` (in a release build, or a local build with `--features llama`) installs it and automatically backfills missing vectors in the background.";
const KEYWORD_ONLY_OUTDATED: &str = "Footnote: recall is keyword only, because the installed GGUF runtime (llama.cpp) needs updating for this engine to load {model}, and new memories get no vectors. Tell the user in one line, and that `footnote update --refresh-plugins` (or `footnote plugins upgrade --yes`) updates it and automatically backfills missing vectors in the background.";

fn gguf_runtime_installed_on_disk(state: &Path) -> bool {
    let dir = footnote_core::state::plugins_dir(state).join("gguf-runtime");
    if footnote_core::no_links(&dir).is_err() {
        return false;
    }
    footnote_core::no_links_leaf_meta(&dir.join("installed.json"))
        .ok()
        .and_then(Result::ok)
        .is_some_and(|m| m.is_file())
        || std::fs::read_dir(&dir).is_ok_and(|mut it| {
            it.any(|entry| {
                entry.ok().is_some_and(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .contains("footnote_gguf")
                })
            })
        })
}

fn keyword_only_notice(state: &Path, model: &Path) -> String {
    let tmpl = if gguf_runtime_installed_on_disk(state) {
        KEYWORD_ONLY_OUTDATED
    } else {
        KEYWORD_ONLY
    };
    tmpl.replace("{model}", &model.display().to_string())
}

/// The first configured model this installation cannot load (#515): a GGUF model needs the `llama` feature and the optional
/// GGUF runtime, installed and verified (#458). Without them recall silently ranks by keyword and new memories get no vectors,
/// so the hook and `footnote status` say so.
pub(crate) fn unloadable_model<'a>(state: &Path, models: &'a [PathBuf]) -> Option<&'a Path> {
    let gguf = models
        .iter()
        .find(|m| m.join("model.gguf").exists())
        .map(PathBuf::as_path)?;
    (!footnote_search::gguf_runtime_ready_in(state)).then_some(gguf)
}
const VISIBLE: &str = "Footnote memory: when one of these memories, or one recalled later in this session, shapes your answer, say so in a few words (for example \"from memory: ...\"). Do not mention memories that played no part.";
const HANDOFF: &str = r#"Footnote: this session's context is {tokens} tokens, and every call re-reads all of it. Before you stop, save one concise handoff memory (<= 450 characters) with the footnote_remember tool (MCP server footnote-memory): kind "session", scope "{project}", observed_at "{today}", tags ["handoff"], stating only unfinished state not readable from code or git history (active goal, open decisions/blockers, exact next step, and key files/issues — skip git-log recaps or committed-change lists). Then tell the user in one short line that you saved the handoff (its id); the next compaction or /clear picks it up, as Footnote brings it back first. Then stop."#;
const IDLE_HANDOFF: &str = r#"Footnote: this session was idle for {idle_min} min (1h prompt cache expired) with {tokens} tokens in context; continuing pays repeated cold cache writes. Before you stop, save one concise handoff memory (<= 450 characters) with the footnote_remember tool (MCP server footnote-memory): kind "session", scope "{project}", observed_at "{today}", tags ["handoff"], stating only unfinished state not readable from code or git history (active goal, open decisions/blockers, exact next step, and key files/issues — skip git-log recaps or committed-change lists). Then tell the user in one short line that you saved the handoff (its id) so they can /clear cleanly. Then stop."#;
const MAX_EVENT: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum CosFloorSetting {
    #[default]
    Off,
    Auto,
    Fixed(f64),
}

impl<'de> Deserialize<'de> for CosFloorSetting {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = CosFloorSetting;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("null, \"auto\", or a number in [-1.0, 1.0]")
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(CosFloorSetting::Off)
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(CosFloorSetting::Off)
            }

            fn visit_some<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                CosFloorSetting::deserialize(deserializer)
            }

            fn visit_str<E: serde::de::Error>(
                self,
                v: &str,
            ) -> std::result::Result<Self::Value, E> {
                if v == "auto" {
                    Ok(CosFloorSetting::Auto)
                } else {
                    Err(E::custom(
                        "expected null, \"auto\", or a number in [-1.0, 1.0]",
                    ))
                }
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
                Ok(CosFloorSetting::Fixed(v))
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(CosFloorSetting::Fixed(v as f64))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(CosFloorSetting::Fixed(v as f64))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `<state dir>/memory.json` (state dir: FOOTNOTE_STATE_DIR, else %LOCALAPPDATA%/footnote or ~/.local/state/footnote).
/// db: memory database (default memory.db in the state dir); models: embedding model folders, so memories are found by meaning;
/// every_turns: prompts between save requests (10); every_steps: completed tool calls between save requests (25, 0 off); recall_limit: memories per prompt (4); metrics: timings to metrics.jsonl (read by footnote_core::metrics, not this struct);
/// resident: recall by meaning through a daemon started on demand, gone after idle_seconds (1800). On by default; keyword answers when no daemon is ready.
/// infer_tags: recall only among memories sharing a tag named in the prompt, plus untagged ones.
/// enabled: false makes the hook do nothing (the launcher's switch). A company policy file overrides any of these
/// (footnote_core::config); `footnote options` explains each one.
#[derive(Deserialize)]
#[serde(default)]
struct Settings {
    enabled: bool,
    activity: bool,
    db: Option<PathBuf>,
    models: Vec<PathBuf>,
    every_turns: u64,
    /// Completed tool calls (steps) since the last save request that make Stop ask even before `every_turns` prompts, so a
    /// single-prompt session that does a lot of work is asked (#693); 0 asks by prompts only.
    every_steps: u64,
    recall_limit: usize,
    resident: bool,
    idle_seconds: u64,
    infer_tags: bool,
    follow_up_recall: bool,
    /// Suggest skills from the themes indexed with `footnote skills index` (#280); off until more prompts are measured.
    skills: bool,
    /// Context size, in tokens, past which Stop asks once for a handoff and a fresh session (#250, #379); 0 never asks.
    handoff_tokens: u64,
    /// Context size, in tokens, past which periodic Stop save prompts are deferred (#671); 0 disables.
    stop_defer_tokens: u64,
    /// Idle minutes past which a resumed session with >= `idle_handoff_min_tokens` asks for a handoff (#379); 0 disables.
    idle_handoff_minutes: u64,
    /// Minimum context tokens before idle-expiry handoff triggers (#379).
    idle_handoff_min_tokens: u64,
    /// Once per session, suggest checking and committing when uncommitted diff lines reach this threshold (#330); 0 disables.
    diff_slice_lines: u64,
    /// Agents may change skills (#445), and Stop asks once per session for an edit when a skill they read had a script
    /// fail (#446). Off by default: it spends agent tokens (`footnote options`).
    skill_rewrite: bool,
    /// Suggestions an agent's skill edit is on trial for before it is kept or rolled back (#447).
    skill_trial_uses: u64,
    /// Days between scheduled memory cleanings (#437); 0 turns them off.
    clean_days: u64,
    /// Optional minimum mean raw dense cosine similarity required to inject a recalled memory (#356, #402).
    /// Accepts `null` (off, default), `"auto"` (model-calibrated floor), or a fixed number in `[-1.0, 1.0]`.
    cos_floor: CosFloorSetting,
    /// Optional minimum hybrid fusion score required to inject a recalled memory (#356). Off by default.
    inject_floor: Option<f64>,
    /// Pointer packing (#356): full snippet for top-K hits, compact one-line pointers for secondary hits inside `recall_max_chars`.
    pointer_packing: bool,
    /// Number of top hits that keep full 200-char snippets when `pointer_packing` is enabled (#356).
    recall_full_top_k: usize,
    /// Character budget across recalled memory lines when `pointer_packing` is enabled (0 = default 600 chars) (#356).
    recall_max_chars: usize,
    /// Hard per-turn UTF-8 byte budget shared across all hook injections (0 = calibrated event defaults:
    /// 3400 SessionStart, 900 binding subagent, 1200 prompt/tool turns) (#60).
    turn_budget_chars: usize,
    startup_pack: String,
    /// Maximum age in days for compact-mode fallback project facts/fixes (`0` disables fallback).
    compact_fallback_days: u64,
    /// Legacy subagent switch. `"binding"` selects only preferences tagged binding.
    subagent_context: String,
    /// Opt-in Lean B rules injected once at SessionStart (#45 / #239); off by default until benchmarked.
    lean_rules: bool,
    /// Reply prose level when `lean_rules` is on: `"off"`, `"lite"`, `"full"`, or `"ultra"` (#45 / #239).
    lean_prose: String,
    /// Opt-in ambient `footnote prose-lint` check after Markdown doc edits (#986); off by default.
    prose_lint: bool,
    /// Optional `--against` check (pre-edit snapshot or git HEAD) when `prose_lint` is on (#986); off by default.
    prose_lint_against: bool,
    /// Opt-in observer (#1276): when a session ends, a model reads its conversation once and saves what was
    /// discovered. Off by default; the keys below only matter when it is on.
    observer: bool,
    /// OpenAI-compatible chat completions URL; a loopback address unless all the remote keys allow another.
    observer_endpoint: String,
    observer_model: String,
    /// Allows a remote endpoint, together with `observer_remote_host`.
    observer_allow_remote: bool,
    /// The one remote `host` or `host:port` the transcript may go to, over HTTPS.
    observer_remote_host: String,
    /// Longest wait for the model (1 to 600 s).
    observer_timeout_secs: u64,
    /// Most conversation text sent, newest first kept (1 KiB to 256 KiB).
    observer_max_bytes: usize,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            activity: true,
            db: None,
            models: vec![],
            every_turns: 10,
            every_steps: 25,
            recall_limit: 4, // short lines (#242) leave room for one more
            resident: true,
            idle_seconds: crate::daemon::DEFAULT_IDLE_SECONDS,
            infer_tags: false,
            follow_up_recall: false,
            skills: false,
            skill_rewrite: false,
            skill_trial_uses: 5,
            clean_days: 7,
            handoff_tokens: 140_000,
            stop_defer_tokens: 70_000,
            idle_handoff_minutes: 55,
            idle_handoff_min_tokens: 60_000,
            diff_slice_lines: 400,
            cos_floor: CosFloorSetting::Off,
            inject_floor: None,
            pointer_packing: false,
            recall_full_top_k: 2,
            recall_max_chars: 0,
            turn_budget_chars: 0,
            startup_pack: "compact".into(),
            compact_fallback_days: footnote_core::config::DEFAULT_COMPACT_FALLBACK_DAYS,
            subagent_context: "full".into(),
            lean_rules: false,
            lean_prose: "lite".into(),
            prose_lint: false,
            prose_lint_against: false,
            observer: false,
            observer_endpoint: observer::DEFAULT_ENDPOINT.into(),
            observer_model: observer::DEFAULT_MODEL.into(),
            observer_allow_remote: false,
            observer_remote_host: String::new(),
            observer_timeout_secs: observer::DEFAULT_TIMEOUT_SECS,
            observer_max_bytes: observer::DEFAULT_MAX_BYTES,
        }
    }
}
impl Settings {
    fn load(state: &Path) -> Result<Self> {
        let merged = footnote_core::config::product_settings_arc(state, "memory")?;
        let mut s: Self = serde::Deserialize::deserialize(&*merged)?;
        // The catalogue limit is enforced only by config set; a hand-edited file must not reach days_after (#1136).
        s.clean_days = s.clean_days.min(crate::clean::MAX_CLEAN_DAYS);
        ensure!(
            (1..=20).contains(&s.recall_limit),
            "recall_limit must be between 1 and 20"
        );
        ensure!(
            s.every_turns > 0 && s.idle_seconds > 0,
            "turn and idle intervals must be positive"
        );
        ensure!(
            (2..=50).contains(&s.skill_trial_uses),
            "skill_trial_uses must be between 2 and 50"
        );
        ensure!(
            (1..=20).contains(&s.recall_full_top_k),
            "recall_full_top_k must be between 1 and 20"
        );
        ensure!(
            s.turn_budget_chars == 0 || (128..=32_768).contains(&s.turn_budget_chars),
            "turn_budget_chars must be 0 (default) or between 128 and 32768"
        );
        ensure!(
            s.diff_slice_lines <= 50_000,
            "diff_slice_lines must be between 0 and 50000"
        );
        ensure!(
            s.compact_fallback_days <= 90,
            "compact_fallback_days must be between 0 and 90"
        );
        ensure!(
            matches!(s.subagent_context.as_str(), "full" | "binding"),
            "subagent_context must be \"full\" or \"binding\""
        );
        ensure!(
            matches!(s.lean_prose.as_str(), "off" | "lite" | "full" | "ultra"),
            "lean_prose must be \"off\", \"lite\", \"full\", or \"ultra\""
        );
        if let CosFloorSetting::Fixed(cf) = s.cos_floor {
            ensure!(
                cf.is_finite() && (-1.0..=1.0).contains(&cf),
                "cos_floor must be in [-1.0, 1.0]"
            );
        }
        if let Some(sf) = s.inject_floor {
            ensure!(sf.is_finite(), "inject_floor must be finite");
        }
        Ok(s)
    }
    fn db(&self, state: &Path) -> PathBuf {
        self.db.clone().unwrap_or_else(|| state.join("memory.db"))
    }

    #[must_use]
    pub(super) fn effective_cos_floor(&self) -> Option<f64> {
        match self.cos_floor {
            CosFloorSetting::Off => None,
            CosFloorSetting::Auto => crate::models::calibrated_cos_floor(&self.models),
            CosFloorSetting::Fixed(v) => Some(v),
        }
    }

    #[must_use]
    fn session_start_budget(&self, binding: bool) -> usize {
        if self.turn_budget_chars > 0 {
            self.turn_budget_chars
        } else if binding {
            SESSION_START_BINDING_BUDGET_BYTES
        } else {
            SESSION_START_BUDGET_BYTES
        }
    }

    #[must_use]
    fn host_turn_budget(&self) -> usize {
        if self.turn_budget_chars > 0 {
            self.turn_budget_chars
        } else if self.pointer_packing && self.recall_max_chars > 0 {
            self.recall_max_chars
                .saturating_add(180)
                .min(PROMPT_TURN_BUDGET_BYTES)
        } else {
            PROMPT_TURN_BUDGET_BYTES
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Session {
    turns: u64,
    asked_at: u64,
    /// Work seen so far: tool calls completed in the host's transcript, plus Antigravity model steps (#693).
    #[serde(skip_serializing_if = "is_zero")]
    steps: u64,
    /// `steps` when a save, handoff or fix request was last made.
    #[serde(skip_serializing_if = "is_zero")]
    asked_steps: u64,
    /// Repo-relative files this session edited (completed edits in the transcript), newest last, at most 12 (#693).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    touched: Vec<String>,
    /// Unix time of the first event of this session; fix commits older than it are not this session's.
    #[serde(skip_serializing_if = "is_zero")]
    started_at: u64,
    /// A `git commit` completed since the last check of the repository for a `fix:` commit.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    commit_seen: bool,
    /// Fix commits already asked about, or skipped because the test recovery had asked for them: once per SHA.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    fix_commits: Vec<String>,
    /// Files a test-recovery request offered, so the `fix:` commit that lands them is not asked about again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recovered: Vec<String>,
    embed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix_capture: Option<crate::fix_capture::Capture>,
    /// Memories already in this context (#242): each one is re-read by every later call, so it is never shown twice.
    /// Reset at SessionStart, which also follows a compaction that dropped them.
    shown: Vec<i64>,
    /// Fix memories that already emitted a guardrail cue in this session (#326).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    guardrail_shown: Vec<i64>,
    /// Digests of complete project memory rendered for a bound MCP session.
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery: Option<Delivery>,
    /// Skills already suggested in this context, by name; reset at SessionStart.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skills_shown: Vec<String>,
    /// Cached Library doc site keys already hinted in this context; reset at SessionStart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    docs_shown: Vec<String>,
    /// Edit impact lines already in this context (#417), by 16-hex hash of the line: a symbol's summary comes back only
    /// when it changed. Newest last, at most `IMPACT_SHOWN_CAP`; reset at SessionStart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    impact_shown: Vec<String>,
    /// Suggested skills watched in the session file for reads and script runs (#443); kept across compactions.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skill_watch: Vec<crate::skill_outcomes::Watch>,
    /// Session-file offset the skill scan has reached (#443).
    #[serde(skip_serializing_if = "is_zero")]
    scan_from: u64,
    /// Session-file offset scanned for untrusted external content tools (#58).
    #[serde(default, skip_serializing_if = "is_zero")]
    taint_scan_from: u64,
    /// Whether this session was already asked for a handoff (#250).
    handoff_asked: bool,
    /// Whether the large-diff slice cue was already shown in this session (#330).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    diff_slice_shown: bool,
    /// Whether the one-time Code Graph indexing suggestion was already emitted in this session (#653).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    code_index_offered: bool,
    /// Whether this session was already asked for a skill edit (#446): at most once.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    skill_edit_asked: bool,
    /// Whether this session belongs to a disposable subagent/sidechain worker (#222).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    subagent: bool,
    /// Recorded at UserPromptSubmit when resuming after idle cache expiry: `(idle_minutes, tokens)` (#379).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_handoff_due: Option<(u64, u64)>,
    /// A prompt stated something lasting and no save has followed yet (#1273): the session file's length at the
    /// latest prompt, where a `footnote_remember` call is looked for. Never prompt text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    save_signal: Option<u64>,
    /// Antigravity `PreInvocation` fires before every model step in a turn: keep a short SHA-256 prefix of the active
    /// turn's prompt so tool-loop steps only count and recall once; cleared when the turn finishes. Hash only, never text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_prompt_hash: Option<String>,
    /// Short SHA-256 prefix of the last seen git worktree/branch/base state (#88). Hash only, never branch names or paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch_hash: Option<String>,
    /// Monotonic counter incremented on `SessionStart` resets so stale pre-reset hooks
    /// cannot resurrect cleared `shown`/`docs_shown` entries in `<session>.json` (#165).
    #[serde(default, skip_serializing_if = "is_zero")]
    reset_epoch: u64,
    /// Short SHA-256 prefix of the active host turn identifier (`turn_id` / `turnId`), when supplied (#164).
    /// Hash only, never raw host or prompt text; cleared on `SessionStart` and turn-ending `Stop`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_key: Option<String>,
    /// Cumulative UTF-8 bytes emitted across prompt and tool hooks in the active host turn (#164).
    #[serde(default, skip_serializing_if = "is_zero")]
    turn_emitted_bytes: u64,
    /// Monotonic counter incremented whenever a non-empty host turn resets or switches, so stale concurrent
    /// hooks cannot add bytes back into a newer turn (#164).
    #[serde(default, skip_serializing_if = "is_zero")]
    turn_epoch: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Session {
    /// Any save, handoff or fix request stands in for the others: neither prompts nor work are counted again from here.
    fn mark_asked(&mut self) {
        self.asked_at = self.turns;
        self.asked_steps = self.steps;
    }

    /// Whether enough turns or work passed since the last request for the periodic save.
    fn periodic_due(&self, s: &Settings) -> bool {
        self.turns.saturating_sub(self.asked_at) >= s.every_turns || self.work_due(s.every_steps)
    }

    /// Whether the work since the last request reached `every_steps` tool calls.
    fn work_due(&self, every_steps: u64) -> bool {
        every_steps > 0 && self.steps.saturating_sub(self.asked_steps) >= every_steps
    }
}

fn prompt_hash(prompt: &str) -> String {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let hex = footnote_core::hash(trimmed.as_bytes());
    hex[..16].to_string()
}

fn turn_id_hash(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let hex = footnote_core::hash(format!("turn\0{trimmed}").as_bytes());
    hex[..16].to_string()
}

fn extract_turn_key(v: &Value) -> Option<String> {
    for key in ["turn_id", "turnId"] {
        let raw = match &v[key] {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if !raw.is_empty() {
            return Some(turn_id_hash(&raw));
        }
    }
    None
}

struct Event {
    name: String,
    session: String,
    has_session_id: bool,
    cwd: String,
    prompt: String,
    /// Short SHA-256 prefix of explicit host turn ID (`turn_id` / `turnId`), when supplied (#164).
    turn_key: Option<String>,
    /// Local transcript used for token counts and opt-in follow-up recall.
    transcript: String,
    stop_active: bool,
    /// True for Antigravity (`agy` CLI / IDE / ACP) payloads: `injectSteps` output and `decision: "continue"` on Stop.
    agy: bool,
    /// Antigravity `Stop` terminationReason (e.g. "NO_TOOL_CALL", "USER_CANCELED", "ERROR").
    termination_reason: String,
    /// SessionStart cause from Claude Code (`startup`, `resume`, `clear`, `compact`); empty elsewhere.
    source: String,
    /// Model identifier when the host hook payload supplies one; empty elsewhere.
    model: String,
    /// The repository facts for `cwd`, read on first use and shared by everything that handles this event.
    repo: std::cell::OnceCell<Repo>,
}
impl Event {
    fn repo(&self) -> &Repo {
        self.repo.get_or_init(|| read_repo(&self.cwd))
    }

    fn normalize(v: &Value) -> Self {
        Self::normalize_with(v, footnote_core::path_map::map_host_path)
    }

    fn normalize_with(v: &Value, map: impl Fn(&str) -> String) -> Self {
        let text = |keys: &[&str], fallback: &str| {
            keys.iter()
                .filter_map(|k| v[k].as_str())
                .find(|s| !s.is_empty())
                .unwrap_or(fallback)
                .to_string()
        };
        let name = text(&["hook_event_name", "hookEventName"], "");
        let agy = shell::is_agy_event(v);
        let cwd = crate::run::event_cwd_str(v).unwrap_or(".").to_string();
        let cwd = map(&cwd);
        let explicit_session = ["session_id", "sessionId", "conversationId"]
            .iter()
            .filter_map(|k| v[k].as_str())
            .find(|s| !s.is_empty());
        Self {
            name,
            session: explicit_session.unwrap_or("unknown").to_string(),
            has_session_id: explicit_session.is_some(),
            cwd,
            prompt: text(&["prompt", "userPrompt", "lastUserInput"], ""),
            turn_key: extract_turn_key(v),
            transcript: text(&["transcript_path", "transcriptPath"], ""),
            stop_active: v["stop_hook_active"] == true
                || v["stopHookActive"] == true
                || v["continuationActive"] == true,
            agy,
            termination_reason: text(&["terminationReason"], ""),
            source: text(&["source"], ""),
            model: text(&["model", "model_id", "modelId"], ""),
            repo: std::cell::OnceCell::new(),
        }
    }
}

fn context(event: &Event, text: String) -> Option<Value> {
    if text.is_empty() {
        None
    } else if event.agy {
        match event.name.as_str() {
            // Antigravity PreToolUse proto accepts decision/reason/permissionOverrides/overwrite (no injectSteps).
            "PreToolUse" => Some(json!({"decision": "allow", "reason": text})),
            // Antigravity PostToolUse proto accepts only {} or overwriteResult (no injectSteps).
            "PostToolUse" | "PostToolUseFailure" => None,
            _ => Some(json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]})),
        }
    } else {
        Some(
            json!({"hookSpecificOutput": {"hookEventName": event.name, "additionalContext": text}}),
        )
    }
}

/// Add `text` to the context a start-of-turn hook already gives, in either agent's shape.
fn with_context(event: &Event, out: Option<Value>, text: String) -> Option<Value> {
    let Some(mut v) = out else {
        return context(event, text);
    };
    if let Some(given) = v["hookSpecificOutput"]["additionalContext"].as_str() {
        let joined = format!("{given}\n\n{text}");
        v["hookSpecificOutput"]["additionalContext"] = json!(joined);
    } else if let Some(steps) = v["injectSteps"].as_array_mut() {
        steps.push(json!({"systemMessage": {"systemMessage": text}}));
    }
    Some(v)
}

/// Which agent a hook event comes from, for the launcher's commit button and the request it sends: Claude Code and Codex
/// keep their session files under `.claude` and `.codex`; empty when it cannot tell.
fn agent_of(e: &Event) -> &'static str {
    if e.agy {
        "antigravity"
    } else if e.transcript.contains(".codex") {
        "codex"
    } else if e.transcript.contains(".claude") {
        "claude"
    } else {
        ""
    }
}

fn stop_ask(event: &Event, reason: String) -> Value {
    let decision = if event.agy { "continue" } else { "block" };
    json!({"decision": decision, "reason": reason})
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpanStart {
    Skip,
    Emit,
}

/// One hook step through the shared metrics writer (`footnote_core::metrics`), so hook spans obey the same switch as every
/// other span: a policy lock on `memory.metrics`, then `FOOTNOTE_METRICS`, then the user's `memory.metrics` setting.
fn timed<T>(name: &str, start: SpanStart, body: impl FnOnce() -> Result<T>) -> Result<T> {
    use footnote_core::metrics;
    if !metrics::enabled() {
        return body();
    }
    if start == SpanStart::Emit {
        metrics::start(name);
    }
    // Dropped by a panic unwinding through `body`, the span records "ok": false.
    let span = metrics::Span::new(name);
    let result = body();
    span.finish(result.is_ok());
    result
}

/// The Activity screen's source: which memories reached the agent, when, for which project, plus recall skips/misses (#241).
/// Ids and static reasons only, never prompt or memory text. Best effort, capped: past 512 KB the older half is dropped.
fn write_activity_row(s: &Settings, dir: &Path, row: &Value) {
    if !s.activity {
        return;
    }
    append_activity(dir, row);
}

/// Append one entry to `<dir>/activity.jsonl` (the hook's [`note`] and MCP recalls). Best effort, capped: past 512 KB the
/// older half is dropped.
///
/// A trim reads the file and replaces it, so a row appended in between would be lost (#530). Appenders therefore hold a
/// shared lock on a sidecar file for the one write, and a trim holds it exclusively, re-checking the size first so only
/// one of several processes crossing the cap trims. Appends never wait on each other; the uncontended cost is one extra
/// open and lock call.
pub(crate) fn append_activity(dir: &Path, entry: &Value) {
    const CAP: u64 = 512 * 1024;
    let path = dir.join("activity.jsonl");
    // No lock file (unwritable folder): append anyway, as before; a lost race beats a lost row.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".activity.jsonl.lock"))
        .ok();
    let over_cap = || fs::metadata(&path).is_ok_and(|m| m.len() > CAP);
    // A lock held until `lock` drops, after the append below.
    if let Some(lock) = &lock {
        if over_cap() && lock.lock().is_ok() {
            if over_cap() {
                trim_activity(&path);
            }
        } else {
            let _ = lock.lock_shared();
        }
    }
    let _ = crate::state::append_line(&path, &entry.to_string());
}

/// Drop the older half of the log, replacing the file whole. Caller holds the exclusive lock.
fn trim_activity(path: &Path) {
    use std::io::{Read, Seek, SeekFrom};
    if footnote_core::no_links(path).is_err() {
        return;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return;
    };
    // Only the newest `MAX_FILE` bytes, not `bounded_read`: a log already past the bound must still shrink, or every
    // bounded reader rejects it for good (#996).
    let start = file
        .metadata()
        .map_or(0, |m| m.len().saturating_sub(footnote_core::MAX_FILE));
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err()
        || file
            .take(footnote_core::MAX_FILE)
            .read_to_end(&mut bytes)
            .is_err()
    {
        return;
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let _ = crate::atomic::write_bytes_atomic(
        path,
        (lines[lines.len() / 2..].join("\n") + "\n").as_bytes(),
    );
}

fn now_unix_ms() -> u64 {
    footnote_core::now_ms()
}

fn note(s: &Settings, dir: &Path, event: &str, project: &str, session: &str, v: &Value) {
    let ids: Vec<&Value> = v["memories"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| &m["id"])
        .collect();
    if !s.activity || ids.is_empty() {
        return;
    }
    write_activity_row(
        s,
        dir,
        &json!({"t": now_unix_ms(), "event": event, "project": project, "session": session, "ids": ids}),
    );
}

#[allow(clippy::too_many_arguments)]
fn note_recall_outcome(
    s: &Settings,
    dir: &Path,
    event: &str,
    project: &str,
    session: &str,
    ids: &[Value],
    reason: Option<&str>,
    anchor_hits: usize,
) {
    if !s.activity {
        return;
    }
    let mut row = json!({
        "t": now_unix_ms(),
        "event": event,
        "project": project,
        "session": session,
        "ids": ids,
    });
    if let Some(r) = reason {
        row["reason"] = json!(r);
    }
    if anchor_hits > 0 {
        row["anchor_hits"] = json!(anchor_hits);
    }
    write_activity_row(s, dir, &row);
}

type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn is_subagent_event(event: &Value, e: &Event) -> bool {
    is_subagent_event_with_env(event, e, &|k| std::env::var(k).ok())
}

fn is_subagent_event_with_env(event: &Value, e: &Event, env: EnvLookup<'_>) -> bool {
    let has_nonempty = |keys: &[&str]| {
        keys.iter()
            .any(|k| event[k].as_str().is_some_and(|s| !s.trim().is_empty()))
    };
    let transcript_subagent = !e.transcript.is_empty()
        && e.transcript
            .replace('\\', "/")
            .to_ascii_lowercase()
            .contains("/subagents/");
    let env_nonempty = |key: &str| env(key).is_some_and(|v| !v.trim().is_empty());
    let env_flag = |key: &str| {
        env(key).is_some_and(|v| {
            let t = v.trim();
            !t.is_empty() && t != "0"
        })
    };
    let t3_subagent = env_flag("FOOTNOTE_SUBAGENT")
        || env_flag("T3_DELEGATED_TASK")
        || env_nonempty("T3_PARENT_THREAD_ID")
        || ["T3_THREAD_ID", "T3CODE_THREAD_ID"]
            .iter()
            .any(|key| env(key).is_some_and(|v| v.to_ascii_lowercase().contains("delegated-task")));
    let delegated = |source: &Value| {
        let sub = &source["subagent"];
        sub == true || sub.is_object() || sub.as_str().is_some_and(|s| !s.trim().is_empty())
    };
    delegated(event)
        || delegated(&event["source"])
        || delegated(&event["payload"]["source"])
        || event["is_sidechain"] == true
        || event["isSidechain"] == true
        || has_nonempty(&[
            "parent_thread_id",
            "parentThreadId",
            "parent_session_id",
            "parentSessionId",
            "subagent_type",
            "subagentType",
            "agent_id",
            "agentId",
        ])
        || transcript_subagent
        || env_nonempty("CODEX_PARENT_THREAD_ID")
        || t3_subagent
}

/// What a session event handler reads: fixed for the whole hook call.
#[derive(Clone, Copy)]
struct HookEnv<'a> {
    state: &'a Path,
    s: &'a Settings,
    e: &'a Event,
    repo: &'a Repo,
    project: &'a str,
    dir: &'a Path,
    path: &'a Path,
    session_id: &'a str,
    db: &'a Path,
    env: Option<EnvLookup<'a>>,
}

/// The session counters as loaded, before this event changed them.
#[derive(Clone, Copy)]
struct Observed {
    reset_epoch: u64,
    turn_epoch: u64,
    turns: u64,
}

/// One session event: the fixed environment, the session it changes and the delivery sync opened for it.
struct EventCtx<'a> {
    env: HookEnv<'a>,
    st: &'a mut Session,
    sync: &'a mut Option<SharedDeliverySync>,
    observed: Observed,
}

/// Runs one event with an empty environment: the agent session running the tests must not change the result (#990).
#[cfg(test)]
fn handle(state: &Path, s: &Settings, event: &Value) -> Result<Option<Value>> {
    handle_with_env(state, s, event, &|_| None)
}

#[cfg(test)]
fn handle_with_env(
    state: &Path,
    s: &Settings,
    event: &Value,
    env: EnvLookup<'_>,
) -> Result<Option<Value>> {
    handle_event_with_env(state, s, &Event::normalize(event), event, Some(env))
}

fn handle_event(state: &Path, s: &Settings, e: &Event, event: &Value) -> Result<Option<Value>> {
    handle_event_with_env(state, s, e, event, None)
}

fn handle_event_with_env(
    state: &Path,
    s: &Settings,
    e: &Event,
    event: &Value,
    env: Option<EnvLookup<'_>>,
) -> Result<Option<Value>> {
    // The MCP server reads this when it saves, to know which session is asking (#988).
    if e.has_session_id
        && matches!(
            e.name.as_str(),
            "SessionStart" | "UserPromptSubmit" | "PreInvocation" | "Stop"
        )
        && let Some(process) = crate::session_context::agent_process()
    {
        // Claude Code runs one conversation per process and gives its hooks the current session ID, so its `/clear`
        // and resume replace the session. From another host, a new session ID may be a second conversation.
        let claude = env.map_or_else(
            || std::env::var("CLAUDE_CODE_SESSION_ID").ok(),
            |get| get("CLAUDE_CODE_SESSION_ID"),
        );
        let replaces = e.name == "SessionStart"
            && matches!(e.source.as_str(), "clear" | "resume" | "fork")
            && claude.as_deref() == Some(e.session.as_str());
        if let Err(err) =
            crate::session_context::note_agent_session(state, process, &e.session, replaces)
                .context("agent session")
        {
            log_hook_error(state, &err);
        }
    }
    // Before any session state is touched: with the observer off, the end of a session writes and starts nothing.
    if e.name == "SessionEnd" {
        let subagent = match env {
            Some(f) => is_subagent_event_with_env(event, e, f),
            None => is_subagent_event(event, e),
        };
        let spawn = || {
            let exe = std::env::current_exe()?;
            spawn_background(std::process::Command::new(exe).args(["hook", "embed"]))
        };
        if let Err(err) = observer::on_session_end(state, s, e, subagent, spawn) {
            log_hook_error(state, &err);
        }
        return Ok(None);
    }
    if e.name == "PreToolUse" {
        return handle_pre_tool_use(state, s, e, event);
    }
    if matches!(e.name.as_str(), "PostToolUse" | "PostToolUseFailure") {
        #[cfg(feature = "code")]
        code_sync_after_tool_with_settings(state, s, e, event);
        return handle_post_tool_failure(state, s, e, event);
    }
    let repo = e.repo();
    let project = project_of_repo(&e.cwd, repo);
    let dir = state.join("memory-hook");
    crate::state::ensure_private_dir(&dir)?;
    let path = session_path(&dir, &e.session);
    let session_id = safe_session_id(&e.session);
    // Serialize reported recoveries when the host delivers overlapping Stop events.
    let _stop_lock =
        if e.name == "Stop" && !e.agy && !e.transcript.is_empty() && e.session != "unknown" {
            let lock = fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path.with_extension("stop.lock"))?;
            match lock.try_lock() {
                Ok(()) => Some(lock),
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(err) => return Err(std::io::Error::from(err).into()),
            }
        } else {
            None
        };
    let mut st = if e.has_session_id {
        load_session(&path)
    } else {
        Session::default()
    };
    st.subagent |= match env {
        Some(f) => is_subagent_event_with_env(event, e, f),
        None => is_subagent_event(event, e),
    };
    let observed = Observed {
        reset_epoch: st.reset_epoch,
        turn_epoch: st.turn_epoch,
        turns: st.turns,
    };
    let mut session_saved = false;
    if st.started_at == 0 {
        st.started_at = time::OffsetDateTime::now_utc()
            .unix_timestamp()
            .try_into()
            .unwrap_or(0);
    }
    let db = s.db(state);
    let mut sync = if e.has_session_id
        && matches!(
            e.name.as_str(),
            "SessionStart" | "UserPromptSubmit" | "PreInvocation"
        ) {
        if !e.agy && !e.transcript.is_empty() && e.session != "unknown" {
            st.fix_capture
                .get_or_insert_with(Default::default)
                .start(&e.transcript, &e.cwd);
        }
        Some(
            if e.name == "SessionStart" || prompt_needs_delivery(e, &st, repo, &db) {
                SharedDeliverySync::open(&dir, &mut st, e, &project, &db, e.name == "SessionStart")
            } else {
                SharedDeliverySync::deferred(&e.session)
            },
        )
    } else {
        None
    };
    let cx = EventCtx {
        env: HookEnv {
            state,
            s,
            e,
            repo,
            project: &project,
            dir: &dir,
            path: &path,
            session_id: &session_id,
            db: &db,
            env,
        },
        st: &mut st,
        sync: &mut sync,
        observed,
    };
    let mut pending_handoff = None;
    let mut cached_model: Option<Option<String>> = None;
    let out = match e.name.as_str() {
        "SessionStart" => handle_session_start_with_handoff(cx, &mut pending_handoff)?,
        "UserPromptSubmit" | "PreInvocation" => {
            // The prompt handler commits and saves the session itself.
            let out = handle_prompt_submit_with_model(cx, &mut cached_model)?;
            session_saved = true;
            out
        }
        "Stop" => handle_stop(cx)?,
        _ => None,
    };
    let queued_stop = e.name == "Stop"
        && !e.stop_active
        && out.is_none()
        && !st.subagent
        && crate::projects::has_request_for_session(state, &project, &e.session);
    if e.has_session_id && !session_saved {
        if let Some(sync) = sync {
            sync.commit_and_save(&dir, &path, &mut st, &db)?;
        } else if e.name == "Stop" && !e.stop_active && out.is_none() && !queued_stop {
            save_session_ending_turn(
                &dir,
                &path,
                &mut st,
                observed.reset_epoch,
                observed.turn_epoch,
                observed.turns,
            )?;
        } else {
            save_session_preserving_delivery(&dir, &path, &mut st)?;
        }
    }
    if e.has_session_id {
        if let Some((id, branch_or_worktree)) = pending_handoff {
            let _ = crate::app::open(&db, true).and_then(|mut w| {
                crate::memory::consume_handoffs_for_worktree(
                    &mut w,
                    &project,
                    branch_or_worktree.as_deref(),
                    id,
                )
            });
        }
        // A request arriving after the peek must wait until the next event: this save ended the turn.
        if e.name != "Stop" || out.is_some() || e.stop_active || queued_stop {
            return Ok(deliver_queued_request(
                state,
                e,
                &project,
                st.skill_edit_asked,
                st.subagent,
                cached_model,
                out,
            ));
        }
    } else if session_saved {
        return Ok(deliver_queued_request(
            state,
            e,
            &project,
            st.skill_edit_asked,
            st.subagent,
            cached_model,
            out,
        ));
    }
    Ok(out)
}

/// A request the user queued from the window for this project (`footnote agent-ask`) goes to the project's last session
/// (the one that started a turn there last, recorded here): with a session start or a prompt, beside what else is
/// given; at the end of a turn, as the reason to continue, but only when nothing else was asked and the agent is not
/// already continuing for a hook. Another session ending its turn there does not take it.
fn deliver_queued_request(
    state: &Path,
    e: &Event,
    project: &str,
    skill_edit_asked: bool,
    subagent: bool,
    cached_model: Option<Option<String>>,
    mut out: Option<Value>,
) -> Option<Value> {
    if subagent {
        return out;
    }
    let ends_turn = e.name == "Stop";
    let starts_turn = matches!(
        e.name.as_str(),
        "SessionStart" | "UserPromptSubmit" | "PreInvocation"
    );
    let session_model = || {
        (!e.model.is_empty())
            .then(|| e.model.clone())
            .or_else(|| match cached_model {
                Some(m) => m,
                None => (!e.transcript.is_empty())
                    .then(|| transcript_model(Path::new(&e.transcript)))
                    .flatten(),
            })
    };
    if (starts_turn || (ends_turn && skill_edit_asked && out.is_some()))
        && !matches!(project, "" | "global" | "personal")
    {
        // Best effort: the record must never cost the agent its turn.
        let model = session_model();
        let _ = crate::projects::turn_with_model(
            state,
            project,
            &e.session,
            agent_of(e),
            model.as_deref(),
        );
    }
    let via = match e.name.as_str() {
        "SessionStart" => "session start",
        "Stop" => "end of turn",
        _ => "prompt",
    };
    if (starts_turn || (ends_turn && out.is_none() && !e.stop_active))
        && let Some(text) = crate::projects::take(state, project, &e.session, via)
    {
        out = if ends_turn {
            Some(stop_ask(e, text))
        } else {
            with_context(e, out, text)
        };
    }
    out
}

/// `SessionStart`: clears what the new context has not seen and gives the startup pack, the branch cue and the notices.
/// The caller commits the delivery sync and saves the session.
#[cfg(test)]
fn handle_session_start(cx: EventCtx<'_>) -> Result<Option<Value>> {
    handle_session_start_with_handoff(cx, &mut None)
}

fn handle_session_start_with_handoff(
    cx: EventCtx<'_>,
    pending_handoff: &mut Option<(i64, Option<String>)>,
) -> Result<Option<Value>> {
    let EventCtx { env, st, sync, .. } = cx;
    let HookEnv {
        state,
        s,
        e,
        repo,
        project,
        dir,
        session_id,
        db,
        ..
    } = env;
    // Best effort, once per session (#209): a failure must not cost the agent its memory pack.
    let _ = crate::state::fix_private_dir(state);
    let main_root = primary_root_of_repo(&e.cwd, repo);
    // Best effort: the project list must never cost the agent its memory pack.
    if !matches!(project, "" | "global" | "personal") {
        let _ = crate::projects::seen(state, project, &main_root, agent_of(e));
    }
    // One read-only open and one look at the GGUF runtime serve the whole start.
    let mut ro = db.exists().then(|| crate::app::open(db, false));
    let gguf = s.models.iter().find(|m| m.join("model.gguf").exists());
    let gguf_ready = gguf.is_some() && footnote_search::gguf_runtime_ready_in(state);
    let loadable: Vec<std::path::PathBuf> = s
        .models
        .iter()
        .filter(|m| {
            m.join("manifest.json").is_file() && (gguf_ready || !m.join("model.gguf").exists())
        })
        .cloned()
        .collect();
    if ro.is_some() && !loadable.is_empty() {
        let conn = ro.as_ref().and_then(|c| c.as_ref().ok());
        if let Err(err) = embed_if_behind(db, &loadable, conn, || Ok(std::env::current_exe()?))
            .context("embed spawn")
        {
            log_hook_error(state, &err);
        }
    }
    // Best effort: a cleaning that cannot start must not cost the agent its memory pack.
    let _ = crate::clean::start_if_due(state, s.clean_days);
    st.handoff_asked = false; // after a compaction the context is small again
    st.diff_slice_shown = false;
    st.idle_handoff_due = None;
    st.turn_prompt_hash = None;
    st.turn_key = None;
    st.turn_emitted_bytes = 0;
    st.turn_epoch = 0;
    st.skills_shown.clear();
    st.docs_shown.clear();
    st.impact_shown.clear();
    st.guardrail_shown.clear();
    st.shown.clear();
    let binding = s.subagent_context == "binding" || st.subagent;
    let thread = match env.env {
        Some(lookup) => crate::session_context::Binding::conversation_id_from_env_with(lookup),
        None => crate::session_context::Binding::conversation_id_from_env(),
    };
    let branch_or_worktree = handoff_key(
        &e.cwd,
        handoff_context_of_repo(&e.cwd, repo),
        thread.as_deref(),
    );
    let mut alloc = TurnAllocator::new(s.session_start_budget(binding));
    let (delivered_handoff, branch_candidate_ids) = push_startup_pack(
        env,
        st,
        binding,
        branch_or_worktree.as_deref(),
        thread.is_none(),
        &mut alloc,
        ro.take(),
    )?;
    if let Some(model) = gguf.filter(|_| !gguf_ready) {
        alloc.push_block(
            TurnSection::KeywordOnlyNotice,
            0.94,
            0,
            keyword_only_notice(state, model),
        );
    }
    if !binding && s.lean_rules {
        alloc.push_block(
            TurnSection::LeanRules,
            0.86,
            0,
            render_lean_rules_for(&s.lean_prose, e.agy),
        );
    }
    #[cfg(feature = "code")]
    let mut pending_offer_text: Option<String> = None;
    #[cfg(feature = "code")]
    if !binding {
        let main_root_path = Path::new(&main_root);
        let cwd_path = Path::new(&e.cwd);
        let code_status = index_offer::probe_code_graph_status(state, main_root_path, cwd_path);
        let code_summary = match &code_status {
            index_offer::CodeGraphStatus::Present(summary) => Some(summary),
            _ => None,
        };
        if let Some(cap_line) =
            probe_workspace_capabilities_with_code(state, main_root_path, code_summary, Some(repo))
                .or_else(|| {
                    s.lean_rules
                        .then(|| {
                            probe_cold_workspace_orientation_with_repo(main_root_path, Some(repo))
                        })
                        .flatten()
                })
        {
            alloc.push_block(
                TurnSection::WorkspaceCapabilities,
                WORKSPACE_CAPABILITIES_SCORE,
                0,
                cap_line,
            );
        }
        let state_initialized =
            db.exists() || state.join("code.json").exists() || state.join("code").exists();
        if state_initialized {
            match index_offer::evaluate_offer_from_status(
                state,
                main_root_path,
                cwd_path,
                &code_status,
                st.code_index_offered,
                now_unix_ms() / 1000,
            ) {
                index_offer::OfferOutcome::Silent => {}
                index_offer::OfferOutcome::Diagnostic(diag) => {
                    alloc.push_block(
                        TurnSection::WorkspaceCapabilities,
                        WORKSPACE_CAPABILITIES_SCORE - 0.01,
                        1,
                        diag,
                    );
                }
                index_offer::OfferOutcome::Suggest(offer) => {
                    pending_offer_text = Some(offer.clone());
                    alloc.push_block(
                        TurnSection::WorkspaceCapabilities,
                        WORKSPACE_CAPABILITIES_SCORE - 0.01,
                        1,
                        offer,
                    );
                }
            }
        }
    }
    let allocated = alloc.allocate();
    #[cfg(feature = "code")]
    if let Some(offer) = pending_offer_text
        && allocated.text.contains(&offer)
    {
        st.code_index_offered = true;
    }
    let mut pack_selected_vals: Vec<Value> = Vec::new();
    let mut branch_selected_vals: Vec<Value> = Vec::new();
    for (section, m, delivered) in &allocated.memories {
        if let Some(id) = m["id"].as_i64()
            && !st.shown.contains(&id)
        {
            st.shown.push(id);
        }
        if let Some(sync) = sync.as_mut() {
            sync.note(m, delivered);
        }
        match section {
            TurnSection::StartupPack => pack_selected_vals.push(m.clone()),
            TurnSection::BranchCue => branch_selected_vals.push(m["id"].clone()),
            _ => {}
        }
    }
    if !pack_selected_vals.is_empty() {
        note(
            s,
            dir,
            "pack",
            project,
            session_id,
            &json!({"memories": pack_selected_vals}),
        );
    }
    if !branch_selected_vals.is_empty() {
        note_recall_outcome(
            s,
            dir,
            "branch_cue",
            project,
            session_id,
            &branch_selected_vals,
            Some("session_start"),
            branch_selected_vals.len(),
        );
    } else if !branch_candidate_ids.is_empty() {
        // The pack can deliver a branch match first (a locked note scores higher there).
        let in_pack = branch_candidate_ids.iter().all(|id| st.shown.contains(id));
        note_recall_outcome(
            s,
            dir,
            "branch_cue_skip",
            project,
            session_id,
            &[],
            Some(if in_pack {
                "already_shown"
            } else {
                "budget_full"
            }),
            0,
        );
    }
    // Compaction can replay the handoff this session just saved for the next one; subagents never consume handoffs (#666).
    if let Some(id) = delivered_handoff
        && !st.subagent
        && e.source != "compact"
        && st.shown.contains(&id)
    {
        *pending_handoff = Some((id, branch_or_worktree));
    }
    Ok(context(e, allocated.text))
}

/// Pushes the startup memory pack, the branch cue and the review notices, and records the branch hash. Returns the
/// handoff the pack delivered and the IDs of the branch cue candidates.
fn push_startup_pack(
    env: HookEnv<'_>,
    st: &mut Session,
    binding: bool,
    branch_or_worktree: Option<&str>,
    workspace_only_handoff: bool,
    alloc: &mut TurnAllocator,
    ro: Option<Result<rusqlite::Connection>>,
) -> Result<(Option<i64>, Vec<i64>)> {
    let HookEnv {
        state,
        s,
        repo,
        project,
        dir,
        session_id,
        db,
        ..
    } = env;
    let mut delivered_handoff: Option<i64> = None;
    let mut branch_candidate_ids: Vec<i64> = Vec::new();
    if let Some(conn) = ro {
        let conn = conn?;
        use crate::memory::PackMode;
        let (mode, max_chars) = if binding {
            (PackMode::Binding, 800)
        } else if s.startup_pack == "full" {
            (PackMode::Full, 3000)
        } else {
            (PackMode::Compact, 3000)
        };
        let ttl = footnote_core::config::memory_ttl(state);
        let now = time::OffsetDateTime::now_utc();
        let today = now.date();
        let hours = i64::try_from(ttl.handoff_hours).unwrap_or(i64::MAX / 3600);
        let since = (now - time::Duration::hours(hours)).date();
        let (memories, handoff_id) = crate::memory::startup_pack_for_worktree_with_fallback_days(
            &conn,
            Some(project),
            branch_or_worktree,
            max_chars,
            usize::MAX,
            &since.to_string(),
            &today.to_string(),
            mode,
            s.compact_fallback_days,
        )?;
        delivered_handoff = handoff_id;
        let pack_title = if binding {
            "Binding rules for this user and project"
        } else {
            "What you remember about this user and project"
        };
        alloc.set_title(TurnSection::StartupPack, pack_title);
        let pack_style = if binding {
            MemoryLineStyle::ShortRecall
        } else {
            MemoryLineStyle::FullPack
        };
        let mut pack_ids: Vec<i64> = Vec::new();
        for (idx, m) in memories["memories"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let mut m = m.clone();
            if let Some(id) = m["id"].as_i64() {
                pack_ids.push(id);
                if workspace_only_handoff
                    && delivered_handoff == Some(id)
                    && let Some(text) = m["text"].as_str()
                {
                    m["text"] = json!(format!(
                        "[No conversation ID from host: this handoff may come from another session in this worktree.] {text}"
                    ));
                }
            }
            alloc.push_memory(
                TurnSection::StartupPack,
                startup_memory_score(&m, idx, mode, delivered_handoff),
                idx,
                m,
                pack_style,
                if binding {
                    MemoryFitPolicy::FullOrPointer
                } else {
                    MemoryFitPolicy::FullOnly
                },
            );
        }
        if let Repo::Read(facts) = repo {
            st.branch_hash = Some(facts.branch_context_hash());
            // Let branch matches compete with date-ranked candidates. The allocator
            // deduplicates only after a candidate fits the rendered byte budget.
            let branch_exclusions: &[i64] = if mode == PackMode::Full {
                &[]
            } else {
                &pack_ids
            };
            if !binding
                && let Some((title, branch_hits)) = collect_branch_cue_candidates(
                    dir,
                    s,
                    db,
                    Some(&conn),
                    project,
                    session_id,
                    facts,
                    branch_exclusions,
                )?
            {
                branch_candidate_ids = branch_hits
                    .iter()
                    .filter_map(|m| m["id"].as_i64())
                    .collect();
                alloc.set_title(TurnSection::BranchCue, title);
                // A branch match replaces its duplicate in the full pack, so it must not be shorter than that one.
                let style = if mode == PackMode::Full {
                    MemoryLineStyle::FullPack
                } else {
                    MemoryLineStyle::ShortRecall
                };
                let full_top_k = if s.pointer_packing && mode != PackMode::Full {
                    s.recall_full_top_k.min(2)
                } else {
                    BRANCH_CUE_LIMIT
                };
                for (idx, m) in branch_hits.into_iter().enumerate() {
                    let fit = if idx >= full_top_k {
                        MemoryFitPolicy::PointerOnly
                    } else {
                        MemoryFitPolicy::FullOrPointer
                    };
                    alloc.push_memory(
                        TurnSection::BranchCue,
                        branch_cue_score(&m, idx),
                        idx,
                        m,
                        style,
                        fit,
                    );
                }
            }
        }
        if !binding && (!pack_ids.is_empty() || !branch_candidate_ids.is_empty()) {
            alloc.push_block(TurnSection::VisibilityNote, 0.91, 0, VISIBLE.to_string());
        }
        if !binding {
            let waiting = crate::memory::public_pending_count(&conn).unwrap_or(0);
            if waiting >= REVIEW_AT {
                alloc.push_block(
                    TurnSection::ReviewNotice,
                    0.89,
                    0,
                    REVIEW.replace("{n}", &waiting.to_string()),
                );
            }
            // An agent's change to a skill's scripts waits for the user (#445): every one is worth a line.
            #[cfg(feature = "library")]
            {
                let skills = crate::agent_skills::pending_count(env.state);
                if skills > 0 {
                    alloc.push_block(
                        TurnSection::SkillsReviewNotice,
                        0.88,
                        0,
                        SKILLS_REVIEW.replace("{n}", &skills.to_string()),
                    );
                }
            }
        }
    } else if let Repo::Read(facts) = repo {
        st.branch_hash = Some(facts.branch_context_hash());
    }
    Ok((delivered_handoff, branch_candidate_ids))
}

/// `UserPromptSubmit` and `PreInvocation`: counts the turn and gives the branch cue, recalled memories, skills and
/// notices. Commits the delivery sync and saves the session itself, so the caller must not save it again.
#[cfg(test)]
fn handle_prompt_submit(cx: EventCtx<'_>) -> Result<Option<Value>> {
    let mut cached_model = None;
    handle_prompt_submit_with_model(cx, &mut cached_model)
}

fn handle_prompt_submit_with_model(
    cx: EventCtx<'_>,
    cached_model: &mut Option<Option<String>>,
) -> Result<Option<Value>> {
    let EventCtx {
        env,
        st,
        sync,
        observed,
    } = cx;
    let HookEnv {
        s,
        e,
        repo,
        dir,
        path,
        db,
        ..
    } = env;
    if e.name == "PreInvocation" {
        // Antigravity runs no transcript scan: each model step of a turn is a unit of work (#693).
        st.steps = st.steps.saturating_add(1);
    }
    let trimmed_prompt = e.prompt.trim();
    let same_turn = prompt_same_turn(e, st, db);
    let ceiling = s.host_turn_budget();
    let intent = if !same_turn {
        TurnIntent::PromptStart {
            key: e.turn_key.clone(),
            observed_reset_epoch: observed.reset_epoch,
            observed_turns: observed.turns,
        }
    } else {
        TurnIntent::TurnEvent {
            key: e.turn_key.clone(),
            observed_reset_epoch: observed.reset_epoch,
            observed_turn_epoch: observed.turn_epoch,
            observed_turns: observed.turns,
        }
    };
    let mut alloc = TurnAllocator::new(ceiling);
    let (had_branch_candidates, branch_candidate_ids, observed_branch_hash) =
        push_switched_branch_cue(env, st, &mut alloc)?;
    let mut recall_reason: Option<&'static str> = None;
    let mut recall_candidates_present = false;
    if !same_turn {
        st.turns = st.turns.saturating_add(1);
        st.embed |= trimmed_prompt.to_lowercase().starts_with("/remember");
        if !st.subagent && (st.save_signal.is_some() || signal::states_durable(&e.prompt)) {
            st.save_signal = Some(fs::metadata(&e.transcript).map_or(0, |m| m.len()));
        }
        let tail = (!e.transcript.is_empty())
            .then(|| read_transcript_tail_bytes(Path::new(&e.transcript)))
            .flatten()
            .and_then(|buf| {
                if e.model.is_empty()
                    && !st.subagent
                    && !matches!(env.project, "" | "global" | "personal")
                {
                    *cached_model = Some(transcript_model_in(&buf));
                }
                transcript_tail_in(&buf)
            });
        let push_ctx = PushOrPullContext::from_session(st.turns, tail.map(|t| t.tokens));
        if !st.handoff_asked
            && let Some(tail) = tail
            && let Some(idle_min) =
                idle_handoff_minutes_hit(s, tail, time::OffsetDateTime::now_utc().unix_timestamp())
        {
            st.idle_handoff_due = Some((idle_min, tail.tokens));
            alloc.push_block(
                TurnSection::IdleNotice,
                0.93,
                0,
                format!(
                    "Footnote: prompt cache expired ({idle_min} min idle, {}k context). Finish concisely so Stop can save a handoff and let the user /clear.",
                    tail.tokens / 1000
                ),
            );
        }
        let recalled =
            push_recalled_memories(env, st, &branch_candidate_ids, push_ctx, &mut alloc)?;
        recall_reason = recalled.reason;
        recall_candidates_present = recalled.candidates_present;
        #[cfg(feature = "library")]
        if s.skills
            && !trimmed_prompt.is_empty()
            && !trimmed_prompt.starts_with('/')
            && !is_micro_prompt(trimmed_prompt)
        {
            let picked = match recalled.prefetched_skills {
                Some(list) => list,
                None => suggest_skills(env.state, db, s, &e.prompt, env.project, &st.skills_shown),
            };
            alloc.set_title(
                TurnSection::Skills,
                "Skills that may fit this prompt (load one only if it does):",
            );
            for (idx, skill) in picked.into_iter().enumerate() {
                alloc.push_skill((0.84 - (idx as f64) * 0.06).max(0.50), idx, skill);
            }
        }
    }
    if !same_turn
        && s.diff_slice_lines > 0
        && !st.diff_slice_shown
        && !trimmed_prompt.starts_with('/')
        && !is_micro_prompt(trimmed_prompt)
        && let Repo::Read(facts) = repo
        && !facts.has_repo_filter
        && let Some(lines) = git::uncommitted_diff_lines(&e.cwd, facts.head_oid.as_deref())
        && lines >= s.diff_slice_lines
    {
        alloc.push_block(
            TurnSection::DiffSliceCue,
            0.78,
            0,
            format!(
                "Footnote: uncommitted diff is {lines} lines (threshold {}). Consider checking and committing this slice before continuing.",
                s.diff_slice_lines
            ),
        );
    }
    let prompt_on_alloc = |st: &mut Session, allocated: &AllocatedTurn| {
        if let Some(hash) = observed_branch_hash.as_deref() {
            st.branch_hash = Some(hash.to_string());
        }
        if allocated.diff_slice_selected {
            st.diff_slice_shown = true;
        }
        #[cfg(feature = "library")]
        if !allocated.skills.is_empty() {
            st.skills_shown.extend(
                allocated
                    .skills
                    .iter()
                    .filter_map(|v| v["name"].as_str().map(String::from)),
            );
            if s.activity {
                watch_skills(env.state, st, e, env.project, &allocated.skills);
            }
        }
    };
    let allocated = if let Some(sync_handle) = sync.take() {
        sync_handle.allocate_and_commit(
            dir,
            path,
            st,
            db,
            &intent,
            ceiling,
            ceiling,
            alloc,
            &[],
            true,
            prompt_on_alloc,
        )?
    } else if !e.has_session_id {
        let allocated = alloc.allocate_with_budget_excluding(ceiling, &[], false, false);
        prompt_on_alloc(st, &allocated);
        allocated
    } else {
        anyhow::bail!("sync not opened for prompt event");
    };
    note_prompt_outcomes(
        env,
        &allocated,
        had_branch_candidates,
        recall_reason,
        recall_candidates_present,
    );
    Ok(context(e, allocated.text))
}

/// Whether this prompt can push a memory: a new turn that recalls, or a branch switched since the last prompt. Only
/// then does the hook need to know what the session was already shown.
fn prompt_needs_delivery(e: &Event, st: &Session, repo: &Repo, db: &Path) -> bool {
    let prompt = e.prompt.trim();
    let slash = prompt.starts_with('/');
    let recalls = !prompt.is_empty()
        && !slash
        && !is_micro_prompt(prompt)
        && !(e.name == "PreInvocation" && pre_invocation_same_turn(e, st, &prompt_hash(&e.prompt)));
    db.exists()
        && (recalls
            || !slash
                && matches!(repo, Repo::Read(facts)
                    if st.branch_hash.as_deref().is_some_and(|prev| prev != facts.branch_context_hash())))
}

fn pre_invocation_same_turn(e: &Event, st: &Session, hash: &str) -> bool {
    let hash_seen = !hash.is_empty() && st.turn_prompt_hash.as_deref() == Some(hash);
    match e.turn_key.as_deref() {
        Some(k) => st.turn_key.as_deref() == Some(k) || (st.turn_key.is_none() && hash_seen),
        None => hash.is_empty() || hash_seen,
    }
}

/// Whether this prompt event belongs to the turn already counted, recording the prompt hash that marks a new one.
fn prompt_same_turn(e: &Event, st: &mut Session, db: &Path) -> bool {
    let trimmed_prompt = e.prompt.trim();
    let h = prompt_hash(&e.prompt);
    if e.name == "PreInvocation" {
        let same = pre_invocation_same_turn(e, st, &h);
        if !same {
            st.turn_prompt_hash = (!h.is_empty()).then_some(h);
        }
        same
    } else {
        if !h.is_empty() && !trimmed_prompt.starts_with('/') && db.exists() {
            // Record the prompt hash so an immediately following `PreInvocation` on the
            // same turn does not double-count `st.turns` or duplicate recall (#60).
            st.turn_prompt_hash = Some(h);
        }
        false
    }
}

/// On a prompt after a branch switch, pushes the new branch's cue and records the branch hash. Returns whether the
/// cue had candidates, their ids (which recall then leaves out), and the observed branch hash when the repo was
/// inspected (`None` on slash prompts, missing db, or non-repo cwd).
fn push_switched_branch_cue(
    env: HookEnv<'_>,
    st: &mut Session,
    alloc: &mut TurnAllocator,
) -> Result<(bool, Vec<i64>, Option<String>)> {
    let HookEnv {
        s,
        e,
        repo,
        project,
        dir,
        session_id,
        db,
        ..
    } = env;
    let mut had_branch_candidates = false;
    let mut branch_candidate_ids: Vec<i64> = Vec::new();
    let mut observed_branch_hash = None;
    if db.exists()
        && !e.prompt.trim().starts_with('/')
        && let Repo::Read(facts) = repo
    {
        let current_hash = facts.branch_context_hash();
        let switched = st
            .branch_hash
            .as_deref()
            .is_some_and(|prev| prev != current_hash);
        observed_branch_hash = Some(current_hash.clone());
        st.branch_hash = Some(current_hash);
        if switched
            && let Some((title, branch_hits)) = collect_branch_cue_candidates(
                dir, s, db, None, project, session_id, facts, &st.shown,
            )?
        {
            had_branch_candidates = !branch_hits.is_empty();
            alloc.set_title(TurnSection::BranchCue, title);
            let full_top_k = if s.pointer_packing {
                s.recall_full_top_k.min(2)
            } else {
                BRANCH_CUE_LIMIT
            };
            for (idx, m) in branch_hits.into_iter().enumerate() {
                if let Some(id) = m["id"].as_i64() {
                    branch_candidate_ids.push(id);
                }
                let fit = if idx >= full_top_k {
                    MemoryFitPolicy::PointerOnly
                } else {
                    MemoryFitPolicy::FullOrPointer
                };
                alloc.push_memory(
                    TurnSection::BranchCue,
                    branch_cue_score(&m, idx),
                    idx,
                    m,
                    MemoryLineStyle::ShortRecall,
                    fit,
                );
            }
        }
    }
    Ok((
        had_branch_candidates,
        branch_candidate_ids,
        observed_branch_hash,
    ))
}

/// What the recall step leaves for the prompt's outcome notes and skill suggestions.
struct RecallPush {
    reason: Option<&'static str>,
    candidates_present: bool,
    #[cfg(feature = "library")]
    prefetched_skills: Option<Vec<Value>>,
}

/// Recalls memories for a new prompt and pushes the ones worth showing, or notes why recall was skipped or missed.
fn push_recalled_memories(
    env: HookEnv<'_>,
    st: &Session,
    branch_candidate_ids: &[i64],
    push_ctx: PushOrPullContext,
    alloc: &mut TurnAllocator,
) -> Result<RecallPush> {
    let HookEnv {
        s,
        e,
        project,
        dir,
        session_id,
        db,
        ..
    } = env;
    let trimmed_prompt = e.prompt.trim();
    let mut out = RecallPush {
        reason: None,
        candidates_present: false,
        #[cfg(feature = "library")]
        prefetched_skills: None,
    };
    let skip = if !db.exists() {
        Some("no_db")
    } else if trimmed_prompt.is_empty() {
        Some("empty_prompt")
    } else if trimmed_prompt.starts_with('/') {
        Some("slash_command")
    } else if is_micro_prompt(trimmed_prompt) {
        Some("micro_prompt")
    } else {
        None
    };
    if let Some(reason) = skip {
        note_recall_outcome(
            s,
            dir,
            "recall_skip",
            project,
            session_id,
            &[],
            Some(reason),
            0,
        );
        return Ok(out);
    }
    let signals = extract_task_signals(&e.prompt, &e.cwd);
    let query = build_recall_query(&e.prompt, &signals);
    let recall_limit = (s.recall_limit * 2).min(20);
    // Twice the limit, so memories already shown in this session do not leave the prompt short.
    let mut hits = timed("hook.recall", SpanStart::Skip, || {
        #[cfg(feature = "library")]
        if s.skills && s.resident && !s.models.is_empty() {
            let (hits, skills) = recall_and_skills_pipelined(
                env.state,
                db,
                s,
                project,
                &query,
                &signals.anchors,
                recall_limit,
                &e.prompt,
                &st.skills_shown,
            )?;
            out.prefetched_skills = Some(skills);
            return Ok(hits);
        }
        recall(
            env.state,
            s,
            db,
            project,
            &query,
            &signals.anchors,
            recall_limit,
        )
    })?;
    let (mut raw_total, mut after_floors) = (0usize, 0usize);
    if let Some(list) = hits["memories"].as_array_mut() {
        raw_total = list.len();
        list.retain(|m| passes_floors(m, s.effective_cos_floor(), s.inject_floor));
        after_floors = list.len();
        list.retain(|m| {
            m["id"]
                .as_i64()
                .is_none_or(|id| !st.shown.contains(&id) && !branch_candidate_ids.contains(&id))
        });
        list.truncate(s.recall_limit);
        if s.follow_up_recall
            && e.name == "UserPromptSubmit"
            && signals.anchors.is_empty()
            && list.iter().filter(|m| m["scope"] == project).count() < s.recall_limit
            && let Some(mut contextual) = follow_up_hits(s, e, db, project, &st.shown)
        {
            contextual.retain(|m| !list.iter().any(|old| old["id"] == m["id"]));
            if !contextual.is_empty() {
                list.retain(|m| m["scope"] == project);
                list.extend(contextual);
                list.truncate(s.recall_limit);
                out.reason = Some("previous_reply");
            }
        }
    }
    let mut kept_after_push_or_pull = 0usize;
    alloc.set_title(TurnSection::RecalledMemories, "Possibly relevant memories");
    for (idx, m) in hits["memories"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let p_need = recall_relevance_prob(m, idx);
        let text = m["text"].as_str().unwrap_or_default();
        let full_cut = text
            .char_indices()
            .nth(FULL_RECALL_CHARS)
            .map_or(text.len(), |(i, _)| i);
        let ptr_cut = text
            .char_indices()
            .nth(POINTER_RECALL_CHARS)
            .map_or(text.len(), |(i, _)| i);
        let decision = push_ctx.decide(p_need, full_cut, ptr_cut);
        if decision == PushDecision::Omit {
            continue;
        }
        kept_after_push_or_pull += 1;
        let fit = if decision == PushDecision::Pointer
            || (s.pointer_packing && idx >= s.recall_full_top_k)
        {
            MemoryFitPolicy::PointerOnly
        } else {
            MemoryFitPolicy::FullOrPointer
        };
        alloc.push_memory(
            TurnSection::RecalledMemories,
            p_need,
            idx,
            m.clone(),
            MemoryLineStyle::ShortRecall,
            fit,
        );
    }
    out.candidates_present = kept_after_push_or_pull > 0;
    if !out.candidates_present {
        let (event, reason) = if raw_total == 0 {
            ("recall_miss", "no_match")
        } else if after_floors == 0
            || kept_after_push_or_pull == 0
                && after_floors > 0
                && hits["memories"].as_array().is_some_and(|a| !a.is_empty())
        {
            ("recall_miss", "below_floor")
        } else {
            ("recall_skip", "already_shown")
        };
        note_recall_outcome(s, dir, event, project, session_id, &[], Some(reason), 0);
    }
    Ok(out)
}

/// Logs which branch-cue and recalled memories a prompt delivered, or that the budget left them out.
fn note_prompt_outcomes(
    env: HookEnv<'_>,
    allocated: &AllocatedTurn,
    had_branch_candidates: bool,
    recall_reason: Option<&'static str>,
    recall_candidates_present: bool,
) {
    let HookEnv {
        s,
        project,
        dir,
        session_id,
        ..
    } = env;
    let mut recalled_ids: Vec<Value> = Vec::new();
    let mut recalled_anchor_hits = 0usize;
    let mut branch_ids: Vec<Value> = Vec::new();
    for (section, m, _) in &allocated.memories {
        match section {
            TurnSection::RecalledMemories => {
                if m["match"] == "anchor" {
                    recalled_anchor_hits += 1;
                }
                recalled_ids.push(m["id"].clone());
            }
            TurnSection::BranchCue => {
                branch_ids.push(m["id"].clone());
            }
            _ => {}
        }
    }
    if !branch_ids.is_empty() {
        note_recall_outcome(
            s,
            dir,
            "branch_cue",
            project,
            session_id,
            &branch_ids,
            Some("branch_switch"),
            branch_ids.len(),
        );
    } else if had_branch_candidates {
        note_recall_outcome(
            s,
            dir,
            "branch_cue_skip",
            project,
            session_id,
            &[],
            Some("budget_full"),
            0,
        );
    }
    if !recalled_ids.is_empty() {
        note_recall_outcome(
            s,
            dir,
            "recall",
            project,
            session_id,
            &recalled_ids,
            recall_reason,
            recalled_anchor_hits,
        );
    } else if recall_candidates_present {
        note_recall_outcome(
            s,
            dir,
            "recall_skip",
            project,
            session_id,
            &[],
            Some("budget_full"),
            0,
        );
    }
}

/// `Stop`: reads what the turn did and asks for at most one thing: a handoff, a skill fix, a fix memory or the
/// periodic save. The caller saves the session.
fn handle_stop(cx: EventCtx<'_>) -> Result<Option<Value>> {
    let EventCtx { env, st, .. } = cx;
    let HookEnv {
        state,
        s,
        e,
        repo,
        project,
        dir,
        session_id,
        db,
        ..
    } = env;
    if e.stop_active {
        st.embed = false;
        st.turn_prompt_hash = None;
        if let Err(err) = embed_in_background(s, db).context("embed spawn") {
            log_hook_error(state, &err);
        }
        return Ok(None);
    }
    // `/remember` is the save itself, and so is a call the agent already made this turn.
    if st.embed
        || st
            .save_signal
            .is_some_and(|from| signal::remembered_since(&e.transcript, from))
    {
        st.save_signal = None;
    }
    let mut out = None;
    let agy_non_normal =
        e.agy && !e.termination_reason.is_empty() && e.termination_reason != "NO_TOOL_CALL";
    let disposable_subagent = st.subagent;
    let allow_handoff = !disposable_subagent;
    let need_tail = allow_handoff && (!st.handoff_asked || s.stop_defer_tokens > 0);
    let need_skills = s.activity && !st.skill_watch.is_empty();
    let need_fix_capture = !st.embed && !e.agy && st.fix_capture.is_some();

    let transcript_buf = if !e.transcript.is_empty()
        && let Ok(len) = fs::metadata(&e.transcript).map(|m| m.len())
        && len > 0
    {
        let mut min_from: Option<u64> = None;
        #[cfg(feature = "library")]
        {
            let f = bounded_scan_from(len, st.taint_scan_from);
            if f < len {
                min_from = Some(f);
            }
        }
        if need_skills {
            let f = bounded_scan_from(len, st.scan_from);
            if f < len {
                min_from = Some(min_from.map_or(f, |m| m.min(f)));
            }
        }
        if need_fix_capture
            && let Some(capture) = st.fix_capture.as_mut()
            && let Some(f) = capture.next_scan_from(&e.transcript, &e.cwd, len)
        {
            min_from = Some(min_from.map_or(f, |m| m.min(f)));
        }
        if need_tail {
            let f = len.saturating_sub(512 * 1024);
            min_from = Some(min_from.map_or(f, |m| m.min(f)));
        }
        min_from.and_then(|from| read_transcript_from(Path::new(&e.transcript), from))
    } else {
        None
    };

    let fix_scan = if let Some((len, base_from, ref buf)) = transcript_buf {
        scan_stop_transcript_in(
            state,
            st,
            e,
            project,
            len,
            base_from,
            buf,
            #[cfg(feature = "library")]
            Some(bounded_scan_from(len, st.taint_scan_from)),
            need_skills.then(|| bounded_scan_from(len, st.scan_from)),
            need_fix_capture,
        )
    } else {
        None
    };
    // Trials of agents' skill edits end here, and watched unread skills are muted, reading skill-outcomes.jsonl once (#447, #448).
    #[cfg(feature = "library")]
    {
        let need_trials = s.skill_rewrite;
        let need_mute = s.activity && !st.skill_watch.is_empty();
        if need_trials || need_mute {
            let outcome_rows = crate::skill_outcomes::load_rows(state);
            if need_trials {
                let _ = crate::agent_skills::end_trials_with_rows(
                    state,
                    s.skill_trial_uses,
                    &outcome_rows,
                );
            }
            if need_mute {
                let names: Vec<String> = st.skill_watch.iter().map(|w| w.name.clone()).collect();
                let _ = crate::skills::mute_unread_with_rows(state, &names, &outcome_rows);
            }
        }
    }
    // What the transcript shows since the last Stop: finished tool calls, edited files, a commit, and a test that
    // failed and then passed after an edit (#693). A Stop that continues for a hook request does not read it, so
    // the agent's reply to a request is counted at the next one.
    let mut recovery = None;
    if let Some(scan) = fix_scan {
        recovery = scan.offer;
        if recovery.is_some() {
            write_activity_row(
                s,
                dir,
                &json!({"t": now_unix_ms(), "event": "fix_recovery", "project": project, "session": session_id}),
            );
        }
        st.steps = st.steps.saturating_add(scan.steps);
        if scan.gap {
            // Too much happened since the last Stop to read it all: that counts as a full interval of work.
            st.steps = st.steps.saturating_add(s.every_steps);
        }
        for file in &scan.touched {
            crate::fix_capture::remember_recent(&mut st.touched, file);
        }
        st.commit_seen |= scan.commit;
    }
    let tail = if need_tail {
        transcript_buf
            .as_ref()
            .and_then(|(_, _, buf)| transcript_tail_in(buf))
    } else {
        None
    };
    let high_context_defer =
        s.stop_defer_tokens > 0 && tail.is_some_and(|t| t.tokens >= s.stop_defer_tokens);
    let size_handoff = (allow_handoff && s.handoff_tokens > 0 && !st.handoff_asked)
        .then(|| tail.map(|t| t.tokens))
        .flatten()
        .filter(|&n| n >= s.handoff_tokens);
    let idle_handoff = if allow_handoff && !st.handoff_asked {
        st.idle_handoff_due.or_else(|| {
            let t = tail?;
            let mins =
                idle_handoff_minutes_hit(s, t, time::OffsetDateTime::now_utc().unix_timestamp())?;
            Some((mins, t.tokens))
        })
    } else {
        None
    };
    if e.stop_active || st.embed {
        st.embed = false;
        st.turn_prompt_hash = None;
        if let Err(err) = embed_in_background(s, db).context("embed spawn") {
            log_hook_error(state, &err);
        }
    } else if agy_non_normal || disposable_subagent {
        st.turn_prompt_hash = None;
    } else if let Some(tokens) = size_handoff {
        // A long session: every call re-reads all of it (83% of a week's cost was on calls past 200k, #238).
        st.handoff_asked = true;
        st.idle_handoff_due = None;
        st.mark_asked(); // the handoff stands in for the periodic save
        let today = time::OffsetDateTime::now_local()?.date().to_string();
        let reason = HANDOFF
            .replace("{tokens}", &format!("{}k", tokens / 1000))
            .replace("{today}", &today)
            .replace("{project}", project)
            + &changed_hint(
                &stop_git_status_for_repo(&e.cwd, repo).unwrap_or_default(),
                &st.touched,
            );
        out = Some(stop_ask(e, reason));
    } else if let Some((idle_min, tokens)) = idle_handoff {
        // Resumed after 1h cache expiry with a large context (#379): hand off before paying repeated cold cache writes.
        st.handoff_asked = true;
        st.idle_handoff_due = None;
        st.mark_asked();
        let today = time::OffsetDateTime::now_local()?.date().to_string();
        let reason = IDLE_HANDOFF
            .replace("{idle_min}", &idle_min.to_string())
            .replace("{tokens}", &format!("{}k", tokens / 1000))
            .replace("{today}", &today)
            .replace("{project}", project)
            + &changed_hint(
                &stop_git_status_for_repo(&e.cwd, repo).unwrap_or_default(),
                &st.touched,
            );
        out = Some(stop_ask(e, reason));
    } else if let Some(w) = (s.skill_rewrite && !st.skill_edit_asked)
        .then(|| st.skill_watch.iter().find(|w| w.read && w.failed))
        .flatten()
    {
        // Evidence only (#446): the agent read the skill and one of its scripts failed. Once per session, never
        // with another request. It goes before the periodic save, while the failure is fresh; the save waits one
        // Stop (the agent's own Stop after a request is `stop_active`, so a save first could starve it).
        st.skill_edit_asked = true;
        let path = Path::new(&w.dir).join("SKILL.md");
        let (failure, target) = w.failed_script.as_deref().map_or_else(
            || {
                (
                    "a command using it".to_string(),
                    "the failing step".to_string(),
                )
            },
            |s| {
                (
                    format!("its script scripts/{s}"),
                    format!("the step that runs scripts/{s}"),
                )
            },
        );
        let reason = SKILL_EDIT
            .replace("{failure}", &failure)
            .replace("{target}", &target)
            .replace("{name}", &w.name)
            .replace("{path}", &path.to_string_lossy())
            .replace("{project}", project);
        out = Some(stop_ask(e, reason));
    } else if let Some(files) = recovery {
        st.mark_asked();
        for file in &files {
            if !st.recovered.contains(file) {
                st.recovered.push(file.clone());
            }
        }
        let today = time::OffsetDateTime::now_local()?.date();
        let reason = format!(
            "Footnote memory: a test failed, files were edited, and the same test passed. If you learned a durable fix that is not already remembered, use footnote_remember once with kind \"fix\", project scope {project:?}, and observed_at \"{today}\". Describe the problem, cause, and fix in one sentence. These are candidate repo-relative paths from completed edits. Keep only the paths the fix actually concerns in \"code\": {}. Skip routine retries or uncertain causes, then finish the turn.",
            json!(files)
        );
        out = Some(stop_ask(e, reason));
    } else if let Some((shas, files)) = std::mem::take(&mut st.commit_seen)
        .then(|| fix_commits_since(&e.cwd, st.started_at, &st.fix_commits))
        .flatten()
    {
        // A `fix:` commit of this session (#693): once per SHA, and not when the test recovery already asked for the
        // files it landed.
        for sha in shas {
            if st.fix_commits.len() == 32 {
                st.fix_commits.remove(0);
            }
            st.fix_commits.push(sha);
        }
        if files.iter().any(|f| st.recovered.contains(f)) {
            st.turn_prompt_hash = None;
        } else {
            st.mark_asked();
            let today = time::OffsetDateTime::now_local()?.date();
            let reason = format!(
                "Footnote memory: this session committed a fix. If you learned a durable fix that is not already remembered, use footnote_remember once with kind \"fix\", project scope {project:?}, and observed_at \"{today}\". Describe the problem, cause, and fix in one sentence. These are the repo-relative files of the commit. Keep only the paths the fix actually concerns in \"code\": {}. Skip a routine or uncertain change, then finish the turn.",
                json!(files)
            );
            out = Some(stop_ask(e, reason));
        }
    } else if !disposable_subagent
        && !high_context_defer
        && (st.periodic_due(s) || st.save_signal.is_some())
    {
        // Other requests above leave the signal pending; this one consumes it.
        let periodic = st.periodic_due(s);
        st.save_signal = None;
        st.mark_asked();
        let today = time::OffsetDateTime::now_local()?.date().to_string();
        let mut reason = if periodic { SAVE } else { SIGNAL_SAVE }
            .replace("{today}", &today)
            .replace("{project}", project);
        if periodic {
            reason += &changed_hint(
                &stop_git_status_for_repo(&e.cwd, repo).unwrap_or_default(),
                &st.touched,
            );
        }
        out = Some(stop_ask(e, reason));
    } else {
        st.turn_prompt_hash = None;
    }
    Ok(out)
}

fn run_hook_embed(s: &Settings, state: &Path) -> Result<()> {
    if !s.enabled || s.models.is_empty() {
        return Ok(());
    }
    let loadable = crate::async_embed::loadable_models(state, &s.models);
    if loadable.is_empty() {
        return Ok(());
    }
    let resolved = crate::memory::resolve_drain_models(&loadable);
    let model_ids: Vec<&str> = resolved.iter().map(|(id, _)| id.as_str()).collect();
    if model_ids.is_empty() {
        return Ok(());
    }
    let db_path = s.db(state);
    if !db_path.exists() {
        return Ok(());
    }
    if let Ok(ro) = crate::app::open(&db_path, false)
        && matches!(crate::semantic::needs_rebuild(&ro, &loadable), Ok(false))
        && matches!(
            crate::memory::has_pending_async_embeds_for_models(&ro, &model_ids),
            Ok(false)
        )
        && matches!(
            crate::memory::has_failed_async_embeds_for_models(&ro, &model_ids),
            Ok(false)
        )
    {
        return Ok(());
    }
    let mut c = crate::app::open(&db_path, true)?;
    let now = i64::try_from(footnote_core::now_secs()).unwrap_or(i64::MAX);
    crate::memory::requeue_failed_for_models(&mut c, &loadable, now)?;
    if crate::memory::has_pending_async_embeds_for_models(&c, &model_ids)? {
        crate::async_embed::drain_conn_bounded(&mut c, &loadable)?;
    }
    if !crate::semantic::needs_rebuild(&c, &loadable)? {
        return Ok(());
    }
    crate::semantic::rebuild(&mut c, &loadable)?;
    Ok(())
}

fn log_hook_error(state: &Path, err: &anyhow::Error) {
    // Keep only the outer stage, never the error chain: SQLite/parser errors can quote user text or paths.
    let dir = state.join("memory-hook");
    if crate::state::ensure_private_dir(&dir).is_ok() {
        let _ = crate::state::append_line_capped(
            &dir.join("hook.log"),
            &log_line(err),
            crate::state::LOG_CAP,
        );
    }
}

fn format_hook_stdout(norm: &Event, enabled: bool, out: Option<Value>) -> Option<String> {
    if norm.agy && norm.name == "PreToolUse" {
        let val = match out {
            Some(mut v) => {
                if let Some(obj) = v.as_object_mut() {
                    obj.entry("decision").or_insert_with(|| json!("allow"));
                }
                v
            }
            None => json!({"decision": "allow"}),
        };
        return Some(val.to_string());
    }
    if !enabled {
        return norm.agy.then(|| "{}".to_string());
    }
    match out {
        Some(v) => Some(v.to_string()),
        None => norm.agy.then(|| "{}".to_string()),
    }
}

fn run_embed(state: &Path) -> Result<()> {
    let s = Settings::load(state).context("settings")?;
    if !s.enabled {
        return Ok(());
    }
    // Before embedding, so what the observer saves gets its vectors in the same run.
    observer::drain(state, &s);
    timed("hook.embed", SpanStart::Emit, || run_hook_embed(&s, state)).context("embedding")
}

fn run_event_input(state: &Path, input: &str) -> Result<Option<String>> {
    let s = Settings::load(state).context("settings")?;
    ensure!(input.len() as u64 <= MAX_EVENT, "event too large");
    let event = if input.is_empty() {
        json!({})
    } else {
        serde_json::from_str(input).context("event JSON")?
    };
    ensure!(event.is_object(), "event must be an object");
    let norm = Event::normalize(&event);
    let out = if s.enabled {
        handle_event(state, &s, &norm, &event).context("event handling")?
    } else if norm.agy && norm.name == "PreToolUse" {
        crate::run::pre_tool_use_hook_in(state, &event)
    } else {
        None
    };
    Ok(format_hook_stdout(&norm, s.enabled, out))
}

pub fn run(embed: bool) {
    if embed {
        // Set by `footnote memory-clean` on the agent it runs, so that session neither recalls nor saves memories.
        if std::env::var_os("FOOTNOTE_HOOK_OFF").is_some() {
            return;
        }
        let Ok(state) = crate::state::state_dir() else {
            return;
        };
        if let Err(e) = run_embed(&state) {
            log_hook_error(&state, &e);
        }
        return;
    }

    let mut input = String::new();
    let read_res = std::io::stdin()
        .take(MAX_EVENT + 1)
        .read_to_string(&mut input);

    // Set by `footnote memory-clean` on the agent it runs, so that session neither recalls nor saves memories.
    if std::env::var_os("FOOTNOTE_HOOK_OFF").is_some() {
        if shell::looks_like_agy_pre_tool_use(&input) {
            println!("{{\"decision\":\"allow\"}}");
        }
        return;
    }
    let Ok(state) = crate::state::state_dir() else {
        if shell::looks_like_agy_pre_tool_use(&input) {
            println!("{{\"decision\":\"allow\"}}");
        }
        return;
    };
    if let Err(e) = read_res.context("event read") {
        log_hook_error(&state, &e);
        if shell::looks_like_agy_pre_tool_use(&input) {
            println!("{{\"decision\":\"allow\"}}");
        }
        return;
    }
    match run_event_input(&state, &input) {
        Ok(Some(line)) => println!("{line}"),
        Ok(None) => {}
        Err(e) => {
            log_hook_error(&state, &e);
            if shell::looks_like_agy_pre_tool_use(&input) {
                println!("{{\"decision\":\"allow\"}}");
            }
        }
    }
}

/// The hook.log line for a failure: the time and the outer stage only (`{e}`, never `{e:#}`), so nothing the user typed or
/// remembered reaches this plain-text file (#172).
fn log_line(e: &anyhow::Error) -> String {
    format!(
        "{} hook failed: {e}",
        time::OffsetDateTime::now_utc().unix_timestamp()
    )
}

#[cfg(test)]
mod persist_before_consume_tests {
    use super::*;

    #[test]
    fn session_start_save_failure_preserves_handoff_and_ask() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let repo = t.path().join("persist-start");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        let project = project_of(&repo.to_string_lossy());
        let db = state.join("memory.db");
        let settings = Settings {
            db: Some(db.clone()),
            ..Default::default()
        };
        let key = handoff_key(
            &repo.to_string_lossy(),
            handoff_context_of(&repo.to_string_lossy()),
            None,
        );
        let mut c = crate::app::open(&db, true).unwrap();
        crate::memory::remember_in_context(&mut c, &json!([{
            "kind":"session", "scope":project, "text":"Unfinished handoff survives save failure.",
            "observed_at":time::OffsetDateTime::now_utc().date().to_string(), "tags":["handoff"]
        }]), &[], "mcp", Some(&project), key.as_deref()).unwrap();
        drop(c);
        let ask = queue(&state, &project, "start");
        let dir = state.join("memory-hook");
        fs::create_dir_all(session_path(&dir, "start")).unwrap();
        let event = json!({"hook_event_name":"SessionStart", "session_id":"start", "cwd":repo});
        assert!(handle_with_env(&state, &settings, &event, &|_| None).is_err());
        let c = crate::app::open(&db, false).unwrap();
        let status: String = c.query_row("SELECT s.status FROM sources s JOIN memories m ON m.source_id=s.id WHERE m.kind='session'", [], |r| r.get(0)).unwrap();
        drop(c);
        assert!(
            ask.exists() && status == "indexed",
            "save failure consumed ask or handoff: ask={}, status={status}",
            ask.exists()
        );
        fs::remove_dir(session_path(&dir, "start")).unwrap();
        let out = handle_with_env(&state, &settings, &event, &|_| None)
            .unwrap()
            .unwrap()
            .to_string();
        assert!(
            out.contains("Unfinished handoff survives save failure"),
            "handoff was retired: {out}"
        );
        assert!(out.contains("commit and push"), "{out}");
        assert!(!ask.exists());
        let c = crate::app::open(&db, false).unwrap();
        let status: String = c.query_row("SELECT s.status FROM sources s JOIN memories m ON m.source_id=s.id WHERE m.kind='session'", [], |r| r.get(0)).unwrap();
        assert_eq!(status, "recalled");
        drop(c);
        let next = json!({"hook_event_name":"SessionStart", "session_id":"next", "cwd":repo});
        let out = handle_with_env(&state, &settings, &next, &|_| None).unwrap();
        assert!(out.is_none_or(|value| {
            !value
                .to_string()
                .contains("Unfinished handoff survives save failure")
        }));
    }

    fn queue(state: &Path, project: &str, session: &str) -> PathBuf {
        let dir = state.join("agent-asks");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{project}.json"));
        fs::write(&path, json!({"kind":"commit", "path":"fixture", "uncommitted":1,
            "session":session, "agent":"claude", "asked_at":time::OffsetDateTime::now_utc().unix_timestamp()}).to_string()).unwrap();
        path
    }

    #[test]
    fn stop_save_failure_preserves_queued_ask() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let repo = t.path().join("persist-stop");
        fs::create_dir_all(&repo).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        let project = project_of(&repo.to_string_lossy());
        let ask = queue(&state, &project, "stop");
        let dir = state.join("memory-hook");
        fs::create_dir_all(session_path(&dir, "stop")).unwrap();
        let event = json!({"hook_event_name":"Stop", "session_id":"stop", "cwd":repo});
        let settings = Settings::default();
        assert!(handle_with_env(&state, &settings, &event, &|_| None).is_err());
        assert!(ask.exists(), "save failure consumed queued ask");
        fs::remove_dir(session_path(&dir, "stop")).unwrap();
        let mut existing = Session {
            turn_key: Some("turn-before-ask".into()),
            ..Default::default()
        };
        save_session_preserving_delivery(&dir, &session_path(&dir, "stop"), &mut existing).unwrap();
        let out = handle_with_env(&state, &settings, &event, &|_| None)
            .unwrap()
            .unwrap()
            .to_string();
        assert!(out.contains("commit and push"), "{out}");
        assert!(!ask.exists());
        assert_eq!(
            load_session(&session_path(&dir, "stop"))
                .turn_key
                .as_deref(),
            Some("turn-before-ask")
        );
    }
}

#[cfg(test)]
mod w4a_bug01_tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn subagent_session_does_not_overwrite_last_session_or_steal_queued_ask() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let proj = t.path().join("proj-w4a1");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&proj).unwrap();

        let git_ok = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&proj)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed: {out:?}");
        };
        git_ok(&["init"]);
        git_ok(&["config", "user.email", "t@example.com"]);
        git_ok(&["config", "user.name", "T"]);
        fs::write(proj.join("a.txt"), "init\n").unwrap();
        git_ok(&["add", "a.txt"]);
        git_ok(&["commit", "-m", "init"]);
        fs::write(proj.join("a.txt"), "dirty\n").unwrap();

        let proj_str = proj.to_string_lossy().to_string();
        let project = super::git::project_of(&proj_str);
        assert_eq!(project, "proj-w4a1");

        crate::projects::turn_with_model(&state, &project, "parent-sess", "claude", None).unwrap();
        fs::create_dir_all(state.join("projects")).unwrap();
        fs::write(
            state.join("projects").join(format!("{project}.json")),
            json!({"name": project, "path": proj_str}).to_string(),
        )
        .unwrap();
        let queued = crate::projects::ask(&state, &project, false).unwrap();
        assert_eq!(queued["queued"], true);
        let ask_file = state.join("agent-asks").join(format!("{project}.json"));
        assert!(ask_file.exists());

        for event_name in ["SessionStart", "UserPromptSubmit", "Stop"] {
            let ev = json!({
                "hook_event_name": event_name,
                "session_id": "subagent-sess",
                "cwd": proj_str,
                "subagent": true,
            });
            let out = run_event_input(&state, &ev.to_string()).unwrap();
            assert!(
                out.as_deref().is_none_or(|s| !s.contains("commit")),
                "{event_name} subagent stole queued ask: {out:?}"
            );
            let last = crate::projects::last_session(&state, &project).unwrap();
            assert_eq!(
                last["session"], "parent-sess",
                "{event_name} subagent overwrote last_session"
            );
            assert!(
                ask_file.exists(),
                "{event_name} subagent consumed queued ask file"
            );
        }
    }
}

#[cfg(test)]
mod trim_tests {
    use super::*;

    #[test]
    fn trim_activity_survives_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.jsonl");
        fs::write(&path, b"old1\n\xff\nnew1\nnew2\n").unwrap();
        trim_activity(&path);
        assert_eq!(fs::read_to_string(&path).unwrap(), "new1\nnew2\n");
    }

    #[test]
    fn trim_activity_shrinks_a_log_past_the_read_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.jsonl");
        let row = "x".repeat(1023) + "\n";
        let rows = footnote_core::MAX_FILE as usize / row.len() + 8;
        fs::write(&path, row.repeat(rows)).unwrap();
        trim_activity(&path);
        assert!(fs::metadata(&path).unwrap().len() <= footnote_core::MAX_FILE / 2);
    }

    #[test]
    fn log_hook_error_rotates_hook_log_past_cap() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let dir = state.join("memory-hook");
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("hook.log");
        let old = dir.join("hook.log.old");
        let initial = vec![b'x'; crate::state::LOG_CAP as usize + 1];
        fs::write(&log, &initial).unwrap();

        log_hook_error(&state, &anyhow::anyhow!("boom"));

        assert_eq!(fs::read(&old).unwrap().len(), initial.len());
        let active = fs::read_to_string(&log).unwrap();
        assert!(active.contains("hook failed: boom"), "{active}");
        assert!(active.len() < 256, "{active}");
    }

    #[test]
    fn session_start_checks_gguf_runtime_in_passed_state() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let repo = t.path().join("repo");
        let model_dir = state.join("models/gguf-test");
        fs::create_dir_all(&model_dir).unwrap();
        fs::create_dir_all(&repo).unwrap();
        fs::write(model_dir.join("model.gguf"), b"").unwrap();
        fs::write(model_dir.join("manifest.json"), b"{}").unwrap();
        let settings = Settings {
            resident: false,
            models: vec![model_dir.clone()],
            ..Default::default()
        };
        let ev = json!({
            "hook_event_name": "SessionStart",
            "session_id": "gguf-state-test",
            "cwd": repo.to_string_lossy(),
        });
        let out = handle(&state, &settings, &ev).unwrap();
        let expected_unloadable = unloadable_model(&state, &settings.models).is_some();
        let text = out
            .as_ref()
            .and_then(|v| v["hookSpecificOutput"]["additionalContext"].as_str())
            .unwrap_or("");
        assert_eq!(text.contains("GGUF runtime"), expected_unloadable, "{text}");
    }
}
