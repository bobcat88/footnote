use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(super) const PRICES: &str = "2026-11-25";

pub(super) const LITELLM_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
pub(super) const LITELLM_SITE: &str = "https://models.litellm.ai";

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Price {
    pub(super) input: f64,
    pub(super) write_5m: f64,
    pub(super) write_1h: f64,
    pub(super) read: f64,
    pub(super) output: f64,
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub(super) struct LiteLlmCache {
    pub(super) synced_at: String,
    pub(super) models: HashMap<String, Price>,
}

pub(super) fn litellm_cache_path_in(state: &Path) -> PathBuf {
    state.join("usage").join("litellm_prices.json")
}

pub(super) fn litellm_cache_path() -> Result<PathBuf> {
    Ok(litellm_cache_path_in(&crate::state::state_dir()?))
}

fn is_valid_scaled_price(x: f64) -> bool {
    x.is_finite() && x >= 0.0
}

fn is_valid_per_token_price(x: f64) -> bool {
    is_valid_scaled_price(x) && (x * 1e6).is_finite()
}

fn is_valid_price(p: &Price) -> bool {
    [p.input, p.write_5m, p.write_1h, p.read, p.output]
        .into_iter()
        .all(is_valid_scaled_price)
}

pub(super) fn load_litellm_cache_with_hash_in(state: &Path) -> Option<(LiteLlmCache, String)> {
    let path = litellm_cache_path_in(state);
    footnote_core::no_links(&path).ok()?;
    let bytes = footnote_core::bounded_read(&path).ok()?;
    let mut cache: LiteLlmCache = serde_json::from_slice(&bytes).ok()?;
    cache.models.retain(|_, p| is_valid_price(p));
    let hash = footnote_core::hash(&bytes)[..12].to_string();
    Some((cache, hash))
}

pub(super) fn write_litellm_cache(path: &Path, cache: &LiteLlmCache) -> Result<()> {
    crate::atomic::write_bytes_atomic(path, &serde_json::to_vec(cache)?)
}

pub(super) const PRICES_MAX_BYTES: u64 = 32 * 1024 * 1024;
const PRICES_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

#[cfg(not(feature = "library"))]
pub(super) mod http_fallback {
    use anyhow::{Context, Result, bail};
    use std::net::IpAddr;
    use std::time::Duration;
    use url::Url;

    const MAX_REDIRECTS: usize = 5;

    fn is_private_or_special_ip(ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                let this_network = o[0] == 0;
                let cgnat = o[0] == 100 && (o[1] & 0b1100_0000) == 64;
                let ietf_protocol = o[0] == 192 && o[1] == 0 && o[2] == 0;
                let deprecated_6to4_relay = o[..3] == [192, 88, 99];
                let benchmarking = o[0] == 198 && (o[1] & 0xfe) == 18;
                this_network
                    || o[0] >= 240
                    || v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_multicast()
                    || v4.is_documentation()
                    || cgnat
                    || ietf_protocol
                    || deprecated_6to4_relay
                    || benchmarking
            }
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return is_private_or_special_ip(IpAddr::V4(v4));
                }
                let [a, b, c, d, e, f, _, _] = v6.segments();
                let unique_local = a & 0xfe00 == 0xfc00;
                let link_or_site_local = matches!(a & 0xffc0, 0xfe80 | 0xfec0);
                let special = matches!(
                    [a, b, c, d, e, f],
                    [0, 0, 0, 0, 0, 0]
                        | [0, 0, 0, 0, 0xffff, 0]
                        | [0x64, 0xff9b, 0, 0, 0, 0]
                        | [0x64, 0xff9b, 1, _, _, _]
                        | [0x100, 0, 0, 0, _, _]
                        | [0x2001, 0 | 0xdb8, _, _, _, _]
                        | [0x2002, _, _, _, _, _]
                );
                v6.is_multicast() || unique_local || link_or_site_local || special
            }
        }
    }

    fn loopback_name(host: &str) -> bool {
        let h = host.trim_end_matches('.').trim_matches(['[', ']']);
        h.eq_ignore_ascii_case("localhost")
            || h.rsplit_once('.')
                .is_some_and(|(_, label)| label.eq_ignore_ascii_case("localhost"))
            || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    pub(super) fn validate_https_target(url: &Url, allow_loopback: bool) -> bool {
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return false;
        }
        let Some(host) = url.host_str() else {
            return false;
        };
        if loopback_name(host) {
            return allow_loopback;
        }
        let clean = host.trim_matches(|c| c == '[' || c == ']');
        if let Ok(ip) = clean.parse::<IpAddr>() {
            return !is_private_or_special_ip(ip);
        }
        true
    }

    pub(in crate::usage) fn resolve_redirect_hop(
        current: &Url,
        location: &str,
        allow_loopback: bool,
    ) -> Result<Url> {
        let next = current
            .join(location.trim())
            .context("invalid redirect URL")?;
        if !validate_https_target(&next, allow_loopback) {
            bail!("refusing unsafe redirect target: {next}");
        }
        Ok(next)
    }

    #[derive(Debug)]
    struct PricesResolver {
        allow_loopback: bool,
    }

    impl ureq::unversioned::resolver::Resolver for PricesResolver {
        fn resolve(
            &self,
            uri: &ureq::http::Uri,
            config: &ureq::config::Config,
            timeout: ureq::unversioned::transport::NextTimeout,
        ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error>
        {
            let addresses = ureq::unversioned::resolver::DefaultResolver::default()
                .resolve(uri, config, timeout)?;
            let local = self.allow_loopback && uri.host().is_some_and(loopback_name);
            if addresses.iter().any(|a| {
                if local {
                    !a.ip().is_loopback()
                } else {
                    is_private_or_special_ip(a.ip())
                }
            }) {
                return Err(ureq::Error::HostNotFound);
            }
            Ok(addresses)
        }
    }

    pub(super) fn pinned_agent_with_loopback(
        timeout: Duration,
        user_agent: &str,
        allow_loopback: bool,
    ) -> ureq::Agent {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        let config = ureq::Agent::config_builder()
            .proxy(None)
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::Rustls)
                    .root_certs(RootCerts::PlatformVerifier)
                    .unversioned_rustls_crypto_provider(crate::models::ring_provider())
                    .build(),
            )
            .timeout_global(Some(timeout))
            .max_redirects(0)
            .user_agent(user_agent)
            .http_status_as_error(false)
            .build();
        ureq::Agent::with_parts(
            config,
            ureq::unversioned::transport::DefaultConnector::default(),
            PricesResolver { allow_loopback },
        )
    }

    pub(super) fn get_validated_https(
        agent: &ureq::Agent,
        url: &Url,
        allow_loopback: bool,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        let mut cur = url.clone();
        for _hop in 0..=MAX_REDIRECTS {
            if !validate_https_target(&cur, allow_loopback) {
                bail!("refusing unsafe prices URL: {cur}");
            }
            let resp = agent
                .get(cur.as_str())
                .call()
                .context("fetch LiteLLM model prices")?;
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) else {
                    return Ok(resp);
                };
                cur = resolve_redirect_hop(&cur, loc, allow_loopback)?;
                continue;
            }
            return Ok(resp);
        }
        bail!("too many redirects fetching LiteLLM model prices")
    }
}

