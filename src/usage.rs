//! `footnote usage`: tokens per day, agent and model, read from the agents' own session files on this computer (Claude Code
//! and Codex). Only counts are kept: no prompt or answer text is copied. Files are read incrementally: the new bytes since the
//! last run, with a guard that starts a file over when it was rewritten.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// List prices in USD per million tokens, from the providers' pricing pages, read 16 Nov 2026:
/// <https://platform.claude.com/docs/en/about-claude/pricing> and <https://developers.openai.com/api/docs/pricing> (standard tier);
/// gpt-6.2-sol read 18 Nov 2026 from the same OpenAI page (#223);
/// <https://api-docs.deepseek.com/quick_start/pricing> read 20 Nov 2026 (standard/peak list rates; off-peak 50% discount not modelled);
/// <https://ai.google.dev/gemini-api/docs/pricing> read 21 Nov 2026 (global standard list rates; implicit cache reads at 5-10% of input).
/// Antigravity Gemini aliases (`gemini-pro-orchestrator-neon` -> Neon, `gemini-flash-worker-agy` -> Hydrogen, `gemini-pro-orchestrator` -> Argon) added 25 Nov 2026.
/// Changing a price: edit the row and `PRICES`; every file is then read again so old counts get the new prices.
/// shortcut: batch, fast tier, US-only inference (x1.1), off-peak discounts and regional endpoints are not priced; add them when someone uses them.
const PRICES: &str = "2026-11-25";
const LITELLM_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const LITELLM_SITE: &str = "https://models.litellm.ai";

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Price {
    input: f64,
    write_5m: f64,
    write_1h: f64,
    read: f64,
    output: f64,
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct LiteLlmCache {
    synced_at: String,
    models: HashMap<String, Price>,
}

fn litellm_cache_path() -> Result<PathBuf> {
    Ok(crate::state::state_dir()?
        .join("usage")
        .join("litellm_prices.json"))
}

fn load_litellm_cache() -> Option<LiteLlmCache> {
    let path = litellm_cache_path().ok()?;
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_litellm_cache(path: &Path, cache: &LiteLlmCache) -> Result<()> {
    crate::atomic::write_bytes_atomic(path, &serde_json::to_vec(cache)?)
}

/// Download LiteLLM's public model price catalog and store a compact local cache for `footnote usage`.
pub fn sync_prices() -> Result<Value> {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    let agent = ureq::Agent::config_builder()
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::Rustls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .timeout_global(Some(std::time::Duration::from_secs(20)))
        .build()
        .new_agent();
    let bytes = agent
        .get(LITELLM_URL)
        .call()
        .context("fetch LiteLLM model prices")?
        .into_body()
        .with_config()
        .limit(32 * 1024 * 1024)
        .read_to_vec()
        .context("read LiteLLM model prices body")?;
    let raw: HashMap<String, Value> =
        serde_json::from_slice(&bytes).context("parse LiteLLM model prices JSON")?;
    let mut models = HashMap::new();
    for (k, v) in raw {
        let Some(inp) = v.get("input_cost_per_token").and_then(Value::as_f64) else {
            continue;
        };
        let Some(out) = v.get("output_cost_per_token").and_then(Value::as_f64) else {
            continue;
        };
        if !(inp.is_finite() && out.is_finite() && inp >= 0.0 && out >= 0.0) {
            continue;
        }
        let read = v
            .get("cache_read_input_token_cost")
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite() && *x >= 0.0)
            .unwrap_or(inp);
        let write_5m = v
            .get("cache_creation_input_token_cost")
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite() && *x >= 0.0)
            .unwrap_or(inp);
        let write_1h = v
            .get("cache_creation_input_token_cost_above_1hr")
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite() && *x >= 0.0)
            .unwrap_or(write_5m);
        models.insert(
            k.to_ascii_lowercase(),
            Price {
                input: inp * 1e6,
                write_5m: write_5m * 1e6,
                write_1h: write_1h * 1e6,
                read: read * 1e6,
                output: out * 1e6,
            },
        );
    }
    let synced_at = time::OffsetDateTime::now_utc().date().to_string();
    let count = models.len();
    let cache = LiteLlmCache {
        synced_at: synced_at.clone(),
        models,
    };
    let path = litellm_cache_path()?;
    write_litellm_cache(&path, &cache)?;
    Ok(json!({
        "source": "LiteLLM",
        "url": LITELLM_SITE,
        "synced_at": synced_at,
        "models": count,
    }))
}

fn litellm_price_lookup(cache: &LiteLlmCache, model: &str) -> Option<Price> {
    let m = model.to_ascii_lowercase();
    if let Some(&p) = cache.models.get(&m) {
        return Some(p);
    }
    // Strip common effort suffixes (e.g. `-xhigh`, `-high`, `-medium`, `-low`, `-minimal`).
    let mut stripped = m.as_str();
    for suffix in ["-xhigh", "-high", "-medium", "-low", "-minimal"] {
        if let Some(s) = stripped.strip_suffix(suffix) {
            stripped = s;
            break;
        }
    }
    if let Some(&p) = cache.models.get(stripped) {
        return Some(p);
    }
    // Try `provider/model` keys in LiteLLM (e.g. `anthropic/claude-...`, `vertex_ai/gemini-...`).
    for prefix in [
        "anthropic/",
        "openai/",
        "gemini/",
        "vertex_ai/",
        "deepseek/",
    ] {
        if let Some(&p) = cache.models.get(&format!("{prefix}{stripped}")) {
            return Some(p);
        }
    }
    None
}

static LITELLM_ACTIVE: std::sync::RwLock<Option<LiteLlmCache>> = std::sync::RwLock::new(None);
static BUNDLED_LITELLM: std::sync::OnceLock<Option<LiteLlmCache>> = std::sync::OnceLock::new();

fn bundled_litellm() -> Option<&'static LiteLlmCache> {
    BUNDLED_LITELLM
        .get_or_init(|| serde_json::from_str(include_str!("litellm_bundled.json")).ok())
        .as_ref()
}

const fn p(input: f64, write_5m: f64, write_1h: f64, read: f64, output: f64) -> Price {
    Price {
        input,
        write_5m,
        write_1h,
        read,
        output,
    }
}

/// A model id prefix, its price, and the price for prompts above a number of tokens.
type Row = (&'static str, Price, Option<(u64, Price)>);

const TABLE: &[Row] = &[
    ("claude-fable-5-2", p(8.0, 10.0, 16.0, 0.20, 40.0), None),
    ("claude-fable-5-1", p(10.0, 12.5, 20.0, 0.25, 50.0), None),
    ("claude-fable-5", p(10.0, 12.5, 20.0, 1.0, 50.0), None),
    ("claude-opus-5-5", p(4.0, 5.0, 8.0, 0.20, 20.0), None),
    ("claude-opus-5", p(5.0, 6.25, 10.0, 0.50, 25.0), None),
    ("claude-opus-4", p(5.0, 6.25, 10.0, 0.50, 25.0), None),
    ("claude-sonnet-5-5", p(2.0, 2.5, 4.0, 0.10, 10.0), None),
    ("claude-sonnet-5", p(2.0, 2.5, 4.0, 0.20, 10.0), None),
    ("claude-sonnet-4", p(3.0, 3.75, 6.0, 0.30, 15.0), None),
    (
        "claude-haiku-5-5",
        p(0.10, 0.125, 0.20, 0.01, 0.50),
        Some((100_000, p(0.50, 0.625, 1.0, 0.05, 2.50))),
    ),
    ("claude-haiku-4-5", p(1.0, 1.25, 2.0, 0.10, 5.0), None),
    // OpenAI has no cache-write price: written tokens are plain input there.
    (
        "gpt-6.2-sol",
        p(2.0, 2.0, 2.0, 0.10, 10.0),
        Some((272_000, p(4.0, 4.0, 4.0, 0.20, 15.0))),
    ),
    (
        "gpt-6.1-sol",
        p(2.0, 2.0, 2.0, 0.10, 10.0),
        Some((272_000, p(4.0, 4.0, 4.0, 0.20, 15.0))),
    ),
    (
        "gpt-6.1-terra",
        p(1.0, 1.0, 1.0, 0.05, 5.0),
        Some((272_000, p(2.0, 2.0, 2.0, 0.10, 7.5))),
    ),
    (
        "gpt-6-astra",
        p(10.0, 10.0, 10.0, 1.0, 50.0),
        Some((272_000, p(20.0, 20.0, 20.0, 2.0, 75.0))),
    ),
    (
        "gpt-6-sol",
        p(2.0, 2.0, 2.0, 0.20, 10.0),
        Some((272_000, p(4.0, 4.0, 4.0, 0.40, 15.0))),
    ),
    (
        "gpt-6-luna",
        p(0.10, 0.10, 0.10, 0.01, 0.50),
        Some((272_000, p(0.20, 0.20, 0.20, 0.02, 0.75))),
    ),
    ("gpt-5.3-codex", p(1.75, 1.75, 1.75, 0.175, 14.0), None),
    // DeepSeek standard/peak list rates (https://api-docs.deepseek.com/quick_start/pricing, 20 Nov 2026; off-peak 50% discount not modelled).
    ("deepseek-flash", p(0.30, 0.30, 0.30, 0.006, 1.20), None),
    ("deepseek-v4-pro", p(1.32, 1.32, 1.32, 0.044, 3.96), None),
    // Google Gemini global standard list rates (https://ai.google.dev/gemini-api/docs/pricing, 21 Nov 2026; no cache-write fee).
    ("gemini-4-neon", p(3.00, 3.00, 3.00, 0.15, 15.0), None),
    ("gemini-4-hydrogen", p(1.50, 1.50, 1.50, 0.075, 7.50), None),
    ("gemini-4-argon", p(4.00, 4.00, 4.00, 0.20, 20.0), None),
    ("gemini-4-carbon", p(4.00, 4.00, 4.00, 0.20, 20.0), None),
    // Antigravity harness aliases for the Gemini 4 models above.
    (
        "gemini-pro-orchestrator-neon",
        p(3.00, 3.00, 3.00, 0.15, 15.0),
        None,
    ),
    (
        "gemini-flash-worker-agy",
        p(1.50, 1.50, 1.50, 0.075, 7.50),
        None,
    ),
    (
        "gemini-pro-orchestrator",
        p(4.00, 4.00, 4.00, 0.20, 20.0),
        None,
    ),
    ("gemini-3.1-pro", p(2.00, 2.00, 2.00, 0.20, 12.0), None),
    ("gemini-2.5-pro", p(0.30, 0.30, 0.30, 0.03, 2.50), None),
    ("gemini-2.5-flash", p(0.30, 0.30, 0.30, 0.03, 2.50), None),
];

/// One request's tokens. `input` is uncached input only; reads and writes are the cached parts.
#[derive(Clone, Copy, Default, Serialize, Deserialize, PartialEq, Debug)]
struct Tokens {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    requests: u64,
    /// What the priced requests would cost at list API prices; requests of a model not in `TABLE` are counted apart.
    api_price_usd: f64,
    /// `api_price_usd` split by bucket (#238): cache traffic, not output, is most of an agent's bill.
    cost_cache_read: f64,
    cost_cache_write: f64,
    cost_input: f64,
    cost_output: f64,
    unpriced_requests: u64,
}

impl Tokens {
    fn add(&mut self, o: &Tokens) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write_5m += o.cache_write_5m;
        self.cache_write_1h += o.cache_write_1h;
        self.requests += o.requests;
        self.api_price_usd += o.api_price_usd;
        self.cost_cache_read += o.cost_cache_read;
        self.cost_cache_write += o.cost_cache_write;
        self.cost_input += o.cost_input;
        self.cost_output += o.cost_output;
        self.unpriced_requests += o.unpriced_requests;
    }
}

fn price(model: &str) -> Option<&'static Row> {
    TABLE
        .iter()
        .filter(|(id, ..)| model.starts_with(id))
        .max_by_key(|(id, ..)| id.len())
}

/// One request, priced: our curated `TABLE` overrides take priority, then the local LiteLLM catalog if synced, then
/// the bundled release LiteLLM snapshot. The long-context price applies when the whole prompt (input, reads, writes)
/// passes the threshold.
fn request(model: &str, mut t: Tokens) -> Tokens {
    t.requests = 1;
    let prompt = t.input + t.cache_read + t.cache_write_5m + t.cache_write_1h;
    let p = if let Some((_, base, long)) = price(model) {
        match long {
            Some((above, long)) if prompt > *above => *long,
            _ => *base,
        }
    } else if let Some(lp) = LITELLM_ACTIVE
        .read()
        .ok()
        .and_then(|g| g.as_ref().and_then(|c| litellm_price_lookup(c, model)))
        .or_else(|| bundled_litellm().and_then(|c| litellm_price_lookup(c, model)))
    {
        lp
    } else {
        t.unpriced_requests = 1;
        return t;
    };
    t.cost_input = t.input as f64 * p.input / 1e6;
    t.cost_cache_write =
        (t.cache_write_5m as f64 * p.write_5m + t.cache_write_1h as f64 * p.write_1h) / 1e6;
    t.cost_cache_read = t.cache_read as f64 * p.read / 1e6;
    t.cost_output = t.output as f64 * p.output / 1e6;
    t.api_price_usd = t.cost_input + t.cost_cache_write + t.cost_cache_read + t.cost_output;
    t
}

/// Structural session metadata kept for activity classification (never prompt or answer text).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct SessionMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    labels: Vec<String>,
}

const MAX_META_LABELS: usize = 16;
const MAX_META_CWD_LEN: usize = 512;
const MAX_META_BRANCH_LEN: usize = 128;
const MAX_META_LABEL_LEN: usize = 64;

fn clean_meta_str(raw: &str, max_bytes: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut end = trimmed.len().min(max_bytes);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let bounded = trimmed[..end].trim();
    (!bounded.is_empty()).then(|| bounded.to_string())
}

impl SessionMeta {
    fn set_cwd(&mut self, raw: &str) {
        if let Some(s) = clean_meta_str(raw, MAX_META_CWD_LEN) {
            self.cwd = Some(s);
        }
    }

    fn set_branch(&mut self, raw: &str) {
        if let Some(s) = clean_meta_str(raw, MAX_META_BRANCH_LEN) {
            self.branch = Some(s);
        }
    }

