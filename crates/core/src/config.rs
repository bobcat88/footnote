//! Product options: the catalogue (what each option gains and costs), the user's settings and the company policy.
//!
//! Settings live per product in the state folder (`memory.json` for Footnote Memory). A machine-wide policy file forces options
//! and wins over the user's settings: `%ProgramData%\footnote\policy.json` on Windows, `/etc/footnote/policy.json` elsewhere.
//! Policy shape: `{"options": {"memory.resident": {"value": false, "reason": "no resident processes on managed laptops"}}}`.
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Default handoff lifetime in hours (`memory.handoff_ttl_hours`).
pub const DEFAULT_HANDOFF_TTL_HOURS: u64 = 48;
/// Default lifetime of a session note in days (`memory.session_ttl_days`).
pub const DEFAULT_SESSION_TTL_DAYS: u64 = 14;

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

/// The configured lifetimes (company policy over user settings over defaults); unreadable or out-of-range values fall back
/// to the defaults, so a damaged settings file never makes recall retire everything.
#[must_use]
pub fn memory_ttl(state: &Path) -> MemoryTtl {
    let settings =
        product_settings_arc(state, "memory").unwrap_or_else(|_| std::sync::Arc::new(Value::Null));
    let pick = |name: &str, lo: u64, hi: u64, default: u64| {
        settings[name]
            .as_u64()
            .filter(|n| (lo..=hi).contains(n))
            .unwrap_or(default)
    };
    MemoryTtl {
        handoff_hours: pick("handoff_ttl_hours", 1, 8_760, DEFAULT_HANDOFF_TTL_HOURS),
        session_days: pick("session_ttl_days", 1, 365, DEFAULT_SESSION_TTL_DAYS),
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

fn build_catalogue() -> Vec<OptionSpec> {
    vec![
        OptionSpec {
            key: "memory.enabled",
            default: json!(true),
            range: None,
            choices: None,
            gain: "Agents receive your memories and are asked to save new ones",
            cost: "Off: the hook does nothing at once, no agent restart; `footnote uninstall --memory` removes it for good",
        },
        OptionSpec {
            key: "library.enabled",
            default: json!(true),
            range: None,
            choices: None,
            gain: "Agents can search your indexed document corpora through Footnote's tools",
            cost: "Off: corpus tools leave agents' tool lists and calls are refused at once; your indexes are kept",
        },
        OptionSpec {
            key: "library.embed_paused",
            default: json!(false),
            range: None,
            choices: None,
            gain: "Pause background document embedding after the current batch without losing progress",
            cost: "On: new and queued libraries stay keyword-only until you resume",
        },
        OptionSpec {
            key: "library.embed_effort",
            default: json!("medium"),
            range: None,
            choices: Some(&["low", "medium", "high"]),
            gain: "How much of the CPU background document embedding uses: low (1–2 cores), medium (half the physical cores) or high (every physical core but one Performance core)",
            cost: "Higher: embedding finishes sooner and uses more CPU while it runs",
        },
        OptionSpec {
            key: "library.embed_gpu",
            default: json!(false),
            range: None,
            choices: None,
            gain: "Embed Library documents on a discrete Vulkan GPU (~6x faster bulk indexing; queries stay on the CPU)",
            cost: "Downloads ggml-vulkan.dll (~42 MB) once; the GPU is shared with games and video while a Library embeds",
        },
        OptionSpec {
            key: "library.auto_docs",
            default: json!(true),
            range: None,
            choices: None,
            gain: "Offer to fetch and index library documentation in the background once a project's code is indexed",
            cost: "Off: never offers or fetches library docs automatically after code-index; existing cached docs stay",
        },
        OptionSpec {
            key: "library.crawler_enabled",
            default: json!(true),
            range: None,
            choices: None,
            gain: "Allow Footnote to crawl documentation websites and refresh cached web docs",
            cost: "Off: blocks all outbound doc crawling, refreshes and auto-docs network fetches; local folder indexing, search and Footnote corpus/bundle imports keep working offline",
        },
        OptionSpec {
            key: "library.corpora_dir",
            default: json!(""),
            range: None,
            choices: None,
            gain: "Store locally indexed folder corpora in a chosen directory (empty uses <state>/corpora/)",
            cost: "Must be an absolute directory path without .. or symlinks/reparse points; company policy can lock this folder",
        },
        OptionSpec {
            key: "code.enabled",
            default: json!(true),
            range: None,
            choices: None,
            gain: "Agents can look up definitions, callers and callees with footnote_code",
            cost: "Off: footnote_code leaves agents' tool lists and calls are refused at once; your code graphs are kept",
        },
        OptionSpec {
            key: "memory.resident",
            default: json!(true),
            range: None,
            choices: None,
            gain: "Recall by meaning on each prompt, not only by keyword",
            cost: "A background process keeps the models in RAM until idle_seconds pass; about 280 MB on Windows and 300 MB on Linux with the default pair (BENCHMARKS.md INF-35, #403); some companies forbid resident processes. Recall@3 on real memories 0.91 against keyword 0.77, +13 ms per prompt at p95 (MEMORY-RECALL-SWITCH.md)",
        },
        OptionSpec {
            key: "memory.infer_tags",
            default: json!(false),
            range: None,
            choices: None,
            gain: "Recall ranks only memories sharing a tag named in the prompt (plus untagged ones): fewer unrelated candidates",
            cost: "A memory tagged without the word the prompt uses is left out; off by default",
        },
        OptionSpec {
            key: "memory.follow_up_recall",
            default: json!(false),
            range: None,
            choices: None,
            gain: "Claude Code follow-ups can recover project memories about the command mentioned in the previous reply",
            cost: "Reads a bounded tail of the local transcript when direct recall leaves room for project memories; the reply is used only to extract a command topic",
        },
        OptionSpec {
            key: "memory.startup_pack",
            default: json!("compact"),
            range: None,
            choices: Some(&["compact", "full"]),
            gain: "Start with the latest handoff, marked project context and binding preferences",
            cost: "Full restores broad startup recall and can add unrelated memories to every new session",
        },
        OptionSpec {
            key: "memory.skills",
            default: json!(false),
            range: None,
            choices: None,
            gain: "Each prompt may get up to 2 skills from the themes you indexed (`footnote skills index`), extracting the task sentence (skipping pasted logs and code) and matching by meaning (`dense_cosine >= 0.65` when resident models are loaded) or 40% topic-word coverage otherwise",
            cost: "Held-out at 100 skills: 88.9% right lexical / 94.4% right hybrid, 2.8% wrong, 0% on plain prompts (BENCHMARKS.md); a few ms per theme per prompt",
        },
        OptionSpec {
            key: "memory.skill_rewrite",
            default: json!(false),
            range: None,
            choices: None,
            gain: "Agents may change the skills you reuse to fit your projects: they get `footnote_skill_edit`, and after a skill's script fails they are asked once whether the skill itself was wrong. Worth it when the same skills come back session after session",
            cost: "Each change request costs one more agent turn, about as much as sending a third of the session's context once as fresh input (see `BENCHMARKS.md`). Later sessions read a changed skill again, and a change that does worse is rolled back. Changes to a skill's scripts wait for your review",
        },
        OptionSpec {
            key: "memory.skill_trial_uses",
            default: json!(5),
            range: Some((2, 50)),
            choices: None,
            gain: "Higher: an agent's skill edit is judged on more suggestions before it is kept or rolled back",
            cost: "Higher: a worse edit is served longer before the rollback. At any size this catches clear regressions only; it is not a statistical test",
        },
        OptionSpec {
            key: "memory.clean_days",
            default: json!(7),
            range: Some((0, 90)),
            choices: None,
            gain: "An agent you already use (Claude Code with Haiku, else Codex) retires stale project memories every this many days, so recall stops serving finished work; `footnote memory-restore` undoes any of it (0: off)",
            cost: "Each run sends up to 400 project memories (not your conversations) to that agent's model once, on your subscription: about 40k input tokens at most",
        },
        OptionSpec {
            key: "memory.clean_merge",
            default: json!(true),
            range: None,
            choices: None,
            gain: "The scheduled cleaning also merges near-duplicate project memories of one scope into one memory that keeps their tags and code anchors, so recall and the session-start pack stop repeating a fact; `footnote memory-restore` undoes a merge whole",
            cost: "One more tool-free model call per run on the same agent (Claude Code with Haiku or Codex), sending only clusters of near-duplicate project memories, each in full; never global or personal memories. `footnote memory-clean --merge --dry-run` lists the proposals first",
        },
        OptionSpec {
            key: "memory.handoff_ttl_hours",
            default: json!(DEFAULT_HANDOFF_TTL_HOURS),
            range: Some((1, 8_760)),
            choices: None,
            gain: "Shorter: a handoff leaves recall sooner, so a new session is not steered by old work. Counted from the moment it was saved",
            cost: "Shorter: a handoff nobody picked up within this many hours is no longer offered; it stays as history and `footnote memory-restore` brings it back",
        },
        OptionSpec {
            key: "memory.session_ttl_days",
            default: json!(DEFAULT_SESSION_TTL_DAYS),
            range: Some((1, 365)),
            choices: None,
            gain: "Shorter: session notes (what happened in one session) leave recall sooner, so current memories are not crowded out",
            cost: "Shorter: older session notes are retired; they stay as history and `footnote memory-restore` brings them back",
        },
        OptionSpec {
            key: "memory.idle_seconds",
            default: json!(1800),
            range: Some((60, 86_400)),
            choices: None,
            gain: "Longer: fewer model reloads (about a second each)",
            cost: "Longer: the models stay in RAM longer",
        },
        OptionSpec {
            key: "memory.every_turns",
            default: json!(10),
            range: Some((1, 1000)),
            choices: None,
            gain: "Lower: more is remembered",
            cost: "Lower: more agent tokens spent on save requests",
        },
        OptionSpec {
            key: "memory.every_steps",
            default: json!(25),
            range: Some((0, 100_000)),
            choices: None,
            gain: "Lower: a session that does a lot of work in few prompts, such as a delegated task, is also asked to save what it learned (0: ask by prompts only)",
            cost: "Lower: more agent tokens spent on save requests; at most one request per finished turn, and a request resets both counters",
        },
        OptionSpec {
            key: "memory.recall_limit",
            default: json!(4),
            range: Some((1, 20)),
            choices: None,
            gain: "Higher: more memories offered per prompt",
            cost: "Higher: more tokens per prompt and more noise",
        },
        OptionSpec {
            key: "memory.handoff_tokens",
            default: json!(140_000),
            range: Some((0, 2_000_000)),
            choices: None,
            gain: "Lower: shorter sessions; every call re-reads the whole context, so a long one costs most (0: never ask)",
            cost: "Lower: more often asked to save a handoff and clear the session",
        },
        OptionSpec {
            key: "memory.stop_defer_tokens",
            default: json!(70_000),
            range: Some((0, 2_000_000)),
            choices: None,
            gain: "Lower: defers periodic mid-session Stop save prompts once context exceeds this token count, avoiding expensive re-reads (0: never defer)",
            cost: "Lower: relies more on handoff or end-of-session saves in large contexts",
        },
        OptionSpec {
            key: "memory.idle_handoff_minutes",
            default: json!(55),
            range: Some((0, 1_440)),
            choices: None,
            gain: "Catches 1-hour prompt-cache expiry before paying repeated cold cache writes on a resumed session (0: never ask)",
            cost: "Asks for a handoff when resuming a large session after a long break",
        },
        OptionSpec {
            key: "memory.idle_handoff_min_tokens",
            default: json!(60_000),
            range: Some((0, 2_000_000)),
            choices: None,
            gain: "Skips idle-expiry handoff on small sessions where a cold cache write is cheap",
            cost: "Higher: larger resumed sessions pay a cold cache write before handing off",
        },
        OptionSpec {
            key: "memory.diff_slice_lines",
            default: json!(400),
            range: Some((0, 50_000)),
            choices: None,
            gain: "Once per session, when the uncommitted diff exceeds this line count (excluding lockfiles and generated files), suggests checking and committing the slice before continuing (0: off)",
            cost: "Adds one short reminder line on the prompt that crosses the threshold",
        },
        OptionSpec {
            key: "memory.activity",
            default: json!(true),
            range: None,
            choices: None,
            gain: "The Activity screen shows which memories reached your agents and when",
            cost: "A local log of memory ids, projects and times (memory-hook/activity.jsonl, capped at 512 KB); never what you asked",
        },
        OptionSpec {
            key: "memory.lean_rules",
            default: json!(false),
            range: None,
            choices: None,
            gain: "Injects Footnote's Lean B write-less rules (code ladder, never-cut list, diff-sized edits, prose level) once at SessionStart",
            cost: "Adds ~500 tokens to the cached session prefix; opt-in and off by default (BENCHMARKS.md)",
        },
        OptionSpec {
            key: "memory.lean_prose",
            default: json!("lite"),
            range: None,
            choices: Some(&["off", "lite", "full", "ultra"]),
            gain: "Reply prose level when memory.lean_rules is on (off = code rules only; lite, full or ultra for chat replies; always off for docs, commits, PR bodies and user-facing text)",
            cost: "Stronger compression shortens chat replies only (output is a small share of billed cost); never applied to durable text",
        },
        OptionSpec {
            key: "memory.prose_lint",
            default: json!(false),
            range: None,
            choices: None,
            gain: "After editing README.md, CHANGELOG.md, or docs/*.md, runs footnote prose-lint in-process and surfaces up to 5 error/warn findings with line:col spans and revision verbs; silent when clean or on code edits",
            cost: "Off by default; adds < 5 ms per edited Markdown doc and never blocks edits",
        },
        OptionSpec {
            key: "memory.prose_lint_against",
            default: json!(false),
            range: None,
            choices: None,
            gain: "When memory.prose_lint is on, also compares the edited Markdown doc against its pre-edit snapshot or git HEAD to flag dropped numbers, inline code, URLs, identifiers, or flipped negations",
            cost: "Off by default; reconstructs pre-edit text in memory when available, or reads git HEAD once on full overwrites",
        },
        OptionSpec {
            key: "usage.lean_log",
            default: json!(true),
            range: None,
            choices: None,
            gain: "Measure Lean output savings and see rewrite rates and pass reasons by agent in footnote gain",
            cost: "Local rotating usage ledgers store sizes and hook decisions. Commands, arguments and tool payloads are excluded",
        },
        OptionSpec {
            key: "memory.metrics",
            default: json!(false),
            range: None,
            choices: None,
            gain: "Timings of each hook step, for reviews and support",
            cost: "A local file, metrics.jsonl in the state folder; nothing leaves the machine",
        },
        OptionSpec {
            key: "launcher.quick_palette_hotkey",
            default: json!(false),
            range: None,
            choices: None,
            gain: "Press Ctrl+Shift+Space from anywhere on Windows to open Footnote's quick-search and memory capture palette",
            cost: "Registers a global Ctrl+Shift+Space shortcut while Footnote runs in the tray; off by default so it never overrides another app's shortcut",
        },
        OptionSpec {
            key: "routing.provider",
            default: json!("auto"),
            range: None,
            // Kept in step with the provider table (`ladders.json` in footnote-fellowship) by a test.
            choices: Some(&["auto", "anthropic", "google", "openai"]),
            gain: "Names the model provider of your agent host when Footnote cannot tell from the host's name or environment, so its model ladder (`ladders` in routing.json) applies",
            cost: "A host that is detected keeps its detected provider; auto means no provider for an unknown host",
        },
        OptionSpec {
            key: "launcher.update_check",
            default: json!(true),
            range: None,
            choices: None,
            gain: "The Launcher tells you when a newer Footnote release is out: one request to GitLab's releases at start and every six hours",
            cost: "One HTTPS request to gitlab.com that sends nothing about you or your data; off means you check by hand with the update button or `footnote update --check`",
        },
    ]
}

#[must_use]
fn spec(key: &str) -> Option<&'static OptionSpec> {
    catalogue().iter().find(|o| o.key == key)
}

/// `spec`, or the error the command line shows for an unknown key.
fn required_spec(key: &str) -> Result<&'static OptionSpec> {
    spec(key).with_context(|| format!("unknown option `{key}`; `footnote options` lists them"))
}