pub(super) fn validate_prices_url(url: &url::Url, allow_loopback: bool) -> Result<()> {
    if url.scheme() != "https" {
        anyhow::bail!("prices URL must use https://: {url}");
    }
    #[cfg(feature = "library")]
    let safe = footnote_library::http::is_safe_url(url, allow_loopback);
    #[cfg(not(feature = "library"))]
    let safe = http_fallback::validate_https_target(url, allow_loopback);
    if !safe {
        anyhow::bail!("refusing unsafe prices URL: {url}");
    }
    Ok(())
}

pub(super) fn fetch_prices_from(url: &str, allow_loopback: bool) -> Result<Vec<u8>> {
    let parsed = url::Url::parse(url).context("parse LiteLLM model prices URL")?;
    validate_prices_url(&parsed, allow_loopback)?;

    #[cfg(feature = "library")]
    let resp = {
        let agent = if allow_loopback {
            footnote_library::http::pinned_agent_with_loopback(PRICES_TIMEOUT, "footnote", true)
        } else {
            footnote_library::http::pinned_agent(PRICES_TIMEOUT, "footnote")
        };
        footnote_library::http::get_validated_https(&agent, &parsed, allow_loopback, None)
            .context("fetch LiteLLM model prices")?
            .0
    };

    #[cfg(not(feature = "library"))]
    let resp = {
        let agent =
            http_fallback::pinned_agent_with_loopback(PRICES_TIMEOUT, "footnote", allow_loopback);
        http_fallback::get_validated_https(&agent, &parsed, allow_loopback)?
    };

    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("fetch LiteLLM model prices failed with HTTP {status}");
    }
    resp.into_body()
        .with_config()
        .limit(PRICES_MAX_BYTES)
        .read_to_vec()
        .context("read LiteLLM model prices body")
}

