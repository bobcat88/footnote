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
use crate::config::{FileStamp, file_stamp, product_settings_arc};
use anyhow::{Context, Result, bail, ensure};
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
use memchr::{memchr, memmem, memrchr};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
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

/// Longest record line a reader accepts. A longer line is skipped and never buffered.
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
/// Bytes read per step of the backwards lookup.
const SCAN_CHUNK_BYTES: usize = 64 * 1024;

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

fn policy_routing_object(policy: &serde_json::Map<String, Value>) -> Value {
    let mut obj = serde_json::Map::new();
    for (k, forced) in policy {
        if let Some(name) = k.strip_prefix("routing.") {
            obj.insert(name.to_string(), forced["value"].clone());
        }
    }
    Value::Object(obj)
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
        Err(_) => Ok(std::sync::Arc::new(policy_routing_object(policy.borrow()))),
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
    let Ok(policy) = policy else {
        return false;
    };
    if let Some(locked) = policy.borrow().get("routing.estimator_shadow") {
        return locked["value"].as_bool().unwrap_or(false);
    }
    if let Some(raw) = env {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("1") || trimmed.eq_ignore_ascii_case("true") {
            return true;
        }
        if trimmed.eq_ignore_ascii_case("0") || trimmed.eq_ignore_ascii_case("false") {
            return false;
        }
    }
    user()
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
    /// Advisory Layer 2 recommendation when estimator shadow mode is enabled (#268); never changes the active pick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_switch_to: Option<String>,
    /// Rationale for [`Self::would_switch_to`] when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_switch_reason: Option<String>,
}

pub fn new_decision_id() -> Result<String> {
    crate::state::random_hex(8)
}

/// Size at which `routing.jsonl` is moved to `routing.jsonl.1` before the next append.
pub const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
const ROTATE_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

/// The single rotated generation kept beside the log: `routing.jsonl.1`.
fn backup_path(path: &Path) -> PathBuf {
    crate::with_suffix(path, ".1")
}

/// The lock file for the log and its backup: `routing.jsonl.lock`. It is never renamed or removed.
fn lock_path(path: &Path) -> PathBuf {
    crate::with_suffix(path, ".lock")
}

/// The held log lock. Unlocks explicitly on drop, as `GraphLock` does in `footnote-code`.
type LogLock = crate::state::FileUnlockGuard<File>;

#[derive(Clone, Copy)]
enum LockMode {
    Shared,
    Exclusive,
}

fn lock_log(path: &Path, mode: LockMode) -> Result<LogLock> {
    let lock = lock_path(path);
    crate::no_links(&lock)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock)?;
    match mode {
        LockMode::Shared => file.lock_shared()?,
        LockMode::Exclusive => file.lock()?,
    }
    Ok(crate::state::FileUnlockGuard(file))
}

/// Refuse links on both generations, then report whether either exists. Runs before the lock file is created,
/// so a lookup on a missing log leaves nothing behind.
fn any_generation_exists(path: &Path) -> Result<bool> {
    let backup = backup_path(path);
    crate::no_links(path)?;
    crate::no_links(&backup)?;
    Ok(path.exists() || backup.exists())
}