    fn add_label(&mut self, raw: &str) {
        if self.labels.len() >= MAX_META_LABELS {
            return;
        }
        let Some(s) = clean_meta_str(raw, MAX_META_LABEL_LEN) else {
            return;
        };
        if !self.labels.iter().any(|l| l.eq_ignore_ascii_case(&s)) {
            self.labels.push(s);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActivityRule {
    cwd: Vec<String>,
    branch: Vec<String>,
    label: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActivityRules {
    reviewing: ActivityRule,
    experimenting: ActivityRule,
    building: ActivityRule,
}

impl Default for ActivityRules {
    fn default() -> Self {
        let v = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect();
        Self {
            reviewing: ActivityRule {
                label: v(&[
                    "review",
                    "reviewer",
                    "code-review",
                    "pr-review",
                    "mr-review",
                    "audit",
                    "critic",
                ]),
                branch: v(&["review/", "pr-", "mr-", "audit/"]),
                cwd: v(&["review", "reviews"]),
            },
            experimenting: ActivityRule {
                label: v(&[
                    "research",
                    "experiment",
                    "explore",
                    "spike",
                    "bench",
                    "benchmark",
                    "eval",
                    "prototype",
                ]),
                branch: v(&[
                    "exp/",
                    "experiment/",
                    "spike/",
                    "research/",
                    "bench/",
                    "poc/",
                    "proto/",
                ]),
                cwd: v(&[
                    "scratch",
                    "sandbox",
                    "spike",
                    "exp",
                    "experiment",
                    "experiments",
                    "bench",
                    "lab",
                    "playground",
                    "tmp",
                    "temp",
                ]),
            },
            building: ActivityRule {
                label: v(&[
                    "build",
                    "builder",
                    "implement",
                    "implementation",
                    "coder",
                    "dev",
                    "fix",
                    "worker",
                ]),
                branch: v(&[
                    "feat/",
                    "fix/",
                    "perf/",
                    "refactor/",
                    "chore/",
                    "ci/",
                    "build/",
                    "docs/",
                    "test/",
                    "release/",
                    "hotfix/",
                ]),
                cwd: v(&["wt", "worktree", "worktrees", "build"]),
            },
        }
    }
}

fn cwd_matches(cwd: &str, pattern: &str) -> bool {
    let norm_cwd = cwd.replace('\\', "/").to_ascii_lowercase();
    let norm_pat = pattern.replace('\\', "/").to_ascii_lowercase();
    let cwd_segs: Vec<&str> = norm_cwd.split('/').filter(|s| !s.is_empty()).collect();
    let pat_segs: Vec<&str> = norm_pat.split('/').filter(|s| !s.is_empty()).collect();
    if pat_segs.is_empty() || pat_segs.len() > cwd_segs.len() {
        return false;
    }
    cwd_segs
        .windows(pat_segs.len())
        .any(|w| w == pat_segs.as_slice())
}

fn branch_matches(branch: &str, pattern: &str) -> bool {
    let branch = branch.trim().replace('\\', "/").to_ascii_lowercase();
    let pat = pattern.trim().replace('\\', "/").to_ascii_lowercase();
    if branch.is_empty() || pat.is_empty() {
        return false;
    }
    if pat.ends_with('/') || pat.ends_with('-') {
        branch.starts_with(&pat)
            || branch
                .match_indices('/')
                .any(|(i, _)| branch[i + 1..].starts_with(&pat))
    } else {
        branch == pat || branch.split('/').any(|seg| seg == pat)
    }
}

fn label_matches(label: &str, pattern: &str) -> bool {
    let label = label.trim().to_ascii_lowercase();
    let pat = pattern.trim().to_ascii_lowercase();
    if label.is_empty() || pat.is_empty() {
        return false;
    }
    if label == pat {
        return true;
    }
    let sep = |c: char| matches!(c, '-' | '_' | ' ' | '/' | ':');
    let label_tokens: Vec<&str> = label.split(sep).filter(|s| !s.is_empty()).collect();
    let pat_tokens: Vec<&str> = pat.split(sep).filter(|s| !s.is_empty()).collect();
    if pat_tokens.is_empty() || pat_tokens.len() > label_tokens.len() {
        return false;
    }
    label_tokens
        .windows(pat_tokens.len())
        .any(|w| w == pat_tokens.as_slice())
}

impl ActivityRule {
    fn matches(&self, meta: &SessionMeta) -> bool {
        if meta
            .labels
            .iter()
            .any(|l| self.label.iter().any(|p| label_matches(l, p)))
        {
            return true;
        }
        if let Some(branch) = &meta.branch
            && self.branch.iter().any(|p| branch_matches(branch, p))
        {
            return true;
        }
        if let Some(cwd) = &meta.cwd
            && self.cwd.iter().any(|p| cwd_matches(cwd, p))
        {
            return true;
        }
        false
    }

    fn apply_override(&mut self, cfg: &Value) {
        let Some(obj) = cfg.as_object() else {
            return;
        };
        let parse_list = |key: &str| -> Option<Vec<String>> {
            let arr = obj.get(key)?.as_array()?;
            if !arr.iter().all(Value::is_string) {
                return None;
            }
            Some(
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
            )
        };
        if let Some(v) = parse_list("cwd") {
            self.cwd = v;
        }
        if let Some(v) = parse_list("branch") {
            self.branch = v;
        }
        if let Some(v) = parse_list("label") {
            self.label = v;
        }
    }
}

impl ActivityRules {
    fn classify(&self, meta: &SessionMeta) -> &'static str {
        if self.reviewing.matches(meta) {
            "reviewing"
        } else if self.experimenting.matches(meta) {
            "experimenting"
        } else if self.building.matches(meta) {
            "building"
        } else {
            "unclassified"
        }
    }
}

fn load_activity_rules(state: &Path) -> ActivityRules {
    let mut rules = ActivityRules::default();
    let settings = footnote_core::config::product_settings(state, "usage").unwrap_or(Value::Null);
    let Some(cfg) = settings.get("activity_rules").and_then(Value::as_object) else {
        return rules;
    };
    if let Some(v) = cfg.get("reviewing") {
        rules.reviewing.apply_override(v);
    }
    if let Some(v) = cfg.get("experimenting") {
        rules.experimenting.apply_override(v);
    }
    if let Some(v) = cfg.get("building") {
        rules.building.apply_override(v);
    }
    rules
}

/// What is kept for one session file between runs.
#[derive(Default, Serialize, Deserialize)]
struct FileState {
    /// Bytes read so far (whole lines only), and a hash of the first bytes to notice a rewritten file.
    offset: u64,
    head: String,
    /// Last observed file modification timestamp (split into seconds and sub-second nanoseconds for JSON).
    #[serde(default)]
    mtime_secs: Option<i64>,
    #[serde(default)]
    mtime_ns: Option<u32>,
    /// Codex: the model of the current turn. Claude Code: the last request ids, as one request is written several times.
    model: String,
    recent: VecDeque<String>,
    /// "date|agent|model" -> tokens.
    rows: BTreeMap<String, Tokens>,
    /// "agent|window" -> the newest limit seen in this file.
    #[serde(default)]
    limits: BTreeMap<String, Limit>,
    /// Structural session metadata for activity classification (never prompt or answer text).
    #[serde(default)]
    meta: SessionMeta,
}

/// A usage limit as the agent wrote it: when it was seen, the share used (Claude Code writes a limit only once hit: 100) and
/// when the window resets, in Unix seconds.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
struct Limit {
    seen: i64,
    used_percent: f64,
    resets_at: i64,
}

impl FileState {
    fn limit(&mut self, agent: &str, window: &str, l: Limit) {
        let e = self.limits.entry(format!("{agent}|{window}")).or_insert(l);
        if l.seen >= e.seen {
            *e = l;
        }
    }
}

/// Unix seconds of an RFC 3339 timestamp.
fn unix(ts: &str) -> Option<i64> {
    time::OffsetDateTime::parse(ts, &time::format_description::well_known::Rfc3339)
        .ok()
        .map(|t| t.unix_timestamp())
}

/// Bumped when FileState gains what old indexes lack, so every file is read again once.
const FORMAT: u32 = 4; // 4: session metadata for by_activity classification

#[derive(Default, Serialize, Deserialize)]
struct Index {
    prices: String,
    #[serde(default)]
    format: u32,
    files: BTreeMap<String, FileState>,
}

const HEAD: u64 = 4096;
const RECENT: usize = 256;

fn head_hash(f: &mut std::fs::File, upto: u64) -> Result<String> {
    let mut buf = vec![0; HEAD.min(upto) as usize];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut buf)?;
    Ok(footnote_core::hash(&buf))
}

/// SIMD substring test for the readers' cheap pre-filters.
fn has(line: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(line, needle).is_some()
}

/// A scalar read the way `Value::as_str` / `Value::as_u64` / `Value::as_bool` read it: any other type counts as absent.
#[derive(Default)]
enum Lax<'a> {
    Str(std::borrow::Cow<'a, str>),
    Num(u64),
    Bool(bool),
    #[default]
    Other,
}

impl<'de: 'a, 'a> Deserialize<'de> for Lax<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
        struct V<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> Visitor<'de> for V<'a> {
            type Value = Lax<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_borrowed_str<E: Error>(self, s: &'de str) -> Result<Lax<'a>, E> {
                Ok(Lax::Str(s.into()))
            }
            fn visit_str<E: Error>(self, s: &str) -> Result<Lax<'a>, E> {
                Ok(Lax::Str(s.to_owned().into()))
            }
            fn visit_u64<E: Error>(self, n: u64) -> Result<Lax<'a>, E> {
                Ok(Lax::Num(n))
            }
            fn visit_i64<E: Error>(self, _: i64) -> Result<Lax<'a>, E> {
                Ok(Lax::Other)
            }
            fn visit_f64<E: Error>(self, _: f64) -> Result<Lax<'a>, E> {
                Ok(Lax::Other)
            }
            fn visit_bool<E: Error>(self, b: bool) -> Result<Lax<'a>, E> {
                Ok(Lax::Bool(b))
            }
            fn visit_unit<E: Error>(self) -> Result<Lax<'a>, E> {
                Ok(Lax::Other)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Lax<'a>, A::Error> {
                while a.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Lax::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Lax<'a>, A::Error> {
                while a.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Lax::Other)
            }
        }
        d.deserialize_any(V(std::marker::PhantomData))
    }
}

impl<'a> Lax<'a> {
    fn str(self) -> Option<std::borrow::Cow<'a, str>> {
        match self {
            Lax::Str(s) => Some(s),
            _ => None,
        }
    }
    fn num(&self) -> u64 {
        match self {
            Lax::Num(n) => *n,
            _ => 0,
        }
    }
    fn bool(&self) -> Option<bool> {
        match self {
            Lax::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

/// The few fields of a Claude Code line that `claude_line` reads. Everything else (the reply's `content`, often
/// hundreds of KB) is skipped by the parser without being built.
#[derive(Deserialize, Default)]
struct ClaudeLine<'a> {
    #[serde(borrow, rename = "type")]
    kind: Lax<'a>,
    #[serde(borrow)]
    timestamp: Lax<'a>,
    #[serde(borrow, rename = "requestId")]
    request_id: Lax<'a>,
    #[serde(borrow)]
    cwd: Lax<'a>,
    #[serde(borrow, rename = "gitBranch")]
    git_branch: Lax<'a>,
    #[serde(borrow, rename = "agentId")]
    agent_id: Lax<'a>,
    #[serde(borrow, rename = "agentType")]
    agent_type: Lax<'a>,
    #[serde(borrow)]
    subagent: Lax<'a>,
    #[serde(borrow, rename = "isSidechain")]
    is_sidechain: Lax<'a>,
    #[serde(borrow)]
    message: Option<ClaudeMessage<'a>>,
}

#[derive(Deserialize, Default)]
struct ClaudeMessage<'a> {
    #[serde(borrow)]
    id: Lax<'a>,
    #[serde(borrow)]
    model: Lax<'a>,
    #[serde(borrow)]
    usage: Option<ClaudeUsage<'a>>,
}

#[derive(Deserialize, Default)]
struct ClaudeUsage<'a> {
    #[serde(borrow)]
    input_tokens: Lax<'a>,
    #[serde(borrow)]
    output_tokens: Lax<'a>,
    #[serde(borrow)]
    cache_creation_input_tokens: Lax<'a>,
    #[serde(borrow)]
    cache_read_input_tokens: Lax<'a>,
    #[serde(borrow)]
    cache_creation: Option<ClaudeCacheCreation<'a>>,
}

#[derive(Deserialize, Default)]
struct ClaudeCacheCreation<'a> {
    #[serde(borrow)]
    ephemeral_1h_input_tokens: Lax<'a>,
}

/// What `claude_line` needs from one assistant line, from either reader.
struct ClaudeReply {
    key: String,
    model: String,
    timestamp: Option<String>,
    tokens: Tokens,
}

fn claude_tokens(input: u64, output: u64, read: u64, write: u64, w1h: u64) -> Tokens {
    Tokens {
        input,
        output,
        cache_read: read,
        cache_write_1h: w1h,
        cache_write_5m: write.saturating_sub(w1h),
        ..Default::default()
    }
}

fn record_claude_meta_typed(l: &ClaudeLine<'_>, st: &mut FileState) {
    if let Lax::Str(s) = &l.cwd {
        st.meta.set_cwd(s);
    }
    if let Lax::Str(s) = &l.git_branch {
        st.meta.set_branch(s);
    }
    if let Lax::Str(s) = &l.agent_type {
        st.meta.add_label(s);
    }
    match &l.subagent {
        Lax::Str(s) => {
            st.meta.add_label("subagent");
            st.meta.add_label(s);
        }
        Lax::Bool(true) => st.meta.add_label("subagent"),
        _ => {}
    }
    if let Lax::Str(s) = &l.agent_id
        && !s.trim().is_empty()
    {
        st.meta.add_label("subagent");
        st.meta.add_label(s);
    }
    if l.is_sidechain.bool() == Some(true) {
        st.meta.add_label("subagent");
    }
}

fn record_claude_meta_value(v: &Value, st: &mut FileState) {
    if let Some(s) = v.get("cwd").and_then(Value::as_str) {
        st.meta.set_cwd(s);
    }
    if let Some(s) = v.get("gitBranch").and_then(Value::as_str) {
        st.meta.set_branch(s);
    }
    if let Some(s) = v.get("agentType").and_then(Value::as_str) {
        st.meta.add_label(s);
    }
    if let Some(sub) = v.get("subagent") {
        if let Some(s) = sub.as_str() {
            st.meta.add_label("subagent");
            st.meta.add_label(s);
        } else if sub.as_bool() == Some(true) {
            st.meta.add_label("subagent");
        }
    }
    if let Some(s) = v.get("agentId").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        st.meta.add_label("subagent");
        st.meta.add_label(s);
    }
    if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        st.meta.add_label("subagent");
    }
}

fn claude_has_meta(line: &[u8]) -> bool {
    has(line, b"\"cwd\"")
        || has(line, b"\"gitBranch\"")
        || has(line, b"\"agentType\"")
        || has(line, b"\"subagent\"")
        || has(line, b"\"agentId\"")
        || has(line, b"\"isSidechain\"")
}

/// The typed reader: `(reply, parsed)`. Records top-level metadata whenever the JSON parses as `ClaudeLine`;
/// returns `None` reply when not an assistant usage line so the `Value` fallback can decide odd shapes.
fn claude_reply_typed(line: &[u8], st: &mut FileState) -> (Option<ClaudeReply>, bool) {
    let Ok(l) = serde_json::from_slice::<ClaudeLine>(line) else {
        return (None, false);
    };
    record_claude_meta_typed(&l, st);
    let reply = (|| {
        let m = l.message?;
        let u = m.usage?;
        let (kind, model, id) = (l.kind.str()?, m.model.str()?, m.id.str()?);
        if kind != "assistant" || model.starts_with('<') {
            return None;
        }
        let w1h = u
            .cache_creation
            .map_or(0, |c| c.ephemeral_1h_input_tokens.num());
        Some(ClaudeReply {
            key: format!("{id}|{}", l.request_id.str().unwrap_or_default()),
            model: model.into_owned(),
            timestamp: l.timestamp.str().map(std::borrow::Cow::into_owned),
            tokens: claude_tokens(
                u.input_tokens.num(),
                u.output_tokens.num(),
                u.cache_read_input_tokens.num(),
                u.cache_creation_input_tokens.num(),
                w1h,
            ),
        })
    })();
    (reply, true)
}

fn claude_reply_from_value(v: &Value) -> Option<ClaudeReply> {
    let m = v.get("message")?;
    let (u, model) = (m.get("usage")?, m.get("model")?.as_str()?);
    if v.get("type")?.as_str()? != "assistant" || model.starts_with('<') {
        return None; // `<synthetic>`: messages Claude Code writes itself, not billed
    }
    let key = format!(
        "{}|{}",
        m.get("id")?.as_str()?,
        v["requestId"].as_str().unwrap_or("")
    );
    let n = |o: &Value, k: &str| o.get(k).and_then(Value::as_u64).unwrap_or(0);
    let w1h = u
        .get("cache_creation")
        .map_or(0, |c| n(c, "ephemeral_1h_input_tokens"));
    Some(ClaudeReply {
        key,
        model: model.into(),
        timestamp: v
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tokens: claude_tokens(
            n(u, "input_tokens"),
            n(u, "output_tokens"),
            n(u, "cache_read_input_tokens"),
            n(u, "cache_creation_input_tokens"),
            w1h,
        ),
    })
}