fn settings_file(state: &Path, product: &str) -> PathBuf {
    state.join(format!("{product}.json"))
}

#[cfg(windows)]
fn windows_program_data() -> Option<PathBuf> {
    static PROGRAM_DATA: OnceLock<Option<PathBuf>> = OnceLock::new();
    PROGRAM_DATA
        .get_or_init(|| {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;
            use windows_sys::Win32::System::Com::CoTaskMemFree;
            use windows_sys::Win32::UI::Shell::{
                FOLDERID_ProgramData, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
            };
            use windows_sys::core::PWSTR;

            let mut raw: PWSTR = std::ptr::null_mut();
            // SAFETY: `FOLDERID_ProgramData` is a valid static GUID and `raw` is a valid out-pointer;
            // any non-null buffer returned by `SHGetKnownFolderPath` is freed with `CoTaskMemFree`.
            let hr = unsafe {
                SHGetKnownFolderPath(
                    &FOLDERID_ProgramData,
                    KF_FLAG_DEFAULT as u32,
                    std::ptr::null_mut(),
                    &raw mut raw,
                )
            };
            let path = if hr >= 0 && !raw.is_null() {
                // SAFETY: `SHGetKnownFolderPath` succeeded and promises a NUL-terminated UTF-16
                // string freed below via `CoTaskMemFree`.
                let slice = unsafe { crate::pwstr_as_u16_slice(raw) };
                let os = OsString::from_wide(slice);
                (!os.is_empty()).then(|| PathBuf::from(os))
            } else {
                None
            };
            if !raw.is_null() {
                // SAFETY: `raw` was allocated by Shell/COM per the `SHGetKnownFolderPath` contract.
                unsafe { CoTaskMemFree(raw.cast()) };
            }
            path
        })
        .clone()
}

fn default_policy_path() -> Option<PathBuf> {
    static DEFAULT_POLICY: OnceLock<Option<PathBuf>> = OnceLock::new();
    DEFAULT_POLICY
        .get_or_init(|| {
            #[cfg(windows)]
            {
                windows_program_data().map(|d| d.join("footnote/policy.json"))
            }
            #[cfg(not(windows))]
            {
                Some(PathBuf::from("/etc/footnote/policy.json"))
            }
        })
        .clone()
}

#[must_use]
pub fn policy_path() -> Option<PathBuf> {
    // Tests point elsewhere; an installed (release) build never lets the user move the company policy away.
    #[cfg(debug_assertions)]
    if let Some(p) = std::env::var_os("FOOTNOTE_POLICY_FILE") {
        return Some(PathBuf::from(p));
    }
    default_policy_path()
}

const MAX_CONFIG_CACHE: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub exists: bool,
    pub is_file: bool,
    len: u64,
    pub modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_ns: i128,
    #[cfg(windows)]
    creation_time: u64,
}

impl FileStamp {
    #[must_use]
    pub fn is_cacheable(&self) -> bool {
        !self.exists || self.modified.is_some()
    }