/// Open one generation for reading, `None` when it does not exist. Call only while holding the log lock.
fn open_generation(path: &Path) -> Result<Option<File>> {
    crate::no_links(path)?;
    match File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Windows only: a program outside Footnote holds one of the two files without delete sharing
/// (`ERROR_ACCESS_DENIED`, `ERROR_SHARING_VIOLATION` 32, `ERROR_LOCK_VIOLATION` 33).
fn rename_blocked(err: &std::io::Error) -> bool {
    cfg!(windows)
        && (err.kind() == std::io::ErrorKind::PermissionDenied
            || matches!(err.raw_os_error(), Some(32 | 33)))
}

/// Move a full log to its backup, replacing the previous backup. Returns whether it rotated. `_held` is the
/// exclusive lock. The caller must have no handle open on `path` or its backup.
fn rotate_if_full(path: &Path, max_bytes: u64, _held: &LogLock) -> Result<bool> {
    // The walk in `append_decision_capped` ran before the lock; re-check now that no one else can rotate or swap.
    crate::no_links(path)?;
    let len = match std::fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if len == 0 || len < max_bytes {
        return Ok(false);
    }
    let backup = backup_path(path);
    crate::no_links(&backup)?;
    match crate::state::rename_retrying(path, &backup, ROTATE_RETRY) {
        Ok(()) => Ok(true),
        Err(e) if rename_blocked(&e) => Ok(false),
        Err(e) => {
            Err(e).with_context(|| format!("rotate {} to {}", path.display(), backup.display()))
        }
    }
}

/// Rotate if the log is full, then append one record. The data file is opened after the rename and closed
/// on return, before the caller releases `lock`.
fn append_rotating<T: Serialize>(
    path: &Path,
    record: &T,
    max_bytes: u64,
    lock: &LogLock,
) -> Result<()> {
    rotate_if_full(path, max_bytes, lock)?;
    crate::state::append_record(path, record)
}

/// Append a decision to the routing log, rotating it first when it has reached [`MAX_LOG_BYTES`].
pub fn append_decision(path: &Path, record: &DecisionRecord) -> Result<()> {
    append_decision_capped(path, record, MAX_LOG_BYTES)
}

fn append_decision_capped(path: &Path, record: &DecisionRecord, max_bytes: u64) -> Result<()> {
    crate::no_links(path)?;
    crate::state::ensure_parent(path)?;
    let lock = lock_log(path, LockMode::Exclusive)?;
    append_rotating(path, record, max_bytes, &lock)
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

/// Return `true` if the routing log at `path`, or its backup `path.1`, holds a `"decision"` record with `decision_id`.
pub fn decision_exists(path: &Path, decision_id: &str) -> Result<bool> {
    if !any_generation_exists(path)? {
        return Ok(false);
    }
    let _lock = lock_log(path, LockMode::Shared)?;
    decision_exists_locked(path, decision_id)
}

/// Newest generation first. The caller holds the log lock. Both files are closed before this returns.
fn decision_exists_locked(path: &Path, decision_id: &str) -> Result<bool> {
    let lookup = Lookup::new(decision_id);
    for generation in [path.to_path_buf(), backup_path(path)] {
        if let Some(mut file) = open_generation(&generation)?
            && scan_for_decision(&mut file, &lookup, SCAN_CHUNK_BYTES, MAX_LINE_BYTES)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// One id to look up. `finder` is set when the id is plain (non-empty ASCII graphic, no `"` or `\`): a record
/// carrying such an id has it verbatim in the line, because serde_json escapes none of those characters.
struct Lookup<'a> {
    id: &'a str,
    finder: Option<memmem::Finder<'a>>,
}

impl<'a> Lookup<'a> {
    fn new(id: &'a str) -> Self {
        let plain = !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\');
        Self {
            id,
            finder: plain.then(|| memmem::Finder::new(id.as_bytes())),
        }
    }

    /// False only when `bytes` cannot hold a matching record. Always true for an id that is not plain.
    fn may_match(&self, bytes: &[u8]) -> bool {
        self.finder.as_ref().is_none_or(|f| f.find(bytes).is_some())
    }

    fn matches(&self, line: &[u8]) -> bool {
        if !self.may_match(line) {
            return false;
        }
        let Ok(line) = std::str::from_utf8(line) else {
            return false;
        };
        serde_json::from_str::<DecisionLookup<'_>>(line)
            .ok()
            .is_some_and(|v| v.kind == "decision" && v.decision_id == self.id)
    }
}

fn read_at<R: Read + Seek>(src: &mut R, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    src.seek(SeekFrom::Start(offset))?;
    src.read_exact(buf)
}

/// Offset of the first byte of the line that ends at or after `before`, found by scanning back for the
/// previous `\n`. Keeps no line bytes, so an oversized line costs no memory.
fn line_start_before<R: Read + Seek>(
    src: &mut R,
    mut before: u64,
    window: &mut [u8],
) -> std::io::Result<u64> {
    while before > 0 {
        let start = before.saturating_sub(window.len() as u64);
        let len = (before - start) as usize;
        read_at(src, start, &mut window[..len])?;
        if let Some(nl) = memrchr(b'\n', &window[..len]) {
            return Ok(start + nl as u64 + 1);
        }
        before = start;
    }
    Ok(0)
}

/// Whether `src` holds a `"decision"` record with this id on a line of at most `max_line` bytes.
/// Scans newest line first in windows of `chunk` bytes.
fn scan_for_decision<R: Read + Seek>(
    src: &mut R,
    lookup: &Lookup<'_>,
    chunk: usize,
    max_line: usize,
) -> Result<bool> {
    let fits = |line: &[u8]| line.len() <= max_line && lookup.matches(line);
    let mut window = vec![0_u8; chunk.max(1)];
    let mut long_line = Vec::new();
    // Everything from `end` on is examined. `end` is the end of the file or the offset of a `\n`,
    // so a line always ends exactly at `end` and no partial line is carried between windows.
    let mut end = src.seek(SeekFrom::End(0))?;
    loop {
        let start = end.saturating_sub(window.len() as u64);
        let len = (end - start) as usize;
        read_at(src, start, &mut window[..len])?;
        let buf = &window[..len];
        let mut cur = len;
        if lookup.may_match(buf) {
            while let Some(nl) = memrchr(b'\n', &buf[..cur]) {
                if fits(&buf[nl + 1..cur]) {
                    return Ok(true);
                }
                cur = nl;
            }
        } else if let Some(nl) = memchr(b'\n', buf) {
            // No id bytes in the window: skip every complete line in it with one search.
            cur = nl;
        }
        // `buf[..cur]` has no newline: it is the head of the line that ends at `start + cur`.
        if start == 0 {
            return Ok(fits(&buf[..cur]));
        }
        if cur < len {
            end = start + cur as u64; // re-read that line whole, as the tail of the next window
            continue;
        }
        // The whole window lies inside one line longer than the window.
        let line_start = line_start_before(src, start, &mut window)?;
        let line_len = end - line_start;
        if line_len <= max_line as u64 {
            long_line.resize(line_len as usize, 0);
            read_at(src, line_start, &mut long_line)?;
            if lookup.matches(&long_line) {
                return Ok(true);
            }
        }
        if line_start == 0 {
            return Ok(false);
        }
        end = line_start - 1;
    }
}

/// Append an [`OutcomeRecord`], failing closed if `decision_id` is in neither the log nor its backup.
pub fn append_outcome(path: &Path, record: &OutcomeRecord) -> Result<()> {
    append_outcome_capped(path, record, MAX_LOG_BYTES)
}

fn append_outcome_capped(path: &Path, record: &OutcomeRecord, max_bytes: u64) -> Result<()> {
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
    if !any_generation_exists(path)? {
        bail!(
            "unknown decision_id `{}`; no matching decision in routing log",
            record.decision_id
        );
    }
    let lock = lock_log(path, LockMode::Exclusive)?;
    if !decision_exists_locked(path, &record.decision_id)? {
        bail!(
            "unknown decision_id `{}`; no matching decision in routing log",
            record.decision_id
        );
    }
    append_rotating(path, record, max_bytes, &lock)
}

/// Read the routing log, backup first, and join each [`DecisionRecord`] with its linked [`OutcomeRecord`]s.
pub fn read_linked_outcomes(path: &Path) -> Result<Vec<(DecisionRecord, Vec<OutcomeRecord>)>> {
    if !any_generation_exists(path)? {
        return Ok(Vec::new());
    }
    let _lock = lock_log(path, LockMode::Shared)?;
    let mut decisions: Vec<DecisionRecord> = Vec::new();
    let mut outcomes: HashMap<String, Vec<OutcomeRecord>> = HashMap::new();
    for generation in [backup_path(path), path.to_path_buf()] {
        if let Some(file) = open_generation(&generation)? {
            read_generation(file, &mut decisions, &mut outcomes)?;
        }
    }
    let mut joined = Vec::with_capacity(decisions.len());
    for d in decisions {
        let matched = outcomes.get(&d.decision_id).cloned().unwrap_or_default();
        joined.push((d, matched));
    }
    Ok(joined)
}

/// Estimator samples from linked log records (#268). An outcome joins the sample set when it names a task class and
/// the model that ran it; `billed_cost_usd` is the cost, so a record without one is kept but unpriced and skipped by
/// the estimator. Low-confidence outcomes count like any other: the estimator's resolve-rate floor guards them.
#[must_use]
pub fn estimator_samples(
    linked: &[(DecisionRecord, Vec<OutcomeRecord>)],
) -> Vec<routing_estimator::Sample> {
    linked
        .iter()
        .flat_map(|(_, outcomes)| outcomes)
        .filter_map(|o| {
            Some(routing_estimator::Sample {
                task_class: o.task_class.clone()?,
                model: o.model_used.clone()?,
                cost_usd: o.billed.billed_cost_usd,
                retries: o.retries,
                escalations: o.escalations,
                resolved: o.resolved,
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct OutcomeSampleRow<'a> {
    #[serde(borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    decision_id: Cow<'a, str>,
    #[serde(borrow)]
    model_used: Option<Cow<'a, str>>,
    #[serde(borrow)]
    task_class: Option<Cow<'a, str>>,
    retries: u32,
    escalations: u32,
    billed: BilledCost,
    resolved: bool,
}

type EstimatorCacheMap = HashMap<PathBuf, ((FileStamp, FileStamp), Estimator)>;
const MAX_ESTIMATOR_CACHE: usize = 32;

fn estimator_cache() -> &'static Mutex<EstimatorCacheMap> {
    static CACHE: OnceLock<Mutex<EstimatorCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn estimator_stamp(path: &Path) -> Result<Option<(FileStamp, FileStamp)>> {
    let live = file_stamp(path)?;
    let backup = file_stamp(&backup_path(path))?;
    let cacheable = live.is_cacheable() && backup.is_cacheable();
    Ok(cacheable.then_some((live, backup)))
}

/// [`Estimator`] over the routing log at `path` and its backup. An absent log gives an empty estimator, which keeps
/// every pick on Layer 1.
pub fn read_estimator(path: &Path) -> Result<Estimator> {
    // Nothing on disk: an empty estimator, never cached, so a log created right after this check is not read under a
    // stale `(missing, missing)` stamp.
    if !any_generation_exists(path)? {
        return Ok(Estimator::default());
    }
    // Shared lock first, then the stamp: writers hold the exclusive lock, so the stamp and the read see the same files.
    let _lock = lock_log(path, LockMode::Shared)?;
    let stamp = estimator_stamp(path)?;
    if let Some(ref st) = stamp
        && let Ok(guard) = estimator_cache().lock()
        && let Some((cached_stamp, est)) = guard.get(path)
        && cached_stamp == st
    {
        return Ok(est.clone());
    }
    let est = {
        let mut decisions: HashSet<String> = HashSet::new();
        let mut outcomes: Vec<(String, routing_estimator::Sample)> = Vec::new();
        for generation in [backup_path(path), path.to_path_buf()] {
            if let Some(file) = open_generation(&generation)? {
                stream_estimator_generation(file, &mut decisions, &mut outcomes)?;
            }
        }
        Estimator::from_samples_owned(
            outcomes
                .into_iter()
                .filter(|(id, _)| decisions.contains(id))
                .map(|(_, sample)| sample),
        )
    };
    if let Some(st) = stamp
        && let Ok(mut guard) = estimator_cache().lock()
    {
        if guard.len() >= MAX_ESTIMATOR_CACHE && !guard.contains_key(path) {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), (st, est.clone()));
    }
    Ok(est)
}

fn stream_estimator_generation(
    file: File,
    decisions: &mut HashSet<String>,
    outcomes: &mut Vec<(String, routing_estimator::Sample)>,
) -> Result<()> {
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    while crate::state::read_bounded_line(&mut reader, &mut buf, MAX_LINE_BYTES)?.is_some() {
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains("\"decision\"")
            && let Ok(head) = serde_json::from_str::<DecisionLookup<'_>>(trimmed)
            && head.kind == "decision"
        {
            decisions.insert(head.decision_id.into_owned());
            continue;
        }
        if trimmed.contains("\"outcome\"")
            && let Ok(row) = serde_json::from_str::<OutcomeSampleRow<'_>>(trimmed)
            && row.kind == "outcome"
            && let (Some(task_class), Some(model_used)) = (row.task_class, row.model_used)
        {
            outcomes.push((
                row.decision_id.into_owned(),
                routing_estimator::Sample {
                    task_class: task_class.into_owned(),
                    model: model_used.into_owned(),
                    cost_usd: row.billed.billed_cost_usd,
                    retries: row.retries,
                    escalations: row.escalations,
                    resolved: row.resolved,
                },
            ));
        }
    }
    Ok(())
}

fn read_generation(
    file: File,
    decisions: &mut Vec<DecisionRecord>,
    outcomes: &mut HashMap<String, Vec<OutcomeRecord>>,
) -> Result<()> {
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    while crate::state::read_bounded_line(&mut reader, &mut buf, MAX_LINE_BYTES)?.is_some() {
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
    fn routing_host_env_providers_are_in_the_provider_table() {
        let l = Ladders::shared();
        assert!(HOST_ENV.iter().all(|(_, p)| l.get(p).is_some()));
    }

    #[test]
    fn routing_resolve_route_uses_builtin_ladder_unless_the_user_set_one() {
        let dir = state_with(r#"{"ladders": {"google": ["mine"]}}"#);
        let r = resolve_route(Some(dir.path()), Some("claude-code"), None, no_env).unwrap();
        assert_eq!((r.provider.as_str(), r.ladder.len()), ("anthropic", 3));
        let r = resolve_route(Some(dir.path()), None, Some("google"), no_env).unwrap();
        assert_eq!(
            (r.source, r.ladder),
            (Source::Manual, vec!["mine".to_string()])
        );
        let r = resolve_route(None, Some("claude"), None, no_env).unwrap();
        assert_eq!((r.source, r.ladder.len()), (Source::ClientName, 3));
        assert!(resolve_route(None, Some("mystery"), None, no_env).is_none());
        assert_eq!(host_for(None, "google"), Host::Advisory);
        assert_eq!(host_for(None, "anthropic"), Host::Steerable);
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
            would_switch_to: None,
            would_switch_reason: None,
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
            would_switch_to: None,
            would_switch_reason: None,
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
        assert!(!lock_path(&missing).exists());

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
                would_switch_to: None,
                would_switch_reason: None,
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
        let line = br#"{"kind":"decision","decision_id":"d-abc12"}"#;
        assert!(Lookup::new("d-abc12").finder.is_some());
        assert!(Lookup::new("d-abc12").matches(line));
        assert!(!Lookup::new("d-abc1").matches(line));
        assert!(!Lookup::new("d-zzz").matches(line));
        // an id with characters JSON may escape is never pre-filtered
        let escaped = br#"{"kind":"decision","decision_id":"a\"b"}"#;
        assert!(Lookup::new("a\"b").finder.is_none() && Lookup::new("").finder.is_none());
        assert!(Lookup::new("a\"b").matches(escaped));
    }

    fn legacy_exists<R: Read + Seek>(src: &mut R, decision_id: &str) -> Result<bool> {
        let mut pos = src.seek(SeekFrom::End(0))?;
        let mut reversed_line = Vec::new();
        let mut oversized = false;
        let mut window = [0_u8; 8192];
        while pos > 0 {
            let start = pos.saturating_sub(window.len() as u64);
            let len = (pos - start) as usize;
            src.seek(SeekFrom::Start(start))?;
            src.read_exact(&mut window[..len])?;
            for &byte in window[..len].iter().rev() {
                if byte == b'\n' {
                    if !oversized {
                        reversed_line.reverse();
                        if legacy_matches(&reversed_line, decision_id) {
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
        Ok(legacy_matches(&reversed_line, decision_id))
    }

    fn legacy_matches(line: &[u8], decision_id: &str) -> bool {
        if !decision_id.is_empty()
            && decision_id
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
            && !legacy_contains(line, decision_id.as_bytes())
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

    fn legacy_contains(haystack: &[u8], needle: &[u8]) -> bool {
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

    fn dec_line(id: &str) -> String {
        format!(r#"{{"kind":"decision","decision_id":"{id}"}}"#)
    }

    /// A decision line of exactly `n` bytes.
    fn padded(id: &str, n: usize) -> String {
        let empty = format!(r#"{{"kind":"decision","decision_id":"{id}","p":""}}"#);
        format!(
            r#"{{"kind":"decision","decision_id":"{id}","p":"{}"}}"#,
            "a".repeat(n - empty.len())
        )
    }

    /// Scan at every chunk size and assert each run agrees with a plain split on `\n`, and the
    /// production sizes agree with the scan this replaced. Returns the answer.
    fn scan_all(bytes: &[u8], id: &str, max_line: usize) -> bool {
        use std::io::Cursor;
        let lookup = Lookup::new(id);
        let want = bytes
            .split(|&b| b == b'\n')
            .any(|l| l.len() <= max_line && lookup.matches(l));
        for chunk in (1..=bytes.len() + 2).chain([4096, SCAN_CHUNK_BYTES]) {
            let got = scan_for_decision(&mut Cursor::new(bytes), &lookup, chunk, max_line).unwrap();
            assert_eq!(got, want, "chunk {chunk}, id {id:?}");
        }
        assert_eq!(
            scan_for_decision(
                &mut Cursor::new(bytes),
                &lookup,
                SCAN_CHUNK_BYTES,
                MAX_LINE_BYTES
            )
            .unwrap(),
            legacy_exists(&mut Cursor::new(bytes), id).unwrap(),
            "legacy, id {id:?}"
        );
        want
    }

    fn decision(id: &str) -> DecisionRecord {
        DecisionRecord {
            kind: "decision".into(),
            decision_id: id.into(),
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
            would_switch_to: None,
            would_switch_reason: None,
        }
    }

    fn outcome(id: &str) -> OutcomeRecord {
        OutcomeRecord {
            kind: "outcome".into(),
            decision_id: id.into(),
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
        }
    }

    #[test]
    fn routing_lookup_unknown_id() {
        let log = format!("{}\n{}\n", dec_line("d-a"), dec_line("d-b"));
        assert!(!scan_all(log.as_bytes(), "d-zzz", MAX_LINE_BYTES));
        assert!(!scan_all(log.as_bytes(), "d-", MAX_LINE_BYTES));
        assert!(scan_all(log.as_bytes(), "d-a", MAX_LINE_BYTES));
        assert!(scan_all(log.as_bytes(), "d-b", MAX_LINE_BYTES));
        assert!(!scan_all(b"", "d-a", MAX_LINE_BYTES));
        assert!(!scan_all(b"\n\n\n", "d-a", MAX_LINE_BYTES));
    }

    #[test]
    fn routing_lookup_outcome_only_id() {
        let log = format!(
            "{}\n{{\"kind\":\"outcome\",\"decision_id\":\"only-out\"}}\n{{\"kind\":\"decision\",\"decision_id\":\"d-b\",\"session\":\"only-out\"}}\n",
            dec_line("d-a")
        );
        assert!(!scan_all(log.as_bytes(), "only-out", MAX_LINE_BYTES));
        assert!(scan_all(log.as_bytes(), "d-b", MAX_LINE_BYTES));
    }

    #[test]
    fn routing_lookup_malformed_lines() {
        let log = format!(
            "{}\n{{\"kind\":\"decision\",\"decision_id\":\"cut\"\n{}\nnot json\n{{\"kind\":\"decision\",\"decision_id\":\"torn\",\"ts",
            dec_line("d-a"),
            dec_line("d-b")
        );
        assert!(!scan_all(log.as_bytes(), "cut", MAX_LINE_BYTES));
        assert!(!scan_all(log.as_bytes(), "torn", MAX_LINE_BYTES));
        assert!(scan_all(log.as_bytes(), "d-a", MAX_LINE_BYTES));
        assert!(scan_all(log.as_bytes(), "d-b", MAX_LINE_BYTES));
    }

    #[test]
    fn routing_lookup_missing_trailing_newline() {
        let log = format!("\n\n{}\r\n\n{}", dec_line("d-a"), dec_line("last"));
        assert!(scan_all(log.as_bytes(), "d-a", MAX_LINE_BYTES));
        assert!(scan_all(log.as_bytes(), "last", MAX_LINE_BYTES));
        let solo = dec_line("solo");
        assert!(scan_all(solo.as_bytes(), "solo", MAX_LINE_BYTES));
    }

    #[test]
    fn routing_lookup_oversized_lines() {
        let log1 = format!(
            "{}\n{}\n{}\n{}\n",
            dec_line("before"),
            padded("big", 65),
            padded("fits", 64),
            dec_line("after")
        );
        assert!(!scan_all(log1.as_bytes(), "big", 64));
        assert!(scan_all(log1.as_bytes(), "fits", 64));
        assert!(scan_all(log1.as_bytes(), "before", 64));
        assert!(scan_all(log1.as_bytes(), "after", 64));

        let log2 = format!(
            "{}\n{}\n{}",
            padded("big", 200),
            dec_line("mid"),
            padded("big", 65)
        );
        assert!(!scan_all(log2.as_bytes(), "big", 64));
        assert!(scan_all(log2.as_bytes(), "mid", 64));
    }

    #[test]
    fn routing_lookup_non_utf8() {
        let mut log = Vec::new();
        log.extend_from_slice(dec_line("d-a").as_bytes());
        log.push(b'\n');
        log.extend_from_slice(b"\xff\xfe\x80\n");
        log.extend_from_slice(br#"{"kind":"decision","decision_id":"bad8","p":""#);
        log.push(0xff);
        log.extend_from_slice(b"\"}\n");
        log.extend_from_slice(r#"{"kind":"decision","decision_id":"ok8","p":"é"}"#.as_bytes());
        log.push(b'\n');
        assert!(!scan_all(&log, "bad8", MAX_LINE_BYTES));
        assert!(scan_all(&log, "ok8", MAX_LINE_BYTES));
        assert!(scan_all(&log, "d-a", MAX_LINE_BYTES));
    }

    #[test]
    fn routing_lookup_line_and_id_straddle_the_chunk_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        let target = dec_line("straddle");
        // The window boundary falls 5 bytes before the end of the target line: inside the id.
        let tail = "x\n".repeat((SCAN_CHUNK_BYTES - 6) / 2);
        assert!(tail.len() < SCAN_CHUNK_BYTES && tail.len() + 6 == SCAN_CHUNK_BYTES);
        let log = format!("{}{target}\n{tail}", "y\n".repeat(40_000));
        std::fs::write(&path, log).unwrap();
        assert!(decision_exists(&path, "straddle").unwrap());
        assert!(!decision_exists(&path, "missing").unwrap());
    }

    #[test]
    fn routing_log_rotates_at_the_cap_and_keeps_one_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        let rec_len = serde_json::to_vec(&decision("d-000")).unwrap().len() as u64 + 1;
        let cap = 3 * rec_len;

        for i in 0..3 {
            append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len(), cap);
        assert!(!backup_path(&path).exists());

        append_decision_capped(&path, &decision("d-003"), cap).unwrap();
        let backup = backup_path(&path);
        assert_eq!(backup, dir.path().join("routing.jsonl.1"));
        assert_eq!(std::fs::metadata(&backup).unwrap().len(), cap);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), rec_len);

        assert!(decision_exists(&path, "d-000").unwrap());
        append_outcome_capped(&path, &outcome("d-000"), cap).unwrap();
        assert!(append_outcome_capped(&path, &outcome("nope"), cap).is_err());

        let linked = read_linked_outcomes(&path).unwrap();
        let ids: Vec<&str> = linked.iter().map(|(d, _)| d.decision_id.as_str()).collect();
        assert_eq!(ids, vec!["d-000", "d-001", "d-002", "d-003"]);
        assert_eq!(linked[0].1, vec![outcome("d-000")]);

        let mut i = 4_u32;
        while decision_exists(&path, "d-000").unwrap() {
            assert!(i < 16, "d-000 should be evicted by the second rotation");
            append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
            i += 1;
        }

        assert!(append_outcome_capped(&path, &outcome("d-000"), cap).is_err());
        assert!(decision_exists(&path, "d-003").unwrap());
        let total =
            std::fs::metadata(&path).unwrap().len() + std::fs::metadata(&backup).unwrap().len();
        assert!(total <= 2 * (cap + rec_len));
        let linked = read_linked_outcomes(&path).unwrap();
        assert!(linked.iter().all(|(d, _)| d.decision_id != "d-000"));
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["routing.jsonl", "routing.jsonl.1", "routing.jsonl.lock"]
        );
    }

    #[test]
    fn routing_outcome_rotates_a_full_log_after_finding_its_decision() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        let rec_len = serde_json::to_vec(&decision("d-000")).unwrap().len() as u64 + 1;
        let cap = 3 * rec_len;
        for i in 0..3 {
            append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
        }
        append_outcome_capped(&path, &outcome("d-002"), cap).unwrap();
        let live = std::fs::read_to_string(&path).unwrap();
        assert_eq!(live.lines().count(), 1);
        let linked = read_linked_outcomes(&path).unwrap();
        assert_eq!(linked[2].1, vec![outcome("d-002")]);
    }

    #[test]
    fn routing_rotation_tolerates_open_reader_handles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        let rec_len = serde_json::to_vec(&decision("d-000")).unwrap().len() as u64 + 1;
        let cap = 3 * rec_len;
        for i in 0..3 {
            append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
        }
        let _reader_live = File::open(&path).unwrap();
        append_decision_capped(&path, &decision("d-003"), cap).unwrap();
        let backup = backup_path(&path);
        assert!(backup.exists());

        for i in 4..7 {
            append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
        }
        let _reader_backup = File::open(&backup).unwrap();
        append_decision_capped(&path, &decision("d-late"), cap).unwrap();
        assert!(decision_exists(&path, "d-late").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn routing_rotation_refuses_a_linked_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        let rec_len = serde_json::to_vec(&decision("d-000")).unwrap().len() as u64 + 1;
        let cap = 3 * rec_len;
        for i in 0..3 {
            append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
        }
        let target = dir.path().join("victim");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, backup_path(&path)).unwrap();

        assert!(append_decision_capped(&path, &decision("d-003"), cap).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert!(decision_exists(&path, "d-000").is_err());
        assert!(read_linked_outcomes(&path).is_err());
    }

    #[test]
    fn routing_lookup_on_a_missing_log_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.jsonl");
        assert!(!decision_exists(&path, "d-000").unwrap());
        assert!(read_linked_outcomes(&path).unwrap().is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn routing_lookup_bench_100mb_unknown_id() {
        if std::env::var_os("FOOTNOTE_ROUTING_BENCH").is_none() {
            return;
        }
        use std::io::Write;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        {
            let mut f = std::io::BufWriter::new(File::create(&path).unwrap());
            let mut line = serde_json::to_vec(&decision("d-0000000000000000")).unwrap();
            line.push(b'\n');
            let target_bytes = 100 * 1024 * 1024;
            let mut written = 0usize;
            while written < target_bytes {
                f.write_all(&line).unwrap();
                written += line.len();
            }
            f.flush().unwrap();
        }

        let mut file = File::open(&path).unwrap();
        let mut best_old = Duration::MAX;
        for _ in 0..3 {
            let t0 = Instant::now();
            assert!(!legacy_exists(&mut file, "unknown-decision-id").unwrap());
            best_old = best_old.min(t0.elapsed());
        }

        let lookup = Lookup::new("unknown-decision-id");
        let mut best_new = Duration::MAX;
        for _ in 0..3 {
            let t0 = Instant::now();
            assert!(
                !scan_for_decision(&mut file, &lookup, SCAN_CHUNK_BYTES, MAX_LINE_BYTES).unwrap()
            );
            best_new = best_new.min(t0.elapsed());
        }

        let speedup = best_old.as_secs_f64() / best_new.as_secs_f64();
        println!(
            "100 MB unknown-id lookup: legacy={:.2}ms new={:.2}ms speedup={:.1}x",
            best_old.as_secs_f64() * 1000.0,
            best_new.as_secs_f64() * 1000.0,
            speedup
        );
        assert!(
            speedup >= 5.0,
            "expected >= 5x speedup, got {speedup:.2}x (legacy={best_old:?}, new={best_new:?})"
        );
    }

    #[test]
    fn rotation_rechecks_links_under_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.jsonl");
        std::fs::write(&target, "x".repeat(64)).unwrap();
        let log = dir.path().join("routing.jsonl");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &log).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &log).is_ok();
        if !linked {
            return; // no symlink right (Windows without elevation or developer mode)
        }
        // The log became a link after the pre-lock walk: `metadata` would follow it and the rename would move the link.
        let lock = lock_log(&log, LockMode::Exclusive).unwrap();
        let err = rotate_if_full(&log, 1, &lock)
            .expect_err("a link swapped in after the pre-lock walk must be refused");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );
        assert!(!backup_path(&log).exists(), "nothing may be renamed");
    }

    #[test]
    fn read_estimator_does_not_cache_an_absent_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        assert_eq!(read_estimator(&path).unwrap().stats("bugfix", "m"), None);
        assert!(
            !estimator_cache().lock().unwrap().contains_key(&path),
            "an estimator read from a missing log must not be cached under (missing, missing)"
        );
        assert!(
            !lock_path(&path).exists(),
            "a lookup on a missing log leaves nothing behind"
        );
    }

    #[test]
    fn routing_estimator_reads_the_log_and_skips_unattributable_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("routing.jsonl");
        assert_eq!(read_estimator(&path).unwrap().stats("bugfix", "m"), None);
        let add = |i: usize, model: Option<&str>, class: Option<&str>, cost: Option<f64>, ok| {
            let id = format!("d-{i}");
            append_decision(&path, &decision(&id)).unwrap();
            let mut o = outcome(&id);
            o.model_used = model.map(Into::into);
            o.task_class = class.map(Into::into);
            o.billed.billed_cost_usd = cost;
            o.resolved = ok;
            append_outcome(&path, &o).unwrap();
        };
        for i in 0..20 {
            add(i, Some("cheap"), Some("bugfix"), Some(0.2), i % 4 == 0); // 25%: $0.80 per resolved
            add(100 + i, Some("strong"), Some("bugfix"), Some(0.5), true); // $0.50 per resolved
        }
        add(200, None, Some("bugfix"), Some(0.5), true);
        add(201, Some("strong"), None, Some(0.5), true);
        add(202, Some("strong"), Some("bugfix"), None, true);
        let est = read_estimator(&path).unwrap();
        let strong = est.stats("bugfix", "strong").unwrap();
        assert_eq!(strong.samples, 20);
        let cheap = est.stats("bugfix", "cheap").unwrap();
        assert_eq!((cheap.samples, cheap.resolved), (20, 5));

        let route = Route {
            provider: "p".into(),
            source: Source::Manual,
            ladder: vec!["cheap".into(), "strong".into()],
        };
        let flags = TaskFlags::default();
        let req = |tier| PickRequest {
            route: &route,
            tier,
            flags: &flags,
            host: Host::Steerable,
            seat: None,
        };
        let d = pick_with_estimator(&req(Tier::Mechanical), Some("bugfix"), &est);
        assert_eq!(
            (d.basis, d.pick.model.as_deref()),
            (Basis::Estimator, Some("strong"))
        );
        let d = pick_with_estimator(&req(Tier::Mechanical), Some("other"), &est);
        assert_eq!(d.pick, pick(&req(Tier::Mechanical)));
    }

    #[test]
    fn estimator_shadow_flag_defaults_off_and_honors_env_then_settings() {
        let dir = tempfile::tempdir().unwrap();
        let none_env = |_: &str| None;
        assert!(!estimator_shadow_enabled(Some(dir.path()), none_env));
        assert!(!estimator_shadow_enabled(None, none_env));

        std::fs::write(
            dir.path().join("routing.json"),
            r#"{"estimator_shadow": true}"#,
        )
        .unwrap();
        assert!(estimator_shadow_enabled(Some(dir.path()), none_env));
        assert!(!estimator_shadow_enabled(Some(dir.path()), |k| {
            (k == "FOOTNOTE_ROUTING_ESTIMATOR_SHADOW").then(|| "0".into())
        }));
        assert!(estimator_shadow_enabled(None, |k| {
            (k == "FOOTNOTE_ROUTING_ESTIMATOR_SHADOW").then(|| "1".into())
        }));
    }

    #[test]
    fn advisory_only_and_host_for_fail_closed_on_corrupt_settings() {
        let bad = state_with("not json");
        assert!(advisory_only(bad.path(), "anthropic"));
        assert_eq!(host_for(Some(bad.path()), "anthropic"), Host::Advisory);
    }

    #[test]
    fn provider_casing_normalizes_for_ladder_resolve_route_and_advisory_only() {
        let dir = state_with(
            r#"{
                "provider": "Google",
                "ladders": {"google": ["g-lo", "g-hi"]},
                "providers": {"google": {"advisory_only": true}}
            }"#,
        );
        assert_eq!(ladder(dir.path(), "Google"), ["g-lo", "g-hi"]);
        assert!(advisory_only(dir.path(), "Google"));
        assert_eq!(host_for(Some(dir.path()), "Google"), Host::Advisory);
        assert_eq!(host_for(None, "Google"), Host::Advisory);

        let explicit = resolve_route(Some(dir.path()), None, Some("Google"), no_env).unwrap();
        assert_eq!(explicit.provider, "google");
        assert_eq!(explicit.ladder, ["g-lo", "g-hi"]);

        let builtin_google = resolve_route(None, None, Some("Google"), no_env).unwrap();
        assert_eq!(builtin_google.provider, "google");
        assert!(builtin_google.ladder.is_empty());

        let builtin_anthropic = resolve_route(None, None, Some("Anthropic"), no_env).unwrap();
        assert_eq!(builtin_anthropic.provider, "anthropic");
        assert_eq!(builtin_anthropic.ladder.len(), 3);

        let detected = detect_with(dir.path(), Some("mystery"), no_env).unwrap();
        assert_eq!(detected.provider, "google");
        assert_eq!(detected.source, Source::Manual);
        assert_eq!(detected.ladder, ["g-lo", "g-hi"]);
    }

    #[test]
    fn advisory_only_and_estimator_shadow_fail_closed_on_policy_error_and_honor_locks() {
        let empty = || Ok(serde_json::Map::new());
        let policy_err = || -> Result<serde_json::Map<String, Value>> { bail!("broken policy") };
        let settings_ok = || Ok(std::sync::Arc::new(serde_json::json!({})));
        let settings_err = || -> Result<std::sync::Arc<Value>> { bail!("broken routing.json") };

        // advisory_only fails closed on policy error and on settings error, and honors policy lock.
        assert!(advisory_only_from(policy_err(), settings_ok, "anthropic"));
        assert!(advisory_only_from(empty(), settings_err, "anthropic"));
        let mut locked_adv = serde_json::Map::new();
        locked_adv.insert(
            "routing.advisory_only".into(),
            serde_json::json!({"value": true}),
        );
        assert!(advisory_only_from(
            Ok(locked_adv),
            settings_err,
            "anthropic"
        ));
        assert!(!advisory_only_from(empty(), settings_ok, "anthropic"));

        // estimator_shadow_enabled checks policy BEFORE env and fails closed on policy error.
        assert!(!estimator_shadow_enabled_from(
            policy_err(),
            Some("1"),
            || true
        ));
        let mut locked_false = serde_json::Map::new();
        locked_false.insert(
            "routing.estimator_shadow".into(),
            serde_json::json!({"value": false}),
        );
        assert!(!estimator_shadow_enabled_from(
            Ok(locked_false),
            Some("1"),
            || true
        ));
        let mut locked_true = serde_json::Map::new();
        locked_true.insert(
            "routing.estimator_shadow".into(),
            serde_json::json!({"value": true}),
        );
        assert!(estimator_shadow_enabled_from(
            Ok(locked_true),
            Some("0"),
            || false
        ));
        let mut locked_bad = serde_json::Map::new();
        locked_bad.insert(
            "routing.estimator_shadow".into(),
            serde_json::json!({"value": "yes"}),
        );
        assert!(!estimator_shadow_enabled_from(
            Ok(locked_bad),
            Some("1"),
            || true
        ));
        assert!(estimator_shadow_enabled_from(empty(), Some("1"), || false));
        assert!(!estimator_shadow_enabled_from(empty(), Some("0"), || true));
    }

    #[test]
    fn ladder_and_detect_with_preserve_policy_locks_and_fail_closed_on_policy_error() {
        let policy_err = || -> Result<serde_json::Map<String, Value>> { bail!("broken policy") };
        let settings_ok = || {
            Ok(std::sync::Arc::new(serde_json::json!({
                "ladders": {"google": ["user-lo"]}
            })))
        };
        let settings_err = || -> Result<std::sync::Arc<Value>> { bail!("broken routing.json") };

        // Policy errors fail closed: no user ladder, no detected route.
        assert!(ladder_from(policy_err(), settings_ok, "google").is_empty());
        assert!(detect_with_from(policy_err(), settings_ok, Some("claude-code"), no_env).is_none());

        // Policy locks survive a broken user routing.json, including mixed-case provider names.
        let mut locked = serde_json::Map::new();
        locked.insert(
            "routing.provider".into(),
            serde_json::json!({"value": "Google"}),
        );
        locked.insert(
            "routing.ladders".into(),
            serde_json::json!({"value": {"google": ["pol-lo", "pol-hi"]}}),
        );
        assert_eq!(
            ladder_from(Ok(locked.clone()), settings_err, "Google"),
            ["pol-lo", "pol-hi"]
        );
        let route = detect_with_from(Ok(locked), settings_err, Some("mystery"), no_env).unwrap();
        assert_eq!(route.provider, "google");
        assert_eq!(route.source, Source::Manual);
        assert_eq!(route.ladder, ["pol-lo", "pol-hi"]);

        // Mixed-case "AUTO" policy lock stays treated as unset.
        let mut locked_auto = serde_json::Map::new();
        locked_auto.insert(
            "routing.provider".into(),
            serde_json::json!({"value": "AUTO"}),
        );
        assert!(detect_with_from(Ok(locked_auto), settings_err, Some("mystery"), no_env).is_none());
    }
}