/// The `Value` reader: slower, reads any shape the typed one declines (a `null` usage, a wrong type, a repeated key).
#[cfg(test)]
fn claude_reply_value(line: &[u8]) -> Option<ClaudeReply> {
    let v: Value = serde_json::from_slice(line).ok()?;
    claude_reply_from_value(&v)
}

/// Claude Code: assistant lines carry `message.usage`; one request is written once per content block, so dedupe on ids.
fn claude_line(line: &[u8], st: &mut FileState) -> Option<(String, String, Tokens)> {
    if has(line, b"\"rate_limit_info\"") {
        // A refused request: Claude Code writes the limit that was hit and when it resets, never the share used before.
        let v: Value = serde_json::from_slice(line).ok()?;
        record_claude_meta_value(&v, st);
        let r = &v["apiErrorParams"]["rate_limit_info"];
        let window = match r["rateLimitType"].as_str()? {
            "five_hour" => "5h",
            "seven_day" => "weekly",
            other => other,
        };
        let l = Limit {
            seen: unix(v["timestamp"].as_str()?)?,
            used_percent: 100.0,
            resets_at: r["resetsAt"].as_i64()?,
        };
        st.limit("claude-code", window, l);
        return None;
    }
    let has_usage = has(line, b"\"usage\"");
    let has_meta = claude_has_meta(line);
    if !has_usage && !has_meta {
        return None;
    }
    if !has_usage {
        if let Ok(l) = serde_json::from_slice::<ClaudeLine>(line) {
            record_claude_meta_typed(&l, st);
        } else if let Ok(v) = serde_json::from_slice::<Value>(line) {
            record_claude_meta_value(&v, st);
        }
        return None;
    }
    let (typed_reply, parsed) = claude_reply_typed(line, st);
    let reply = match typed_reply {
        Some(r) => r,
        None => {
            let v: Value = serde_json::from_slice(line).ok()?;
            if !parsed && has_meta {
                record_claude_meta_value(&v, st);
            }
            claude_reply_from_value(&v)?
        }
    };
    if st.recent.contains(&reply.key) {
        return None;
    }
    st.recent.push_back(reply.key);
    if st.recent.len() > RECENT {
        st.recent.pop_front();
    }
    let ts = reply.timestamp?;
    Some((
        ts.get(..10)?.into(),
        reply.model.clone(),
        request(&reply.model, reply.tokens),
    ))
}

fn record_structural_meta_obj(v: &Value, st: &mut FileState) {
    for key in ["cwd", "workspace"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            st.meta.set_cwd(s);
        }
    }
    for key in ["branch", "git_branch", "gitBranch"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            st.meta.set_branch(s);
        }
    }
    if let Some(s) = v
        .get("git")
        .and_then(|g| g.get("branch"))
        .and_then(Value::as_str)
    {
        st.meta.set_branch(s);
    }
    for key in ["role", "agent_role", "label", "agentType"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            st.meta.add_label(s);
        }
    }
    if let Some(arr) = v.get("labels").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                st.meta.add_label(s);
            }
        }
    }
}

fn antigravity_has_meta(line: &[u8]) -> bool {
    has(line, b"\"SESSION_META\"")
        || has(line, b"\"METADATA\"")
        || has(line, b"\"CONTEXT\"")
        || has(line, b"\"cwd\"")
        || has(line, b"\"workspace\"")
        || has(line, b"\"branch\"")
        || has(line, b"\"git_branch\"")
        || has(line, b"\"gitBranch\"")
        || has(line, b"\"role\"")
        || has(line, b"\"agent_role\"")
        || has(line, b"\"label\"")
}

/// Antigravity (`agy` CLI / IDE / ACP / T3 Code): each `PLANNER_RESPONSE` line carries `model`, `input_tokens`
/// (uncached input), `cache_read_tokens`, `output_tokens`, and `created_at` (RFC 3339).
fn antigravity_line(line: &[u8], st: &mut FileState) -> Option<(String, String, Tokens)> {
    let is_planner = has(line, b"\"PLANNER_RESPONSE\"");
    let has_meta = antigravity_has_meta(line);
    if !is_planner && !has_meta {
        return None;
    }
    let v: Value = serde_json::from_slice(line).ok()?;
    let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
    if matches!(kind, "USER_INPUT" | "GENERIC") {
        return None;
    }
    if has_meta {
        record_structural_meta_obj(&v, st);
        if matches!(kind, "SESSION_META" | "METADATA" | "CONTEXT") {
            for sub in ["metadata", "payload", "data"] {
                if let Some(obj) = v.get(sub) {
                    record_structural_meta_obj(obj, st);
                }
            }
        }
    }
    if kind != "PLANNER_RESPONSE" {
        return None;
    }
    let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let (input, cache_read, output) = (
        n("input_tokens"),
        n("cache_read_tokens"),
        n("output_tokens"),
    );
    if input == 0 && cache_read == 0 && output == 0 {
        return None;
    }
    let model = v.get("model").and_then(Value::as_str).unwrap_or("unknown");
    let t = Tokens {
        input,
        output,
        cache_read,
        ..Default::default()
    };
    Some((
        v.get("created_at")?.as_str()?.get(..10)?.into(),
        model.into(),
        request(model, t),
    ))
}

fn dsh_has_meta(line: &[u8]) -> bool {
    has(line, b"\"session/start\"")
        || has(line, b"\"session/meta\"")
        || has(line, b"\"cwd\"")
        || has(line, b"\"branch\"")
        || has(line, b"\"gitBranch\"")
        || has(line, b"\"role\"")
        || has(line, b"\"label\"")
}

/// DeepSeek Harness: each `assistant/message` line carries its reply's `usage` (input excludes cache reads) and the model in
/// `message.source.model`; `time` is in milliseconds.
fn dsh_line(line: &[u8], st: &mut FileState) -> Option<(String, String, Tokens)> {
    let has_usage = has(line, b"\"usage\"");
    let has_meta = dsh_has_meta(line);
    if !has_usage && !has_meta {
        return None;
    }
    let v: Value = serde_json::from_slice(line).ok()?;
    let kind = v.get("type")?.as_str()?;
    if kind == "user/message" {
        return None;
    }
    if has_meta {
        record_structural_meta_obj(&v, st);
        if matches!(kind, "session/start" | "session/meta")
            && let Some(data) = v.get("data")
        {
            record_structural_meta_obj(data, st);
        }
    }
    if kind != "assistant/message" {
        return None;
    }
    let d = v.get("data")?;
    let u = d.get("usage")?;
    let model = d["message"]["source"]["model"]
        .as_str()
        .unwrap_or("deepseek");
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let t = Tokens {
        input: n("inputTokens"),
        output: n("outputTokens"),
        cache_read: n("cacheReadTokens"),
        cache_write_5m: n("cacheWriteTokens"),
        ..Default::default()
    };
    let date = time::OffsetDateTime::from_unix_timestamp(v.get("time")?.as_i64()? / 1000)
        .ok()?
        .date()
        .to_string();
    Some((date, model.into(), request(model, t)))
}

fn record_codex_session_meta(payload: &Value, st: &mut FileState) {
    if let Some(s) = payload.get("cwd").and_then(Value::as_str) {
        st.meta.set_cwd(s);
    }
    if let Some(s) = payload
        .get("git")
        .and_then(|g| g.get("branch"))
        .and_then(Value::as_str)
    {
        st.meta.set_branch(s);
    }
    if let Some(src) = payload.get("source") {
        if let Some(s) = src.as_str() {
            st.meta.add_label(s);
        } else if let Some(sub) = src.get("subagent") {
            if let Some(s) = sub.as_str() {
                st.meta.add_label("subagent");
                st.meta.add_label(s);
            } else if sub.as_bool() == Some(true) {
                st.meta.add_label("subagent");
            } else if let Some(obj) = sub.as_object() {
                st.meta.add_label("subagent");
                for key in ["role", "agent_role", "kind", "type"] {
                    if let Some(s) = obj.get(key).and_then(Value::as_str) {
                        st.meta.add_label(s);
                    }
                }
                if let Some(spawn) = obj.get("thread_spawn") {
                    for key in ["agent_role", "role", "agent_nickname"] {
                        if let Some(s) = spawn.get(key).and_then(Value::as_str) {
                            st.meta.add_label(s);
                        }
                    }
                }
            }
        }
    }
    for key in ["agent_role", "agent_nickname"] {
        if let Some(s) = payload.get(key).and_then(Value::as_str) {
            st.meta.add_label(s);
        }
    }
}

/// Codex: `session_meta` sets session metadata; `turn_context` sets the model (and cwd); each `token_usage_record` is one response, input including its cached part.
fn codex_line(line: &[u8], st: &mut FileState) -> Option<(String, String, Tokens)> {
    let (meta, turn, record) = (
        has(line, b"\"session_meta\""),
        has(line, b"\"turn_context\""),
        has(line, b"\"token_usage_record\""),
    );
    if !meta && !turn && !record {
        if has(line, b"\"rate_limits\"") {
            codex_limits(line, st);
        }
        return None;
    }
    let v: Value = serde_json::from_slice(line).ok()?;
    let kind = v.get("type")?.as_str()?;
    if kind == "session_meta" {
        record_codex_session_meta(&v["payload"], st);
        return None;
    }
    if kind == "turn_context" {
        if let Some(cwd) = v["payload"]["cwd"].as_str() {
            st.meta.set_cwd(cwd);
        }
        if let Some(model) = v["payload"]["model"].as_str() {
            st.model = model.to_string();
        }
        return None;
    }
    if kind != "token_usage_record" {
        return None;
    }
    if st.model.is_empty() {
        st.model = "unknown".into(); // a response logged before its turn's settings: counted, not priced
    }
    let u = &v["payload"]["usage"];
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let cached = n("cached_input_tokens");
    let t = Tokens {
        input: n("input_tokens").saturating_sub(cached),
        output: n("output_tokens"),
        cache_read: cached,
        cache_write_5m: n("cache_write_input_tokens"),
        ..Default::default()
    };
    Some((
        v.get("timestamp")?.as_str()?.get(..10)?.into(),
        st.model.clone(),
        request(&st.model, t),
    ))
}

/// Codex writes its limits with every token count: the share used of each window, its length and its reset time.
fn codex_limits(line: &[u8], st: &mut FileState) -> Option<()> {
    let v: Value = serde_json::from_slice(line).ok()?;
    let seen = unix(v["timestamp"].as_str()?)?;
    let r = &v["payload"]["rate_limits"];
    for w in [&r["primary"], &r["secondary"]] {
        let (Some(used), Some(minutes), Some(resets_at)) = (
            w["used_percent"].as_f64(),
            w["window_minutes"].as_i64(),
            w["resets_at"].as_i64(),
        ) else {
            continue;
        };
        let window = match minutes {
            300 => "5h".to_string(),
            10080 => "weekly".to_string(),
            m => format!("{m}m"),
        };
        let l = Limit {
            seen,
            used_percent: used,
            resets_at,
        };
        st.limit("codex", &window, l);
    }
    Some(())
}

type Parse = fn(&[u8], &mut FileState) -> Option<(String, String, Tokens)>;

fn file_mtime(meta: &std::fs::Metadata) -> Option<(i64, u32)> {
    let t = meta.modified().ok()?;
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs())
            .ok()
            .map(|s| (s, d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            let secs = i64::try_from(d.as_secs()).ok()?;
            if d.subsec_nanos() == 0 {
                Some((-secs, 0))
            } else {
                Some((-secs - 1, 1_000_000_000 - d.subsec_nanos()))
            }
        }
    }
}

const ZSTD_SESSION_WINDOW_LOG: u32 = 27;
const MAX_ZSTD_SESSION_BYTES: u64 = 1 << ZSTD_SESSION_WINDOW_LOG;

fn read_zstd_session(input: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::new(input)?;
    decoder.window_log_max(ZSTD_SESSION_WINDOW_LOG)?;
    let mut decoded = Vec::new();
    (&mut decoder).take(limit).read_to_end(&mut decoded)?;
    anyhow::ensure!(
        decoder.read(&mut [0])? == 0,
        "Zstandard session exceeds the {limit}-byte decoded size limit"
    );
    Ok(decoded)
}

fn record_path_meta(path: &Path, st: &mut FileState) {
    if let Some(parent) = path.parent()
        && parent.components().any(|c| {
            c.as_os_str()
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("subagents"))
        })
    {
        st.meta.add_label("subagent");
    }
}

/// Read what is new in one file. Returns `(bytes_read, state_changed)`, skipping `File::open`
/// and `head_hash` when `len == st.offset` and `mtime` matches the cached stamp.
fn read_file_delta(
    path: &Path,
    agent: &str,
    parse: Parse,
    st: &mut FileState,
) -> Result<(u64, bool)> {
    let meta = std::fs::metadata(path)?;
    let len = meta.len();
    let mtime = file_mtime(&meta);
    let stored_mtime = st.mtime_secs.zip(st.mtime_ns);
    if len == st.offset && mtime.is_some() && mtime == stored_mtime {
        return Ok((0, false));
    }
    let mut f = std::fs::File::open(path)?;
    let mut changed = false;
    if path.extension().is_some_and(|x| x == "zstd") {
        // Compressed sessions cannot be read from where the last run stopped: a changed file is counted again in full.
        if len == st.offset && st.offset > 0 && head_hash(&mut f, st.offset)? == st.head {
            if stored_mtime != mtime {
                st.mtime_secs = mtime.map(|m| m.0);
                st.mtime_ns = mtime.map(|m| m.1);
                changed = true;
            }
            return Ok((0, changed));
        }
        f.seek(SeekFrom::Start(0))?;
        let data = read_zstd_session((&mut f).take(len), MAX_ZSTD_SESSION_BYTES)?;
        *st = FileState::default();
        record_path_meta(path, st);
        for line in data.split(|&b| b == b'\n') {
            if let Some((date, model, t)) = parse(line, st) {
                st.rows
                    .entry(format!("{date}|{agent}|{model}"))
                    .or_default()
                    .add(&t);
            }
        }
        st.offset = len;
        st.head = head_hash(&mut f, len)?;
        st.mtime_secs = mtime.map(|m| m.0);
        st.mtime_ns = mtime.map(|m| m.1);
        return Ok((len, true));
    }
    if len < st.offset || (st.offset > 0 && head_hash(&mut f, st.offset)? != st.head) {
        *st = FileState::default(); // rewritten or cut: start over
        changed = true;
    }
    if len == st.offset {
        if stored_mtime != mtime {
            st.mtime_secs = mtime.map(|m| m.0);
            st.mtime_ns = mtime.map(|m| m.1);
            changed = true;
        }
        return Ok((0, changed));
    }
    record_path_meta(path, st);
    f.seek(SeekFrom::Start(st.offset))?;
    let mut buf = Vec::with_capacity((len - st.offset) as usize);
    (&mut f).take(len - st.offset).read_to_end(&mut buf)?;
    let whole = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1); // a line still being written waits
    for line in buf[..whole].split(|&b| b == b'\n') {
        if let Some((date, model, t)) = parse(line, st) {
            st.rows
                .entry(format!("{date}|{agent}|{model}"))
                .or_default()
                .add(&t);
        }
    }
    st.offset += whole as u64;
    if st.offset > 0 {
        st.head = head_hash(&mut f, st.offset)?; // over the same first bytes the next run compares
    }
    st.mtime_secs = mtime.map(|m| m.0);
    st.mtime_ns = mtime.map(|m| m.1);
    Ok((whole as u64, true))
}

fn read_file(path: &Path, agent: &str, parse: Parse, st: &mut FileState) -> Result<u64> {
    read_file_delta(path, agent, parse, st).map(|(bytes, _)| bytes)
}