    #[must_use]
    pub fn from_metadata(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        Self {
            exists: true,
            is_file: meta.is_file(),
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            ino: meta.ino(),
            #[cfg(unix)]
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
            #[cfg(windows)]
            creation_time: meta.creation_time(),
        }
    }

    #[must_use]
    pub fn missing() -> Self {
        Self {
            exists: false,
            is_file: false,
            len: 0,
            modified: None,
            #[cfg(unix)]
            ino: 0,
            #[cfg(unix)]
            ctime_ns: 0,
            #[cfg(windows)]
            creation_time: 0,
        }
    }

    #[must_use]
    pub fn stat(path: &Path) -> Option<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Some(Self::from_metadata(&meta)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Self::missing()),
            Err(_) => None,
        }
    }
}

pub(crate) fn file_stamp(path: &Path) -> Result<FileStamp> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if crate::is_link_meta(&meta) {
                bail!("symlinks/reparse points are not allowed");
            }
            Ok(FileStamp::from_metadata(&meta))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FileStamp::missing()),
        Err(e) => Err(e.into()),
    }
}

struct PolicyDoc {
    options: std::sync::Arc<Map<String, Value>>,
    plugins: std::sync::Arc<HashMap<String, PluginPolicyRule>>,
}

type PolicyDocCacheMap = HashMap<PathBuf, (FileStamp, std::sync::Arc<PolicyDoc>)>;
static POLICY_DOC_CACHE: OnceLock<Mutex<PolicyDocCacheMap>> = OnceLock::new();
type UserCacheMap = HashMap<PathBuf, (FileStamp, std::sync::Arc<Map<String, Value>>)>;
static USER_CACHE: OnceLock<Mutex<UserCacheMap>> = OnceLock::new();

fn policy_doc_cache() -> &'static Mutex<PolicyDocCacheMap> {
    POLICY_DOC_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn user_cache() -> &'static Mutex<UserCacheMap> {
    USER_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn evict_policy_cache(path: &Path) {
    if let Some(cache) = POLICY_DOC_CACHE.get() {
        let mut guard = match cache.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.remove(path);
    }
}

fn invalidate_user_cache(path: &Path) {
    if let Some(cache) = USER_CACHE.get() {
        let mut guard = match cache.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.remove(path);
    }
}

/// Options forced by the company: key -> {value, reason}. No file: nothing forced. An unreadable or unresolvable policy
/// path is an error, so a broken policy never silently unlocks everything.
pub fn policy() -> Result<Map<String, Value>> {
    policy_arc().map(|m| (*m).clone())
}

/// `policy` without the map clone, for read-only callers.
pub fn policy_arc() -> Result<std::sync::Arc<Map<String, Value>>> {
    policy_at_arc(policy_path())
}

/// `policy_arc` against the policy file at `path`, for callers that carry their own policy file.
pub fn policy_arc_at(path: Option<PathBuf>) -> Result<std::sync::Arc<Map<String, Value>>> {
    policy_at_arc(path)
}

#[cfg(test)]
fn policy_at(path: Option<PathBuf>) -> Result<Map<String, Value>> {
    policy_at_arc(path).map(|m| (*m).clone())
}

/// What a company policy says about one engine plugin (#388).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginPolicyAction {
    /// The plugin may not be installed, verified or loaded.
    Forbid,
    /// The plugin may be installed with the user's consent (the default without a rule).
    Allow,
    /// The organisation has consented: the plugin installs without asking the user.
    PreApprove,
}

impl PluginPolicyAction {
    /// The name used in `policy.json` and in JSON output.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forbid => "forbid",
            Self::Allow => "allow",
            Self::PreApprove => "pre_approve",
        }
    }
}

/// A `plugins` rule from the company policy: the action and the reason shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPolicyRule {
    pub action: PluginPolicyAction,
    pub reason: Option<String>,
}

/// The policy rule for plugin `id`: an exact rule wins over the `"*"` rule; no rule (or no policy file) is `None`. An
/// unreadable or malformed policy is an error, as in `policy`.
pub fn plugin_policy(id: &str) -> Result<Option<PluginPolicyRule>> {
    plugin_policy_at(policy_path(), id)
}

fn read_policy_doc(path: Option<PathBuf>) -> Result<std::sync::Arc<PolicyDoc>> {
    let path = path.context("cannot determine system company policy path")?;
    let stamp = file_stamp(&path)?;
    // A stamp hit returns what an earlier call read after a full `no_links` walk, so the walk runs on a miss only. The
    // leaf was just checked by `file_stamp`; a parent swapped for a link would have to leave the same size, mtime and
    // creation time, which means the same file content.
    if (!stamp.exists || stamp.modified.is_some())
        && let Some(cache) = POLICY_DOC_CACHE.get()
        && let Ok(guard) = cache.lock()
        && let Some((cached_stamp, cached_doc)) = guard.get(&path)
        && *cached_stamp == stamp
    {
        return Ok(std::sync::Arc::clone(cached_doc));
    }
    let parsed = (|| -> Result<PolicyDoc> {
        crate::no_links(&path)?;
        if !stamp.exists {
            return Ok(PolicyDoc {
                options: std::sync::Arc::new(Map::new()),
                plugins: std::sync::Arc::new(HashMap::new()),
            });
        }
        let v: Value = serde_json::from_slice(&crate::bounded_read_checked(&path)?)
            .with_context(|| format!("company policy {}", path.display()))?;
        let Some(root) = v.as_object() else {
            bail!("company policy {}: expected a JSON object", path.display());
        };
        let plugins = std::sync::Arc::new(plugin_rules(root, &path)?);
        let options = std::sync::Arc::new(policy_options(root, &path)?);
        Ok(PolicyDoc { options, plugins })
    })();
    // A failed read must not leave an older success behind: a later stamp match would serve it over the error.
    let doc = match parsed {
        Ok(d) => std::sync::Arc::new(d),
        Err(e) => {
            evict_policy_cache(&path);
            return Err(e);
        }
    };
    if !stamp.exists || stamp.modified.is_some() {
        let mut guard = match policy_doc_cache().lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if guard.len() >= MAX_CONFIG_CACHE && !guard.contains_key(&path) {
            guard.clear();
        }
        guard.insert(path, (stamp, std::sync::Arc::clone(&doc)));
    }
    Ok(doc)
}

/// `plugin_policy` against the policy file at `path`.
pub fn plugin_policy_at(path: Option<PathBuf>, id: &str) -> Result<Option<PluginPolicyRule>> {
    let doc = read_policy_doc(path)?;
    Ok(doc
        .plugins
        .get(id)
        .or_else(|| doc.plugins.get("*"))
        .cloned())
}

/// The `plugins` section of a policy, checked: every entry is `{"action": "forbid"|"allow"|"pre_approve", "reason"?: string}`.
fn plugin_rules(
    root: &Map<String, Value>,
    path: &Path,
) -> Result<HashMap<String, PluginPolicyRule>> {
    let Some(section) = root.get("plugins") else {
        return Ok(HashMap::new());
    };
    let Some(section) = section.as_object() else {
        bail!(
            "company policy {}: expected a \"plugins\" JSON object",
            path.display()
        );
    };
    let mut rules = HashMap::new();
    for (id, entry) in section {
        let action = match entry.get("action").and_then(Value::as_str) {
            Some("forbid") => PluginPolicyAction::Forbid,
            Some("allow") => PluginPolicyAction::Allow,
            Some("pre_approve") => PluginPolicyAction::PreApprove,
            _ => bail!(
                "company policy {}: plugin \"{id}\" must be an object with \"action\" set to \"forbid\", \"allow\" or \"pre_approve\"",
                path.display()
            ),
        };
        let reason = match entry.get("reason") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => bail!(
                "company policy {}: plugin \"{id}\" has a \"reason\" that is not a string",
                path.display()
            ),
        };
        rules.insert(id.clone(), PluginPolicyRule { action, reason });
    }
    Ok(rules)
}