/// Download LiteLLM's public model price catalog and store a compact local cache for `footnote usage`.
pub fn sync_prices() -> Result<Value> {
    let bytes = fetch_prices_from(LITELLM_URL, false)?;
    let raw: HashMap<String, Value> =
        serde_json::from_slice(&bytes).context("parse LiteLLM model prices JSON")?;
    let models = parse_litellm_models(raw);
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

fn parse_litellm_models(raw: HashMap<String, Value>) -> HashMap<String, Price> {
    let mut models = HashMap::new();
    for (k, v) in raw {
        let Some(inp) = v.get("input_cost_per_token").and_then(Value::as_f64) else {
            continue;
        };
        let Some(out) = v.get("output_cost_per_token").and_then(Value::as_f64) else {
            continue;
        };
        if !(is_valid_per_token_price(inp) && is_valid_per_token_price(out)) {
            continue;
        }
        let read = v
            .get("cache_read_input_token_cost")
            .and_then(Value::as_f64)
            .filter(|x| is_valid_per_token_price(*x))
            .unwrap_or(inp);
        let write_5m = v
            .get("cache_creation_input_token_cost")
            .and_then(Value::as_f64)
            .filter(|x| is_valid_per_token_price(*x))
            .unwrap_or(inp);
        let write_1h = v
            .get("cache_creation_input_token_cost_above_1hr")
            .and_then(Value::as_f64)
            .filter(|x| is_valid_per_token_price(*x))
            .unwrap_or(write_5m);
        let price = Price {
            input: inp * 1e6,
            write_5m: write_5m * 1e6,
            write_1h: write_1h * 1e6,
            read: read * 1e6,
            output: out * 1e6,
        };
        if is_valid_price(&price) {
            models.insert(k.to_ascii_lowercase(), price);
        }
    }
    models
}

pub(super) fn litellm_price_lookup(cache: &LiteLlmCache, model: &str) -> Option<Price> {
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
    // Try `provider/model` keys in LiteLLM (e.g. `anthropic/claude-...`, `vertex_ai/gemini-...`), in one reused buffer.
    let mut key = String::with_capacity(
        PROVIDER_PREFIXES.iter().map(|p| p.len()).max().unwrap_or(0) + stripped.len(),
    );
    for prefix in PROVIDER_PREFIXES {
        key.clear();
        key.push_str(prefix);
        key.push_str(stripped);
        if let Some(&p) = cache.models.get(key.as_str()) {
            return Some(p);
        }
    }
    None
}

const PROVIDER_PREFIXES: [&str; 5] = [
    "anthropic/",
    "openai/",
    "gemini/",
    "vertex_ai/",
    "deepseek/",
];

pub(super) static LITELLM_ACTIVE: std::sync::RwLock<Option<LiteLlmCache>> =
    std::sync::RwLock::new(None);
/// Bumped each time `LITELLM_ACTIVE` changes (always under its write lock, by [`set_litellm_active`]); the price memo
/// below is valid for one generation only.
static LITELLM_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Make `catalog` the synced LiteLLM catalog requests are priced from, and drop every memoised price.
pub(super) fn set_litellm_active(catalog: Option<LiteLlmCache>) {
    if let Ok(mut g) = LITELLM_ACTIVE.write() {
        *g = catalog;
        LITELLM_GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// A model's LiteLLM price (`None`: no entry) as of one `LITELLM_ACTIVE` generation.
struct PriceMemo {
    generation: u64,
    prices: HashMap<String, Option<Price>>,
}

static PRICE_MEMO: std::sync::Mutex<Option<PriceMemo>> = std::sync::Mutex::new(None);
/// A report meets a few dozen distinct model names; the cap only bounds a pathological transcript.
const PRICE_MEMO_MAX: usize = 1024;

/// The synced catalog's price for `model`, else the bundled snapshot's: the lookup `request` falls back to, memoised
/// per model for the current catalog so a report with many thousands of requests does not repeat it (#955).
fn litellm_memo_lookup(model: &str) -> Option<Price> {
    // The generation is read under the catalog's read lock, and `set_litellm_active` bumps it under the write lock:
    // the pair is always consistent.
    let (generation, found) = {
        let guard = LITELLM_ACTIVE.read().ok();
        let generation = LITELLM_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        let memoised = PRICE_MEMO.lock().ok().and_then(|memo| {
            let memo = memo.as_ref().filter(|m| m.generation == generation)?;
            memo.prices.get(model).copied()
        });
        if let Some(price) = memoised {
            return price;
        }
        let found = guard
            .as_deref()
            .and_then(|g| g.as_ref().and_then(|c| litellm_price_lookup(c, model)))
            .or_else(|| bundled_litellm().and_then(|c| litellm_price_lookup(c, model)));
        (generation, found)
    };
    if let Ok(mut memo) = PRICE_MEMO.lock() {
        let m = memo.get_or_insert_with(|| PriceMemo {
            generation,
            prices: HashMap::new(),
        });
        if m.generation < generation || m.prices.len() >= PRICE_MEMO_MAX {
            m.generation = generation;
            m.prices.clear();
        }
        if m.generation == generation {
            m.prices.insert(model.to_owned(), found);
        }
    }
    found
}
/// Tests run reports in parallel: each one holds this from setting `LITELLM_ACTIVE` until its last price, so another test's
/// catalog (usually none) never prices its requests.
#[cfg(test)]
pub(super) static LITELLM_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
pub(super) static BUNDLED_LITELLM: std::sync::OnceLock<Option<LiteLlmCache>> =
    std::sync::OnceLock::new();

pub(super) fn bundled_litellm() -> Option<&'static LiteLlmCache> {
    BUNDLED_LITELLM
        .get_or_init(|| serde_json::from_str(include_str!("../litellm_bundled.json")).ok())
        .as_ref()
}

pub(super) const fn p(input: f64, write_5m: f64, write_1h: f64, read: f64, output: f64) -> Price {
    Price {
        input,
        write_5m,
        write_1h,
        read,
        output,
    }
}

/// A model id prefix, its price, and the price for prompts above a number of tokens.
pub(super) type Row = (&'static str, Price, Option<(u64, Price)>);

pub(super) const TABLE: &[Row] = &[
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
    ("gemini-helium", p(1.50, 1.50, 1.50, 0.075, 7.50), None),
    ("gemini-4-helium", p(1.50, 1.50, 1.50, 0.075, 7.50), None),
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
pub(crate) struct Tokens {
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
    pub(crate) cache_write_5m: u64,
    pub(crate) cache_write_1h: u64,
    pub(crate) requests: u64,
    /// What the priced requests would cost at list API prices; requests of a model not in `TABLE` are counted apart.
    pub(crate) api_price_usd: f64,
    /// `api_price_usd` split by bucket (#238): cache traffic, not output, is most of an agent's bill.
    pub(crate) cost_cache_read: f64,
    pub(crate) cost_cache_write: f64,
    pub(crate) cost_input: f64,
    pub(crate) cost_output: f64,
    pub(crate) unpriced_requests: u64,
}

impl Tokens {
    pub(super) fn add(&mut self, o: &Tokens) {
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

pub(super) fn price(model: &str) -> Option<&'static Row> {
    TABLE
        .iter()
        .filter(|(id, ..)| model.starts_with(id))
        .max_by_key(|(id, ..)| id.len())
}

/// One request, priced: our curated `TABLE` overrides take priority, then the local LiteLLM catalog if synced, then
/// the bundled release LiteLLM snapshot. The long-context price applies when the whole prompt (input, reads, writes)
/// passes the threshold.
pub(super) fn request(model: &str, mut t: Tokens) -> Tokens {
    t.requests = 1;
    let prompt = t.input + t.cache_read + t.cache_write_5m + t.cache_write_1h;
    let p = if let Some((_, base, long)) = price(model) {
        match long {
            Some((above, long)) if prompt > *above => *long,
            _ => *base,
        }
    } else if let Some(lp) = litellm_memo_lookup(model) {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The provider is set by hand (`ureq/rustls-no-provider`); without it ureq panics on the first HTTPS connection.
    #[cfg(not(feature = "library"))]
    #[test]
    fn prices_fallback_client_starts_a_tls_handshake() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut first = [0u8; 1];
            listener.accept().unwrap().0.read_exact(&mut first).unwrap();
            first[0]
        });
        let agent = http_fallback::pinned_agent_with_loopback(PRICES_TIMEOUT, "footnote", true);
        assert!(agent.get(&url).call().is_err());
        assert_eq!(server.join().unwrap(), 0x16, "a TLS handshake record");
    }

    #[test]
    fn parse_litellm_models_rejects_scaled_overflow_prices() {
        let raw: HashMap<String, Value> = serde_json::from_value(json!({
            "valid": {
                "input_cost_per_token": 2e-6,
                "output_cost_per_token": 4e-6,
                "cache_read_input_token_cost": 0.5e-6,
                "cache_creation_input_token_cost": 2.5e-6,
                "cache_creation_input_token_cost_above_1hr": 3e-6
            },
            "overflow-input": {
                "input_cost_per_token": 1e305,
                "output_cost_per_token": 1e-6
            },
            "overflow-output": {
                "input_cost_per_token": 1e-6,
                "output_cost_per_token": 1e305
            },
            "overflow-read": {
                "input_cost_per_token": 1e-6,
                "output_cost_per_token": 2e-6,
                "cache_read_input_token_cost": 1e305
            },
            "overflow-write-5m": {
                "input_cost_per_token": 1e-6,
                "output_cost_per_token": 2e-6,
                "cache_creation_input_token_cost": 1e305
            },
            "overflow-write-1h": {
                "input_cost_per_token": 1e-6,
                "output_cost_per_token": 2e-6,
                "cache_creation_input_token_cost": 1.5e-6,
                "cache_creation_input_token_cost_above_1hr": 1e305
            }
        }))
        .unwrap();

        let models = parse_litellm_models(raw);
        assert!(!models.contains_key("overflow-input"));
        assert!(!models.contains_key("overflow-output"));

        let valid = models.get("valid").expect("valid model retained");
        assert!((valid.input - 2.0).abs() < 1e-9);
        assert!((valid.output - 4.0).abs() < 1e-9);
        assert!((valid.read - 0.5).abs() < 1e-9);
        assert!((valid.write_5m - 2.5).abs() < 1e-9);
        assert!((valid.write_1h - 3.0).abs() < 1e-9);

        let r = models.get("overflow-read").expect("fallback to input");
        assert!((r.read - 1.0).abs() < 1e-9);
        let w5 = models.get("overflow-write-5m").expect("fallback to input");
        assert!((w5.write_5m - 1.0).abs() < 1e-9);
        let w1 = models
            .get("overflow-write-1h")
            .expect("fallback to write_5m");
        assert!((w1.write_1h - 1.5).abs() < 1e-9);

        // Serializing and reloading must never be poisoned with `null` from `inf`.
        let dir = tempfile::tempdir().unwrap();
        let cache = LiteLlmCache {
            synced_at: "2026-12-22".into(),
            models,
        };
        let path = litellm_cache_path_in(dir.path());
        write_litellm_cache(&path, &cache).unwrap();
        let (reloaded, _) =
            load_litellm_cache_with_hash_in(dir.path()).expect("cache reloads cleanly");
        assert_eq!(reloaded.models.len(), 4);
    }

    #[test]
    fn load_litellm_cache_drops_negative_and_non_finite_prices() {
        let dir = tempfile::tempdir().unwrap();
        let path = litellm_cache_path_in(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        let payload = json!({
            "synced_at": "2026-12-22",
            "models": {
                "valid": {
                    "input": 1.0,
                    "write_5m": 1.25,
                    "write_1h": 2.0,
                    "read": 0.1,
                    "output": 5.0
                },
                "neg-input": {
                    "input": -1.0,
                    "write_5m": 1.0,
                    "write_1h": 1.0,
                    "read": 0.1,
                    "output": 5.0
                },
                "neg-write-5m": {
                    "input": 1.0,
                    "write_5m": -0.5,
                    "write_1h": 1.0,
                    "read": 0.1,
                    "output": 5.0
                },
                "neg-write-1h": {
                    "input": 1.0,
                    "write_5m": 1.0,
                    "write_1h": -2.0,
                    "read": 0.1,
                    "output": 5.0
                },
                "neg-read": {
                    "input": 1.0,
                    "write_5m": 1.0,
                    "write_1h": 1.0,
                    "read": -0.1,
                    "output": 5.0
                },
                "neg-output": {
                    "input": 1.0,
                    "write_5m": 1.0,
                    "write_1h": 1.0,
                    "read": 0.1,
                    "output": -5.0
                }
            }
        });
        std::fs::write(&path, serde_json::to_vec(&payload).unwrap()).unwrap();

        let (loaded, _) = load_litellm_cache_with_hash_in(dir.path()).expect("valid cache loads");
        assert!(loaded.models.contains_key("valid"));
        for bad in [
            "neg-input",
            "neg-write-5m",
            "neg-write-1h",
            "neg-read",
            "neg-output",
        ] {
            assert!(!loaded.models.contains_key(bad), "{bad} should be dropped");
        }
        assert_eq!(loaded.models.len(), 1);

        // Non-finite JSON representations (null from overflowed f64, Infinity, NaN) fail to load.
        for raw in [
            r#"{"synced_at":"2026-12-22","models":{"bad":{"input":null,"write_5m":1.0,"write_1h":1.0,"read":0.1,"output":5.0}}}"#,
            r#"{"synced_at":"2026-12-22","models":{"bad":{"input":Infinity,"write_5m":1.0,"write_1h":1.0,"read":0.1,"output":5.0}}}"#,
            r#"{"synced_at":"2026-12-22","models":{"bad":{"input":NaN,"write_5m":1.0,"write_1h":1.0,"read":0.1,"output":5.0}}}"#,
        ] {
            std::fs::write(&path, raw).unwrap();
            assert!(load_litellm_cache_with_hash_in(dir.path()).is_none());
        }

        // Direct predicate check for non-finite and negative values.
        assert!(is_valid_price(&p(0.0, 1.0, 2.0, 0.1, 5.0)));
        for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!is_valid_price(&p(bad, 1.0, 1.0, 1.0, 1.0)));
            assert!(!is_valid_price(&p(1.0, bad, 1.0, 1.0, 1.0)));
            assert!(!is_valid_price(&p(1.0, 1.0, bad, 1.0, 1.0)));
            assert!(!is_valid_price(&p(1.0, 1.0, 1.0, bad, 1.0)));
            assert!(!is_valid_price(&p(1.0, 1.0, 1.0, 1.0, bad)));
        }
    }
}