/// Price one session file (#223), Claude Code, Codex, DeepSeek Harness, or Antigravity, found by which reader recognises it:
/// tokens per category, list price, priced and unpriced requests, per model. The benchmark collector calls this instead of copying the price table.
pub fn session(path: &Path) -> Result<Value> {
    let mut best: Option<(&str, Parse, FileState)> = None;
    for (agent, parse) in [
        ("claude-code", claude_line as Parse),
        ("codex", codex_line),
        ("antigravity", antigravity_line),
        ("deepseek-harness", dsh_line),
    ] {
        let mut st = FileState::default();
        read_file(path, agent, parse, &mut st)?;
        if !st.rows.is_empty() {
            best = Some((agent, parse, st));
            break;
        }
    }
    let (agent, parse, st) =
        best.context("no Claude Code, Codex, Antigravity, or DeepSeek token counts in this file")?;
    let (mut totals, mut by_model) = (Tokens::default(), BTreeMap::<String, Tokens>::new());
    for (key, t) in &st.rows {
        totals.add(t);
        by_model
            .entry(key.rsplit('|').next().unwrap_or_default().to_string())
            .or_default()
            .add(t);
    }
    let by_model: Vec<Value> = by_model
        .into_iter()
        .map(|(model, t)| {
            let mut v = serde_json::to_value(t).unwrap_or_default();
            v["model"] = json!(model);
            v
        })
        .collect();
    let rules = crate::state::state_dir()
        .map(|s| load_activity_rules(&s))
        .unwrap_or_default();
    let activity = rules.classify(&st.meta);
    let (fixed, floor) = fixed_overhead(path, parse, totals.requests, totals.cache_read);
    Ok(
        json!({"file": path.display().to_string(), "agent": agent, "activity": activity, "prices": PRICES, "totals": totals, "by_model": by_model,
            "fixed_overhead": {"first_prompt_tokens": fixed, "share_of_cache_reads_at_least": floor,
                "note": "the first request's whole prompt: system prompt, tool schemas, CLAUDE.md, skills, hook text and the first message; every later turn reads it again. A resumed session starts larger, so this is only a clean measure on a fresh one."}}),
    )
}

/// The first request's prompt size, and the share of all cache reads that re-reading it every later turn accounts for at
/// least (#238). `None` for a compressed file: shortcut, the readers cannot be asked for one request there, add it if needed.
fn fixed_overhead(
    path: &Path,
    parse: Parse,
    requests: u64,
    cache_read: u64,
) -> (Option<u64>, Option<f64>) {
    let Ok(data) = std::fs::read(path) else {
        return (None, None);
    };
    let mut st = FileState::default();
    let first = data.split(|&b| b == b'\n').find_map(|l| parse(l, &mut st));
    let Some((_, _, t)) = first else {
        return (None, None);
    };
    let prompt = t.input + t.cache_read + t.cache_write_5m + t.cache_write_1h;
    let floor = (cache_read > 0)
        .then(|| ((prompt * requests.saturating_sub(1)) as f64 / cache_read as f64).min(1.0));
    (Some(prompt), floor.map(|f| (f * 1000.0).round() / 1000.0))
}

fn sessions(agent: &str, dir: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            if !e.file_type().is_file() {
                return false;
            }
            let name = e.file_name().to_string_lossy();
            if agent == "antigravity" {
                // Antigravity writes both `transcript.jsonl` and `transcript_full.jsonl` with identical steps; count only `transcript.jsonl`.
                return name == "transcript.jsonl";
            }
            name.ends_with(".jsonl") || name.ends_with(".jsonl.zstd")
        })
        .map(|e| e.into_path())
        .collect()
}

/// Where each agent keeps its sessions: Claude Code under `CLAUDE_CONFIG_DIR` (default `~/.claude`) `/projects`, Codex under
/// `CODEX_HOME` (default `~/.codex`) `/sessions`, DeepSeek Harness under `DSH_HOME` (default `~/.dsh`) `/sessions`, and
/// Antigravity under `GEMINI_HOME` (default `~/.gemini`) `/antigravity*/brain` plus T3 Code's isolated provider roots.
fn sources() -> Vec<(&'static str, PathBuf, Parse)> {
    let home = crate::home::home_dir();
    let dir = |var: &str, default: &str| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(default)))
    };
    let mut out: Vec<(&'static str, PathBuf, Parse)> = Vec::new();
    if let Some(d) = dir("CLAUDE_CONFIG_DIR", ".claude") {
        out.push(("claude-code", d.join("projects"), claude_line));
    }
    if let Some(d) = dir("CODEX_HOME", ".codex") {
        out.push(("codex", d.join("sessions"), codex_line));
        // Archiving moves a session here; without it the session drops out of the totals (#238 audit: 83 responses in 7 days).
        out.push(("codex", d.join("archived_sessions"), codex_line));
    }
    if let Some(d) = dir("DSH_HOME", ".dsh") {
        out.push(("deepseek-harness", d.join("sessions"), dsh_line));
    }
    if let Some(d) = dir("GEMINI_HOME", ".gemini") {
        for sub in [
            "antigravity/brain",
            "antigravity-cli/brain",
            "antigravity-ide/brain",
            "antigravity-acp/brain",
        ] {
            let p = d.join(sub);
            if p.is_dir() {
                out.push(("antigravity", p, antigravity_line));
            }
        }
    }
    if let Some(h) = &home {
        let providers = h.join(".t3/userdata/providers/antigravity");
        if let Ok(entries) = std::fs::read_dir(&providers) {
            for entry in entries.flatten() {
                let brain = entry.path().join("antigravity-acp/brain");
                if brain.is_dir() {
                    out.push(("antigravity", brain, antigravity_line));
                }
            }
        }
    }
    out
}

pub fn usage(days: u16) -> Result<Value> {
    let state = crate::state::state_dir()?;
    usage_with_sources(&state, &sources(), days).map(|(v, _)| v)
}

fn usage_with_sources(
    state: &Path,
    source_list: &[(&'static str, PathBuf, Parse)],
    days: u16,
) -> Result<(Value, bool)> {
    let started = std::time::Instant::now();
    let litellm = load_litellm_cache();
    let litellm_synced_at = litellm.as_ref().map(|c| c.synced_at.clone());
    if let Ok(mut g) = LITELLM_ACTIVE.write() {
        *g = litellm;
    }
    let bundled_synced_at = bundled_litellm().map(|c| c.synced_at.as_str());
    let price_version = match (&litellm_synced_at, bundled_synced_at) {
        (Some(d), Some(b)) => format!("{PRICES}+litellm:{d}+bundled:{b}"),
        (Some(d), None) => format!("{PRICES}+litellm:{d}"),
        (None, Some(b)) => format!("{PRICES}+bundled:{b}"),
        (None, None) => PRICES.to_string(),
    };
    let path = state.join("usage").join("index.json");
    let mut index: Index = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let rebuilt = !path.exists() || index.prices != price_version || index.format != FORMAT;
    if index.prices != price_version || index.format != FORMAT {
        index = Index {
            prices: price_version,
            format: FORMAT,
            ..Default::default()
        };
    }

    let mut seen_keys = std::collections::BTreeSet::new();
    let mut work: Vec<(String, &'static str, PathBuf, Parse, Option<FileState>)> = Vec::new();
    for &(agent, ref dir, parse) in source_list {
        for file in sessions(agent, dir) {
            let key = file.to_string_lossy().into_owned();
            if seen_keys.insert(key.clone()) {
                let existing = index.files.remove(&key);
                work.push((key, agent, file, parse, existing));
            }
        }
    }
    // Any entry left in `index.files` was removed on disk.
    let mut removed = index.files.len();
    index.files.clear();

    let (mut files, mut new_bytes, mut any_state_changed) = (0usize, 0u64, false);
    if !work.is_empty() {
        let workers = std::thread::available_parallelism()
            .map_or(4, |n| n.get().clamp(2, 8))
            .min(work.len());
        // One queue, one lock per item taken: each worker owns the item it pops, previous state included, and keeps its
        // own results, so no per-item lock and no copy of a file's state.
        let queue = std::sync::Mutex::new(work.into_iter());
        type Done = std::result::Result<(String, FileState, u64, bool), bool>;
        let outcomes: Vec<Done> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    s.spawn(|| {
                        let mut mine = Vec::new();
                        loop {
                            let next = queue.lock().ok().and_then(|mut q| q.next());
                            let Some((key, agent, file, parse, existing)) = next else {
                                break;
                            };
                            let is_new = existing.is_none();
                            let mut st = existing.unwrap_or_default();
                            mine.push(match read_file_delta(&file, agent, parse, &mut st) {
                                Ok((bytes, changed)) => Ok((key, st, bytes, changed || is_new)),
                                Err(_) => Err(!is_new),
                            });
                        }
                        mine
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                .collect()
        });
        for outcome in outcomes {
            match outcome {
                Ok((key, st, bytes, changed)) => {
                    new_bytes += bytes;
                    any_state_changed |= changed;
                    files += 1;
                    index.files.insert(key, st);
                }
                Err(had_prior) => {
                    // unreadable now (locked, permissions): drop from live set
                    if had_prior {
                        removed += 1;
                    }
                }
            }
        }
    }

    let dirty = rebuilt || new_bytes > 0 || any_state_changed || removed > 0;
    if dirty {
        crate::atomic::write_bytes_atomic(&path, &serde_json::to_vec(&index)?)?;
    }

    let rules = load_activity_rules(state);
    let first = (time::OffsetDateTime::now_utc().date()
        - time::Duration::days(i64::from(days) - 1))
    .to_string();
    let mut rows: BTreeMap<(String, String, String), Tokens> = BTreeMap::new();
    let mut by_activity: HashMap<String, Tokens> = HashMap::new();
    for st in index.files.values() {
        let activity = rules.classify(&st.meta);
        for (k, t) in &st.rows {
            let mut p = k.splitn(3, '|');
            let (date, agent, model) = (
                p.next().unwrap_or(""),
                p.next().unwrap_or(""),
                p.next().unwrap_or(""),
            );
            if date >= first.as_str() {
                rows.entry((date.into(), agent.into(), model.into()))
                    .or_default()
                    .add(t);
                by_activity.entry(activity.to_string()).or_default().add(t);
            }
        }
    }
    let mut totals = Tokens::default();
    let mut by: [HashMap<String, Tokens>; 3] = Default::default();
    let mut by_day_agent: BTreeMap<(String, String), Tokens> = BTreeMap::new();
    for ((date, agent, model), t) in &rows {
        totals.add(t);
        for (i, k) in [date, agent, model].into_iter().enumerate() {
            by[i].entry(k.clone()).or_default().add(t);
        }
        by_day_agent
            .entry((date.clone(), agent.clone()))
            .or_default()
            .add(t);
    }
    let day_agent_list: Vec<Value> = by_day_agent
        .into_iter()
        .map(|((date, agent), t)| {
            let mut o = json!(t);
            o["date"] = json!(date);
            o["agent"] = json!(agent);
            o
        })
        .collect();
    let list = |m: &HashMap<String, Tokens>, name: &str| {
        let mut v: Vec<Value> = m
            .iter()
            .map(|(k, t)| {
                let mut o = json!(t);
                o[name] = json!(k);
                o
            })
            .collect();
        v.sort_by(|a, b| a[name].as_str().cmp(&b[name].as_str()));
        v
    };
    let unpriced: std::collections::BTreeSet<&str> = rows
        .iter()
        .filter(|(_, t)| t.unpriced_requests > 0)
        .map(|((_, _, m), _)| m.as_str())
        .collect();
    #[cfg_attr(not(feature = "memory"), allow(unused_mut))]
    let mut payload = json!({
        "days": days,
        "agents_not_measured": [
            "grok: keeps no token counts on this computer (only a general log)"
        ],
        "note": "dates in UTC; counts only, no prompt or answer text is kept; api_price_usd is what the priced requests would cost at list API prices, not what a subscription pays, and cost_cache_read, cost_cache_write, cost_input and cost_output split it by bucket; unpriced_requests are of models without a price yet",
        "prices": PRICES,
        "price_source": {
            "name": "LiteLLM",
            "url": LITELLM_SITE,
            "synced_at": litellm_synced_at,
            "bundled_at": bundled_synced_at,
            "overrides_date": PRICES,
        },
        "totals": totals,
        "by_day": list(&by[0], "date"),
        "by_day_agent": day_agent_list,
        "by_agent": list(&by[1], "agent"),
        "by_model": list(&by[2], "model"),
        "by_activity": list(&by_activity, "activity"),
        "unpriced_models": unpriced,
        "limits": limits(&index, time::OffsetDateTime::now_utc().unix_timestamp()),
        "measured_savings": measured_savings_in(state, &first),
        "read": {"files": files, "new_bytes": new_bytes, "ms": started.elapsed().as_millis()},
    });
    #[cfg(feature = "memory")]
    {
        payload["fix_recall_helpfulness"] = crate::fix_help::report(state, &first);
    }
    Ok((payload, dirty))
}

/// The newest limit per agent and window across all files, for windows that have not reset yet (a past reset means the
/// share used is no longer known). Read from local session files only; no account endpoint is called.
fn limits(index: &Index, now: i64) -> Value {
    let mut newest: BTreeMap<&str, Limit> = BTreeMap::new();
    for (k, l) in index.files.values().flat_map(|st| &st.limits) {
        let e = newest.entry(k).or_insert(*l);
        if l.seen >= e.seen {
            *e = *l;
        }
    }
    let current: Vec<Value> = newest
        .into_iter()
        .filter(|(_, l)| l.resets_at > now)
        .map(|(k, l)| {
            let (agent, window) = k.split_once('|').unwrap_or((k, ""));
            json!({"agent": agent, "window": window, "used_percent": l.used_percent, "resets_at": l.resets_at,
                   "resets_in_minutes": (l.resets_at - now + 59) / 60, "seen_at": l.seen})
        })
        .collect();
    json!({"current": current,
           "note": "from the agents' session files only: Codex writes the share used on every turn; Claude Code writes a limit only when one is hit (100 %), so it shows here only until that limit resets; times in Unix seconds"})
}

fn measured_savings_in(state: &Path, first: &str) -> Value {
    let not_measured = json!([
        "behaviour skills: a saving exists only against a benchmark without them, so it is an estimate, not shown here"
    ]);
    let ledger = lean_ledger(state, first);
    json!({
        "source": "Footnote Lean (usage/lean.jsonl: shell output filters and trimmed search results)",
        "note": "bytes measured directly before and after filtering; tokens estimated as bytes / 4; not priced, because trimmed output would also have been re-read at cache rates on later turns",
        "shell": ledger["shell"],
        "footnote": ledger["footnote"],
        "total_saved_bytes": ledger["total_saved_bytes"],
        "total_saved_tokens_estimate": ledger["total_saved_tokens_estimate"],
        "not_measured": not_measured,
    })
}

/// `footnote gain [--days N] [--attrib] [--missed]`: Footnote Lean savings ledger (shell output filters, handle
/// re-retrieval miss rate, trimmed MCP search results), optional token/cache-bucket attribution, and uncovered
/// shell command discovery (#351, #381).
pub fn gain(days: u16, attrib: bool, missed: bool) -> Result<Value> {
    let state = crate::state::state_dir()?;
    let first = (time::OffsetDateTime::now_utc().date()
        - time::Duration::days(i64::from(days) - 1))
    .to_string();
    let ledger = lean_ledger(&state, &first);
    let mut out = json!({
        "days": days,
        "from": first,
        "source": "Footnote Lean (usage/lean.jsonl)",
        "shell": ledger["shell"],
        "footnote": ledger["footnote"],
        "hook_decisions": hook_decisions(&state, &first),
        "total_saved_bytes": ledger["total_saved_bytes"],
        "total_saved_tokens_estimate": ledger["total_saved_tokens_estimate"],
    });
    if attrib {
        let u = usage(days)?;
        let t = &u["totals"];
        let input = t["input"].as_u64().unwrap_or(0);
        let cache_read = t["cache_read"].as_u64().unwrap_or(0);
        let cache_write =
            t["cache_write_5m"].as_u64().unwrap_or(0) + t["cache_write_1h"].as_u64().unwrap_or(0);
        let prompt_total = input + cache_read + cache_write;
        let cache_hit_share = if prompt_total > 0 {
            ((cache_read as f64 / prompt_total as f64) * 1000.0).round() / 1000.0
        } else {
            0.0
        };
        out["attribution"] = json!({
            "prices": u["prices"],
            "totals": u["totals"],
            "cache_hit_share": cache_hit_share,
            "by_agent": u["by_agent"],
            "by_model": u["by_model"],
            "by_day": u["by_day"],
        });
    }
    if missed {
        out["missed"] = missed_commands(days, &first);
    }
    Ok(out)
}

#[derive(Default)]
struct HookTotals {
    rewrites: u64,
    passes: u64,
    errors: u64,
    pass_reasons: BTreeMap<String, u64>,
}

fn hook_decisions(state: &Path, first: &str) -> Value {
    let path = state.join("usage").join(crate::run::LEAN_HOOK_LOG);
    let mut by_agent: BTreeMap<String, HookTotals> = BTreeMap::new();
    let mut by_reason = BTreeMap::new();
    for path in [path.with_extension("jsonl.old"), path] {
        let Ok(log) = std::fs::read_to_string(path) else {
            continue;
        };
        for row in log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        {
            if !ledger_date(&row).is_some_and(|day| day.as_str() >= first) {
                continue;
            }
            let Some(agent) = row["agent"].as_str() else {
                continue;
            };
            let total = by_agent.entry(agent.into()).or_default();
            match row["decision"].as_str() {
                Some("rewrite") => total.rewrites += 1,
                Some("pass") => {
                    total.passes += 1;
                    if let Some(reason) = row["reason"].as_str() {
                        *total.pass_reasons.entry(reason.into()).or_default() += 1;
                        *by_reason.entry(reason.to_owned()).or_insert(0u64) += 1;
                    }
                }
                Some("error") => total.errors += 1,
                _ => {}
            }
        }
    }
    let agents: BTreeMap<_, _> = by_agent
        .into_iter()
        .map(|(agent, v)| {
            let calls = v.rewrites + v.passes + v.errors;
            (
                agent,
                json!({
                    "calls": calls, "rewrites": v.rewrites, "passes": v.passes, "errors": v.errors,
                    "rewrite_rate": if calls == 0 { 0.0 } else { v.rewrites as f64 / calls as f64 },
                    "pass_reasons": v.pass_reasons,
                }),
            )
        })
        .collect();
    let mut ranked: Vec<_> = by_reason.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let reasons: Vec<_> = ranked
        .into_iter()
        .map(|(reason, calls)| {
            json!({
                "reason": reason, "calls": calls,
            })
        })
        .collect();
    json!({
        "source": "actual hook calls (usage/lean-hooks.jsonl)",
        "by_agent": agents,
        "top_pass_reasons": reasons,
    })
}

fn ledger_date(row: &Value) -> Option<String> {
    row["t"]
        .as_i64()
        .and_then(|ms| time::OffsetDateTime::from_unix_timestamp(ms / 1000).ok())
        .map(|t| t.date().to_string())
}

#[derive(Default)]
struct MissedAgg {
    calls: u64,
    raw_bytes: u64,
    max_bytes: u64,
}

#[derive(Default)]
struct MissedTotals {
    covered: u64,
    uncovered: u64,
    bytes: u64,
}

/// Sanitize a raw shell invocation into a safe command prefix (binary or `binary subcommand`) with zero
/// arguments, paths, flags, URLs, or payloads retained (#381).
/// Coverage uses the hook's rewrite check on the entire call.
fn classify_shell_prefix(raw_cmd: &str, agent: &str, tool: &str) -> Option<(String, bool)> {
    const SUBCOMMAND_BINS: &[&str] = &[
        "git",
        "cargo",
        "gh",
        "npm",
        "pnpm",
        "yarn",
        "bun",
        "docker",
        "kubectl",
        "az",
        "aws",
        "gcloud",
        "wrangler",
        "cf",
        "uv",
        "pip",
        "python",
        "python3",
        "py",
        "go",
        "rustup",
        "footnote",
        "npx",
        "pnpx",
        "bunx",
        "dotnet",
        "helm",
        "terraform",
        "make",
        "just",
    ];
    // Split on top-level command separators to skip leading `cd <dir>` or env-var assignments.
    let mut chosen: Option<Vec<String>> = None;
    for seg in raw_cmd.split([';', '\n']) {
        for part in seg.split("&&") {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            // Take the left-hand side of any pipe; tokenize whitespace safely without storing arg values.
            let before_pipe = trimmed.split('|').next().unwrap_or(trimmed).trim();
            let tokens: Vec<String> = before_pipe
                .split_whitespace()
                .map(|t| t.trim_matches(|c| c == '"' || c == '\''))
                .filter(|t| !t.is_empty())
                .map(String::from)
                .collect();
            let mut idx = 0;
            // Skip POSIX `KEY=VAL`, PowerShell `$env:KEY = ...`, or `env` prefixes.
            while idx < tokens.len() {
                let tok = &tokens[idx];
                if tok.starts_with("$env:")
                    || (tok.contains('=') && !tok.starts_with('-'))
                    || tok == "env"
                    || tok == "sudo"
                    || tok == "time"
                {
                    // If PowerShell `$env:FOO = 'bar'`, also skip `=` and its value.
                    if tok.starts_with("$env:")
                        && tokens.get(idx + 1).is_some_and(|s| s == "=")
                        && idx + 2 < tokens.len()
                    {
                        idx += 3;
                    } else {
                        idx += 1;
                    }
                    continue;
                }
                break;
            }
            if idx >= tokens.len() {
                continue;
            }
            let slice = &tokens[idx..];
            let bin = Path::new(&slice[0])
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&slice[0])
                .to_ascii_lowercase();
            if matches!(
                bin.as_str(),
                "cd" | "pushd" | "set-location" | "export" | "set"
            ) {
                continue;
            }
            chosen = Some(slice.to_vec());
            break;
        }
        if chosen.is_some() {
            break;
        }
    }

    let words = chosen?;
    let raw_bin = words.first()?;
    let bin = Path::new(raw_bin)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(raw_bin.as_str())
        .to_ascii_lowercase();
    if bin.is_empty()
        || bin.len() > 32
        || matches!(
            bin.as_str(),
            "const" | "let" | "var" | "await" | "async" | "function" | "import" | "class" | "try"
        )
        || !bin
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }

    let covered = crate::run::would_rewrite(raw_cmd, agent, tool);

    let sub = if SUBCOMMAND_BINS.contains(&bin.as_str()) {
        words
            .iter()
            .skip(1)
            .find(|w| !w.starts_with('-'))
            .map(|w| w.to_ascii_lowercase())
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 24
                    && s.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                    })
            })
    } else {
        None
    };

    let prefix = match sub {
        Some(s) => format!("{bin} {s}"),
        None => bin,
    };
    Some((prefix, covered))
}