/// Validate a parsed JSON value against a catalogued option's type, numeric range, and allowed choices.
fn validate_option_value(o: &OptionSpec, value: &Value) -> Result<()> {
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

/// The forced `options` of a policy root, checked. A plugins-only (or empty) policy forces none.
fn policy_options(root: &Map<String, Value>, path: &Path) -> Result<Map<String, Value>> {
    if root.is_empty() || (root.len() == 1 && root.contains_key("plugins")) {
        return Ok(Map::new());
    }
    let Some(opts) = root.get("options").and_then(Value::as_object) else {
        bail!(
            "company policy {}: expected an \"options\" JSON object",
            path.display()
        );
    };
    // Every entry must be {"value": <non-null>, ...}. A bare value or a missing value would read as unset
    // downstream and silently unlock the option.
    for (key, entry) in opts {
        let Some(value) = entry.get("value").filter(|v| !v.is_null()) else {
            bail!(
                "company policy {}: option \"{key}\" must be an object with a non-null \"value\"",
                path.display()
            );
        };
        if let Some(o) = spec(key) {
            validate_option_value(o, value)
                .with_context(|| format!("company policy {}: option \"{key}\"", path.display()))?;
        }
    }
    Ok(opts.clone())
}

fn policy_at_arc(path: Option<PathBuf>) -> Result<std::sync::Arc<Map<String, Value>>> {
    read_policy_doc(path).map(|doc| std::sync::Arc::clone(&doc.options))
}

fn policy_bool_switch_at(path: Option<PathBuf>, state: &Path, key: &str, default: bool) -> bool {
    let policy = match policy_at_arc(path) {
        Ok(p) => p,
        Err(_) => return false,
    };
    if let Some(locked) = policy.get(key) {
        return locked["value"].as_bool().unwrap_or(false);
    }
    let Some((product, name)) = key.split_once('.') else {
        return false;
    };
    let user = match read_user_arc(state, product) {
        Ok(u) => u,
        Err(_) => return false,
    };
    match user.get(name) {
        Some(v) => v.as_bool().unwrap_or(false),
        None => default,
    }
}

/// Resolve a boolean option from company policy and user settings, failing closed to `false` on any policy or
/// user-settings error.
///
/// Order of precedence:
/// 1. Company policy (`policy_arc()`): an unreadable or malformed policy returns `false`; if `key` is locked, its
///    boolean value is returned (`false` if non-boolean), regardless of whether the user settings file can be read.
/// 2. User settings (`<state>/<product>.json`): an unreadable, malformed, or symlinked user file returns `false`; if
///    the key is present, its boolean value is returned (`false` if non-boolean); otherwise `default` is returned.
#[must_use]
pub fn policy_bool_switch(state: &Path, key: &str, default: bool) -> bool {
    policy_bool_switch_at(policy_path(), state, key, default)
}

/// Merged settings for one product, keyed by the settings path and valid while both source `Arc`s are the cached ones.
type MergedEntry = (
    std::sync::Arc<Map<String, Value>>,
    std::sync::Arc<Map<String, Value>>,
    std::sync::Arc<Value>,
);
static MERGED_CACHE: OnceLock<Mutex<HashMap<PathBuf, MergedEntry>>> = OnceLock::new();

fn product_settings_arc_at(
    path: Option<PathBuf>,
    state: &Path,
    product: &str,
) -> Result<std::sync::Arc<Value>> {
    let policy = policy_at_arc(path)?;
    let user = read_user_arc(state, product)?;
    let key = settings_file(state, product);
    let cache = MERGED_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some((u, p, merged)) = guard.get(&key)
        && std::sync::Arc::ptr_eq(u, &user)
        && std::sync::Arc::ptr_eq(p, &policy)
    {
        return Ok(std::sync::Arc::clone(merged));
    }
    let mut obj = (*user).clone();
    let prefix = format!("{product}.");
    for (k, forced) in policy.iter() {
        if let Some(name) = k.strip_prefix(&prefix) {
            obj.insert(name.to_string(), forced["value"].clone());
        }
    }
    let merged = std::sync::Arc::new(Value::Object(obj));
    let mut guard = match cache.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if guard.len() >= MAX_CONFIG_CACHE && !guard.contains_key(&key) {
        guard.clear();
    }
    guard.insert(key, (user, policy, std::sync::Arc::clone(&merged)));
    Ok(merged)
}

/// A product's settings as its code sees them: the user's file, then the policy on top. Hot callers use this form: a
/// cache hit costs two stats and no map clone. Policy errors are checked before reading the user file.
pub fn product_settings_arc(state: &Path, product: &str) -> Result<std::sync::Arc<Value>> {
    product_settings_arc_at(policy_path(), state, product)
}

/// `product_settings_arc` as an owned value, for callers that edit it.
pub fn product_settings(state: &Path, product: &str) -> Result<Value> {
    product_settings_arc(state, product).map(|v| (*v).clone())
}

/// One option as `footnote options` and `footnote config get` report it: the policy's value, else the user's, else
/// the default. `user` is the settings map of the option's own product.
#[must_use]
fn effective(o: &OptionSpec, policy: &Map<String, Value>, user: &Map<String, Value>) -> Value {
    let name = o.key.split_once('.').map_or(o.key, |(_, name)| name);
    let (value, source, reason) = match policy.get(o.key) {
        Some(f) => (f["value"].clone(), "policy", f["reason"].clone()),
        None => match user.get(name) {
            Some(v) => (v.clone(), "user", Value::Null),
            None => (o.default.clone(), "default", Value::Null),
        },
    };
    let mut entry = json!({
        "key": o.key,
        "value": value,
        "source": source,
        "locked": source == "policy",
        "reason": reason,
        "default": o.default,
        "range": o.range,
        "gain": o.gain,
        "cost": o.cost,
    });
    if let Some(choices) = o.choices {
        entry["choices"] = json!(choices);
    }
    entry
}

/// `footnote options`: every option with its value, where the value comes from, gain and cost.
pub fn options(state: &Path) -> Result<Value> {
    let policy = policy_arc()?;
    let mut out = Vec::with_capacity(catalogue().len());
    // One read per product, not per option: the catalogue spans a few products.
    let mut users: std::collections::HashMap<&str, std::sync::Arc<Map<String, Value>>> =
        Default::default();
    for o in catalogue() {
        let (product, _) = o.key.split_once('.').unwrap_or(("", o.key));
        if !users.contains_key(product) {
            users.insert(product, read_user_arc(state, product)?);
        }
        out.push(effective(o, &policy, &users[product]));
    }
    Ok(json!({"options": out, "policy_file": policy_path()}))
}

/// One shared empty map for a missing user settings file, so `MERGED_CACHE` sees the same `Arc` on every call.
static EMPTY_USER: std::sync::LazyLock<std::sync::Arc<Map<String, Value>>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(Map::new()));

fn read_user_arc(state: &Path, product: &str) -> Result<std::sync::Arc<Map<String, Value>>> {
    let path = settings_file(state, product);
    let stamp =
        file_stamp(&path).with_context(|| format!("inspect settings file {}", path.display()))?;
    if !stamp.exists {
        invalidate_user_cache(&path);
        crate::no_links(&path)
            .with_context(|| format!("check settings file {}", path.display()))?;
        return Ok(std::sync::Arc::clone(&EMPTY_USER));
    }
    // Same rule as `policy_at_arc`: the `no_links` walk runs on a cache miss only.
    if stamp.modified.is_some()
        && let Ok(guard) = user_cache().lock()
        && let Some((cached_stamp, cached_map)) = guard.get(&path)
        && *cached_stamp == stamp
    {
        return Ok(std::sync::Arc::clone(cached_map));
    }
    let parsed = (|| -> Result<Map<String, Value>> {
        crate::no_links(&path)
            .with_context(|| format!("check settings file {}", path.display()))?;
        #[cfg(windows)]
        let bytes = crate::state::retry_windows_sharing(
            std::time::Duration::from_millis(50),
            || crate::bounded_read_checked(&path),
            |e: &anyhow::Error| {
                e.downcast_ref::<std::io::Error>()
                    .is_some_and(crate::state::is_windows_sharing_or_lock_error)
            },
        );
        #[cfg(not(windows))]
        let bytes = crate::bounded_read_checked(&path);
        let bytes = bytes.with_context(|| format!("read settings file {}", path.display()))?;
        let v: Value = serde_json::from_slice(&bytes)?;
        v.as_object()
            .cloned()
            .with_context(|| format!("{} must hold a JSON object", path.display()))
    })();
    let map = match parsed {
        Ok(m) => std::sync::Arc::new(m),
        Err(e) => {
            invalidate_user_cache(&path);
            return Err(e);
        }
    };
    if stamp.modified.is_some() {
        let mut guard = match user_cache().lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if guard.len() >= MAX_CONFIG_CACHE && !guard.contains_key(&path) {
            guard.clear();
        }
        guard.insert(path, (stamp, std::sync::Arc::clone(&map)));
    }
    Ok(map)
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
    if p.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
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

/// The one refusal for a key the company policy sets.
fn refuse_if_forced(key: &str) -> Result<()> {
    if let Some(f) = policy_arc()?.get(key) {
        bail!(
            "`{key}` is set by your company policy: {}",
            f["reason"].as_str().unwrap_or("no reason given")
        );
    }
    Ok(())
}

/// `footnote config set`: checks the key, the type, the range and the policy; keeps every other setting of the file.
pub fn set(state: &Path, key: &str, raw: &str) -> Result<Value> {
    let o = required_spec(key)?;
    refuse_if_forced(key)?;
    let value = if let Some(choices) = o.choices {
        if choices.contains(&raw) {
            json!(raw)
        } else {
            bail!("`{key}` takes one of: {}", choices.join(", "));
        }
    } else if let Some((lo, hi)) = o.range {
        match raw.parse::<u64>() {
            Ok(n) if (lo..=hi).contains(&n) => json!(n),
            _ => bail!("`{key}` takes a whole number from {lo} to {hi}"),
        }
    } else if o.default.is_string() {
        json!(validate_dir_option(key, raw)?)
    } else {
        match raw {
            "true" | "on" => json!(true),
            "false" | "off" => json!(false),
            _ => bail!("`{key}` takes true or false"),
        }
    };
    let (product, name) = key.split_once('.').unwrap_or(("", key));
    write_value(state, product, name, value.clone())?;
    Ok(json!({"key": key, "value": value}))
}

/// Write one setting of a product's file (also used for values outside the catalogue, such as the model list), unless the
/// company policy sets it; every other setting in the file is kept.
pub fn set_value(state: &Path, product: &str, name: &str, value: Value) -> Result<()> {
    refuse_if_forced(&format!("{product}.{name}"))?;
    write_value(state, product, name, value)
}

/// The write itself; the caller has checked the company policy.
fn write_value(state: &Path, product: &str, name: &str, value: Value) -> Result<()> {
    let dest = settings_file(state, product);
    crate::no_links(&dest)?;
    crate::state::ensure_private_dir(state)?;
    // Hold an exclusive lock from the read to the rename, so two writers of different keys cannot lose each other's
    // update. Readers never take it: they only see whole files because the write below renames over the old one.
    let lock_path = state.join(format!(".{product}.json.lock"));
    crate::no_links(&lock_path)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open lock {}", lock_path.display()))?;
    lock.lock()
        .with_context(|| format!("lock {}", lock_path.display()))?;
    let mut user = (*read_user_arc(state, product)
        .with_context(|| format!("read existing {product} settings"))?)
    .clone();
    user.insert(name.to_string(), value);
    // Write beside, then rename over: a crash never leaves a half-written settings file for the hook to read.
    let payload = serde_json::to_string_pretty(&user)?;
    let tmp = crate::state::write_unique_temp(
        state,
        &format!(".{product}.json"),
        payload.as_bytes(),
        false,
    )?;
    if let Err(e) = crate::state::rename_retrying(&tmp, &dest, std::time::Duration::from_millis(50))
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {}", dest.display()));
    }
    invalidate_user_cache(&dest);
    drop(lock);
    Ok(())
}

/// `footnote config get`: one option's effective value, or every option.
pub fn get(state: &Path, key: Option<&str>) -> Result<Value> {
    let Some(key) = key else {
        return options(state);
    };
    let o = required_spec(key)?;
    let policy = policy_arc()?;
    let (product, _) = o.key.split_once('.').unwrap_or(("", o.key));
    let user = read_user_arc(state, product)?;
    Ok(effective(o, &policy, &user))
}

#[cfg(test)]
mod tests {
    use super::{MemoryTtl, catalogue, get, memory_ttl, set};

    #[test]
    fn routing_provider_choices_match_the_provider_table() {
        let spec = catalogue()
            .iter()
            .find(|s| s.key == "routing.provider")
            .unwrap();
        let mut choices: Vec<&str> = spec.choices.unwrap().to_vec();
        assert_eq!(choices.remove(0), "auto");
        let mut table: Vec<&str> = footnote_fellowship::Ladders::shared().providers().collect();
        choices.sort_unstable();
        table.sort_unstable();
        assert_eq!(choices, table);
    }

    #[test]
    fn memory_lifetimes_default_come_from_settings_and_ignore_bad_values() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        assert_eq!(memory_ttl(state), MemoryTtl::default());
        assert_eq!(MemoryTtl::default().handoff_hours, 48);
        assert_eq!(MemoryTtl::default().session_days, 14);
        set(state, "memory.handoff_ttl_hours", "72").unwrap();
        set(state, "memory.session_ttl_days", "30").unwrap();
        let ttl = memory_ttl(state);
        assert_eq!((ttl.handoff_hours, ttl.session_days), (72, 30));
        assert!(set(state, "memory.handoff_ttl_hours", "0").is_err());
        assert!(set(state, "memory.session_ttl_days", "366").is_err());
        // A hand-edited file with an out-of-range value falls back to the default, never to "retire everything".
        std::fs::write(
            state.join("memory.json"),
            r#"{"handoff_ttl_hours": 0, "session_ttl_days": "x"}"#,
        )
        .unwrap();
        assert_eq!(memory_ttl(state), MemoryTtl::default());
    }

    #[test]
    fn quick_palette_hotkey_defaults_false_and_toggles_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let initial = get(dir.path(), Some("launcher.quick_palette_hotkey")).unwrap();
        assert_eq!(initial["value"], false);
        assert_eq!(initial["default"], false);
        assert_eq!(initial["source"], "default");

        let on = set(dir.path(), "launcher.quick_palette_hotkey", "true").unwrap();
        assert_eq!(on["value"], true);
        let after_on = get(dir.path(), Some("launcher.quick_palette_hotkey")).unwrap();
        assert_eq!(after_on["value"], true);
        assert_eq!(after_on["source"], "user");

        let off = set(dir.path(), "launcher.quick_palette_hotkey", "false").unwrap();
        assert_eq!(off["value"], false);
    }

    #[test]
    fn update_check_defaults_true_and_toggles_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let initial = get(dir.path(), Some("launcher.update_check")).unwrap();
        assert_eq!(initial["value"], true);
        assert_eq!(initial["default"], true);
        assert_eq!(initial["source"], "default");

        let off = set(dir.path(), "launcher.update_check", "false").unwrap();
        assert_eq!(off["value"], false);
        let after_off = get(dir.path(), Some("launcher.update_check")).unwrap();
        assert_eq!(after_off["value"], false);
        assert_eq!(after_off["source"], "user");

        let on = set(dir.path(), "launcher.update_check", "true").unwrap();
        assert_eq!(on["value"], true);
        assert!(set(dir.path(), "launcher.update_check", "maybe").is_err());
    }

    #[test]
    fn corpora_dir_validates_paths_and_resets() {
        let dir = tempfile::tempdir().unwrap();
        let initial = get(dir.path(), Some("library.corpora_dir")).unwrap();
        assert_eq!(initial["value"], "");
        assert_eq!(initial["default"], "");

        let corpora = dir.path().join("corpora-store");
        let saved = set(dir.path(), "library.corpora_dir", corpora.to_str().unwrap()).unwrap();
        assert_eq!(saved["value"], corpora.to_str().unwrap());

        let reset = set(dir.path(), "library.corpora_dir", "").unwrap();
        assert_eq!(reset["value"], "");

        assert!(set(dir.path(), "library.corpora_dir", "relative/dir").is_err());
        let traversal = format!("{}/../escape", dir.path().display());
        assert!(set(dir.path(), "library.corpora_dir", &traversal).is_err());
        assert!(
            set(
                dir.path(),
                "library.corpora_dir",
                "https://example.com/corpora"
            )
            .is_err()
        );
        assert!(set(dir.path(), "library.corpora_dir", "C:\\bad\ndir").is_err());

        let file = dir.path().join("not-a-dir.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(set(dir.path(), "library.corpora_dir", file.to_str().unwrap()).is_err());
    }

    #[test]
    fn policy_fails_closed_when_policy_path_is_none() {
        assert!(super::policy_at(None).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_policy_path_ignores_program_data_env_var() {
        let expected = super::windows_program_data()
            .expect("SHGetKnownFolderPath(FOLDERID_ProgramData) must resolve on Windows")
            .join("footnote/policy.json");
        assert_eq!(super::default_policy_path().as_ref(), Some(&expected));

        let bogus = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("ProgramData");
        // SAFETY: `footnote-core` unit tests use pure-Rust dependencies with no concurrent `ProgramData` readers.
        unsafe { std::env::set_var("ProgramData", bogus.path()) };
        let with_bogus = super::default_policy_path();
        // SAFETY: see above.
        unsafe { std::env::remove_var("ProgramData") };
        let with_unset = super::default_policy_path();
        match prev {
            // SAFETY: restoring previous process env var.
            Some(v) => unsafe { std::env::set_var("ProgramData", v) },
            // SAFETY: restoring previous process env var.
            None => unsafe { std::env::remove_var("ProgramData") },
        }

        assert_eq!(with_bogus.as_ref(), Some(&expected));
        assert_eq!(with_unset.as_ref(), Some(&expected));
        assert!(
            !expected.starts_with(bogus.path()),
            "policy path must not resolve from ProgramData env var"
        );
    }

    #[test]
    fn set_value_concurrent_writers_never_collide_or_leak_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_path_buf();

        let workers: Vec<_> = (0..8)
            .map(|i| {
                let state = state.clone();
                std::thread::spawn(move || {
                    for iter in 0..8 {
                        super::set_value(
                            &state,
                            "memory",
                            "every_turns",
                            serde_json::json!(i * 10 + iter + 1),
                        )
                        .unwrap_or_else(|e| panic!("writer {i} iteration {iter}: {e:#}"));
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.join("memory.json")).unwrap()).unwrap();
        assert!(saved["every_turns"].as_u64().is_some(), "{saved}");
        let entries: Vec<_> = std::fs::read_dir(&state)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        // Only the settings file and the lock file stay behind, no temp files.
        let mut entries = entries;
        entries.sort();
        assert_eq!(
            entries,
            vec![".memory.json.lock".to_string(), "memory.json".to_string()]
        );
    }

    #[test]
    fn set_value_concurrent_writers_of_different_keys_keep_both() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_path_buf();

        let workers: Vec<_> = [("resident", false), ("every_turns", true)]
            .into_iter()
            .map(|(name, as_number)| {
                let state = state.clone();
                std::thread::spawn(move || {
                    for iter in 0..200u64 {
                        let value = if as_number {
                            serde_json::json!(iter + 1)
                        } else {
                            serde_json::json!(iter % 2 == 0)
                        };
                        super::set_value(&state, "memory", name, value)
                            .unwrap_or_else(|e| panic!("{name} iteration {iter}: {e:#}"));
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.join("memory.json")).unwrap()).unwrap();
        assert_eq!(saved["every_turns"], 200, "{saved}");
        assert_eq!(saved["resident"], false, "{saved}");
        let mut entries: Vec<_> = std::fs::read_dir(&state)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![".memory.json.lock".to_string(), "memory.json".to_string()]
        );
    }

    #[cfg(all(test, windows))]
    #[test]
    fn retries_transient_permission_denied_settings_reads() {
        let mut attempts = 0;
        let result: anyhow::Result<i32> = crate::state::retry_windows_sharing(
            std::time::Duration::from_millis(50),
            || {
                attempts += 1;
                if attempts == 1 {
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())
                } else {
                    Ok(7)
                }
            },
            |e: &anyhow::Error| {
                e.downcast_ref::<std::io::Error>()
                    .is_some_and(crate::state::is_windows_sharing_or_lock_error)
            },
        );

        assert_eq!(result.unwrap(), 7);
        assert_eq!(attempts, 2);
    }

    #[test]
    fn set_value_rejects_links_and_cleans_up_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let real_state = dir.path().join("real-state");
        std::fs::create_dir_all(&real_state).unwrap();
        let linked_state = dir.path().join("linked-state");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&linked_state)
                    .arg(&real_state)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_state, &linked_state).is_ok()
            }
        };
        assert!(linked, "creating directory link failed");
        assert!(
            super::set_value(&linked_state, "memory", "enabled", serde_json::json!(false)).is_err()
        );
        assert!(!real_state.join("memory.json").exists());

        #[cfg(windows)]
        {
            let ro_state = dir.path().join("ro-state");
            std::fs::create_dir_all(&ro_state).unwrap();
            let dest = ro_state.join("ro.json");
            std::fs::write(&dest, "{}").unwrap();
            let mut perms = std::fs::metadata(&dest).unwrap().permissions();
            perms.set_readonly(true);
            std::fs::set_permissions(&dest, perms).unwrap();
            assert!(super::set_value(&ro_state, "ro", "k", serde_json::json!(1)).is_err());
            let mut perms = std::fs::metadata(&dest).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&dest, perms);
            let mut leftovers: Vec<_> = std::fs::read_dir(&ro_state)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            leftovers.sort();
            assert_eq!(
                leftovers,
                vec![".ro.json.lock".to_string(), "ro.json".to_string()]
            );
        }
    }

    #[test]
    fn product_settings_cache_reflects_user_and_policy_edits_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();

        // Missing file -> empty settings.
        let initial = super::product_settings(state, "memory").unwrap();
        assert_eq!(initial, serde_json::json!({}));

        // User write via `set_value` invalidates cache immediately.
        super::set_value(state, "memory", "every_turns", serde_json::json!(7)).unwrap();
        let after_set = super::product_settings(state, "memory").unwrap();
        assert_eq!(after_set["every_turns"], 7);

        // External file edit with changed contents/size invalidates the mtime+len cache.
        std::fs::write(
            state.join("memory.json"),
            r#"{"every_turns": 12, "infer_tags": true}"#,
        )
        .unwrap();
        let after_external = super::product_settings(state, "memory").unwrap();
        assert_eq!(after_external["every_turns"], 12);
        assert_eq!(after_external["infer_tags"], true);

        // Removing the user file resets back to empty.
        std::fs::remove_file(state.join("memory.json")).unwrap();
        assert_eq!(
            super::product_settings(state, "memory").unwrap(),
            serde_json::json!({})
        );

        // Corrupt JSON is never masked by a previously cached read.
        std::fs::write(state.join("memory.json"), "{broken").unwrap();
        assert!(super::product_settings(state, "memory").is_err());

        // Policy cache reflects creation, edits, and removal immediately.
        let policy_path = state.join("test-policy.json");
        assert!(
            super::policy_at(Some(policy_path.clone()))
                .unwrap()
                .is_empty()
        );
        std::fs::write(
            &policy_path,
            r#"{"options":{"memory.resident":{"value":false,"reason":"managed"}}}"#,
        )
        .unwrap();
        let p1 = super::policy_at(Some(policy_path.clone())).unwrap();
        assert_eq!(p1["memory.resident"]["value"], false);

        std::fs::write(
            &policy_path,
            r#"{"options":{"memory.resident":{"value":true,"reason":"allowed now"}}}"#,
        )
        .unwrap();
        let p2 = super::policy_at(Some(policy_path.clone())).unwrap();
        assert_eq!(p2["memory.resident"]["value"], true);

        std::fs::remove_file(&policy_path).unwrap();
        assert!(super::policy_at(Some(policy_path)).unwrap().is_empty());
    }

    /// `product_settings_arc` against a policy file only this test reads. With the shared system path, parallel tests
    /// that miss a cold policy cache each store their own `Arc`, which breaks `ptr_eq` between two calls (#989).
    fn private_policy_settings(
        state: &std::path::Path,
        product: &str,
    ) -> anyhow::Result<std::sync::Arc<serde_json::Value>> {
        super::product_settings_arc_at(Some(state.join("policy.json")), state, product)
    }

    #[test]
    fn product_settings_arc_is_shared_until_a_source_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        std::fs::write(state.join("memory.json"), r#"{"every_turns": 3}"#).unwrap();

        let a = private_policy_settings(state, "memory").unwrap();
        let b = private_policy_settings(state, "memory").unwrap();
        // Same allocation: a warm call neither re-read the file nor cloned the merged map.
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        assert_eq!(a["every_turns"], 3);
        // Another product has its own entry.
        let other = private_policy_settings(state, "library").unwrap();
        assert!(!std::sync::Arc::ptr_eq(&a, &other));

        // A different length forces a new stamp even on a coarse mtime clock.
        std::fs::write(state.join("memory.json"), r#"{"every_turns": 11}"#).unwrap();
        let c = private_policy_settings(state, "memory").unwrap();
        assert!(!std::sync::Arc::ptr_eq(&a, &c));
        assert_eq!(c["every_turns"], 11);
        assert_eq!(a["every_turns"], 3, "old readers keep their snapshot");
    }

    #[test]
    fn missing_user_settings_file_hits_the_merged_cache() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        assert!(!super::settings_file(state, "memory").exists());
        let a = private_policy_settings(state, "memory").unwrap();
        let b = private_policy_settings(state, "memory").unwrap();
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        let u1 = super::read_user_arc(state, "memory").unwrap();
        let u2 = super::read_user_arc(state, "memory").unwrap();
        assert!(std::sync::Arc::ptr_eq(&u1, &u2));
        assert!(u1.is_empty());
    }

    #[test]
    fn missing_policy_and_user_files_through_linked_parent_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target_empty");
        std::fs::create_dir_all(&target).unwrap();
        let link = temp.path().join("link_empty");
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .status()
            .unwrap()
            .success();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &link).is_ok();
        assert!(linked, "creating directory link failed");

        let missing_policy = link.join("policy.json");
        assert!(!missing_policy.exists());
        let policy_err = super::policy_arc_at(Some(missing_policy.clone())).unwrap_err();
        assert!(
            format!("{policy_err:#}").contains("symlinks/reparse points"),
            "unexpected policy error: {policy_err:#}"
        );
        let plugin_err = super::plugin_policy_at(Some(missing_policy), "gpu-vulkan").unwrap_err();
        assert!(
            format!("{plugin_err:#}").contains("symlinks/reparse points"),
            "unexpected plugin policy error: {plugin_err:#}"
        );

        let missing_user = super::settings_file(&link, "memory");
        assert!(!missing_user.exists());
        let user_err = super::read_user_arc(&link, "memory").unwrap_err();
        assert!(
            format!("{user_err:#}").contains("symlinks/reparse points"),
            "unexpected user settings error: {user_err:#}"
        );
        assert!(super::product_settings_arc(&link, "memory").is_err());

        // Legitimate missing files in a real directory remain accepted.
        let real_policy = target.join("policy.json");
        assert!(super::policy_arc_at(Some(real_policy)).unwrap().is_empty());
        assert!(super::read_user_arc(&target, "memory").unwrap().is_empty());
    }

    #[test]
    fn warm_user_cache_still_refuses_a_file_turned_into_a_link() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        let path = super::settings_file(state, "memory");
        std::fs::write(&path, r#"{"metrics": true}"#).unwrap();
        let warm = private_policy_settings(state, "memory").unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &warm,
            &private_policy_settings(state, "memory").unwrap()
        ));

        let real = state.join("real.json");
        std::fs::rename(&path, &real).unwrap();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real, &path).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&real, &path).is_ok();
        if linked {
            assert!(private_policy_settings(state, "memory").is_err());
        }
    }

    #[test]
    fn policy_arc_cache_hit_is_shared_and_edit_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        std::fs::write(
            &path,
            r#"{"options":{"memory.resident":{"value":false,"reason":"x"}}}"#,
        )
        .unwrap();
        let a = super::policy_at_arc(Some(path.clone())).unwrap();
        let b = super::policy_at_arc(Some(path.clone())).unwrap();
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        std::fs::write(
            &path,
            r#"{"options":{"memory.resident":{"value":true,"reason":"changed"}}}"#,
        )
        .unwrap();
        let c = super::policy_at_arc(Some(path)).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&a, &c));
        assert_eq!(c["memory.resident"]["value"], true);
    }

    #[test]
    fn failed_policy_parse_evicts_the_cached_rule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let valid = r#"{"options":{"memory.resident":{"value":false,"reason":"x"}}}"#;
        let invalid = "x".repeat(valid.len());
        std::fs::write(&path, valid).unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(super::policy_at_arc(Some(path.clone())).is_ok());

        // Same length, so only the mtime tells the files apart.
        std::fs::write(&path, &invalid).unwrap();
        let bump = mtime + std::time::Duration::from_secs(5);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(bump)
            .unwrap();
        assert!(super::policy_at_arc(Some(path.clone())).is_err());

        // The invalid file now carries the stamp of the cached valid one. The error must not be masked.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert!(super::policy_at_arc(Some(path)).is_err());
    }

    #[test]
    fn policy_at_fails_closed_on_malformed_shape() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("policy.json");

        for bad in [
            "[]",
            "null",
            "\"str\"",
            r#"{"options": []}"#,
            r#"{"options": null}"#,
            r#"{"memory.metrics": {"value": false}}"#,
        ] {
            std::fs::write(&policy_path, bad).unwrap();
            assert!(
                super::policy_at(Some(policy_path.clone())).is_err(),
                "expected Err for malformed policy: {bad}"
            );
        }

        for empty_ok in ["{}", r#"{"options": {}}"#] {
            std::fs::write(&policy_path, empty_ok).unwrap();
            assert!(
                super::policy_at(Some(policy_path.clone()))
                    .unwrap()
                    .is_empty(),
                "expected empty Ok for: {empty_ok}"
            );
        }

        std::fs::write(
            &policy_path,
            r#"{"options": {"memory.metrics": {"value": false, "reason": "managed"}}}"#,
        )
        .unwrap();
        let parsed = super::policy_at(Some(policy_path)).unwrap();
        assert_eq!(parsed["memory.metrics"]["value"], false);
        assert_eq!(parsed["memory.metrics"]["reason"], "managed");
    }

    #[test]
    fn plugin_policy_exact_rule_overrides_wildcard_and_fails_closed() {
        use super::{PluginPolicyAction, plugin_policy_at};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        assert_eq!(
            plugin_policy_at(Some(path.clone()), "gpu-vulkan").unwrap(),
            None
        );
        assert!(plugin_policy_at(None, "gpu-vulkan").is_err());

        std::fs::write(
            &path,
            r#"{"options": {"memory.metrics": {"value": false}}, "plugins": {
                "*": {"action": "forbid", "reason": "managed machines prohibit side downloads"},
                "gpu-vulkan": {"action": "pre_approve", "reason": "approved GPU backend"}}}"#,
        )
        .unwrap();
        let exact = plugin_policy_at(Some(path.clone()), "gpu-vulkan")
            .unwrap()
            .unwrap();
        assert_eq!(exact.action, PluginPolicyAction::PreApprove);
        assert_eq!(exact.reason.as_deref(), Some("approved GPU backend"));
        let wild = plugin_policy_at(Some(path.clone()), "cpp-grammar")
            .unwrap()
            .unwrap();
        assert_eq!(wild.action, PluginPolicyAction::Forbid);
        // The options keep working beside a plugins section.
        assert_eq!(
            super::policy_at(Some(path.clone())).unwrap()["memory.metrics"]["value"],
            false
        );

        // A plugins-only policy forces no option.
        std::fs::write(&path, r#"{"plugins": {"x": {"action": "allow"}}}"#).unwrap();
        assert!(super::policy_at(Some(path.clone())).unwrap().is_empty());
        let allow = plugin_policy_at(Some(path.clone()), "x").unwrap().unwrap();
        assert_eq!(
            (allow.action, allow.reason),
            (PluginPolicyAction::Allow, None)
        );
        assert_eq!(plugin_policy_at(Some(path.clone()), "y").unwrap(), None);

        for bad in [
            "{not json",
            r#"{"plugins": []}"#,
            r#"{"plugins": {"x": "forbid"}}"#,
            r#"{"plugins": {"x": {}}}"#,
            r#"{"plugins": {"x": {"action": "block"}}}"#,
            r#"{"plugins": {"x": {"action": "allow", "reason": 3}}}"#,
            r#"{"options": {}, "plugins": {"*": {"action": null}}}"#,
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(plugin_policy_at(Some(path.clone()), "x").is_err(), "{bad}");
            if bad != "{not json" {
                assert!(super::policy_at(Some(path.clone())).is_err(), "{bad}");
            }
        }
    }

    #[test]
    fn plugin_policy_at_validates_options_like_policy_at() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        for bad in [
            r#"{"options": [], "plugins": {"x": {"action": "allow"}}}"#,
            r#"{"options": {"memory.metrics": false}, "plugins": {"x": {"action": "allow"}}}"#,
            r#"{"options": {"memory.metrics": {"value": null}}, "plugins": {"x": {"action": "allow"}}}"#,
            r#"{"unknown": 1, "plugins": {"x": {"action": "allow"}}}"#,
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(super::policy_at(Some(path.clone())).is_err(), "{bad}");
            assert!(
                super::plugin_policy_at(Some(path.clone()), "x").is_err(),
                "plugin_policy_at must fail closed like policy_at: {bad}"
            );
        }
    }

    #[test]
    fn policy_at_fails_closed_on_entry_without_value() {
        let dir = tempfile::tempdir().unwrap();
        let policy_path = dir.path().join("policy.json");

        for bad in [
            r#"{"options": {"memory.enabled": false}}"#,
            r#"{"options": {"memory.enabled": "off"}}"#,
            r#"{"options": {"memory.enabled": null}}"#,
            r#"{"options": {"memory.enabled": {"reason": "x"}}}"#,
            r#"{"options": {"memory.enabled": {"value": null}}}"#,
            r#"{"options": {"memory.metrics": {"value": false}, "memory.enabled": {}}}"#,
        ] {
            std::fs::write(&policy_path, bad).unwrap();
            let err = super::policy_at(Some(policy_path.clone())).unwrap_err();
            assert!(
                format!("{err:#}").contains("memory.enabled"),
                "error should name the option for: {bad}"
            );
        }

        std::fs::write(
            &policy_path,
            r#"{"options": {"memory.enabled": {"value": false, "reason": "r"}}}"#,
        )
        .unwrap();
        let opts = super::policy_at(Some(policy_path)).unwrap();
        assert_eq!(opts["memory.enabled"]["value"], false);
    }

    #[test]
    fn policy_at_and_plugin_policy_at_reject_invalid_option_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");

        for (key, bad) in [
            ("memory.enabled", r#"{"value": "false"}"#),
            ("memory.enabled", r#"{"value": 0}"#),
            ("library.crawler_enabled", r#"{"value": "true"}"#),
            ("library.auto_docs", r#"{"value": 1}"#),
            ("memory.recall_limit", r#"{"value": 0}"#),
            ("memory.recall_limit", r#"{"value": 21}"#),
            ("memory.recall_limit", r#"{"value": -1}"#),
            ("memory.recall_limit", r#"{"value": 2.5}"#),
            ("memory.recall_limit", r#"{"value": "4"}"#),
            ("memory.lean_prose", r#"{"value": "verbose"}"#),
            ("memory.lean_prose", r#"{"value": true}"#),
            ("library.corpora_dir", r#"{"value": 123}"#),
        ] {
            std::fs::write(&path, format!(r#"{{"options": {{"{key}": {bad}}}}}"#)).unwrap();
            let err = super::policy_at(Some(path.clone())).unwrap_err();
            assert!(
                format!("{err:#}").contains(key),
                "policy_at error should mention {key} for {bad}: {err:#}"
            );
            let plugin_err = super::plugin_policy_at(Some(path.clone()), "x").unwrap_err();
            assert!(
                format!("{plugin_err:#}").contains(key),
                "plugin_policy_at error should mention {key} for {bad}: {plugin_err:#}"
            );
        }

        // Valid boundary values and uncatalogued non-null options stay accepted.
        let valid_dir = dir.path().join("corpora");
        let valid = serde_json::json!({
            "options": {
                "memory.enabled": {"value": false},
                "memory.recall_limit": {"value": 20},
                "memory.lean_prose": {"value": "ultra"},
                "library.corpora_dir": {"value": valid_dir.to_string_lossy()},
                "usage.lean_enabled": {"value": false},
            }
        });
        std::fs::write(&path, valid.to_string()).unwrap();
        let parsed = super::policy_at(Some(path.clone())).unwrap();
        assert_eq!(parsed["memory.enabled"]["value"], false);
        assert_eq!(parsed["memory.recall_limit"]["value"], 20);
        assert_eq!(parsed["memory.lean_prose"]["value"], "ultra");
        assert!(super::plugin_policy_at(Some(path), "x").is_ok());
    }

    #[test]
    fn policy_bool_switch_and_product_settings_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let policy = dir.path().join("policy.json");

        // (d) Valid empty policy + missing/empty user settings -> defaults remain unchanged.
        std::fs::write(&policy, "{}").unwrap();
        assert!(super::policy_bool_switch_at(
            Some(policy.clone()),
            &state,
            "memory.enabled",
            true
        ));
        assert!(!super::policy_bool_switch_at(
            Some(policy.clone()),
            &state,
            "memory.metrics",
            false
        ));
        std::fs::write(state.join("memory.json"), "{}").unwrap();
        assert!(super::policy_bool_switch_at(
            Some(policy.clone()),
            &state,
            "memory.enabled",
            true
        ));

        // (a) Policy lock false + corrupt user settings -> false.
        std::fs::write(
            &policy,
            r#"{"options":{"memory.enabled":{"value":false},"library.crawler_enabled":{"value":false}}}"#,
        )
        .unwrap();
        std::fs::write(state.join("memory.json"), "{broken").unwrap();
        assert!(!super::policy_bool_switch_at(
            Some(policy.clone()),
            &state,
            "memory.enabled",
            true
        ));

        // (a) Policy lock false + symlinked user settings -> false.
        let real = dir.path().join("real.json");
        std::fs::write(&real, r#"{"crawler_enabled": true}"#).unwrap();
        let lib_path = state.join("library.json");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real, &lib_path).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&real, &lib_path).is_ok();
        if linked {
            assert!(!super::policy_bool_switch_at(
                Some(policy.clone()),
                &state,
                "library.crawler_enabled",
                true
            ));
        }

        // (b) Malformed / unreadable / wrong-typed policy -> false (and product_settings surfaces policy error first).
        for bad in [
            "{not json",
            r#"{"options":{"memory.enabled":{"value":"false"}}}"#,
            r#"{"options":{"memory.enabled":{"value":0}}}"#,
        ] {
            std::fs::write(&policy, bad).unwrap();
            assert!(!super::policy_bool_switch_at(
                Some(policy.clone()),
                &state,
                "memory.enabled",
                true
            ));
            let err =
                super::product_settings_arc_at(Some(policy.clone()), &state, "memory").unwrap_err();
            assert!(
                format!("{err:#}").contains("company policy"),
                "expected policy error before user error for {bad}: {err:#}"
            );
        }
        assert!(!super::policy_bool_switch_at(
            None,
            &state,
            "memory.enabled",
            true
        ));

        // Valid empty policy + corrupt/symlinked user file -> false.
        std::fs::write(&policy, "{}").unwrap();
        assert!(!super::policy_bool_switch_at(
            Some(policy.clone()),
            &state,
            "memory.enabled",
            true
        ));
        if linked {
            assert!(!super::policy_bool_switch_at(
                Some(policy.clone()),
                &state,
                "library.crawler_enabled",
                true
            ));
        }

        // Valid empty policy + non-boolean user value -> false.
        std::fs::write(state.join("memory.json"), r#"{"enabled":"true"}"#).unwrap();
        assert!(!super::policy_bool_switch_at(
            Some(policy.clone()),
            &state,
            "memory.enabled",
            true
        ));

        // Policy lock true + corrupt user file -> true.
        std::fs::write(state.join("memory.json"), "{broken").unwrap();
        std::fs::write(&policy, r#"{"options":{"memory.enabled":{"value":true}}}"#).unwrap();
        assert!(super::policy_bool_switch_at(
            Some(policy),
            &state,
            "memory.enabled",
            true
        ));
    }

    #[test]
    fn warm_cache_hits_return_identical_settings_and_reject_links() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let settings_path = super::settings_file(&state, "memory");
        std::fs::write(&settings_path, r#"{"metrics": true}"#).unwrap();

        let first = super::product_settings(&state, "memory").unwrap();
        let second = super::product_settings(&state, "memory").unwrap();
        assert_eq!(first, second);
        assert_eq!(second["metrics"], true);

        #[cfg(windows)]
        {
            let target = temp.path().join("target_state");
            std::fs::create_dir_all(&target).unwrap();
            std::fs::write(
                super::settings_file(&target, "memory"),
                r#"{"metrics": false}"#,
            )
            .unwrap();
            let junc_state = temp.path().join("junc_state");
            let junc_str = junc_state.to_string_lossy().to_string();
            let target_str = target.to_string_lossy().to_string();
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J", &junc_str, &target_str])
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
            assert!(super::product_settings(&junc_state, "memory").is_err());
        }

        #[cfg(unix)]
        {
            let target = temp.path().join("target_state");
            std::fs::create_dir_all(&target).unwrap();
            std::fs::write(
                super::settings_file(&target, "memory"),
                r#"{"metrics": false}"#,
            )
            .unwrap();
            let link_state = temp.path().join("link_state");
            std::os::unix::fs::symlink(&target, &link_state).unwrap();
            assert!(super::product_settings(&link_state, "memory").is_err());
        }
    }

    #[test]
    fn get_one_key_reads_only_that_keys_product_file() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        std::fs::write(state.join("memory.json"), r#"{"recall_limit": 9}"#).unwrap();
        // Every other product's file is unreadable.
        let others: std::collections::BTreeSet<&str> = catalogue()
            .iter()
            .filter_map(|o| o.key.split_once('.'))
            .map(|(product, _)| product)
            .filter(|product| *product != "memory")
            .collect();
        assert!(others.contains("library"));
        for product in &others {
            std::fs::write(state.join(format!("{product}.json")), "{broken").unwrap();
        }
        let one = get(state, Some("memory.recall_limit")).unwrap();
        assert_eq!(one["value"], 9);
        assert_eq!(one["source"], "user");
        // Nothing is masked: the broken files still fail their own keys and the full listing.
        assert!(get(state, Some("library.enabled")).is_err());
        assert!(get(state, None).is_err());
        assert!(get(state, Some("memory.nope")).is_err());
    }

    #[test]
    fn get_one_key_equals_its_entry_in_the_full_listing() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        set(state, "memory.recall_limit", "9").unwrap();
        set(state, "library.embed_effort", "high").unwrap();
        let all = get(state, None).unwrap();
        let listed = all["options"].as_array().unwrap();
        assert_eq!(listed.len(), catalogue().len());
        for (o, entry) in catalogue().iter().zip(listed) {
            assert_eq!(&get(state, Some(o.key)).unwrap(), entry, "{}", o.key);
        }
    }

    #[test]
    fn the_catalogue_is_built_once_and_spec_borrows_from_it() {
        assert!(std::ptr::eq(catalogue().as_ptr(), catalogue().as_ptr()));
        assert!(std::ptr::eq(
            super::spec("memory.enabled").unwrap(),
            &catalogue()[0]
        ));
        assert!(super::spec("memory.nope").is_none());
    }

    #[test]
    fn effective_prefers_policy_value_and_reports_locked_and_reason() {
        let spec = super::spec("memory.recall_limit").unwrap();
        let mut user = serde_json::Map::new();
        user.insert("recall_limit".into(), serde_json::json!(9));

        let mut with_reason = serde_json::Map::new();
        with_reason.insert(
            "memory.recall_limit".into(),
            serde_json::json!({ "value": 4, "reason": "company baseline" }),
        );
        let forced = super::effective(spec, &with_reason, &user);
        assert_eq!(forced["value"], 4);
        assert_eq!(forced["source"], "policy");
        assert_eq!(forced["locked"], true);
        assert_eq!(forced["reason"], "company baseline");

        let mut without_reason = serde_json::Map::new();
        without_reason.insert(
            "memory.recall_limit".into(),
            serde_json::json!({ "value": 5 }),
        );
        let forced_plain = super::effective(spec, &without_reason, &user);
        assert_eq!(forced_plain["value"], 5);
        assert_eq!(forced_plain["source"], "policy");
        assert_eq!(forced_plain["locked"], true);
        assert!(forced_plain["reason"].is_null());
    }

    #[test]
    fn config_validation_lean_choices_corpora_and_policy_locks() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();

        let all = get(&state, None).unwrap();
        let find_opt = |k: &str| {
            all["options"]
                .as_array()
                .unwrap()
                .iter()
                .find(|o| o["key"] == k)
                .unwrap()
                .clone()
        };
        let lean_rules = find_opt("memory.lean_rules");
        assert_eq!(lean_rules["value"], false);
        assert_eq!(lean_rules["default"], false);
        let lean_prose = find_opt("memory.lean_prose");
        assert_eq!(lean_prose["value"], "lite");
        assert_eq!(
            lean_prose["choices"],
            serde_json::json!(["off", "lite", "full", "ultra"])
        );
        let prose_lint = find_opt("memory.prose_lint");
        assert_eq!(prose_lint["value"], false);
        assert_eq!(prose_lint["default"], false);
        let prose_lint_against = find_opt("memory.prose_lint_against");
        assert_eq!(prose_lint_against["value"], false);
        assert_eq!(prose_lint_against["default"], false);

        let traversal = format!("{}/../escape", dir.path().display());
        for (k, v) in [
            ("memory.recall_limit", "99"),
            ("memory.enabled", "maybe"),
            ("memory.nope", "1"),
            ("memory.lean_prose", "verbose"),
            ("memory.prose_lint", "maybe"),
            ("memory.prose_lint_against", "yes"),
            ("library.corpora_dir", "relative/dir"),
            ("library.corpora_dir", traversal.as_str()),
        ] {
            assert!(set(&state, k, v).is_err(), "{k}={v}");
        }
        assert!(!state.join("memory.json").exists());

        assert_eq!(
            set(&state, "memory.lean_rules", "true").unwrap()["value"],
            true
        );
        assert_eq!(
            set(&state, "memory.prose_lint", "true").unwrap()["value"],
            true
        );
        assert_eq!(
            set(&state, "memory.prose_lint_against", "true").unwrap()["value"],
            true
        );
        assert_eq!(
            get(&state, Some("memory.prose_lint")).unwrap()["value"],
            true
        );
        assert_eq!(
            set(&state, "memory.prose_lint", "false").unwrap()["value"],
            false
        );
        for level in ["off", "lite", "full", "ultra"] {
            assert_eq!(
                set(&state, "memory.lean_prose", level).unwrap()["value"],
                level
            );
        }
        let custom = dir.path().join("custom-corpora");
        let set_custom = set(&state, "library.corpora_dir", custom.to_str().unwrap()).unwrap();
        assert_eq!(set_custom["value"], custom.to_str().unwrap());
        assert_eq!(
            get(&state, Some("library.corpora_dir")).unwrap()["value"],
            custom.to_str().unwrap()
        );
        assert_eq!(set(&state, "library.corpora_dir", "").unwrap()["value"], "");

        let policy_dir = dir.path().join("policy-corpora");
        let mut policy = serde_json::Map::new();
        policy.insert(
            "memory.lean_prose".into(),
            serde_json::json!({"value": "lite", "reason": "readable prose in team sessions"}),
        );
        policy.insert(
            "library.corpora_dir".into(),
            serde_json::json!({
                "value": policy_dir.to_str().unwrap(),
                "reason": "managed laptops store corpora in the company directory"
            }),
        );
        let user = serde_json::Map::new();
        let locked_prose =
            super::effective(super::spec("memory.lean_prose").unwrap(), &policy, &user);
        assert_eq!(locked_prose["value"], "lite");
        assert_eq!(locked_prose["locked"], true);
        assert!(
            locked_prose["reason"]
                .as_str()
                .unwrap()
                .contains("readable prose")
        );
        let locked_dir =
            super::effective(super::spec("library.corpora_dir").unwrap(), &policy, &user);
        assert_eq!(locked_dir["value"], policy_dir.to_str().unwrap());
        assert_eq!(locked_dir["locked"], true);
        assert!(
            locked_dir["reason"]
                .as_str()
                .unwrap()
                .contains("company directory")
        );
    }
}