fn missed_commands(days: u16, first: &str) -> Value {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(
            (u64::from(days) + 2) * 86_400,
        ))
        .unwrap_or(std::time::UNIX_EPOCH);

    let mut files_scanned = 0u64;
    let mut by_agent: BTreeMap<&str, MissedTotals> = BTreeMap::new();
    let mut agg: HashMap<String, MissedAgg> = HashMap::new();

    for (agent, dir, _) in sources() {
        if !matches!(agent, "claude-code" | "codex" | "antigravity") {
            continue;
        }
        for file in sessions(agent, &dir) {
            if let Ok(meta) = std::fs::metadata(&file)
                && let Ok(mtime) = meta.modified()
                && mtime < cutoff
            {
                continue;
            }
            files_scanned += 1;
            scan_missed_file(
                agent,
                &file,
                first,
                by_agent.entry(agent).or_default(),
                &mut agg,
            );
        }
    }

    let mut ranked: Vec<(String, MissedAgg)> = agg.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.raw_bytes
            .cmp(&a.1.raw_bytes)
            .then_with(|| b.1.calls.cmp(&a.1.calls))
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked.truncate(20);

    let top_uncovered: Vec<Value> = ranked
        .into_iter()
        .map(|(prefix, m)| {
            json!({
                "prefix": prefix,
                "calls": m.calls,
                "raw_bytes": m.raw_bytes,
                "est_tokens": m.raw_bytes / 4,
                "avg_bytes": m.raw_bytes.checked_div(m.calls).unwrap_or(0),
                "max_bytes": m.max_bytes,
            })
        })
        .collect();

    let covered_calls = by_agent.values().map(|v| v.covered).sum::<u64>();
    let uncovered_calls = by_agent.values().map(|v| v.uncovered).sum::<u64>();
    let uncovered_bytes = by_agent.values().map(|v| v.bytes).sum::<u64>();
    let agents: BTreeMap<_, _> = by_agent
        .into_iter()
        .map(|(agent, v)| {
            (
                agent,
                json!({
                    "total_shell_calls": v.covered + v.uncovered,
                    "covered_calls": v.covered,
                    "uncovered_calls": v.uncovered,
                    "uncovered_bytes": v.bytes,
                }),
            )
        })
        .collect();
    json!({
        "days": days,
        "from": first,
        "files_scanned": files_scanned,
        "total_shell_calls": covered_calls + uncovered_calls,
        "covered_calls": covered_calls,
        "uncovered_calls": uncovered_calls,
        "uncovered_bytes": uncovered_bytes,
        "uncovered_tokens_estimate": uncovered_bytes / 4,
        "by_agent": agents,
        "note": "estimates from completed transcript calls checked by the current hook rules; use hook_decisions for actual rewrites",
        "top_uncovered": top_uncovered,
    })
}

fn scan_missed_file(
    agent: &str,
    path: &Path,
    first: &str,
    totals: &mut MissedTotals,
    agg: &mut HashMap<String, MissedAgg>,
) {
    let data = if path.extension().is_some_and(|x| x == "zstd") {
        let Ok(f) = std::fs::File::open(path) else {
            return;
        };
        let Ok(d) = read_zstd_session(f, MAX_ZSTD_SESSION_BYTES) else {
            return;
        };
        d
    } else {
        let Ok(d) = std::fs::read(path) else {
            return;
        };
        d
    };

    // Map tool call id -> (prefix, covered, in_date_range)
    let mut pending: HashMap<String, (String, bool, bool)> = HashMap::new();
    let mut last_date = String::new();

    for line in data.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let has_hint = match agent {
            "claude-code" => has(line, b"\"tool_use\"") || has(line, b"\"tool_result\""),
            "codex" => {
                has(line, b"\"function_call\"")
                    || has(line, b"\"function_call_output\"")
                    || has(line, b"\"custom_tool_call\"")
                    || has(line, b"\"custom_tool_call_output\"")
            }
            "antigravity" => {
                has(line, b"\"tool_calls\"") || (!pending.is_empty() && has(line, b"\"GENERIC\""))
            }
            _ => false,
        };
        if !has_hint {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if let Some(d) = v
            .get("timestamp")
            .or_else(|| v.get("created_at"))
            .and_then(Value::as_str)
            .and_then(|ts| ts.get(..10))
        {
            last_date.clear();
            last_date.push_str(d);
        }
        let in_range = last_date.is_empty() || last_date.as_str() >= first;

        match agent {
            "claude-code" => {
                let Some(items) = v["message"]["content"].as_array() else {
                    continue;
                };
                for item in items {
                    match item["type"].as_str().unwrap_or("") {
                        "tool_use" => {
                            let name = item["name"].as_str().unwrap_or("");
                            if !matches!(
                                name.to_ascii_lowercase().as_str(),
                                "bash" | "powershell" | "shell" | "run_command" | "terminal"
                            ) {
                                continue;
                            }
                            let Some(id) = item["id"].as_str() else {
                                continue;
                            };
                            let Some(cmd) = item["input"]["command"]
                                .as_str()
                                .or_else(|| item["input"]["CommandLine"].as_str())
                            else {
                                continue;
                            };
                            if let Some((prefix, covered)) = classify_shell_prefix(cmd, agent, name)
                            {
                                pending.insert(id.to_string(), (prefix, covered, in_range));
                            }
                        }
                        "tool_result" => {
                            let Some(id) = item["tool_use_id"].as_str() else {
                                continue;
                            };
                            let Some((prefix, covered, ok_date)) = pending.remove(id) else {
                                continue;
                            };
                            if !ok_date {
                                continue;
                            }
                            let bytes = tool_result_bytes(&item["content"]);
                            record_missed(prefix, covered, bytes, totals, agg);
                        }
                        _ => {}
                    }
                }
            }
            "codex" => {
                let payload = &v["payload"];
                match payload["type"].as_str().unwrap_or("") {
                    "function_call" | "custom_tool_call" => {
                        let name = payload["name"].as_str().unwrap_or("");
                        if !matches!(
                            name.to_ascii_lowercase().as_str(),
                            "exec"
                                | "exec_command"
                                | "shell"
                                | "shell_command"
                                | "bash"
                                | "run_command"
                        ) {
                            continue;
                        }
                        let Some(id) = payload["call_id"].as_str() else {
                            continue;
                        };
                        let raw_args = payload.get("arguments").or_else(|| payload.get("input"));
                        if let Some(cmd) = extract_codex_cmd(raw_args)
                            && let Some((prefix, covered)) =
                                classify_shell_prefix(&cmd, agent, name)
                        {
                            pending.insert(id.to_string(), (prefix, covered, in_range));
                        }
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        let Some(id) = payload["call_id"].as_str() else {
                            continue;
                        };
                        let Some((prefix, covered, ok_date)) = pending.remove(id) else {
                            continue;
                        };
                        if !ok_date {
                            continue;
                        }
                        let bytes = tool_result_bytes(&payload["output"]);
                        record_missed(prefix, covered, bytes, totals, agg);
                    }
                    _ => {}
                }
            }
            "antigravity" => match v["type"].as_str().unwrap_or("") {
                "PLANNER_RESPONSE" => {
                    let Some(step_idx) = v["step_index"].as_u64() else {
                        continue;
                    };
                    let Some(calls) = v["tool_calls"].as_array() else {
                        continue;
                    };
                    for (i, tc) in calls.iter().enumerate() {
                        let name = tc["name"].as_str().unwrap_or("");
                        if !matches!(
                            name.to_ascii_lowercase().as_str(),
                            "run_command" | "run_shell_command" | "bash" | "shell"
                        ) {
                            continue;
                        }
                        let Some(raw_cmd) = tc["args"]["CommandLine"]
                            .as_str()
                            .or_else(|| tc["args"]["command"].as_str())
                        else {
                            continue;
                        };
                        // Antigravity transcript args encode string values as JSON string literals (`"\"git status\""`).
                        let decoded = serde_json::from_str::<String>(raw_cmd)
                            .unwrap_or_else(|_| raw_cmd.to_string());
                        if let Some((prefix, covered)) =
                            classify_shell_prefix(&decoded, agent, name)
                        {
                            let result_step = step_idx.saturating_add(1).saturating_add(i as u64);
                            pending.insert(result_step.to_string(), (prefix, covered, in_range));
                        }
                    }
                }
                "GENERIC" => {
                    let Some(step_idx) = v["step_index"].as_u64() else {
                        continue;
                    };
                    let Some((prefix, covered, ok_date)) = pending.remove(&step_idx.to_string())
                    else {
                        continue;
                    };
                    if !ok_date {
                        continue;
                    }
                    let bytes = tool_result_bytes(&v["content"]);
                    record_missed(prefix, covered, bytes, totals, agg);
                }
                _ => {}
            },
            _ => {}
        }
    }
}

fn tool_result_bytes(v: &Value) -> u64 {
    match v {
        Value::String(s) => s.len() as u64,
        Value::Array(items) => items
            .iter()
            .map(|it| {
                it.get("text")
                    .and_then(Value::as_str)
                    .map_or(0, |s| s.len() as u64)
            })
            .sum(),
        _ => 0,
    }
}

fn extract_codex_cmd(raw: Option<&Value>) -> Option<String> {
    let v = raw?;
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.starts_with('{')
            && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
        {
            return extract_codex_cmd(Some(&parsed));
        }
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(obj) = v.as_object() {
        for key in ["cmd", "command", "CommandLine"] {
            if let Some(val) = obj.get(key) {
                if let Some(s) = val.as_str() {
                    return Some(s.to_string());
                }
                if let Some(arr) = val.as_array() {
                    let joined: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                    if !joined.is_empty() {
                        return Some(joined.join(" "));
                    }
                }
            }
        }
    }
    None
}

fn record_missed(
    prefix: String,
    covered: bool,
    bytes: u64,
    totals: &mut MissedTotals,
    agg: &mut HashMap<String, MissedAgg>,
) {
    if covered {
        totals.covered += 1;
        return;
    }
    totals.uncovered += 1;
    totals.bytes += bytes;
    let e = agg.entry(prefix).or_default();
    e.calls += 1;
    e.raw_bytes += bytes;
    if bytes > e.max_bytes {
        e.max_bytes = bytes;
    }
}

fn lean_ledger(state: &Path, first: &str) -> Value {
    let dir = state.join("usage");
    let mut lines = Vec::new();
    for file in ["lean.jsonl.old", "lean.jsonl"] {
        if let Ok(text) = std::fs::read_to_string(dir.join(file)) {
            lines.extend(text.lines().map(String::from));
        }
    }
    lean_ledger_from_lines(&lines, first)
}

fn lean_ledger_from_lines(lines: &[String], first: &str) -> Value {
    // MCP search trimming: date -> (calls, before, after)
    let mut mcp_by_day: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    // Shell (`footnote run`): date -> (commands, before, after, stored, retrieved)
    let mut sh_by_day: BTreeMap<String, (u64, u64, u64, u64, u64)> = BTreeMap::new();
    // Shell per command family: family -> (commands, before, after)
    let mut sh_by_family: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();

    for raw in lines {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let date = ledger_date(&v);
        let Some(date) = date.filter(|d| d.as_str() >= first) else {
            continue;
        };
        match v["tool"].as_str().unwrap_or("") {
            "run" => {
                let before = v["before"].as_u64().unwrap_or(0);
                let after = v["after"].as_u64().unwrap_or(0);
                let stored = u64::from(v["stored"].as_bool().unwrap_or(false));
                let e = sh_by_day.entry(date).or_default();
                e.0 += 1;
                e.1 += before;
                e.2 += after;
                e.3 += stored;
                let fam = v["family"].as_str().unwrap_or("generic").to_string();
                let f = sh_by_family.entry(fam).or_default();
                f.0 += 1;
                f.1 += before;
                f.2 += after;
            }
            "output" => {
                if v["miss"].as_bool().unwrap_or(true) {
                    let e = sh_by_day.entry(date).or_default();
                    e.4 += 1;
                }
            }
            _ => {
                let e = mcp_by_day.entry(date).or_default();
                e.0 += 1;
                e.1 += v["before"].as_u64().unwrap_or(0);
                e.2 += v["after"].as_u64().unwrap_or(0);
            }
        }
    }

    let (sh_cmds, sh_before, sh_after, sh_stored, sh_retrieved) = sh_by_day
        .values()
        .fold((0u64, 0u64, 0u64, 0u64, 0u64), |a, d| {
            (a.0 + d.0, a.1 + d.1, a.2 + d.2, a.3 + d.3, a.4 + d.4)
        });
    let sh_saved = sh_before.saturating_sub(sh_after);
    let sh_share = if sh_before > 0 {
        ((sh_saved as f64 / sh_before as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    };
    let miss_rate = if sh_stored > 0 {
        ((sh_retrieved as f64 / sh_stored as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    };

    let (mcp_calls, mcp_before, mcp_after) = mcp_by_day
        .values()
        .fold((0u64, 0u64, 0u64), |a, d| (a.0 + d.0, a.1 + d.1, a.2 + d.2));
    let mcp_saved = mcp_before.saturating_sub(mcp_after);
    let total_saved = sh_saved + mcp_saved;

    let by_family: Vec<Value> = sh_by_family
        .into_iter()
        .map(|(family, (commands, before, after))| {
            let saved = before.saturating_sub(after);
            let share = if before > 0 {
                ((saved as f64 / before as f64) * 1000.0).round() / 1000.0
            } else {
                0.0
            };
            json!({
                "family": family,
                "commands": commands,
                "before_bytes": before,
                "after_bytes": after,
                "saved_bytes": saved,
                "saved_tokens_estimate": saved / 4,
                "saved_share": share,
            })
        })
        .collect();

    let shell_days: Vec<Value> = sh_by_day
        .into_iter()
        .map(|(d, (commands, before, after, stored, retrieved))| {
            json!({
                "date": d,
                "commands": commands,
                "before_bytes": before,
                "after_bytes": after,
                "saved_bytes": before.saturating_sub(after),
                "handles_stored": stored,
                "handles_retrieved": retrieved,
            })
        })
        .collect();

    let mcp_days: Vec<Value> = mcp_by_day
        .into_iter()
        .map(|(d, (c, b, a))| json!({"date": d, "calls": c, "before_bytes": b, "after_bytes": a}))
        .collect();

    json!({
        "shell": {
            "source": "Footnote Lean shell output filters (`footnote run`, usage/lean.jsonl)",
            "commands": sh_cmds,
            "before_bytes": sh_before,
            "after_bytes": sh_after,
            "saved_bytes": sh_saved,
            "saved_tokens_estimate": sh_saved / 4,
            "saved_share": sh_share,
            "handles_stored": sh_stored,
            "handles_retrieved": sh_retrieved,
            "miss_rate": miss_rate,
            "by_family": by_family,
            "by_day": shell_days,
        },
        "footnote": {
            "source": "Footnote's lean search results, measured on each agent call (usage.lean_log)",
            "calls": mcp_calls,
            "before_bytes": mcp_before,
            "after_bytes": mcp_after,
            "saved_bytes": mcp_saved,
            "saved_tokens_estimate": mcp_saved / 4,
            "by_day": mcp_days,
        },
        "total_saved_bytes": total_saved,
        "total_saved_tokens_estimate": total_saved / 4,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_sessions_respect_the_decoded_size_limit() {
        let input = b"one synthetic session record";
        let compressed = zstd::encode_all(input.as_slice(), 0).unwrap();
        let len = input.len() as u64;
        assert!(read_zstd_session(compressed.as_slice(), len - 1).is_err());
        assert_eq!(
            read_zstd_session(compressed.as_slice(), len).unwrap(),
            input
        );
    }

    #[test]
    fn compressed_sessions_count_the_same_records_as_plain_sessions() {
        let input = concat!(
            r#"{"type":"assistant/message","time":1792964444792,"data":{"message":{"source":{"model":"deepseek-flash"}},"usage":{"inputTokens":15,"outputTokens":4}}}"#,
            "\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("session.jsonl");
        let compressed = dir.path().join("session.jsonl.zstd");
        std::fs::write(&plain, input).unwrap();
        std::fs::write(&compressed, zstd::encode_all(input.as_bytes(), 0).unwrap()).unwrap();

        let summarize = |path: &Path| {
            let mut state = FileState::default();
            read_file(path, "deepseek-harness", dsh_line, &mut state).unwrap();
            assert_eq!(state.rows.len(), 1);
            serde_json::to_value(state.rows).unwrap()
        };
        assert_eq!(summarize(&compressed), summarize(&plain));
    }

    /// Every shape `claude_line` may meet, valid or not: the typed reader with its `Value` fallback must give what the
    /// `Value` reader alone gives (#253).
    #[test]
    fn claude_typed_reader_matches_the_value_reader_on_odd_lines() {
        let ok = |extra: &str| {
            format!(
                r#"{{"type":"assistant","requestId":"r1","timestamp":"2026-11-02T10:00:00Z","message":{{"id":"m1","model":"claude-opus-4-5","content":[{{"type":"text","text":"héllo \"usage\" ✓ 😀 é ✓"}}],"usage":{{"input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":7,"cache_read_input_tokens":3{extra}}}}}}}"#
            )
        };
        let lines = [
            ok(r#","cache_creation":{"ephemeral_1h_input_tokens":4}"#),
            ok(""),
            ok(r#","cache_creation":null"#),
            ok(r#","cache_creation":{"ephemeral_1h_input_tokens":"4"}"#),
            ok(r#","input_tokens":99"#), // repeated key: the last one wins
            ok(r#","unknown":{"a":[1,{"b":null}]}"#),
            r#"{"type":"assistant","requestId":5,"timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"claude-opus-4-5","usage":{"input_tokens":-1,"output_tokens":2.5,"cache_read_input_tokens":"9"}}}"#.into(),
            r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"claude-opus-4-5","usage":null}}"#.into(),
            r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"claude-opus-4-5","usage":[]}}"#.into(),
            r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"claude-opus-4-5"}}"#.into(),
            r#"{"type":"assistant","message":{"id":"m","model":"claude-opus-4-5","usage":{"input_tokens":1}}}"#.into(),
            r#"{"type":"assistant","timestamp":"2026-11-02","message":{"id":"m","model":"claude-opus-4-5","usage":{"input_tokens":1}}}"#.into(),
            r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"<synthetic>","usage":{"input_tokens":1}}}"#.into(),
            r#"{"type":"user","timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"claude-opus-4-5","usage":{"input_tokens":1}}}"#.into(),
            r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":{"id":7,"model":"claude-opus-4-5","usage":{"input_tokens":1}}}"#.into(),
            r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":"usage"}"#.into(),
            r#"["usage"]"#.into(),
            r#"{"type":"assistant","message":{"usage":{"input_tokens":1"#.into(), // cut off
            r#"not json "usage""#.into(),
            String::new(),
        ];
        let summarize = |r: Option<(String, String, Tokens)>| {
            r.map(|(d, m, t)| (d, m, serde_json::to_value(t).unwrap()))
        };
        for line in &lines {
            let (mut a, mut b) = (FileState::default(), FileState::default());
            let got = summarize(claude_line(line.as_bytes(), &mut a));
            // The reference: the `Value` reader alone, through the same bookkeeping.
            let want = claude_reply_value(line.as_bytes()).and_then(|r| {
                if b.recent.contains(&r.key) {
                    return None;
                }
                b.recent.push_back(r.key);
                let ts = r.timestamp?;
                Some((
                    ts.get(..10)?.to_string(),
                    r.model.clone(),
                    request(&r.model, r.tokens),
                ))
            });
            assert_eq!(got, summarize(want), "line: {line}");
            assert_eq!(a.recent, b.recent, "line: {line}");
        }
        // Spot values, so the table above cannot pass by both sides being None.
        let mut st = FileState::default();
        let (d, m, t) = claude_line(lines[0].as_bytes(), &mut st).unwrap();
        assert_eq!((d.as_str(), m.as_str()), ("2026-11-02", "claude-opus-4-5"));
        assert_eq!(
            (
                t.input,
                t.output,
                t.cache_read,
                t.cache_write_1h,
                t.cache_write_5m
            ),
            (10, 5, 3, 4, 3)
        );
        assert!(
            claude_line(lines[0].as_bytes(), &mut st).is_none(),
            "same message and request id"
        );
    }

    #[test]
    fn claude_rate_limit_lines_record_the_limit_and_no_tokens() {
        let line = br#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","apiErrorParams":{"rate_limit_info":{"rateLimitType":"five_hour","resetsAt":1793000000}},"message":{"usage":{"input_tokens":1}}}"#;
        let mut st = FileState::default();
        assert!(claude_line(line, &mut st).is_none());
        assert_eq!(st.limits.len(), 1);
    }

    #[test]
    fn deepseek_harness_replies_are_counted_with_their_cache_reads_apart() {
        let line = br#"{"type":"assistant/message","time":1792964444792,"data":{"message":{"source":{"model":"deepseek-flash"}},"usage":{"cacheReadTokens":8576,"cacheWriteTokens":0,"inputTokens":4081,"outputTokens":136,"totalTokens":12793}}}"#;
        let (date, model, t) = dsh_line(line, &mut FileState::default()).unwrap();
        assert_eq!(
            (date.as_str(), model.as_str()),
            ("2026-10-25", "deepseek-flash")
        );
        assert_eq!(
            (
                t.input,
                t.output,
                t.cache_read,
                t.requests,
                t.unpriced_requests
            ),
            (4081, 136, 8576, 1, 0)
        );
        let approx = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(approx(t.cost_input, 4081.0 * 0.30 / 1e6));
        assert!(approx(t.cost_cache_read, 8576.0 * 0.006 / 1e6));
        assert!(approx(t.cost_output, 136.0 * 1.20 / 1e6));
        assert!(approx(
            t.api_price_usd,
            (4081.0 * 0.30 + 8576.0 * 0.006 + 136.0 * 1.20) / 1e6
        ));
        let user =
            br#"{"type":"user/message","time":1792964444792,"data":{"usage":{"inputTokens":1}}}"#;
        assert!(dsh_line(user, &mut FileState::default()).is_none());
    }

    #[test]
    fn antigravity_planner_responses_are_counted_with_cache_reads_apart() {
        let line = br#"{"step_index":9,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-21T10:52:29Z","model":"gemini-4-neon-medium","input_tokens":10000,"cache_read_tokens":40000,"output_tokens":500}"#;
        let (date, model, t) = antigravity_line(line, &mut FileState::default()).unwrap();
        assert_eq!(
            (date.as_str(), model.as_str()),
            ("2026-11-21", "gemini-4-neon-medium")
        );
        assert_eq!(
            (
                t.input,
                t.output,
                t.cache_read,
                t.requests,
                t.unpriced_requests
            ),
            (10_000, 500, 40_000, 1, 0)
        );
        let approx = |a: f64, b: f64| (a - b).abs() < 1e-9;
        // gemini-4-neon: $3.00 input, $0.15 cache read, $15.00 output per million.
        assert!(approx(t.cost_input, 10_000.0 * 3.00 / 1e6));
        assert!(approx(t.cost_cache_read, 40_000.0 * 0.15 / 1e6));
        assert!(approx(t.cost_output, 500.0 * 15.00 / 1e6));
        assert!(approx(
            t.api_price_usd,
            (10_000.0 * 3.00 + 40_000.0 * 0.15 + 500.0 * 15.00) / 1e6
        ));
        let user =
            br#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-21T10:52:13Z"}"#;
        assert!(antigravity_line(user, &mut FileState::default()).is_none());
    }

    #[test]
    fn limits_keep_the_newest_per_window_and_drop_reset_ones() {
        let mut st = FileState::default();
        let codex = |t: &str, used: f64| {
            format!(
                r#"{{"timestamp":"{t}","type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":{used},"window_minutes":300,"resets_at":2000}},"secondary":{{"used_percent":85.0,"window_minutes":10080,"resets_at":900}}}}}}}}"#
            )
        };
        // Newer line first: the older one must not overwrite it.
        assert!(codex_line(codex("1970-01-01T00:10:00Z", 8.0).as_bytes(), &mut st).is_none());
        assert!(codex_line(codex("1970-01-01T00:05:00Z", 3.0).as_bytes(), &mut st).is_none());
        let claude = br#"{"type":"assistant","timestamp":"1970-01-01T00:01:40Z","apiError":"usage_limit_reached","apiErrorParams":{"rate_limit_info":{"status":"rejected","resetsAt":1500,"rateLimitType":"five_hour"}}}"#;
        assert!(claude_line(claude, &mut st).is_none());
        let index = Index {
            files: BTreeMap::from([("a".into(), st)]),
            ..Default::default()
        };
        let current = limits(&index, 1000)["current"].as_array().unwrap().clone();
        // The weekly Codex window reset at 900, before now (1000): dropped.
        let got: Vec<_> = current
            .iter()
            .map(|l| {
                (
                    l["agent"].as_str().unwrap(),
                    l["window"].as_str().unwrap(),
                    l["used_percent"].as_f64().unwrap(),
                )
            })
            .collect();
        assert_eq!(got, [("claude-code", "5h", 100.0), ("codex", "5h", 8.0)]);
        assert_eq!(current[1]["resets_in_minutes"], 17);
    }

    #[test]
    fn lean_savings_separate_shell_mcp_and_track_retrieve_misses() {
        // 2026-11-10T00:00:00Z = 1794268800_000, 2026-11-16T12:00:00Z = 1794830400_000
        let lines = vec![
            json!({"t": 1_794_268_800_000_i64, "tool": "run", "family": "git", "before": 1000, "after": 200, "stored": true}).to_string(),
            json!({"t": 1_794_830_400_000_i64, "tool": "run", "family": "cargo-test", "before": 4000, "after": 800, "stored": true}).to_string(),
            json!({"t": 1_794_830_405_000_i64, "tool": "run", "family": "search", "before": 1000, "after": 800, "stored": true}).to_string(),
            json!({"t": 1_794_830_410_000_i64, "tool": "output", "handle": "h-abc", "miss": true, "before": 0, "after": 120}).to_string(),
            json!({"t": 1_794_830_420_000_i64, "tool": "footnote_recall", "before": 2000, "after": 1200}).to_string(),
        ];
        let r = lean_ledger_from_lines(&lines, "2026-11-16");
        assert_eq!(r["shell"]["commands"], 2);
        assert_eq!(r["shell"]["before_bytes"], 5000);
        assert_eq!(r["shell"]["after_bytes"], 1600);
        assert_eq!(r["shell"]["saved_bytes"], 3400);
        assert_eq!(r["shell"]["handles_stored"], 2);
        assert_eq!(r["shell"]["handles_retrieved"], 1);
        assert_eq!(r["shell"]["miss_rate"], 0.5);
        assert_eq!(r["footnote"]["calls"], 1);
        assert_eq!(r["footnote"]["saved_bytes"], 800);
        assert_eq!(r["total_saved_bytes"], 4200);
        assert_eq!(r["total_saved_tokens_estimate"], 1050);
    }

    #[test]
    fn prices_pick_the_longest_prefix_and_the_long_context_tier() {
        assert_eq!(price("claude-sonnet-5-5").unwrap().0, "claude-sonnet-5-5");
        assert_eq!(price("claude-sonnet-5").unwrap().0, "claude-sonnet-5");
        assert_eq!(
            price("claude-sonnet-4-5-20250929").unwrap().0,
            "claude-sonnet-4"
        );
        assert_eq!(
            price("gemini-pro-orchestrator-neon").unwrap().0,
            "gemini-pro-orchestrator-neon"
        );
        assert_eq!(
            price("gemini-flash-worker-agy").unwrap().0,
            "gemini-flash-worker-agy"
        );
        assert_eq!(
            price("gemini-pro-orchestrator").unwrap().0,
            "gemini-pro-orchestrator"
        );
        assert!(price("some-new-model").is_none());
        let t = |input| Tokens {
            input,
            output: 0,
            ..Default::default()
        };
        // Haiku 5.5: $0.10 per million up to 100k prompt tokens, $0.50 above.
        let usd = |m: &str, n| request(m, t(n)).api_price_usd;
        assert!((usd("claude-haiku-5-5", 100_000) - 0.01).abs() < 1e-9);
        assert!((usd("claude-haiku-5-5", 200_000) - 0.10).abs() < 1e-9);
        assert_eq!(request("some-new-model", t(1)).unpriced_requests, 1);

        let sample = Tokens {
            input: 100_000,
            cache_read: 400_000,
            output: 10_000,
            ..Default::default()
        };
        for (alias, base) in [
            ("gemini-pro-orchestrator-neon", "gemini-4-neon"),
            ("gemini-flash-worker-agy", "gemini-4-hydrogen"),
            ("gemini-pro-orchestrator", "gemini-4-argon"),
        ] {
            let got = request(alias, sample);
            let want = request(base, sample);
            assert_eq!(got.unpriced_requests, 0);
            assert!((got.api_price_usd - want.api_price_usd).abs() < 1e-9);
        }
    }

    #[test]
    fn fixed_overhead_is_the_first_prompt_and_its_share_of_cache_reads() {
        let line = |id: &str, read: u64, write: u64| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-11-19T10:00:00Z","requestId":"{id}","message":{{"id":"{id}","model":"claude-sonnet-5-5","usage":{{"input_tokens":5,"output_tokens":1,"cache_read_input_tokens":{read},"cache_creation_input_tokens":{write}}}}}}}"#
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("s.jsonl");
        // First prompt 1,000 (5 + 0 + 995); two later turns each re-read 1,000 and 1,100.
        std::fs::write(
            &f,
            [line("a", 0, 995), line("b", 1000, 100), line("c", 1100, 50)]
                .map(|l| l + "\n")
                .concat(),
        )
        .unwrap();
        let v = session(&f).unwrap();
        assert_eq!(v["fixed_overhead"]["first_prompt_tokens"], 1000);
        // 1000 x 2 later requests / 2100 cache reads.
        assert_eq!(v["fixed_overhead"]["share_of_cache_reads_at_least"], 0.952);
    }

    #[test]
    fn bundled_litellm_and_vertex_lookup_and_curated_priority() {
        let bundled = bundled_litellm().expect("bundled LiteLLM snapshot must parse");
        assert!(
            !bundled.models.is_empty(),
            "bundled snapshot must include models"
        );
        // `vertex_ai/gemini-3.6-flash` is resolved through vertex_ai/ prefix + effort stripping.
        let synthetic = LiteLlmCache {
            synced_at: "2026-11-25".into(),
            models: HashMap::from([(
                "vertex_ai/gemini-synthetic-test".into(),
                p(1.25, 1.25, 1.25, 0.125, 5.0),
            )]),
        };
        for m in [
            "vertex_ai/gemini-synthetic-test",
            "gemini-synthetic-test-xhigh",
            "gemini-synthetic-test-minimal",
        ] {
            let hit = litellm_price_lookup(&synthetic, m).expect("vertex_ai/ lookup hit");
            assert!((hit.input - 1.25).abs() < 1e-9);
        }
        assert!(litellm_price_lookup(bundled, "gemini-3.6-flash-high").is_some());

        // Bundled snapshot prices models absent from `TABLE` even without runtime sync.
        let bundled_hit = request(
            "gpt-4o",
            Tokens {
                input: 1_000_000,
                ..Default::default()
            },
        );
        assert_eq!(bundled_hit.unpriced_requests, 0);
        assert!(bundled_hit.api_price_usd > 0.0);

        // Curated `TABLE` overrides take priority over bundled LiteLLM rates.
        let argon = request(
            "gemini-pro-orchestrator",
            Tokens {
                input: 100_000,
                ..Default::default()
            },
        );
        assert_eq!(argon.unpriced_requests, 0);
        assert!((argon.cost_input - 0.40).abs() < 1e-9);
    }

    #[test]
    fn write_litellm_cache_handles_concurrent_writes_without_leaking_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let usage_dir = dir.path().join("usage");
        let path = usage_dir.join("litellm_prices.json");
        let workers: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut models = HashMap::new();
                    models.insert(format!("model-{i}"), p(1.0 + i as f64, 1.0, 1.0, 0.1, 2.0));
                    let cache = LiteLlmCache {
                        synced_at: "2026-11-27".into(),
                        models,
                    };
                    write_litellm_cache(&path, &cache).unwrap();
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let parsed: LiteLlmCache = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed.synced_at, "2026-11-27");
        assert_eq!(parsed.models.len(), 1);
        let entries: Vec<_> = std::fs::read_dir(&usage_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["litellm_prices.json".to_string()]);
    }

    #[test]
    fn read_file_skips_head_hash_when_mtime_and_size_match_and_detects_edits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.jsonl");
        let line1 = "{\"type\":\"assistant/message\",\"time\":1792964444792,\"data\":{\"message\":{\"source\":{\"model\":\"deepseek-flash\"}},\"usage\":{\"cacheReadTokens\":0,\"cacheWriteTokens\":0,\"inputTokens\":10,\"outputTokens\":5,\"totalTokens\":15}}}\n";
        std::fs::write(&file, line1).unwrap();

        let mut st = FileState::default();
        let (bytes1, changed1) =
            read_file_delta(&file, "deepseek-harness", dsh_line, &mut st).unwrap();
        assert_eq!(bytes1, line1.len() as u64);
        assert!(changed1);
        assert!(st.mtime_secs.is_some());

        // Mutate `st.head` without changing the file's mtime/len: if `head_hash` ran, it would detect
        // a mismatch, reset `st`, and re-read `line1`. Because mtime+len match, `read_file_delta` skips opening.
        let saved_head = st.head.clone();
        st.head = "deadbeef".into();
        let (bytes2, changed2) =
            read_file_delta(&file, "deepseek-harness", dsh_line, &mut st).unwrap();
        assert_eq!((bytes2, changed2), (0, false));
        assert_eq!(st.rows.values().map(|t| t.input).sum::<u64>(), 10);

        // Appending a line changes `len` -> falls back to `head_hash` and reads only the delta.
        st.head = saved_head;
        let line2 = "{\"type\":\"assistant/message\",\"time\":1792964445792,\"data\":{\"message\":{\"source\":{\"model\":\"deepseek-flash\"}},\"usage\":{\"cacheReadTokens\":0,\"cacheWriteTokens\":0,\"inputTokens\":20,\"outputTokens\":5,\"totalTokens\":25}}}\n";
        let mut combined = String::from(line1);
        combined.push_str(line2);
        std::fs::write(&file, &combined).unwrap();
        let (bytes3, changed3) =
            read_file_delta(&file, "deepseek-harness", dsh_line, &mut st).unwrap();
        assert_eq!(bytes3, line2.len() as u64);
        assert!(changed3);
        assert_eq!(st.rows.values().map(|t| t.input).sum::<u64>(), 30);

        // Rewriting the file header (with changed mtime/len or forced stale mtime) triggers `head_hash` reset.
        st.mtime_secs = Some(0);
        let rewritten = "{\"type\":\"assistant/message\",\"time\":1792964446792,\"data\":{\"message\":{\"source\":{\"model\":\"deepseek-flash\"}},\"usage\":{\"cacheReadTokens\":0,\"cacheWriteTokens\":0,\"inputTokens\":40,\"outputTokens\":5,\"totalTokens\":45}}}\n";
        std::fs::write(&file, rewritten).unwrap();
        let (bytes4, changed4) =
            read_file_delta(&file, "deepseek-harness", dsh_line, &mut st).unwrap();
        assert_eq!(bytes4, rewritten.len() as u64);
        assert!(changed4);
        assert_eq!(st.rows.values().map(|t| t.input).sum::<u64>(), 40);
    }

    #[test]
    fn usage_with_sources_parallelizes_delta_reads_and_skips_rewriting_unchanged_index() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let sessions_dir = dir.path().join("dsh_sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let today = time::OffsetDateTime::now_utc().date().to_string();
        let ts_ms = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
        let line = format!(
            "{{\"type\":\"assistant/message\",\"time\":{ts_ms},\"data\":{{\"message\":{{\"source\":{{\"model\":\"deepseek-flash\"}}}},\"usage\":{{\"cacheReadTokens\":0,\"cacheWriteTokens\":0,\"inputTokens\":100,\"outputTokens\":10,\"totalTokens\":110}}}}}}\n"
        );
        for i in 0..6 {
            std::fs::write(sessions_dir.join(format!("s{i}.jsonl")), &line).unwrap();
        }
        let srcs = vec![("deepseek-harness", sessions_dir.clone(), dsh_line as Parse)];

        // Cold run: reads all 6 files in parallel and writes `index.json`.
        let (first, wrote1) = usage_with_sources(&state, &srcs, 7).unwrap();
        assert!(wrote1);
        assert_eq!(first["read"]["files"], 6);
        assert_eq!(first["totals"]["input"], 600);
        let index_path = state.join("usage/index.json");
        assert!(index_path.is_file());
        let first_bytes = std::fs::read(&index_path).unwrap();

        // Warm no-op run: unchanged mtime+len skips opening files and `!dirty` skips rewriting `index.json`.
        let (second, wrote2) = usage_with_sources(&state, &srcs, 7).unwrap();
        assert!(
            !wrote2,
            "unchanged usage scan must skip rewriting index.json"
        );
        assert_eq!(second["read"]["files"], 6);
        assert_eq!(second["read"]["new_bytes"], 0);
        assert_eq!(second["totals"]["input"], 600);
        assert_eq!(second["by_day"][0]["date"], today);
        assert_eq!(std::fs::read(&index_path).unwrap(), first_bytes);

        // Removing one session file sets `dirty` (`removed > 0`) and rewrites `index.json`.
        std::fs::remove_file(sessions_dir.join("s5.jsonl")).unwrap();
        let (third, wrote3) = usage_with_sources(&state, &srcs, 7).unwrap();
        assert!(wrote3);
        assert_eq!(third["read"]["files"], 5);
        assert_eq!(third["totals"]["input"], 500);
    }

    #[test]
    fn activity_matching_semantics_boundaries_and_precedence() {
        let rules = ActivityRules::default();

        // Segment-bounded cwd matching: `wt` matches `D:\wt\foo`, NOT `D:\Projets\newt`.
        assert!(cwd_matches(r"D:\wt\foo", "wt"));
        assert!(!cwd_matches(r"D:\Projets\newt", "wt"));
        assert!(cwd_matches("/home/user/proj/reviews/pr-1", "proj/reviews"));
        assert!(!cwd_matches(
            "/home/user/myproj/reviews/pr-1",
            "proj/reviews"
        ));

        // Branch matching: prefix (`/` or `-`), prefix after `/`, exact segment, no substring false positives.
        assert!(branch_matches("feat/337-usage", "feat/"));
        assert!(branch_matches("johan/feat/337", "feat/"));
        assert!(!branch_matches("defeat/337", "feat/"));
        assert!(branch_matches("pr-42", "pr-"));
        assert!(branch_matches("team/pr-42", "pr-"));
        assert!(!branch_matches("apr-42", "pr-"));
        assert!(branch_matches("team/spike/perf", "spike"));
        assert!(!branch_matches("team/spiked/perf", "spike"));

        // Label matching: exact or tokenized on `[-_ /:]`, no substring false positives.
        assert!(label_matches("code-reviewer", "reviewer"));
        assert!(label_matches("code-review", "review"));
        assert!(label_matches("my_pr_review:strict", "pr-review"));
        assert!(!label_matches("preview", "review"));

        // Precedence: reviewing > experimenting > building > unclassified.
        let rev_over_exp_and_build = SessionMeta {
            cwd: Some(r"D:\wt\footnote".into()),
            branch: Some("exp/cache-test".into()),
            labels: vec!["code-reviewer".into()],
        };
        assert_eq!(rules.classify(&rev_over_exp_and_build), "reviewing");

        let exp_over_build = SessionMeta {
            cwd: Some(r"D:\wt\footnote".into()),
            branch: Some("feat/337".into()),
            labels: vec!["research".into()],
        };
        assert_eq!(rules.classify(&exp_over_build), "experimenting");

        let build_only = SessionMeta {
            cwd: Some(r"D:\wt\footnote".into()),
            branch: Some("main".into()),
            labels: vec!["subagent".into()],
        };
        assert_eq!(rules.classify(&build_only), "building");

        let unclassified = SessionMeta {
            cwd: Some(r"D:\Projets\newt".into()),
            branch: Some("main".into()),
            labels: vec!["subagent".into(), "preview".into()],
        };
        assert_eq!(rules.classify(&unclassified), "unclassified");

        // Label dedup and cap at MAX_META_LABELS.
        let mut meta = SessionMeta::default();
        meta.add_label("Review");
        meta.add_label("review");
        assert_eq!(meta.labels, vec!["Review"]);
        for i in 0..32 {
            meta.add_label(&format!("tag-{i}"));
        }
        assert_eq!(meta.labels.len(), MAX_META_LABELS);
    }

    #[test]
    fn by_activity_classifies_all_four_agents_and_matches_totals_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let claude_dir = dir.path().join("claude");
        let claude_sub = claude_dir.join("proj").join("subagents");
        let codex_dir = dir.path().join("codex");
        let agy_dir = dir.path().join("agy");
        let dsh_dir = dir.path().join("dsh");
        for d in [&claude_sub, &codex_dir, &agy_dir, &dsh_dir] {
            std::fs::create_dir_all(d).unwrap();
        }

        let now = time::OffsetDateTime::now_utc();
        let today = now.date().to_string();
        let today_iso = format!("{today}T10:00:00Z");
        let old_date = (now.date() - time::Duration::days(30)).to_string();
        let old_iso = format!("{old_date}T10:00:00Z");
        let today_ms = now.unix_timestamp() * 1000;

        // 1. Claude Code (subagent path + non-usage metadata line + building branch + reviewing label -> reviewing)
        let claude_rev = claude_sub.join("agent-rev.jsonl");
        std::fs::write(
            &claude_rev,
            format!(
                concat!(
                    "{{\"type\":\"system\",\"cwd\":\"D:\\\\wt\\\\footnote\",\"gitBranch\":\"feat/337\",\"agentType\":\"code-reviewer\"}}\n",
                    "{{\"type\":\"assistant\",\"timestamp\":\"{today_iso}\",\"requestId\":\"r1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":1000,\"output_tokens\":200,\"cache_read_input_tokens\":5000,\"cache_creation_input_tokens\":400,\"cache_creation\":{{\"ephemeral_1h_input_tokens\":100}}}}}}}}\n",
                    "{{\"type\":\"assistant\",\"timestamp\":\"{old_iso}\",\"requestId\":\"r-old\",\"message\":{{\"id\":\"m-old\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":9999,\"output_tokens\":999}}}}}}\n"
                ),
                today_iso = today_iso,
                old_iso = old_iso
            ),
        )
        .unwrap();

        // Check /subagents/ path recorded "subagent" label and `session()` reports `"reviewing"`.
        let mut st_sub = FileState::default();
        read_file(&claude_rev, "claude-code", claude_line, &mut st_sub).unwrap();
        assert!(st_sub.meta.labels.iter().any(|l| l == "subagent"));
        assert!(st_sub.meta.labels.iter().any(|l| l == "code-reviewer"));

        // 2. Codex (session_meta with experimenting branch & subagent source -> experimenting)
        std::fs::write(
            codex_dir.join("exp.jsonl"),
            format!(
                concat!(
                    "{{\"timestamp\":\"{today_iso}\",\"type\":\"session_meta\",\"payload\":{{\"cwd\":\"/work/repo\",\"git\":{{\"branch\":\"spike/perf-eval\"}},\"source\":{{\"subagent\":\"explore\"}}}}}}\n",
                    "{{\"timestamp\":\"{today_iso}\",\"type\":\"turn_context\",\"payload\":{{\"model\":\"gpt-6.1-sol\",\"cwd\":\"/work/repo\"}}}}\n",
                    "{{\"timestamp\":\"{today_iso}\",\"type\":\"token_usage_record\",\"payload\":{{\"usage\":{{\"input_tokens\":3000,\"cached_input_tokens\":1000,\"output_tokens\":300,\"cache_write_input_tokens\":50}}}}}}\n"
                ),
                today_iso = today_iso
            ),
        )
        .unwrap();

        // 3. Antigravity (SESSION_META with worktree cwd -> building)
        let agy_conv = agy_dir.join("conv-build");
        std::fs::create_dir_all(&agy_conv).unwrap();
        std::fs::write(
            agy_conv.join("transcript.jsonl"),
            format!(
                concat!(
                    "{{\"type\":\"SESSION_META\",\"workspace\":\"C:/Users/dev/worktrees/app\",\"git_branch\":\"feat/123\"}}\n",
                    "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{today_iso}\",\"model\":\"gemini-4-neon\",\"input_tokens\":2500,\"cache_read_tokens\":8000,\"output_tokens\":450}}\n"
                ),
                today_iso = today_iso
            ),
        )
        .unwrap();

        // 4. DeepSeek Harness (session/start with non-matching cwd `newt` and `main` -> unclassified, plus unpriced model)
        std::fs::write(
            dsh_dir.join("unclassified.jsonl"),
            format!(
                concat!(
                    "{{\"type\":\"session/start\",\"time\":{today_ms},\"data\":{{\"cwd\":\"D:\\\\Projets\\\\newt\",\"branch\":\"main\"}}}}\n",
                    "{{\"type\":\"assistant/message\",\"time\":{today_ms},\"data\":{{\"message\":{{\"source\":{{\"model\":\"unknown-custom-model\"}}}},\"usage\":{{\"inputTokens\":700,\"outputTokens\":80,\"cacheReadTokens\":200,\"cacheWriteTokens\":20}}}}}}\n"
                ),
                today_ms = today_ms
            ),
        )
        .unwrap();

        let srcs = vec![
            ("claude-code", claude_dir.clone(), claude_line as Parse),
            ("codex", codex_dir.clone(), codex_line as Parse),
            ("antigravity", agy_dir.clone(), antigravity_line as Parse),
            ("deepseek-harness", dsh_dir.clone(), dsh_line as Parse),
        ];

        let (payload, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
        assert!(wrote);

        let by_act = payload["by_activity"].as_array().unwrap();
        let mut by_name: HashMap<&str, &Value> = HashMap::new();
        for entry in by_act {
            by_name.insert(entry["activity"].as_str().unwrap(), entry);
        }
        assert_eq!(by_name.len(), 4);
        assert_eq!(by_name["reviewing"]["input"], 1000);
        assert_eq!(by_name["experimenting"]["input"], 2000); // 3000 - 1000 cached
        assert_eq!(by_name["building"]["input"], 2500);
        assert_eq!(by_name["unclassified"]["input"], 700);
        assert_eq!(by_name["unclassified"]["unpriced_requests"], 1);

        // Exact totals invariant across every integer and float field for the same days window.
        let totals = &payload["totals"];
        for field in [
            "input",
            "output",
            "cache_read",
            "cache_write_5m",
            "cache_write_1h",
            "requests",
            "unpriced_requests",
        ] {
            let sum: u64 = by_act.iter().map(|e| e[field].as_u64().unwrap()).sum();
            assert_eq!(
                sum,
                totals[field].as_u64().unwrap(),
                "integer field {field} mismatch"
            );
        }
        for field in [
            "api_price_usd",
            "cost_cache_read",
            "cost_cache_write",
            "cost_input",
            "cost_output",
        ] {
            let sum: f64 = by_act.iter().map(|e| e[field].as_f64().unwrap()).sum();
            let want = totals[field].as_f64().unwrap();
            assert!(
                (sum - want).abs() < 1e-9,
                "float field {field} mismatch: sum={sum} want={want}"
            );
        }

        // `session()` emits `"activity"` as well.
        let single = session(&agy_conv.join("transcript.jsonl")).unwrap();
        assert_eq!(single["activity"], "building");
    }

    #[test]
    fn prompt_and_reply_text_never_affect_classification_or_enter_index_json() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let claude_dir = dir.path().join("claude");
        let codex_dir = dir.path().join("codex");
        let agy_dir = dir.path().join("agy/c1");
        let dsh_dir = dir.path().join("dsh");
        for d in [&claude_dir, &codex_dir, &agy_dir, &dsh_dir] {
            std::fs::create_dir_all(d).unwrap();
        }

        let now = time::OffsetDateTime::now_utc();
        let today = now.date().to_string();
        let today_iso = format!("{today}T12:00:00Z");
        let today_ms = now.unix_timestamp() * 1000;

        let secret_prompt = "SENTINEL_PROMPT_please review this experiment on feat/branch";
        let secret_reply = "SENTINEL_REPLY_code-reviewer spike benchmark audit";
        let secret_tool = "SENTINEL_TOOL_OUTPUT_review_experiment_build";

        // Claude Code: neutral cwd/branch, sensitive prompt & reply text containing metadata keywords.
        std::fs::write(
            claude_dir.join("s.jsonl"),
            format!(
                concat!(
                    "{{\"type\":\"user\",\"cwd\":\"D:\\\\Projets\\\\newt\",\"gitBranch\":\"main\",\"message\":{{\"role\":\"user\",\"content\":\"{prompt} \\\"agentType\\\":\\\"reviewer\\\"\"}}}}\n",
                    "{{\"type\":\"assistant\",\"timestamp\":\"{iso}\",\"requestId\":\"r1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-sonnet-5-5\",\"content\":[{{\"type\":\"text\",\"text\":\"{reply}\"}}],\"usage\":{{\"input_tokens\":100,\"output_tokens\":20}}}}}}\n"
                ),
                prompt = secret_prompt,
                reply = secret_reply,
                iso = today_iso
            ),
        )
        .unwrap();

        // Codex: neutral session_meta, sensitive message payload.
        std::fs::write(
            codex_dir.join("s.jsonl"),
            format!(
                concat!(
                    "{{\"timestamp\":\"{iso}\",\"type\":\"session_meta\",\"payload\":{{\"cwd\":\"/plain/app\",\"git\":{{\"branch\":\"main\"}}}}}}\n",
                    "{{\"timestamp\":\"{iso}\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":\"{prompt}\"}}}}\n",
                    "{{\"timestamp\":\"{iso}\",\"type\":\"turn_context\",\"payload\":{{\"model\":\"gpt-6.1-sol\"}}}}\n",
                    "{{\"timestamp\":\"{iso}\",\"type\":\"token_usage_record\",\"payload\":{{\"usage\":{{\"input_tokens\":100,\"cached_input_tokens\":0,\"output_tokens\":20}}}}}}\n"
                ),
                prompt = secret_prompt,
                iso = today_iso
            ),
        )
        .unwrap();

        // Antigravity: USER_INPUT with tempting top-level keys (must be ignored), PLANNER_RESPONSE with text & tool_calls.
        std::fs::write(
            agy_dir.join("transcript.jsonl"),
            format!(
                concat!(
                    "{{\"type\":\"USER_INPUT\",\"role\":\"reviewer\",\"cwd\":\"/review\",\"content\":\"{prompt}\"}}\n",
                    "{{\"type\":\"GENERIC\",\"role\":\"experiment\",\"content\":\"{tool}\"}}\n",
                    "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{iso}\",\"model\":\"gemini-4-neon\",\"text\":\"{reply}\",\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{\"command\":\"{tool}\"}}}}],\"input_tokens\":100,\"cache_read_tokens\":0,\"output_tokens\":20}}\n"
                ),
                prompt = secret_prompt,
                reply = secret_reply,
                tool = secret_tool,
                iso = today_iso
            ),
        )
        .unwrap();

        // DeepSeek Harness: user/message and assistant/message with tempting text in data.message.content.
        std::fs::write(
            dsh_dir.join("s.jsonl"),
            format!(
                concat!(
                    "{{\"type\":\"user/message\",\"time\":{ms},\"role\":\"reviewer\",\"data\":{{\"message\":{{\"content\":\"{prompt}\"}}}}}}\n",
                    "{{\"type\":\"assistant/message\",\"time\":{ms},\"data\":{{\"message\":{{\"content\":\"{reply}\",\"source\":{{\"model\":\"deepseek-flash\"}}}},\"usage\":{{\"inputTokens\":100,\"outputTokens\":20,\"cacheReadTokens\":0,\"cacheWriteTokens\":0}}}}}}\n"
                ),
                ms = today_ms,
                prompt = secret_prompt,
                reply = secret_reply
            ),
        )
        .unwrap();

        let srcs = vec![
            ("claude-code", claude_dir, claude_line as Parse),
            ("codex", codex_dir, codex_line as Parse),
            (
                "antigravity",
                dir.path().join("agy"),
                antigravity_line as Parse,
            ),
            ("deepseek-harness", dsh_dir, dsh_line as Parse),
        ];

        let (payload, _) = usage_with_sources(&state, &srcs, 7).unwrap();
        let by_act = payload["by_activity"].as_array().unwrap();
        assert_eq!(by_act.len(), 1);
        assert_eq!(by_act[0]["activity"], "unclassified");
        assert_eq!(by_act[0]["requests"], 4);

        let index_text = std::fs::read_to_string(state.join("usage/index.json")).unwrap();
        for sentinel in [secret_prompt, secret_reply, secret_tool, "SENTINEL_"] {
            assert!(
                !index_text.contains(sentinel),
                "index.json must never store prompt, reply, or tool text ({sentinel})"
            );
        }
    }

    #[test]
    fn custom_activity_rules_override_without_rereading_and_malformed_config_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let dsh_dir = dir.path().join("dsh");
        std::fs::create_dir_all(&dsh_dir).unwrap();

        let ts_ms = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
        // Session with cwd `D:\custom\sandbox-x` and branch `feat/my-task` -> default is `building`.
        std::fs::write(
            dsh_dir.join("s.jsonl"),
            format!(
                concat!(
                    "{{\"type\":\"session/start\",\"time\":{ts_ms},\"data\":{{\"cwd\":\"D:\\\\custom\\\\alpha\",\"branch\":\"feat/my-task\",\"label\":\"team-qa\"}}}}\n",
                    "{{\"type\":\"assistant/message\",\"time\":{ts_ms},\"data\":{{\"message\":{{\"source\":{{\"model\":\"deepseek-flash\"}}}},\"usage\":{{\"inputTokens\":500,\"outputTokens\":50,\"cacheReadTokens\":0,\"cacheWriteTokens\":0}}}}}}\n"
                ),
                ts_ms = ts_ms
            ),
        )
        .unwrap();

        let srcs = vec![("deepseek-harness", dsh_dir, dsh_line as Parse)];

        // Cold run with default rules -> building (`feat/`).
        let (first, wrote1) = usage_with_sources(&state, &srcs, 7).unwrap();
        assert!(wrote1);
        assert_eq!(first["by_activity"][0]["activity"], "building");

        // Override `activity_rules` in `<state>/usage.json`: map label `team-qa` to `reviewing` and
        // disable `building.branch` with `[]`. Must reclassify WITHOUT re-reading session files.
        std::fs::write(
            state.join("usage.json"),
            r#"{"activity_rules":{"reviewing":{"label":["team-qa"]},"building":{"branch":[]}}}"#,
        )
        .unwrap();
        let (second, wrote2) = usage_with_sources(&state, &srcs, 7).unwrap();
        assert!(!wrote2, "config change must not rewrite index.json");
        assert_eq!(second["read"]["new_bytes"], 0);
        assert_eq!(second["by_activity"][0]["activity"], "reviewing");

        // Now disable reviewing label override and building branch -> falls through to unclassified.
        std::fs::write(
            state.join("usage.json"),
            r#"{"activity_rules":{"reviewing":{"label":[]},"building":{"branch":[],"cwd":[],"label":[]}}}"#,
        )
        .unwrap();
        let (third, wrote3) = usage_with_sources(&state, &srcs, 7).unwrap();
        assert!(!wrote3);
        assert_eq!(third["read"]["new_bytes"], 0);
        assert_eq!(third["by_activity"][0]["activity"], "unclassified");

        // Malformed field types in `usage.json` fall back safely to defaults (`building`).
        std::fs::write(
            state.join("usage.json"),
            r#"{"activity_rules":{"building":{"branch":[123,null],"cwd":"not-an-array"}}}"#,
        )
        .unwrap();
        let (fourth, wrote4) = usage_with_sources(&state, &srcs, 7).unwrap();
        assert!(!wrote4);
        assert_eq!(fourth["by_activity"][0]["activity"], "building");

        // Corrupted JSON in `usage.json` falls back safely to defaults without failing.
        std::fs::write(state.join("usage.json"), "{not valid json").unwrap();
        let (fifth, wrote5) = usage_with_sources(&state, &srcs, 7).unwrap();
        assert!(!wrote5);
        assert_eq!(fifth["by_activity"][0]["activity"], "building");
    }
}
