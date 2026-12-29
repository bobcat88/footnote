//! Embedding model manager: list, install, use, remove, recommend (P1 item 9).
//!
//! `models install` is the only command that reaches the network: it fetches public model files pinned to a Hugging Face commit
//! and checks them against pinned SHA-256 hashes. The manifest it writes is byte-identical to the one the former Python script
//! wrote, because a model's identity is the hash of its manifest (vectors computed before stay valid).
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

struct Recipe {
    name: &'static str,
    kind: &'static str,
    repo: &'static str,
    revision: &'static str,
    /// The model file in the repository: `.onnx` (with `tokenizer.json`), or `.gguf` (llama.cpp, tokenizer inside).
    file: &'static str,
    /// Extra `(remote, local)` files fetched alongside the primary file (e.g. `config.json` for ONNX rerankers).
    extra_files: &'static [(&'static str, &'static str)],
    /// What `install` downloads, in bytes (model file plus tokenizer at the pinned revision, from the Hugging Face API).
    download_bytes: u64,
    query_prefix: &'static str,
    passage_prefix: &'static str,
    max_length: u32,
    pad_token: &'static str,
    quantization: &'static str,
    /// Pinned (file, sha256) of every downloaded file; a download that does not match is removed.
    sha256: &'static [(&'static str, &'static str)],
    role: &'static str,
    /// Written into the manifest and shown on install when it restricts use; empty for the permissive ONNX models.
    license: &'static str,
    /// Calibrated memory prompt-recall `cos_floor` for this model used standalone (#402).
    cos_floor: Option<f64>,
    /// Calibrated `LEAN-18` skill meaning cosine gate for this model used standalone (#402).
    #[cfg_attr(not(feature = "library"), allow(dead_code))]
    skill_cosine_gate: Option<f64>,
    /// Calibrated default z-score blend weight for reranker recipes (#1101).
    rerank_weight: Option<f64>,
}

impl Recipe {
    fn gguf(&self) -> bool {
        self.file.ends_with(".gguf")
    }

    fn is_reranker(&self) -> bool {
        self.kind == "reranker"
    }
}

const RECIPES: &[Recipe] = &[
    Recipe {
        name: "bekko-a8m",
        kind: "embedding",
        download_bytes: 164462521,
        repo: "hotchpotch/bekko-embedding-v1-a8m",
        revision: "c721113d59a1d91b447450324f51c4b3332c924a",
        file: "onnx/model.onnx",
        extra_files: &[],
        query_prefix: "",
        passage_prefix: "",
        max_length: 512,
        pad_token: "<pad>",
        quantization: "none (fp32)",
        sha256: &[
            (
                "model.onnx",
                "96d8cc6199e96357b21b2fb12f6d7ffd2d4abc7b182fe94b5468fbd6dc819af7",
            ),
            (
                "tokenizer.json",
                "8bd47075711f75a143d1b78e01a41cc65c1c591b00d3cfeffc23db07adce1392",
            ),
        ],
        role: "default pair, multilingual half",
        license: "MIT",
        cos_floor: None,
        skill_cosine_gate: None,
        rerank_weight: None,
    },
    Recipe {
        name: "gte-small",
        kind: "embedding",
        download_bytes: 34726087,
        repo: "Xenova/gte-small",
        revision: "5927d1727bb12db490052a1b33265ad78058de08",
        file: "onnx/model_quantized.onnx",
        extra_files: &[],
        query_prefix: "",
        passage_prefix: "",
        max_length: 512,
        pad_token: "[PAD]",
        quantization: "onnx-dynamic-int8",
        sha256: &[
            (
                "model.onnx",
                "18dec105109b6004369799ca4761fb8fb413c64172c02147bcfac186b5c5f6cb",
            ),
            (
                "tokenizer.json",
                "da0e79933b9ed51798a3ae27893d3c5fa4a201126cef75586296df9b4d2c62a0",
            ),
        ],
        role: "default pair, English half",
        license: "MIT",
        cos_floor: None,
        skill_cosine_gate: None,
        rerank_weight: None,
    },
    Recipe {
        name: "e5-small",
        kind: "embedding",
        download_bytes: 135390915,
        repo: "Xenova/multilingual-e5-small",
        revision: "761b726dd34fb83930e26aab4e9ac3899aa1fa78",
        file: "onnx/model_quantized.onnx",
        extra_files: &[],
        query_prefix: "query: ",
        passage_prefix: "passage: ",
        max_length: 512,
        pad_token: "<pad>",
        quantization: "onnx-dynamic-int8",
        sha256: &[
            (
                "model.onnx",
                "f80102d3f2a1229f387d3c81909990d8945513e347b0eab049f7de3c6f98c193",
            ),
            (
                "tokenizer.json",
                "0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39",
            ),
        ],
        role: "earlier model, tests and comparison",
        license: "MIT",
        cos_floor: None,
        skill_cosine_gate: None,
        rerank_weight: None,
    },
    Recipe {
        name: "minilm",
        kind: "embedding",
        download_bytes: 135391039,
        repo: "Xenova/paraphrase-multilingual-MiniLM-L12-v2",
        revision: "2c4055b12046f11709e9df2c122e59ffbdc2f900",
        file: "onnx/model_quantized.onnx",
        extra_files: &[],
        query_prefix: "",
        passage_prefix: "",
        max_length: 128,
        pad_token: "<pad>",
        quantization: "onnx-dynamic-int8",
        sha256: &[
            (
                "model.onnx",
                "66fc00f5f29afcaff34092e1bdd20008ca3918265a82fb9695a551e510cc4ebc",
            ),
            (
                "tokenizer.json",
                "b60b6b43406a48bf3638526314f3d232d97058bc93472ff2de930d43686fa441",
            ),
        ],
        role: "earlier model, tests and comparison",
        license: "Apache-2.0",
        cos_floor: None,
        skill_cosine_gate: None,
        rerank_weight: None,
    },
    Recipe {
        name: "jina-v5-nano",
        kind: "embedding",
        download_bytes: 232883776,
        repo: "jinaai/jina-embeddings-v5-text-nano-retrieval-GGUF",
        revision: "59cfaceeeb7d738c404659435af4c0da74d06c96",
        file: "v5-nano-retrieval-Q8_0.gguf",
        extra_files: &[],
        query_prefix: "Query: ",
        passage_prefix: "Document: ",
        max_length: 512,
        pad_token: "",
        quantization: "Q8_0",
        sha256: &[(
            "model.gguf",
            "86b6e6279e9b9e71389f02a082764a2ac2b15a50e37482c26f98d69092f12442",
        )],
        role: "French or mixed corpora, opt-in",
        license: "CC-BY-NC-4.0 (no commercial use)",
        cos_floor: Some(0.48),
        skill_cosine_gate: Some(0.52),
        rerank_weight: None,
    },
    Recipe {
        name: "bge-reranker-v2-m3",
        kind: "reranker",
        download_bytes: 635676416,
        repo: "gpustack/bge-reranker-v2-m3-GGUF",
        revision: "3093af03b1a635e67b084b1d8c03c5f5e020fd05",
        file: "bge-reranker-v2-m3-Q8_0.gguf",
        extra_files: &[],
        query_prefix: "",
        passage_prefix: "",
        max_length: 512,
        pad_token: "",
        quantization: "Q8_0",
        sha256: &[(
            "model.gguf",
            "a43c7c9b11a4c1517e5bf95151960e1621d1b72f7a493364b01e386cf1aaa1d3",
        )],
        role: "cross-encoder reranker, opt-in (recommended; GPU/CPU)",
        license: "Apache-2.0",
        cos_floor: None,
        skill_cosine_gate: None,
        rerank_weight: Some(1.0),
    },
    Recipe {
        name: "mmarco-mminilm-l12",
        kind: "reranker",
        download_bytes: 135360067,
        repo: "keisuke-miyako/mmarco-mMiniLMv2-L12-H384-v1-onnx-int8",
        revision: "af0aa000fa70759c92821f65ee6e14524e992bba",
        file: "model_quantized.onnx",
        extra_files: &[("config.json", "config.json")],
        query_prefix: "",
        passage_prefix: "",
        max_length: 384,
        pad_token: "<pad>",
        quantization: "onnx-dynamic-int8",
        sha256: &[
            (
                "model.onnx",
                "e170efd82667178fef0b1dcfed2f3b25f51d9615344e4f4f6d4512e9e5fdef0c",
            ),
            (
                "tokenizer.json",
                "3a56def25aa40facc030ea8b0b87f3688e4b3c39eb8b45d5702b3a1300fe2a20",
            ),
            (
                "config.json",
                "773bb79a85adaacc7c15b3fb1c5f78246a2167e81df4aa593933c8c8dc096005",
            ),
        ],
        role: "cross-encoder reranker, opt-in (CPU; best on short chunks)",
        license: "Apache-2.0",
        cos_floor: None,
        skill_cosine_gate: None,
        rerank_weight: Some(0.5),
    },
];
const DEFAULT_PAIR: [&str; 2] = ["bekko-a8m", "gte-small"];
const DEFAULT_PAIR_COS_FLOOR: f64 = 0.65;

/// A model's `manifest.json`: a regular file of at most 1 MiB, never read through a link.
fn read_manifest(dir: &Path) -> Option<Value> {
    const MAX: u64 = 1024 * 1024;
    let mut raw = Vec::new();
    footnote_core::state::open_regular_read(&dir.join("manifest.json"))
        .ok()?
        .take(MAX + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX {
        return None;
    }
    serde_json::from_slice(&raw).ok()
}

fn manifest_unit_f64(manifest: Option<&Value>, key: &str) -> Option<f64> {
    manifest?
        .get(key)?
        .as_f64()
        .filter(|v| v.is_finite() && (-1.0..=1.0).contains(v))
}

fn recipe_for_dir(dir: &Path, manifest: Option<&Value>) -> Option<&'static Recipe> {
    if let Some(repo) = manifest
        .and_then(|m| m.get("repository"))
        .and_then(Value::as_str)
        && let Some(r) = RECIPES.iter().find(|r| r.repo == repo)
    {
        return Some(r);
    }
    let name = dir.file_name()?.to_str()?;
    RECIPES.iter().find(|r| r.name == name)
}

fn is_default_pair(models: &[PathBuf], manifests: &[Option<Value>]) -> bool {
    if models.len() != 2 {
        return false;
    }
    let r0 = recipe_for_dir(&models[0], manifests[0].as_ref()).map(|r| r.name);
    let r1 = recipe_for_dir(&models[1], manifests[1].as_ref()).map(|r| r.name);
    matches!(
        (r0, r1),
        (Some("bekko-a8m"), Some("gte-small")) | (Some("gte-small"), Some("bekko-a8m"))
    )
}

/// Calibrated memory prompt-recall `cos_floor` for the configured model folders (#402).
///
/// Returns `None` when no models are configured or any model is uncalibrated (fail safe: do not blind-prune).
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) fn calibrated_cos_floor(models: &[PathBuf]) -> Option<f64> {
    if models.is_empty() {
        return None;
    }
    let manifests: Vec<Option<Value>> = models.iter().map(|d| read_manifest(d)).collect();
    if is_default_pair(models, &manifests)
        && manifests
            .iter()
            .all(|m| manifest_unit_f64(m.as_ref(), "cos_floor").is_none())
    {
        return Some(DEFAULT_PAIR_COS_FLOOR);
    }
    let mut sum = 0.0;
    for (dir, manifest) in models.iter().zip(manifests.iter()) {
        let floor = manifest_unit_f64(manifest.as_ref(), "cos_floor")
            .or_else(|| recipe_for_dir(dir, manifest.as_ref()).and_then(|r| r.cos_floor))?;
        sum += floor;
    }
    Some(sum / models.len() as f64)
}

/// Calibrated `LEAN-18` skill meaning cosine gate for the configured model folders (#402).
///
/// Falls back to `crate::skills::MEANING_COSINE_GATE` (`0.65`) when empty, default pair, or uncalibrated.
#[cfg(feature = "library")]
pub(crate) fn calibrated_skill_gate(models: &[PathBuf]) -> f64 {
    let default_gate = crate::skills::MEANING_COSINE_GATE;
    if models.is_empty() {
        return default_gate;
    }
    let manifests: Vec<Option<Value>> = models.iter().map(|d| read_manifest(d)).collect();
    if is_default_pair(models, &manifests)
        && manifests
            .iter()
            .all(|m| manifest_unit_f64(m.as_ref(), "skill_cosine_gate").is_none())
    {
        return default_gate;
    }
    let mut sum = 0.0;
    for (dir, manifest) in models.iter().zip(manifests.iter()) {
        let Some(gate) = manifest_unit_f64(manifest.as_ref(), "skill_cosine_gate")
            .or_else(|| recipe_for_dir(dir, manifest.as_ref()).and_then(|r| r.skill_cosine_gate))
        else {
            return default_gate;
        };
        sum += gate;
    }
    sum / models.len() as f64
}

fn recipe(name: &str) -> Result<&'static Recipe> {
    RECIPES
        .iter()
        .find(|r| r.name == name)
        .with_context(|| format!("unknown model `{name}`; `footnote models list` shows them"))
}

pub fn models_dir(state: &Path) -> PathBuf {
    footnote_core::state::models_dir(state)
}

/// True when `dir` holds a regular `manifest.json` that parses as an embedding model (not a reranker).
pub(crate) fn is_embedding_model_dir(dir: &Path) -> bool {
    let manifest = dir.join("manifest.json");
    if !footnote_core::no_links_leaf_meta(&manifest)
        .ok()
        .and_then(Result::ok)
        .is_some_and(|m| m.is_file())
    {
        return false;
    }
    footnote_core::bounded_read(&manifest)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| footnote_search::manifest::ModelManifest::parse(&s).ok())
        .is_some_and(|m| !m.is_reranker())
}

fn ensure_models_writable() -> Result<()> {
    ensure_models_writable_with(|k| std::env::var_os(k))
}

fn ensure_models_writable_with<F>(get_env: F) -> Result<()>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    if footnote_core::state::models_override_with(get_env).is_some() {
        bail!(
            "model changes are disabled while {} is set (read-only override); unset {} to install, import, or remove models",
            footnote_core::state::ENV_MODELS_DIR,
            footnote_core::state::ENV_MODELS_DIR,
        );
    }
    Ok(())
}

/// Models the memory hook uses (memory.json `models`), as written there.
pub(crate) fn in_use(state: &Path) -> Result<Vec<String>> {
    let s = footnote_core::config::product_settings(state, "memory")?;
    Ok(s["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m.as_str().map(|p| p.replace('\\', "/")))
        .collect())
}

fn same_model(path: &str, dir: &Path) -> bool {
    let dir = dir.to_string_lossy().replace('\\', "/");
    let a = path.trim_end_matches('/');
    let b = dir.trim_end_matches('/');
    if cfg!(windows) {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

pub fn list(state: &Path) -> Result<Value> {
    let models_root = models_dir(state);
    if footnote_core::state::models_override().is_some() {
        footnote_core::no_links(&models_root)
            .with_context(|| format!("{} failed symlink check", models_root.display()))?;
    }
    let used = in_use(state)?;
    let rows: Vec<Value> = RECIPES
        .iter()
        .map(|r| {
            let dir = models_root.join(r.name);
            let manifest = dir.join("manifest.json");
            let installed = footnote_core::no_links_leaf_meta(&manifest)
                .ok()
                .and_then(Result::ok)
                .is_some_and(|m| m.is_file());
            let bytes: u64 = ["model.onnx", "tokenizer.json", "config.json", "model.gguf"]
                .iter()
                .filter_map(|f| fs::metadata(dir.join(f)).ok())
                .map(|m| m.len())
                .sum();
            let mut row = json!({"name": r.name, "kind": r.kind, "role": r.role, "installed": installed, "path": installed.then(|| dir.clone()),
                "bytes": installed.then_some(bytes), "download_bytes": r.download_bytes, "used_by_memory": used.iter().any(|u| same_model(u, &dir)),
                "source": format!("{}@{}", r.repo, &r.revision[..12]),
                "license": (!r.license.is_empty()).then_some(r.license)});
            if let Some(w) = r.rerank_weight {
                row["rerank_weight"] = json!(w);
            }
            row
        })
        .collect();
    // Models imported from a GGUF file (#556): any other folder of the models folder with a manifest.
    let mut rows = rows;
    for dir in fs::read_dir(&models_root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
    {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let manifest = dir.join("manifest.json");
        let valid_manifest = footnote_core::no_links_leaf_meta(&manifest)
            .ok()
            .and_then(Result::ok)
            .is_some_and(|m| m.is_file());
        if !valid_manifest || recipe(&name).is_ok() {
            continue;
        }
        let bytes = fs::metadata(dir.join("model.gguf")).map_or(0, |m| m.len());
        let facts = imported_facts(&dir);
        rows.push(json!({"name": name, "role": "imported GGUF", "installed": true, "imported": true, "path": dir,
            "bytes": bytes, "download_bytes": null, "used_by_memory": used.iter().any(|u| same_model(u, &dir)),
            "source": "imported", "license": facts["license"], "family": facts["family"],
            "dimension": facts["dimension"], "prefixes": facts["prefixes"]}));
    }
    // Models the hook uses from elsewhere (for example a development checkout) are reported too.
    let elsewhere: Vec<&String> = used
        .iter()
        .filter(|u| {
            !rows.iter().any(|r| {
                r["path"]
                    .as_str()
                    .is_some_and(|p| same_model(u, Path::new(p)))
            })
        })
        .collect();
    Ok(
        json!({"models": rows, "memory_uses_from_elsewhere": elsewhere, "folder": models_root, "llama": cfg!(feature = "llama"),
            "gguf_runtime": gguf_runtime_json(state)}),
    )
}

/// The rustls crypto provider of the engine's own HTTPS clients: ring, the only one compiled in (`footnote-library` sets its own).
#[expect(
    deprecated,
    reason = "rustls wants post-quantum key exchange, which needs aws-lc-rs; ring is our only provider"
)]
pub(crate) fn ring_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    std::sync::Arc::new(rustls::crypto::ring::default_provider())
}

fn agent_config_with(https_only: bool) -> ureq::config::Config {
    use std::time::Duration;
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    let builder = ureq::Agent::config_builder()
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::Rustls)
                .root_certs(RootCerts::PlatformVerifier) // OS roots via rustls-platform-verifier, so company TLS proxies work (as in crawl.rs)
                .unversioned_rustls_crypto_provider(ring_provider())
                .build(),
        )
        .https_only(https_only)
        .max_redirects(5)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(30)))
        .timeout_global(Some(Duration::from_secs(1800)));
    #[cfg(any(test, debug_assertions))]
    let builder = if !https_only {
        builder.middleware(reject_non_https_unless_loopback)
    } else {
        builder
    };
    builder.build()
}

#[cfg(any(test, not(debug_assertions)))]
fn agent_config() -> ureq::config::Config {
    agent_config_with(true)
}

#[cfg(any(test, debug_assertions))]
fn reject_non_https_unless_loopback(
    req: ureq::http::Request<ureq::SendBody>,
    next: ureq::middleware::MiddlewareNext,
) -> std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    let uri = req.uri();
    if uri.scheme_str() != Some("https") {
        let loopback = uri.host().is_some_and(|h| {
            let h = h.trim_matches(['[', ']']);
            h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1"
        });
        if !loopback {
            return Err(ureq::Error::RequireHttpsOnly(uri.to_string()));
        }
    }
    next.handle(req)
}

pub(crate) fn agent() -> ureq::Agent {
    #[cfg(not(any(test, debug_assertions)))]
    {
        agent_config().into()
    }
    #[cfg(any(test, debug_assertions))]
    {
        // Unit and integration tests in debug builds bind plaintext loopback listeners; keep non-loopback HTTPS-only.
        agent_config_with(false).into()
    }
}

/// Perform GET following up to 5 redirects; in debug/test builds (where `agent()` has `https_only(false)` for
/// loopback listeners), enforce HTTPS or loopback on every redirect hop before connecting.
fn get_checked(url: &str) -> Result<ureq::http::Response<ureq::Body>> {
    #[cfg(not(any(test, debug_assertions)))]
    {
        agent()
            .get(url)
            .call()
            .with_context(|| format!("download {url}"))
    }
    #[cfg(any(test, debug_assertions))]
    {
        let mut current = url.to_string();
        for _ in 0..=5 {
            let parsed = url::Url::parse(&current).with_context(|| format!("download {url}"))?;
            let host = parsed
                .host_str()
                .unwrap_or_default()
                .trim_matches(['[', ']']);
            let loopback =
                host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1";
            if parsed.scheme() != "https" && !loopback {
                return Err(anyhow::Error::new(ureq::Error::RequireHttpsOnly(current))
                    .context(format!("download {url}")));
            }
            let resp = agent()
                .get(&current)
                .config()
                .max_redirects(0)
                .max_redirects_will_error(false)
                .build()
                .call()
                .with_context(|| format!("download {url}"))?;
            if matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308)
                && let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok())
            {
                let next = parsed
                    .join(loc)
                    .with_context(|| format!("download {url}"))?;
                current = next.to_string();
                continue;
            }
            return Ok(resp);
        }
        Err(anyhow::Error::new(ureq::Error::TooManyRedirects).context(format!("download {url}")))
    }
}

/// Stream `url` into `to`, failing if the response exceeds `max_bytes` and reporting progress against the announced size.
/// Enforces `no_links`, creates `to` privately (`create_private_file_new`), and syncs before returning (#685).
pub(crate) fn download(
    url: &str,
    to: &Path,
    max_bytes: u64,
    job: &mut footnote_core::jobs::Job,
) -> Result<()> {
    use std::io::Write;
    footnote_core::no_links(to).map_err(crate::update::fatal_err)?;
    let response = get_checked(url)?;
    let total = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    if let Some(len) = total
        && len > max_bytes
    {
        let _ = fs::remove_file(to);
        return Err(crate::update::fatal_err(anyhow::anyhow!(
            "download {url} announced {len} bytes, exceeding cap of {max_bytes} bytes"
        )));
    }
    let mut body = response.into_body();
    let mut reader = body.as_reader();
    let mut out =
        footnote_core::state::create_private_file_new(to).map_err(crate::update::fatal_err)?;
    let (mut buf, mut done) = (vec![0u8; 1 << 16], 0u64);
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("download {url}"))?;
        if n == 0 {
            break;
        }
        done += n as u64;
        if done > max_bytes {
            drop(out);
            let _ = fs::remove_file(to);
            return Err(crate::update::fatal_err(anyhow::anyhow!(
                "download {url} exceeded cap of {max_bytes} bytes (received {done} bytes)"
            )));
        }
        out.write_all(&buf[..n])
            .map_err(|e| crate::update::fatal_err(e.into()))?;
        job.progress(done, total);
    }
    out.sync_all()
        .map_err(|e| crate::update::fatal_err(e.into()))?;
    job.progress(done, total.or(Some(done)));
    Ok(())
}

pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    Ok(footnote_core::hash_reader(
        footnote_core::state::open_regular_read(path)?,
    )?)
}

/// The SHA-256 a release's `.sha256` file names: its first token, which must be exactly 64 hex digits (returned lowercase).
pub(crate) fn parse_checksum(text: &str) -> Result<String> {
    let sum = text
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    ensure!(
        sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()),
        "unreadable checksum file"
    );
    Ok(sum)
}

/// Read `url` as text, sending `user_agent`. The address is checked before any request: HTTPS only (and loopback in
/// debug builds, for tests), redirects cannot leave HTTPS, non-2xx statuses fail, and responses over 1 MiB are refused.
pub(crate) fn get_text(url: &str, user_agent: &str) -> Result<String> {
    crate::signing::fetch_text_with_limit(url, user_agent, 1024 * 1024)
}

/// One download checked before it is placed (see [`fetch_verified`]).
pub(crate) struct VerifiedDownload<'a> {
    pub state: &'a Path,
    /// The job that reports progress (`footnote jobs`): its kind and label.
    pub job_kind: &'a str,
    pub label: &'a str,
    pub url: &'a str,
    /// Where the file ends up, and the partial file it is downloaded to first.
    pub dest: &'a Path,
    pub part: &'a Path,
    pub max_bytes: u64,
    /// The SHA-256 the file must have; `None` accepts any digest (it is still returned).
    pub expected: Option<&'a str>,
    /// Delete a `dest` that no longer passes before downloading again, instead of keeping it until the rename replaces it.
    pub remove_stale: bool,
}

/// What [`fetch_verified`] placed: the file's SHA-256, what `check` returned, and whether `dest` was already there.
pub(crate) struct Fetched<T> {
    pub sha256: String,
    pub checked: T,
    pub cached: bool,
}

/// Download, verify and place one file. An existing `dest` whose SHA-256 matches `expected` and passes `check` is reused.
/// Otherwise any stale `part` is removed, `url` is streamed into it (at most `max_bytes`) inside a job, its SHA-256 is
/// held to `expected` (`mismatch(got)` is the error text), `check(part, got)` runs on the partial file, and only then is it
/// renamed over `dest`. Every failure removes `part`, so nothing unverified is left behind.
pub(crate) fn fetch_verified<T>(
    d: &VerifiedDownload<'_>,
    mismatch: impl Fn(&str) -> String,
    check: impl Fn(&Path, &str) -> Result<T>,
) -> Result<Fetched<T>> {
    footnote_core::no_links(d.dest).map_err(crate::update::fatal_err)?;
    footnote_core::no_links(d.part).map_err(crate::update::fatal_err)?;
    if fs::symlink_metadata(d.dest).is_ok_and(|m| m.is_file()) {
        let got = sha256_file(d.dest).map_err(crate::update::fatal_err)?;
        if d.expected.is_none_or(|e| got == e)
            && let Ok(checked) = check(d.dest, &got)
        {
            return Ok(Fetched {
                sha256: got,
                checked,
                cached: true,
            });
        }
        if d.remove_stale {
            let _ = fs::remove_file(d.dest);
        }
    }
    // A failed earlier attempt leaves nothing to trust: start over.
    let _ = fs::remove_file(d.part);
    let mut job = footnote_core::jobs::Job::start(d.state, d.job_kind, d.label, "bytes")
        .map_err(crate::update::fatal_err)?;
    let res = (|| {
        download(d.url, d.part, d.max_bytes, &mut job)?;
        let got = sha256_file(d.part).map_err(crate::update::fatal_err)?;
        if let Some(expected) = d.expected
            && got != expected
        {
            return Err(crate::update::fatal_err(anyhow::anyhow!(
                "{}",
                mismatch(&got)
            )));
        }
        let checked = check(d.part, &got).map_err(crate::update::fatal_err)?;
        footnote_core::state::rename_retrying(
            d.part,
            d.dest,
            std::time::Duration::from_millis(250),
        )
        .with_context(|| {
            format!(
                "could not place {} (stop any process using it and try again)",
                d.dest.display()
            )
        })
        .map_err(crate::update::fatal_err)?;
        Ok(Fetched {
            sha256: got,
            checked,
            cached: false,
        })
    })();
    if res.is_err() {
        let _ = fs::remove_file(d.part);
    }
    job.finish(&res);
    res
}

/// The manifest exactly as the former Python script wrote it (`json.dumps(indent=2)` plus a newline, in text mode, so CRLF on
/// Windows): a model's identity is the hash of these bytes.
fn manifest_text(r: &Recipe, files: &[(&str, String, u64, String)]) -> Result<String> {
    let s = |v: &str| serde_json::to_string(v);
    let entries = files
        .iter()
        .map(|(local, sha, bytes, url)| -> Result<String> {
            Ok(format!(
                "    {}: {{\n      \"sha256\": {},\n      \"bytes\": {bytes},\n      \"url\": {}\n    }}",
                s(local)?,
                s(sha)?,
                s(url)?
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    if r.is_reranker() {
        let runtime = if r.gguf() { "llama.cpp" } else { "onnx" };
        let mut obj = json!({
            "kind": "reranker",
            "repository": r.repo,
            "revision": r.revision,
            "license": r.license,
            "runtime": runtime,
            "pooling": "rank",
            "max_length": r.max_length,
            "dimension": 1,
            "quantization": r.quantization,
            "rerank_weight": r.rerank_weight.unwrap_or(footnote_search::rerank::DEFAULT_WEIGHT),
            "files": files.iter().map(|(local, sha, bytes, url)| (local.to_string(), json!({
                "sha256": sha,
                "bytes": bytes,
                "url": url,
            }))).collect::<serde_json::Map<String, Value>>(),
        });
        if !r.gguf() {
            obj["pad_token"] = json!(r.pad_token);
        }
        return Ok(format!("{}\n", serde_json::to_string_pretty(&obj)?));
    }
    if r.gguf() {
        // Byte-identical to the manifest the benchmark lab wrote for test 6 (LF on every platform), so vectors stay valid.
        // shortcut: pooling and width are Jina v5 nano's, generalise when a second GGUF model is offered.
        return Ok(format!(
            "{{
  \"repository\": {},
  \"revision\": {},
  \"license\": {},
  \"runtime\": \"llama.cpp\",
  \"files\": {{
{}
  }},
  \"pooling\": \"last\",
  \"query_prefix\": {},
  \"passage_prefix\": {},
  \"max_length\": {},
  \"dimension\": 768,
  \"quantization\": {}
}}
",
            s(r.repo)?,
            s(r.revision)?,
            s(r.license)?,
            entries.join(
                ",
"
            ),
            s(r.query_prefix)?,
            s(r.passage_prefix)?,
            r.max_length,
            s(r.quantization)?
        ));
    }
    let text = format!(
        "{{\n  \"repository\": {},\n  \"revision\": {},\n  \"files\": {{\n{}\n  }},\n  \"pooling\": \"attention-mask-mean-l2\",\n  \"query_prefix\": {},\n  \"passage_prefix\": {},\n  \"max_length\": {},\n  \"pad_token\": {},\n  \"dimension\": 384,\n  \"quantization\": {}\n}}\n",
        s(r.repo)?,
        s(r.revision)?,
        entries.join(",\n"),
        s(r.query_prefix)?,
        s(r.passage_prefix)?,
        r.max_length,
        s(r.pad_token)?,
        s(r.quantization)?
    );
    Ok(if cfg!(windows) {
        text.replace('\n', "\r\n")
    } else {
        text
    })
}

/// The optional GGUF runtime (#458) as `models list` reports it: whether this build can use one, whether it is installed and
/// passes its checks, and the command that installs it. Loads nothing.
fn gguf_runtime_json(state: &Path) -> Value {
    #[cfg(feature = "llama")]
    {
        let Some(spec) = crate::plugins::gguf_spec(env!("CARGO_PKG_VERSION")) else {
            return json!({"available": false, "installed": false, "ready": false,
                "reason": "the GGUF runtime is not built for this platform"});
        };
        let why = footnote_search::llama::verify_runtime(state).err();
        json!({
            "available": true,
            "id": spec.id,
            "installed": footnote_search::llama::runtime_receipt_path(state).exists(),
            "ready": why.is_none(),
            "reason": why.map(|e| format!("{e:#}")),
            "version": spec.version,
            "size_bytes": spec.estimated_bytes,
            "files": spec.files(),
            "command": format!("footnote plugins install {} --yes", spec.id),
        })
    }
    #[cfg(not(feature = "llama"))]
    {
        let _ = state;
        json!({"available": false, "installed": false, "ready": false,
            "reason": "this build of Footnote has no GGUF loader (`--features llama`)"})
    }
}

/// Before a GGUF model is downloaded (#458): `None` when the GGUF runtime is installed and verified, or was just installed with
/// consent (`yes`, or a company pre-approval); otherwise what to ask, with the runtime's version, files and size, and nothing
/// fetched.
#[cfg(feature = "llama")]
fn gguf_runtime_offer(state: &Path, name: &str, yes: bool) -> Result<Option<Value>> {
    let Some(offer) = crate::plugins::gguf_runtime_for_model(state, yes)? else {
        return Ok(None);
    };
    Ok(Some(json!({
        "needs_consent": true,
        "installed": false,
        "model": name,
        "runtime": offer["plugin"],
        "command": format!("footnote models install {name} --yes"),
        "note": "this model runs through the optional GGUF runtime (llama.cpp), downloaded and verified apart from Footnote; nothing was downloaded. Accept with --yes, or keep the default ONNX models, which need nothing more",
    })))
}

pub fn install(state: &Path, names: &[String], yes: bool) -> Result<Value> {
    ensure_models_writable()?;
    // A GGUF model needs the GGUF runtime: ask once, before anything is downloaded.
    for name in names {
        let r = recipe(name)?;
        if r.gguf() && !cfg!(feature = "llama") {
            bail!("`{name}` runs through llama.cpp, which this build of Footnote does not include");
        }
        #[cfg(feature = "llama")]
        if r.gguf()
            && let Some(offer) = gguf_runtime_offer(state, name, yes)?
        {
            return Ok(offer);
        }
    }
    #[cfg(not(feature = "llama"))]
    let _ = yes;
    let mut done = Vec::new();
    for name in names {
        let r = recipe(name)?;
        let dir = models_dir(state).join(r.name);
        ignore_models(state)?;
        let mut files = Vec::new();
        let mut wanted: Vec<(&str, &str)> = if r.gguf() {
            vec![(r.file, "model.gguf")]
        } else {
            vec![("tokenizer.json", "tokenizer.json"), (r.file, "model.onnx")]
        };
        wanted.extend_from_slice(r.extra_files);
        for &(remote, local) in &wanted {
            let path = dir.join(local);
            let url = format!(
                "https://huggingface.co/{}/resolve/{}/{remote}",
                r.repo, r.revision
            );
            let pinned = r.sha256.iter().find(|(f, _)| *f == local).map(|p| p.1);
            let max_bytes = r.download_bytes.saturating_add(16 * 1024 * 1024);
            let digest = fetch(state, r.name, &path, &url, max_bytes, pinned)?;
            files.push((local, digest, fs::metadata(&path)?.len(), url));
        }
        footnote_core::state::write_atomic_private(
            &dir.join("manifest.json"),
            manifest_text(r, &files)?.as_bytes(),
        )?;
        done.push(json!({"name": r.name, "path": dir, "license": (!r.license.is_empty()).then_some(r.license)}));
    }
    Ok(json!({"installed": done}))
}

/// Hundreds of MB that must never reach a repository, even if the state folder ends up inside a synced git folder.
fn ignore_models(state: &Path) -> Result<()> {
    if footnote_core::state::models_override().is_some() {
        return Ok(());
    }
    let models = models_dir(state);
    footnote_core::no_links(&models)?;
    let ignore = models.join(".gitignore");
    footnote_core::no_links(&ignore)?;
    if fs::symlink_metadata(&ignore).is_err() {
        fs::create_dir_all(&models)?;
        footnote_core::state::write_atomic_private(
            &ignore,
            b"# Downloaded models: never commit them.\n*\n",
        )?;
    }
    Ok(())
}

/// Download `url` to `path` unless present, verifying its sha256 against `pinned` on `.partial` before renaming into place.
fn fetch(
    state: &Path,
    name: &str,
    path: &Path,
    url: &str,
    max_bytes: u64,
    pinned: Option<&str>,
) -> Result<String> {
    footnote_core::no_links(path)?;
    let file = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path.parent().context("model file path")?)?;
            let mut partial = path.as_os_str().to_owned();
            partial.push(".partial");
            let partial = PathBuf::from(partial);
            let fetched = fetch_verified(
                &VerifiedDownload {
                    state,
                    job_kind: "models.install",
                    label: &format!("{name} {file}"),
                    url,
                    dest: path,
                    part: &partial,
                    max_bytes,
                    expected: pinned,
                    remove_stale: false,
                },
                |digest| {
                    format!(
                        "{name}/{file}: sha256 {digest} does not match the pinned {}; file removed",
                        pinned.unwrap_or_default()
                    )
                },
                |_, _| Ok(()),
            )?;
            return Ok(fetched.sha256);
        }
        Err(e) => return Err(e).with_context(|| format!("inspect {}", path.display())),
        Ok(meta) => {
            ensure!(meta.is_file(), "{} is not a regular file", path.display());
        }
    }
    let digest = sha256_file(path)?;
    if let Some(pinned) = pinned
        && digest != pinned
    {
        fs::remove_file(path)?;
        bail!("{name}/{file}: sha256 {digest} does not match the pinned {pinned}; file removed");
    }
    Ok(digest)
}

/// Point the memory hook at these installed models. Vectors for the new models are computed at the next session start.
pub fn use_models(state: &Path, names: &[String]) -> Result<Value> {
    let mut paths = Vec::new();
    for name in names {
        ensure!(
            recipe(name).is_ok() || valid_name(name),
            "unknown model `{name}`; `footnote models list` shows them"
        );
        let dir = models_dir(state).join(name);
        let manifest = dir.join("manifest.json");
        footnote_core::no_links(&manifest)?;
        if !manifest.exists() {
            bail!("`{name}` is not installed; run `footnote models install {name}` first");
        }
        let raw_manifest = String::from_utf8(footnote_core::bounded_read(&manifest)?)?;
        if footnote_search::manifest::ModelManifest::parse(&raw_manifest)?.is_reranker() {
            bail!(
                "`{name}` is a reranker model and cannot be used for embeddings; pass `--reranker {name}` instead"
            );
        }
        // #515: configuring a model this build cannot load leaves recall on keywords and new memories without vectors.
        let gguf = dir.join("model.gguf").exists();
        ensure!(
            cfg!(feature = "llama") || !gguf,
            "`{name}` runs through llama.cpp, which this build of Footnote does not include; install a release build (or build with `--features llama`) first"
        );
        // #458: nor without the GGUF runtime it runs on.
        ensure!(
            !gguf || footnote_search::gguf_runtime_ready_in(state),
            "`{name}` runs through the optional GGUF runtime (llama.cpp), which is not installed or did not pass its checks; `footnote plugins install gguf-runtime --yes` installs it (`footnote plugins list` shows its size)"
        );
        paths.push(dir.to_string_lossy().replace('\\', "/"));
    }
    if paths.is_empty() || paths.len() > 3 {
        bail!("give one to three models");
    }
    footnote_core::config::set_value(state, "memory", "models", json!(paths))?;
    Ok(
        json!({"memory_models": paths, "note": "vectors these models do not have yet are computed in the background at the next session start (none when only the folder changed)"}),
    )
}

/// Resolve a reranker specification to a validated model directory.
/// When `allow_path` is false (MCP/remote callers), only an installed folder name inside `models_dir(state)` is accepted.
pub fn resolve_reranker(state: &Path, spec: &str, allow_path: bool) -> Result<PathBuf> {
    let spec = spec.trim();
    ensure!(!spec.is_empty(), "reranker model name must not be empty");
    let dir = if valid_name(spec) {
        let candidate = models_dir(state).join(spec);
        if !candidate.exists() && allow_path && Path::new(spec).exists() {
            PathBuf::from(spec)
        } else {
            candidate
        }
    } else if allow_path {
        PathBuf::from(spec)
    } else {
        bail!(
            "reranker must be an installed model name inside Footnote's models folder, got `{spec}`"
        );
    };
    footnote_core::no_links(&dir)?;
    let manifest_path = dir.join("manifest.json");
    footnote_core::no_links(&manifest_path)?;
    if !manifest_path.is_file() {
        bail!(
            "reranker `{spec}` is not installed; run `footnote models install {spec}` or pass a valid reranker directory"
        );
    }
    let raw = String::from_utf8(footnote_core::bounded_read(&manifest_path)?)
        .with_context(|| format!("{} is not UTF-8", manifest_path.display()))?;
    footnote_search::manifest::ModelManifest::parse(&raw)?
        .validate_reranker()
        .with_context(|| format!("`{spec}` is not a valid reranker model"))?;
    std::fs::canonicalize(&dir).with_context(|| format!("resolve reranker {}", dir.display()))
}

/// An imported model's folder name: lowercase ASCII, digits, `-`, `_` and `.`, never a path or `..`.
fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

/// The folder name for an imported file: its stem, lowercased, other characters as `-`.
fn import_name(file: &Path) -> String {
    let stem = file
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let name: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    name.trim_matches(|c| c == '-' || c == '.')
        .chars()
        .take(64)
        .collect()
}

/// Query and passage prefixes for the model families Footnote knows: the catalogue's (Jina v5, E5) and the GGUF candidates
/// measured in `BENCHMARKS.md`. A family matches when all its
/// tokens are words of the file's name or the model's declared name. Any other model gets no prefixes, and its card says so.
struct Family {
    name: &'static str,
    tokens: &'static [&'static str],
    query_prefix: &'static str,
    passage_prefix: &'static str,
}

const FAMILIES: &[Family] = &[
    Family {
        name: "jina-v5",
        tokens: &["jina", "v5"],
        query_prefix: "Query: ",
        passage_prefix: "Document: ",
    },
    Family {
        name: "e5",
        tokens: &["e5"],
        query_prefix: "query: ",
        passage_prefix: "passage: ",
    },
    Family {
        name: "embeddinggemma",
        tokens: &["embeddinggemma"],
        query_prefix: "task: search result | query: ",
        passage_prefix: "title: none | text: ",
    },
    Family {
        name: "qwen3-embedding",
        tokens: &["qwen3", "embedding"],
        query_prefix: "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery: ",
        passage_prefix: "",
    },
];

/// The known family of a model with these names (file stem, declared name), if any.
fn family(names: &[&str]) -> Option<&'static Family> {
    let words: Vec<String> = names
        .iter()
        .flat_map(|n| n.split(|c: char| !c.is_ascii_alphanumeric()))
        .map(str::to_ascii_lowercase)
        .collect();
    FAMILIES
        .iter()
        .find(|f| f.tokens.iter().all(|t| words.iter().any(|w| w == t)))
}

/// Copy a GGUF embedding model into the models folder with a manifest, so `models use` can pick it (#556). The original file
/// stays where it is. Refused, with the reason, by a build without llama.cpp and for a file that is not an embedding model.
pub fn import(state: &Path, file: &Path) -> Result<Value> {
    ensure_models_writable()?;
    ensure!(
        cfg!(feature = "llama"),
        "this build of Footnote has no llama.cpp, so it cannot run a GGUF model; install a release build (or build with `--features llama`) first"
    );
    ensure!(
        footnote_search::gguf_runtime_ready_in(state),
        "importing a GGUF model needs the optional GGUF runtime (llama.cpp), which is not installed or did not pass its checks; `footnote plugins install gguf-runtime --yes` installs it"
    );
    import_checked(state, file, &load_check)
}

/// The last check before copying: llama.cpp loads the weights and gives the embedding width it will produce.
#[cfg(feature = "llama")]
fn load_check(file: &Path) -> Result<Option<usize>> {
    Ok(Some(footnote_search::llama::inspect(file)?.dimension))
}
#[cfg(not(feature = "llama"))]
fn load_check(_: &Path) -> Result<Option<usize>> {
    bail!("this build of Footnote has no llama.cpp")
}

/// `import` after the build check; `load` is llama.cpp's check (tests pass one that accepts a synthetic header).
/// Copies `file` into a private partial file first, then validates and hashes that exact private copy
/// to eliminate TOCTOU races between validation and copy (#685).
fn import_checked(
    state: &Path,
    file: &Path,
    load: &dyn Fn(&Path) -> Result<Option<usize>>,
) -> Result<Value> {
    ensure_models_writable()?;
    ensure!(
        file.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("gguf")),
        "{} is not a .gguf file",
        file.display()
    );
    footnote_core::no_links(file)?;
    let meta =
        fs::symlink_metadata(file).with_context(|| format!("cannot read {}", file.display()))?;
    ensure!(meta.is_file(), "not a file");
    let size = meta.len();
    let name = import_name(file);
    ensure!(
        valid_name(&name),
        "cannot name a model after {}",
        file.display()
    );
    ensure!(
        recipe(&name).is_err(),
        "`{name}` is a catalogue model; install it with `footnote models install {name}`"
    );
    let dir = models_dir(state).join(&name);
    footnote_core::no_links(&dir)?;
    match fs::symlink_metadata(&dir) {
        Ok(_) => bail!("a model named `{name}` is already installed"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("inspect {}", dir.display())),
    }
    let stem = file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    ignore_models(state)?;
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("a model named `{name}` is already installed");
        }
        Err(e) => return Err(e).with_context(|| format!("create {}", dir.display())),
    }
    let imported = (|| -> Result<_> {
        let partial = dir.join("model.gguf.partial");
        let mut dst = footnote_core::state::create_private_file_new(&partial)?;
        // Bounded by the size seen above: a file still growing is refused.
        let bytes = crate::update::copy_regular(file, &mut dst, size)
            .with_context(|| format!("copy {} into the models folder", file.display()))?;
        dst.sync_all()?;
        drop(dst);

        let info = crate::gguf::read(&partial)?
            .embedding()
            .with_context(|| format!("{} cannot be used for search", file.display()))?;
        let dimension = load(&partial)?.unwrap_or(info.dimension);
        let sha = sha256_file(&partial)?;
        fs::rename(&partial, dir.join("model.gguf"))?;
        let fam = family(&[&stem, &info.name]);
        let manifest = json!({
            "repository": "imported", "revision": "", "license": info.license, "source": file, "name": info.name,
            "architecture": info.architecture, "family": fam.map_or("", |f| f.name),
            "runtime": "llama.cpp", "files": {"model.gguf": {"sha256": sha, "bytes": bytes}},
            "pooling": info.pooling, "query_prefix": fam.map_or("", |f| f.query_prefix),
            "passage_prefix": fam.map_or("", |f| f.passage_prefix),
            "max_length": info.context.clamp(8, 512), "dimension": dimension, "quantization": "",
        });
        let manifest_bytes = serde_json::to_string_pretty(&manifest)? + "\n";
        footnote_core::state::write_atomic_private(
            &dir.join("manifest.json"),
            manifest_bytes.as_bytes(),
        )?;
        Ok((info, dimension, bytes, fam))
    })();
    let (info, dimension, bytes, fam) = match imported {
        Ok(v) => v,
        Err(e) => {
            // Only remove `dir` when this attempt created it exclusively via `fs::create_dir`.
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
    };
    let prefixes = match fam {
        Some(f) => format!(
            "It uses the {} family's query and passage prefixes.",
            f.name
        ),
        None => "No query or passage prefixes are known for it.".into(),
    };
    let license = if info.license.is_empty() {
        "Its licence is unknown: check the model card before use at work.".to_string()
    } else {
        format!("The file declares the licence {}.", info.license)
    };
    Ok(
        json!({"imported": true, "name": name, "path": dir, "bytes": bytes, "dimension": dimension, "pooling": info.pooling,
        "family": fam.map(|f| f.name), "license": (!info.license.is_empty()).then_some(&info.license),
        "note": format!("`footnote models use {name}` makes Footnote Memory use it; its vectors are computed at the next session start. {prefixes} {license}")}),
    )
}

/// What an imported model's manifest says about it, for `models list`.
fn imported_facts(dir: &Path) -> Value {
    let m = read_manifest(dir).unwrap_or_default();
    let text = |k: &str| m[k].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    json!({"license": text("license"), "family": text("family"), "dimension": m["dimension"],
        "prefixes": text("query_prefix").is_some() || text("passage_prefix").is_some()})
}

pub fn remove(state: &Path, name: &str) -> Result<Value> {
    ensure_models_writable()?;
    ensure!(
        recipe(name).is_ok() || valid_name(name),
        "unknown model `{name}`; `footnote models list` shows them"
    );
    let dir = models_dir(state).join(name);
    if in_use(state)?.iter().any(|u| same_model(u, &dir)) {
        bail!("`{name}` is used by Footnote Memory; switch with `footnote models use` first");
    }
    if !dir.exists() {
        return Ok(json!({"removed": false, "name": name}));
    }
    footnote_core::no_links(&dir)?;
    fs::remove_dir_all(&dir)?;
    Ok(json!({"removed": true, "name": name}))
}

/// French share of a corpus sample from function words: an estimate, not a language detector.
fn corpus_language(db: &Path) -> Result<Value> {
    let c = crate::app::open(db, false)?;
    let mut s = c.prepare("SELECT text FROM chunks ORDER BY id LIMIT 400")?;
    let texts: Vec<String> = s
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let (mut fr, mut en) = (0usize, 0usize);
    for t in &texts {
        for w in t
            .split(|ch: char| !ch.is_alphabetic())
            .map(str::to_lowercase)
        {
            match w.as_str() {
                "le" | "la" | "les" | "des" | "est" | "une" | "pour" | "que" | "dans" | "avec"
                | "sur" | "pas" => fr += 1,
                "the" | "and" | "is" | "of" | "to" | "for" | "that" | "with" | "on" | "not"
                | "are" | "this" => en += 1,
                _ => {}
            }
        }
    }
    let share = if fr + en == 0 {
        0.0
    } else {
        fr as f64 / (fr + en) as f64
    };
    let label = if fr + en < 50 {
        "too little text"
    } else if share >= 0.8 {
        "French"
    } else if share > 0.2 {
        "mixed French and English"
    } else {
        "English"
    };
    Ok(
        json!({"estimate": label, "french_share": (share * 100.0).round() / 100.0, "chunks_sampled": texts.len()}),
    )
}

/// Static model selection matrix (`licence × hardware × language`, `BENCHMARKS.md` + `docs/MODELS.md`).
fn selection_matrix() -> Value {
    json!([
        {
            "name": "bekko-a8m",
            "license": "MIT",
            "commercial_ok": true,
            "runtime": "onnx",
            "download_mb": 164.5,
            "languages": ["en", "fr", "mixed"],
            "status": "default",
            "setup": "footnote models install bekko-a8m gte-small && footnote models use bekko-a8m gte-small"
        },
        {
            "name": "gte-small",
            "license": "MIT",
            "commercial_ok": true,
            "runtime": "onnx",
            "download_mb": 34.7,
            "languages": ["en", "mixed"],
            "status": "default",
            "setup": "footnote models install bekko-a8m gte-small && footnote models use bekko-a8m gte-small"
        },
        {
            "name": "jina-v5-nano",
            "license": "CC-BY-NC-4.0 (no commercial use)",
            "commercial_ok": false,
            "runtime": "llama.cpp",
            "download_mb": 232.9,
            "languages": ["fr", "mixed"],
            "status": "recommended_non_commercial",
            "setup": "footnote models install jina-v5-nano && footnote models use jina-v5-nano"
        },
        {
            "name": "jina-v5-small",
            "license": "CC-BY-NC-4.0 (no commercial use)",
            "commercial_ok": false,
            "runtime": "llama.cpp (import)",
            "download_mb": 639.0,
            "languages": ["fr", "mixed"],
            "status": "evaluated_not_adopted",
            "setup": "footnote models import <v5-small-retrieval-Q8_0.gguf>"
        },
        {
            "name": "embeddinggemma-300m",
            "license": "Gemma Terms (check licence before commercial use)",
            "commercial_ok": false,
            "runtime": "llama.cpp (import)",
            "download_mb": 334.0,
            "languages": ["en", "mixed"],
            "status": "evaluated_not_adopted",
            "setup": "footnote models import <embeddinggemma-300M-Q8_0.gguf>"
        },
        {
            "name": "e5-small",
            "license": "MIT",
            "commercial_ok": true,
            "runtime": "onnx",
            "download_mb": 135.4,
            "languages": ["en", "fr", "mixed"],
            "status": "evaluated_below_default",
            "setup": "footnote models install e5-small"
        },
        {
            "name": "minilm",
            "license": "Apache-2.0",
            "commercial_ok": true,
            "runtime": "onnx",
            "download_mb": 135.4,
            "languages": ["en", "fr", "mixed"],
            "status": "evaluated_below_default",
            "setup": "footnote models install minilm"
        }
    ])
}

/// Recommendation from Footnote's own measured results only; where nothing was measured, it says so (#31).
pub fn recommend(
    db: Option<&Path>,
    commercial_only: bool,
    language_override: Option<&str>,
) -> Result<Value> {
    let hardware = crate::hardware::detect();
    let language = db.map(corpus_language).transpose()?;
    let language_profile = match language_override {
        Some(l) => l,
        None => match language.as_ref().and_then(|l| l["estimate"].as_str()) {
            Some("French") => "fr",
            Some("mixed French and English") => "mixed",
            Some("English") => "en",
            _ => "unknown",
        },
    };
    let french = matches!(language_profile, "fr" | "mixed");
    let english = language_profile == "en";

    let mut consider: Vec<&str> = Vec::new();
    let mut reasons = vec![json!(
        "The default pair (bekko-a8m + gte-small, MIT) is the shipped default across English, French, and mixed workloads, chosen with benchmark protocol v1 (BENCHMARKS.md)."
    )];
    if french {
        if commercial_only {
            reasons.push(json!(
                "Commercial licence filter active: keeping the MIT default pair (bekko-a8m + gte-small) paired with footnote_subword_v2 French elision stripping (+0.0181 Alloprof lexical / +0.0083 hybrid nDCG@10, ADR 0005). Optional jina-v5-nano/small models carry CC-BY-NC-4.0 (no commercial use) and are excluded."
            ));
        } else {
            consider.push("jina-v5-nano");
            reasons.push(json!(
                "French or mixed corpus: jina-v5-nano (Q8_0 GGUF, runs on the optional GGUF runtime: `footnote plugins install gguf-runtime --yes`) scored +0.083 mixed (0.572 vs 0.489) and +0.103 French (0.578 vs 0.473 Alloprof) nDCG@10 at 69 ms search p95 (vs 42 ms for the pair) in BENCHMARKS.md. Licence CC-BY-NC-4.0: no commercial use. Install with `footnote models install jina-v5-nano`."
            ));
        }
    } else if english {
        reasons.push(json!(
            "English corpus: keep the MIT default pair (bekko-a8m + gte-small). Larger GGUF models evaluated in ADR 0008 (DOC-21, including embeddinggemma-300m and 0.6B models) did not clear unseen held-out quality, speed, and RAM gates. Custom GGUF models can still be loaded with `footnote models import <file.gguf>`."
        ));
    }

    if hardware["discrete_gpu"].is_string()
        || hardware["gpus"].as_array().is_some_and(|g| !g.is_empty())
    {
        let vulkan = hardware["vulkan_driver"].as_bool().unwrap_or(false);
        reasons.push(json!(format!(
            "GPU detected: interactive search queries stay on CPU (single-query DirectML was 10x to 34x slower than CPU on Radeon RX 6800, BENCHMARKS.md). For bulk GGUF Library embedding (`INF-31`: 83.8–85.0 chunks/s at 166 MiB VRAM on jina-v5-nano), enable Vulkan with `footnote gpu enable`{}",
            if vulkan { "." } else { " after installing your GPU vendor's Vulkan driver (vulkan-1.dll)." }
        )));
    }
    if hardware["ram_bytes"]
        .as_u64()
        .is_some_and(|b| b > 0 && b < 8 * 1024 * 1024 * 1024)
    {
        reasons.push(json!(
            "Constrained RAM (< 8 GiB): use `footnote config set memory.resident false` (no resident daemon, which holds about 280 MB with the default models loaded, INF-35) or rely on lexical-only Tantivy retrieval (0 MB model RAM, 3.79 ms p50)."
        ));
    }
    Ok(json!({
        "hardware": hardware,
        "corpus_language": language,
        "language": language_profile,
        "commercial_only": commercial_only,
        "recommended": DEFAULT_PAIR,
        "consider": consider,
        "reasons": reasons,
        "playbook": "docs/MODELS.md",
        "matrix": selection_matrix(),
    }))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn links_are_not_hashed_and_an_oversized_manifest_is_not_read() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("real");
        std::fs::write(&real, b"x").unwrap();
        let link = t.path().join("link");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real, &link);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&real, &link);
        // Windows without Developer Mode cannot create a file link; the size check below still runs.
        if linked.is_ok() {
            assert!(super::sha256_file(&link).is_err());
        }
        let mut manifest = br#"{"license":"mit"}"#.to_vec();
        manifest.resize(2 * 1024 * 1024, b' ');
        std::fs::write(t.path().join("manifest.json"), manifest).unwrap();
        assert!(super::imported_facts(t.path())["license"].is_null());
    }

    #[test]
    fn sha256_file_matches_a_golden_multi_chunk_digest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("blob.bin");
        let data: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        std::fs::write(&file, data).unwrap();
        assert_eq!(
            super::sha256_file(&file).unwrap(),
            "e24bc62381f1224fbbb74688663f8f9743b9680b193edd666835e97b06e730eb"
        );
    }

    #[test]
    fn imported_names_are_folder_safe() {
        assert_eq!(
            super::import_name(Path::new("D:/m/Qwen3-Embedding-0.6B-Q8_0.gguf")),
            "qwen3-embedding-0.6b-q8_0"
        );
        assert_eq!(super::import_name(Path::new("../..gguf")), "");
        for bad in ["", "..", ".hidden", "a/b", "a\\b", "Upper", &"x".repeat(65)] {
            assert!(!super::valid_name(bad), "{bad}");
        }
        assert!(super::valid_name("bge-m3-q8_0"));
    }

    /// An imported model shows in the list, can be used and then removed; a bad name or a non-GGUF file is refused.
    #[test]
    fn an_imported_model_is_listed_used_and_removed() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let dir = super::models_dir(state).join("my-embed");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("manifest.json"), "{}").unwrap();
        std::fs::write(dir.join("model.gguf"), b"1234").unwrap();
        let list = super::list(state).unwrap();
        let row = list["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == "my-embed")
            .unwrap()
            .clone();
        assert_eq!(
            (row["imported"].clone(), row["bytes"].clone()),
            (serde_json::json!(true), serde_json::json!(4))
        );
        let used = super::use_models(state, &["my-embed".into()]);
        if !footnote_search::gguf_runtime_ready_in(state) {
            // #515, #458: a GGUF model is refused by a build or an installation that cannot load it; the rest needs it
            // configured.
            assert!(used.unwrap_err().to_string().contains("llama.cpp"));
            return;
        }
        used.unwrap();
        assert!(
            super::list(state).unwrap()["memory_uses_from_elsewhere"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            super::remove(state, "my-embed").is_err(),
            "removed while in use"
        );
        assert!(super::use_models(state, &["../outside".into()]).is_err());
        assert!(super::import(state, &t.path().join("notes.txt")).is_err());
    }

    fn embedding_gguf(arch: &str, name: &str, license: Option<&str>) -> Vec<u8> {
        use crate::gguf::Meta;
        let mut keys = vec![
            ("general.architecture".to_string(), Meta::Str(arch.into())),
            ("general.name".to_string(), Meta::Str(name.into())),
            (format!("{arch}.pooling_type"), Meta::Int(3)),
            (format!("{arch}.embedding_length"), Meta::Int(1024)),
            (format!("{arch}.context_length"), Meta::Int(32768)),
        ];
        if let Some(l) = license {
            keys.push(("general.license".into(), Meta::Str(l.into())));
        }
        let keys: Vec<(&str, Meta)> = keys.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        crate::gguf::synthetic(&keys)
    }

    /// #556: a build without llama.cpp refuses an import with the reason, before reading the file.
    #[cfg(not(feature = "llama"))]
    #[test]
    fn a_build_without_llama_refuses_an_import() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("tiny.gguf");
        std::fs::write(&file, embedding_gguf("qwen3", "Tiny", None)).unwrap();
        let err = super::import(&t.path().join("state"), &file)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no llama.cpp"), "{err}");
        assert!(!super::models_dir(&t.path().join("state")).exists());
    }

    /// #556: with llama.cpp, a file whose weights it cannot load is refused and nothing is left in the models folder.
    #[cfg(feature = "llama")]
    #[test]
    fn llama_refuses_a_header_without_weights() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("tiny.gguf");
        std::fs::write(&file, embedding_gguf("qwen3", "Tiny", None)).unwrap();
        assert!(super::import(t.path(), &file).is_err());
        assert!(!super::models_dir(t.path()).join("tiny").exists());
    }

    /// #556: a chat model or reranker is refused before anything is copied.
    #[test]
    fn a_gguf_that_is_not_an_embedding_model_is_refused() {
        use crate::gguf::Meta;
        let t = tempfile::tempdir().unwrap();
        let chat = t.path().join("chat-7b.gguf");
        std::fs::write(
            &chat,
            crate::gguf::synthetic(&[
                ("general.architecture", Meta::Str("llama".into())),
                ("llama.embedding_length", Meta::Int(4096)),
            ]),
        )
        .unwrap();
        let err = format!(
            "{:#}",
            super::import_checked(t.path(), &chat, &|_| Ok(None)).unwrap_err()
        );
        assert!(err.contains("not an embedding model"), "{err}");
        let fake = t.path().join("fake.gguf");
        std::fs::write(&fake, b"not a model").unwrap();
        assert!(super::import_checked(t.path(), &fake, &|_| Ok(None)).is_err());
        assert!(!super::models_dir(t.path()).join("chat-7b").exists());
        assert!(!super::models_dir(t.path()).join("fake").exists());
    }

    /// #556: an embedding GGUF is copied (the original stays), with a manifest llama.cpp can load, the family's prefixes and
    /// an unknown licence reported as such; a second import of the same name is refused.
    #[test]
    fn an_embedding_gguf_is_copied_with_its_manifest() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let file = t.path().join("Qwen3-Embedding-Tiny-Q8_0.gguf");
        let bytes = embedding_gguf("qwen3", "Qwen3 Embedding Tiny", None);
        std::fs::write(&file, &bytes).unwrap();
        let out = super::import_checked(&state, &file, &|_| Ok(None)).unwrap();
        assert!(file.exists(), "the original stays where it is");
        let dir = super::models_dir(&state).join("qwen3-embedding-tiny-q8_0");
        assert_eq!(out["name"], "qwen3-embedding-tiny-q8_0");
        assert_eq!(std::fs::read(dir.join("model.gguf")).unwrap(), bytes);
        let m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(
            (
                &m["runtime"],
                &m["pooling"],
                &m["dimension"],
                &m["max_length"],
                &m["family"]
            ),
            (
                &serde_json::json!("llama.cpp"),
                &serde_json::json!("last"),
                &serde_json::json!(1024),
                &serde_json::json!(512),
                &serde_json::json!("qwen3-embedding")
            )
        );
        assert_eq!(
            m["files"]["model.gguf"]["sha256"].as_str().unwrap(),
            super::sha256_file(&file).unwrap()
        );
        assert!(m["query_prefix"].as_str().unwrap().ends_with("Query: "));
        assert!(out["note"].as_str().unwrap().contains("licence is unknown"));
        let row = super::list(&state).unwrap()["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "qwen3-embedding-tiny-q8_0")
            .unwrap()
            .clone();
        assert_eq!(
            (&row["license"], &row["prefixes"], &row["dimension"]),
            (
                &serde_json::Value::Null,
                &serde_json::json!(true),
                &serde_json::json!(1024)
            )
        );
        let again = super::import_checked(&state, &file, &|_| Ok(None)).unwrap_err();
        assert!(again.to_string().contains("already installed"));

        // an unknown family gets no prefixes; a declared licence is kept
        let other = t.path().join("my-embed.gguf");
        std::fs::write(
            &other,
            embedding_gguf("bert", "My Embed", Some("apache-2.0")),
        )
        .unwrap();
        super::import_checked(&state, &other, &|_| Ok(Some(384))).unwrap();
        let m: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(super::models_dir(&state).join("my-embed/manifest.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (&m["query_prefix"], &m["license"], &m["dimension"]),
            (
                &serde_json::json!(""),
                &serde_json::json!("apache-2.0"),
                &serde_json::json!(384)
            )
        );
    }

    #[test]
    fn known_families_match_on_whole_words() {
        let name = |n: &[&str]| super::family(n).map(|f| f.name);
        assert_eq!(
            name(&["v5-nano-retrieval-Q8_0", "Jina Embeddings V5 Text Nano"]),
            Some("jina-v5")
        );
        assert_eq!(name(&["multilingual-e5-small-q8_0", ""]), Some("e5"));
        assert_eq!(
            name(&["embeddinggemma-300M-Q8_0", ""]),
            Some("embeddinggemma")
        );
        assert_eq!(
            name(&["Qwen3-Embedding-0.6B-Q8_0", ""]),
            Some("qwen3-embedding")
        );
        assert_eq!(name(&["bge-m3-q8_0", "be5t"]), None);
    }

    /// Same bytes as the manifest the lab wrote for test 6, so a model's identity (the manifest hash) does not change.
    #[test]
    fn nano_manifest_matches_the_benchmarked_one() {
        let r = super::recipe("jina-v5-nano").unwrap();
        let url = "https://huggingface.co/jinaai/jina-embeddings-v5-text-nano-retrieval-GGUF/resolve/59cfaceeeb7d738c404659435af4c0da74d06c96/v5-nano-retrieval-Q8_0.gguf";
        let files = [(
            "model.gguf",
            r.sha256[0].1.to_string(),
            232883776,
            url.to_string(),
        )];
        let expected = r#"{
  "repository": "jinaai/jina-embeddings-v5-text-nano-retrieval-GGUF",
  "revision": "59cfaceeeb7d738c404659435af4c0da74d06c96",
  "license": "CC-BY-NC-4.0 (no commercial use)",
  "runtime": "llama.cpp",
  "files": {
    "model.gguf": {
      "sha256": "86b6e6279e9b9e71389f02a082764a2ac2b15a50e37482c26f98d69092f12442",
      "bytes": 232883776,
      "url": "https://huggingface.co/jinaai/jina-embeddings-v5-text-nano-retrieval-GGUF/resolve/59cfaceeeb7d738c404659435af4c0da74d06c96/v5-nano-retrieval-Q8_0.gguf"
    }
  },
  "pooling": "last",
  "query_prefix": "Query: ",
  "passage_prefix": "Document: ",
  "max_length": 512,
  "dimension": 768,
  "quantization": "Q8_0"
}
"#;
        assert_eq!(
            super::manifest_text(r, &files).unwrap(),
            expected.replace("\r\n", "\n")
        );
    }

    #[test]
    fn recommend_filters_non_commercial_models_and_includes_matrix() {
        let fr = super::recommend(None, false, Some("fr")).unwrap();
        assert_eq!(fr["language"], "fr");
        assert_eq!(fr["commercial_only"], false);
        assert_eq!(fr["consider"], serde_json::json!(["jina-v5-nano"]));
        assert_eq!(fr["playbook"], "docs/MODELS.md");

        let fr_comm = super::recommend(None, true, Some("fr")).unwrap();
        assert_eq!(fr_comm["commercial_only"], true);
        assert_eq!(
            fr_comm["recommended"],
            serde_json::json!(["bekko-a8m", "gte-small"])
        );
        assert_eq!(fr_comm["consider"], serde_json::json!([]));

        let en = super::recommend(None, false, Some("en")).unwrap();
        assert_eq!(en["language"], "en");
        assert_eq!(en["consider"], serde_json::json!([]));
        let matrix = en["matrix"].as_array().unwrap();
        assert!(
            matrix
                .iter()
                .any(|m| m["name"] == "bekko-a8m" && m["commercial_ok"] == true)
        );
        assert!(
            matrix
                .iter()
                .any(|m| m["name"] == "jina-v5-nano" && m["commercial_ok"] == false)
        );
    }

    #[test]
    fn model_http_client_uses_rustls_with_platform_verifier() {
        use std::time::Duration;
        let cfg = super::agent_config();
        assert_eq!(cfg.tls_config().provider(), ureq::tls::TlsProvider::Rustls);
        assert!(matches!(
            cfg.tls_config().root_certs(),
            ureq::tls::RootCerts::PlatformVerifier
        ));
        assert!(
            cfg.tls_config()
                .unversioned_rustls_crypto_provider()
                .is_some()
        );
        assert!(cfg.https_only());
        assert_eq!(cfg.max_redirects(), 5);
        assert_eq!(cfg.timeouts().connect, Some(Duration::from_secs(15)));
        assert_eq!(cfg.timeouts().recv_response, Some(Duration::from_secs(30)));
        assert_eq!(cfg.timeout_per_read(), Some(Duration::from_secs(30)));
        assert_eq!(cfg.timeouts().global, Some(Duration::from_secs(1800)));

        let err = super::agent()
            .get("http://example.com/model.onnx")
            .call()
            .unwrap_err();
        assert!(matches!(err, ureq::Error::RequireHttpsOnly(_)), "{err:?}");
    }

    /// The provider is set by hand (`ureq/rustls-no-provider`); without it ureq panics on the first HTTPS connection.
    #[test]
    fn model_http_client_starts_a_tls_handshake() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut first = [0u8; 1];
            listener.accept().unwrap().0.read_exact(&mut first).unwrap();
            first[0]
        });
        let agent = super::agent();
        assert!(agent.get(&url).call().is_err());
        assert_eq!(server.join().unwrap(), 0x16, "a TLS handshake record");
    }

    #[test]
    fn model_http_client_enforces_redirect_limit_and_timeouts() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        // 6 redirect hops exceed max_redirects(5).
        let redirect_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let r_addr = redirect_listener.local_addr().unwrap();
        let r_srv = std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = redirect_listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let err = super::agent()
            .get(&format!("http://{r_addr}/start"))
            .call()
            .unwrap_err();
        assert!(matches!(err, ureq::Error::TooManyRedirects), "{err:?}");
        drop(r_srv);

        // A stalled server that accepts without answering triggers recv_response timeout.
        let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let s_addr = stall_listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let s_srv = std::thread::spawn(move || {
            if let Ok((stream, _)) = stall_listener.accept() {
                let _ = rx.recv_timeout(Duration::from_secs(2));
                drop(stream);
            }
        });
        let err = super::agent()
            .get(&format!("http://{s_addr}/hang"))
            .config()
            .timeout_recv_response(Some(Duration::from_millis(120)))
            .build()
            .call()
            .unwrap_err();
        let _ = tx.send(());
        let _ = s_srv.join();
        assert!(matches!(err, ureq::Error::Timeout(_)), "{err:?}");
    }

    #[test]
    fn parse_checksum_takes_64_hex_digits_lowercased() {
        let sum = "AB".repeat(32);
        assert_eq!(
            super::parse_checksum(&format!("{sum}  file.exe\n")).unwrap(),
            sum.to_lowercase()
        );
        for bad in ["", "abc", &"z".repeat(64), &"a".repeat(65), &"é".repeat(32)] {
            assert!(super::parse_checksum(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn fetch_verifies_sha256_on_partial_before_renaming_to_final_path() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let model_path = state.join("models/test-model/model.onnx");
        let partial_path = model_path.with_extension("onnx.partial");
        let good_bytes = b"valid-model-weights-payload";
        let good_sha = footnote_core::hash(good_bytes);
        let bad_sha = "f".repeat(64);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    good_bytes.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(good_bytes);
            }
        });

        // 1. Hash mismatch fails before renaming .partial -> final model_path.
        let url = format!("http://{addr}/model.onnx");
        let err = super::fetch(
            &state,
            "test-model",
            &model_path,
            &url,
            1024 * 1024,
            Some(&bad_sha),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("sha256"), "{err}");
        assert!(
            !model_path.exists(),
            "final model file must never exist after a sha256 mismatch"
        );
        assert!(
            !partial_path.exists(),
            ".partial file must be removed after a sha256 mismatch"
        );
        let jobs = footnote_core::jobs::list(&state).unwrap();
        assert!(
            jobs["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["kind"] == "models.install" && j["state"] == "failed")
        );

        // 2. Matching hash verifies .partial and atomically renames to final model_path.
        let digest = super::fetch(
            &state,
            "test-model",
            &model_path,
            &url,
            1024 * 1024,
            Some(&good_sha),
        )
        .unwrap();
        assert_eq!(digest, good_sha);
        assert_eq!(std::fs::read(&model_path).unwrap(), good_bytes);
        assert!(!partial_path.exists());
        let jobs = footnote_core::jobs::list(&state).unwrap();
        assert!(
            jobs["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["kind"] == "models.install" && j["state"] == "done")
        );
        let _ = srv.join();
    }

    #[test]
    fn calibrated_floors_resolve_default_pair_jina_manifest_and_uncalibrated() {
        let t = tempfile::tempdir().unwrap();
        let bekko = t.path().join("bekko-a8m");
        let gte = t.path().join("gte-small");
        let jina = t.path().join("jina-v5-nano");
        let custom_calibrated = t.path().join("custom-cal");
        let custom_uncalibrated = t.path().join("custom-raw");
        for d in [
            &bekko,
            &gte,
            &jina,
            &custom_calibrated,
            &custom_uncalibrated,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            custom_calibrated.join("manifest.json"),
            r#"{"cos_floor": 0.44, "skill_cosine_gate": 0.51}"#,
        )
        .unwrap();
        std::fs::write(custom_uncalibrated.join("manifest.json"), r#"{}"#).unwrap();

        // Empty -> None / default skill gate
        assert_eq!(super::calibrated_cos_floor(&[]), None);
        // Default MIT pair in either order -> 0.65
        assert_eq!(
            super::calibrated_cos_floor(&[bekko.clone(), gte.clone()]),
            Some(0.65)
        );
        assert_eq!(
            super::calibrated_cos_floor(&[gte.clone(), bekko.clone()]),
            Some(0.65)
        );
        // Opt-in jina-v5-nano -> 0.48
        assert_eq!(
            super::calibrated_cos_floor(std::slice::from_ref(&jina)),
            Some(0.48)
        );
        // Custom manifest override -> 0.44
        assert_eq!(
            super::calibrated_cos_floor(std::slice::from_ref(&custom_calibrated)),
            Some(0.44)
        );
        // Uncalibrated custom model -> None (fail safe)
        assert_eq!(
            super::calibrated_cos_floor(std::slice::from_ref(&custom_uncalibrated)),
            None
        );
        assert_eq!(
            super::calibrated_cos_floor(&[jina.clone(), custom_uncalibrated.clone()]),
            None
        );

        #[cfg(feature = "library")]
        {
            assert_eq!(super::calibrated_skill_gate(&[]), 0.65);
            assert_eq!(super::calibrated_skill_gate(&[bekko, gte]), 0.65);
            assert_eq!(
                super::calibrated_skill_gate(std::slice::from_ref(&jina)),
                0.52
            );
            assert_eq!(super::calibrated_skill_gate(&[custom_calibrated]), 0.51);
            assert_eq!(
                super::calibrated_skill_gate(std::slice::from_ref(&custom_uncalibrated)),
                0.65
            );
            assert_eq!(
                super::calibrated_skill_gate(&[jina, custom_uncalibrated]),
                0.65
            );
        }
    }

    #[test]
    fn download_caps_streaming_body_above_max_bytes_and_removes_partial() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let partial = t.path().join("file.part");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = vec![b'a'; 128 * 1024];
        let srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let header = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&payload);
            }
        });

        let mut job = footnote_core::jobs::Job::start(&state, "test.dl", "over", "bytes").unwrap();
        let url = format!("http://{addr}/over.bin");
        let err = super::download(&url, &partial, 1024, &mut job)
            .unwrap_err()
            .to_string();
        assert!(err.contains("1024"), "expected cap in error: {err}");
        assert!(
            !partial.exists(),
            "partial file must be removed when streaming exceeds max_bytes"
        );
        let _ = srv.join();
    }

    #[test]
    fn download_rejects_content_length_above_max_bytes_without_creating_file() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let partial = t.path().join("file.part");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let header = "HTTP/1.1 200 OK\r\nContent-Length: 2048\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(header.as_bytes());
            }
        });

        let mut job = footnote_core::jobs::Job::start(&state, "test.dl", "cl", "bytes").unwrap();
        let url = format!("http://{addr}/cl.bin");
        let err = super::download(&url, &partial, 1024, &mut job)
            .unwrap_err()
            .to_string();
        assert!(err.contains("1024"), "expected cap in error: {err}");
        assert!(
            !partial.exists(),
            "partial file must not exist when Content-Length exceeds max_bytes"
        );
        let _ = srv.join();
    }

    #[test]
    fn download_succeeds_at_exact_max_bytes() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let partial = t.path().join("file.part");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = vec![b'z'; 1024];
        let expected = payload.clone();
        let srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&payload);
            }
        });

        let mut job = footnote_core::jobs::Job::start(&state, "test.dl", "exact", "bytes").unwrap();
        let url = format!("http://{addr}/exact.bin");
        super::download(&url, &partial, 1024, &mut job).unwrap();
        assert_eq!(std::fs::read(&partial).unwrap(), expected);
        let _ = srv.join();
    }

    #[test]
    fn valid_name_blocks_dot_dot_sequences() {
        assert!(super::valid_name("my-model_1.0"));
        assert!(!super::valid_name(".."));
        assert!(!super::valid_name("a..b"));
        assert!(!super::valid_name("foo.."));
        assert!(!super::valid_name("..foo"));
    }

    #[test]
    fn import_checked_validates_private_copy_and_rejects_symlinks() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let src = t.path().join("custom-embed.gguf");
        std::fs::write(&src, embedding_gguf("qwen3", "Custom", None)).unwrap();

        let seen = std::cell::RefCell::new(None::<std::path::PathBuf>);
        let out = super::import_checked(&state, &src, &|p| {
            *seen.borrow_mut() = Some(p.to_path_buf());
            Ok(Some(384))
        })
        .unwrap();
        assert_eq!(out["imported"], true);

        // TOCTOU fix: `load` must validate the copied private `.partial` file inside `models_dir(state)`,
        // never the caller-controlled `src` path.
        let validated_path = seen.into_inner().expect("load callback should run");
        assert_ne!(validated_path, src);
        assert!(
            validated_path.starts_with(super::models_dir(&state)),
            "expected validated path inside models dir, got {}",
            validated_path.display()
        );
        assert!(
            super::models_dir(&state)
                .join("custom-embed")
                .join("manifest.json")
                .is_file()
        );

        // Symlinked source file must be rejected by `no_links`.
        let sym = t.path().join("linked-embed.gguf");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&src, &sym).is_ok();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&src, &sym).is_ok();
        if linked {
            assert!(super::import_checked(&state, &sym, &|_| Ok(Some(384))).is_err());
        }
    }

    #[test]
    fn concurrent_imports_isolate_loser_from_winner() {
        use std::sync::{Arc, Barrier};

        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("race-model.gguf");
        let bytes = embedding_gguf("qwen3", "Race Model", None);
        std::fs::write(&src, &bytes).unwrap();

        for iter in 0..40 {
            let state = t.path().join(format!("state-{iter}"));
            let barrier = Arc::new(Barrier::new(2));
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let state = state.clone();
                    let src = src.clone();
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        super::import_checked(&state, &src, &|_| Ok(Some(384)))
                    })
                })
                .collect();
            let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let ok_count = results.iter().filter(|r| r.is_ok()).count();
            let errs: Vec<_> = results
                .iter()
                .filter_map(|r| r.as_ref().err().map(|e| format!("{e:#}")))
                .collect();
            assert_eq!(
                ok_count, 1,
                "iter {iter}: expected exactly one winning import, got {ok_count} ok and errors {errs:?}"
            );
            assert!(
                errs[0].contains("already installed"),
                "iter {iter}: expected losing import to report already installed, got: {}",
                errs[0]
            );
            let dir = super::models_dir(&state).join("race-model");
            assert_eq!(
                std::fs::read(dir.join("model.gguf")).unwrap(),
                bytes,
                "iter {iter}: winning model.gguf must survive losing import"
            );
            assert!(
                dir.join("manifest.json").is_file(),
                "iter {iter}: winning manifest.json must survive losing import"
            );
            assert!(
                !dir.join("model.gguf.partial").exists(),
                "iter {iter}: no partial file should remain"
            );
        }
    }

    #[test]
    fn get_text_rejects_oversized_and_http_error_status() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("GET /big") {
                        let body = vec![b'a'; 1024 * 1024 + 64];
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&body);
                    } else {
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 3\r\nConnection: close\r\n\r\n404";
                        let _ = stream.write_all(resp.as_bytes());
                    }
                }
            }
        });

        let big_url = format!("http://{addr}/big");
        assert!(
            super::get_text(&big_url, "test").is_err(),
            "oversized body must be rejected"
        );
        let err_url = format!("http://{addr}/missing");
        assert!(
            super::get_text(&err_url, "test").is_err(),
            "non-2xx status must be rejected"
        );
        let _ = srv.join();
    }

    #[test]
    fn models_validation_use_remove_and_recommend_permutations() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();

        assert!(
            super::install(state, &["nope".into()], false)
                .unwrap_err()
                .to_string()
                .contains("unknown model")
        );
        assert!(
            super::use_models(state, &["gte-small".into()])
                .unwrap_err()
                .to_string()
                .contains("not installed")
        );
        assert!(!state.join("memory.json").exists());

        let installed = state.join("models/gte-small");
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(installed.join("manifest.json"), "{}").unwrap();
        std::fs::write(state.join("memory.json"), r#"{"every_turns": 5}"#).unwrap();
        let used = super::use_models(state, &["gte-small".into()]).unwrap();
        assert_eq!(used["memory_models"].as_array().unwrap().len(), 1, "{used}");
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.join("memory.json")).unwrap()).unwrap();
        assert_eq!(settings["every_turns"], 5, "other settings must survive");
        assert!(
            super::list(state).unwrap()["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["name"] == "gte-small"
                    && m["installed"] == true
                    && m["used_by_memory"] == true)
        );

        assert!(
            super::remove(state, "gte-small")
                .unwrap_err()
                .to_string()
                .contains("used by Footnote Memory")
        );
        let other = state.join("models/minilm");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("manifest.json"), "{}").unwrap();
        super::use_models(state, &["minilm".into()]).unwrap();
        assert_eq!(super::remove(state, "gte-small").unwrap()["removed"], true);
        assert!(!installed.exists());

        let rec = super::recommend(None, false, None).unwrap();
        assert!(
            rec["hardware"]["cpu_threads"].as_u64().unwrap() > 0,
            "{rec}"
        );
        assert_eq!(rec["recommended"][0], "bekko-a8m");

        let rec_fr = super::recommend(None, false, Some("fr")).unwrap();
        assert_eq!(rec_fr["language"], "fr", "{rec_fr}");
        assert_eq!(rec_fr["commercial_only"], false, "{rec_fr}");
        assert!(
            rec_fr["consider"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "jina-v5-nano"),
            "{rec_fr}"
        );
    }

    #[test]
    fn models_dir_override_supports_list_and_use_refuses_mutations_and_links() {
        const CHILD: &str = "FOOTNOTE_MODELS_OVERRIDE_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            let tmp = tempfile::tempdir().unwrap();
            let empty_state = tmp.path().join("empty-state");
            std::fs::create_dir_all(&empty_state).unwrap();
            let override_dir =
                std::path::PathBuf::from(std::env::var_os("FOOTNOTE_MODELS_DIR").unwrap());

            match mode.as_str() {
                "valid" => {
                    assert_eq!(super::models_dir(&empty_state), override_dir);

                    // `list` discovers models from FOOTNOTE_MODELS_DIR.
                    let listed = super::list(&empty_state).unwrap();
                    assert_eq!(
                        listed["folder"].as_str().map(Path::new),
                        Some(override_dir.as_path())
                    );
                    assert!(
                        listed["models"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|m| m["name"] == "gte-small" && m["installed"] == true),
                        "{listed}"
                    );

                    // `use_models` stays allowed (writes memory.json in state, nothing in override dir).
                    let used = super::use_models(&empty_state, &["gte-small".into()]).unwrap();
                    assert_eq!(used["memory_models"].as_array().unwrap().len(), 1, "{used}");
                    assert!(empty_state.join("memory.json").is_file());

                    // `ignore_models` never writes `.gitignore` into the override directory.
                    super::ignore_models(&empty_state).unwrap();
                    assert!(!override_dir.join(".gitignore").exists());

                    // `install`, `import_checked`, and `remove` fail closed.
                    let install_err = super::install(&empty_state, &["gte-small".into()], true)
                        .unwrap_err()
                        .to_string();
                    assert!(install_err.contains("FOOTNOTE_MODELS_DIR"), "{install_err}");

                    let dummy_gguf = tmp.path().join("demo.gguf");
                    std::fs::write(&dummy_gguf, b"not-used").unwrap();
                    let import_err =
                        super::import_checked(&empty_state, &dummy_gguf, &|_| Ok(None))
                            .unwrap_err()
                            .to_string();
                    assert!(import_err.contains("FOOTNOTE_MODELS_DIR"), "{import_err}");

                    let remove_err = super::remove(&empty_state, "gte-small")
                        .unwrap_err()
                        .to_string();
                    assert!(remove_err.contains("FOOTNOTE_MODELS_DIR"), "{remove_err}");
                    assert!(
                        override_dir
                            .join("gte-small")
                            .join("manifest.json")
                            .is_file()
                    );
                }
                "linked" => {
                    let list_err = super::list(&empty_state).unwrap_err().to_string();
                    assert!(
                        list_err.contains("symlink") || list_err.contains("reparse"),
                        "expected link refusal from list, got: {list_err}"
                    );
                    let use_err = super::use_models(&empty_state, &["gte-small".into()])
                        .unwrap_err()
                        .to_string();
                    assert!(
                        use_err.contains("symlink") || use_err.contains("reparse"),
                        "expected link refusal from use_models, got: {use_err}"
                    );
                }
                other => panic!("unexpected child mode: {other}"),
            }
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let models = tmp.path().join("shared-models");
        let gte = models.join("gte-small");
        std::fs::create_dir_all(&gte).unwrap();
        std::fs::write(gte.join("manifest.json"), "{}").unwrap();

        let run_child = |mode: &str, dir: &Path| {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "models::tests::models_dir_override_supports_list_and_use_refuses_mutations_and_links",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env("FOOTNOTE_MODELS_DIR", dir)
                .env_remove("FOOTNOTE_RUNTIME_DIR")
                .env_remove("FOOTNOTE_PLUGINS_DIR")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "mode={mode} failed\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_child("valid", &models);

        let link_models = tmp.path().join("link-models");
        #[cfg(windows)]
        {
            let ok = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_models)
                .arg(&models)
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&models, &link_models).unwrap();
        }
        run_child("linked", &link_models);
    }

    #[test]
    fn reranker_recipes_emit_valid_manifests_and_are_refused_for_embeddings() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        for name in ["bge-reranker-v2-m3", "mmarco-mminilm-l12"] {
            let r = super::recipe(name).unwrap();
            assert!(r.is_reranker());
            assert_eq!(r.license, "Apache-2.0");
            let files: Vec<(&str, String, u64, String)> = r
                .sha256
                .iter()
                .map(|&(f, h)| {
                    (
                        f,
                        h.to_string(),
                        100,
                        format!("https://example.invalid/{f}"),
                    )
                })
                .collect();
            let text = super::manifest_text(r, &files).unwrap();
            let m = footnote_search::manifest::ModelManifest::parse(&text).unwrap();
            assert!(m.validate_reranker().is_ok());
            assert!(m.validate_onnx().is_err());
            assert!(m.validate_llama().is_err());

            let dir = super::models_dir(state).join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("manifest.json"), &text).unwrap();

            // `models use` refuses rerankers for embedding vectors.
            let err = super::use_models(state, &[name.to_string()]).unwrap_err();
            assert!(format!("{err:#}").contains("reranker"), "{err:#}");

            // `resolve_reranker` accepts installed names with allow_path=false.
            let resolved = super::resolve_reranker(state, name, false).unwrap();
            assert_eq!(resolved, std::fs::canonicalize(&dir).unwrap());
        }

        // Arbitrary path is refused when allow_path=false and accepted when allow_path=true.
        let ext = t.path().join("external-reranker");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(
            ext.join("manifest.json"),
            r#"{"kind":"reranker","runtime":"onnx","pooling":"rank","max_length":384,"dimension":1}"#,
        )
        .unwrap();
        let ext_str = ext.to_string_lossy().into_owned();
        assert!(super::resolve_reranker(state, &ext_str, false).is_err());
        assert!(super::resolve_reranker(state, "../escape", false).is_err());
        assert_eq!(
            super::resolve_reranker(state, &ext_str, true).unwrap(),
            std::fs::canonicalize(&ext).unwrap()
        );
    }

    #[test]
    fn same_model_respects_platform_case_sensitivity() {
        let dir = Path::new(r"C:\Users\Demo\models\gte-small\");
        assert!(super::same_model("C:/Users/Demo/models/gte-small", dir));
        assert!(super::same_model("C:/Users/Demo/models/gte-small/", dir));
        assert_eq!(
            super::same_model("c:/users/demo/models/GTE-SMALL/", dir),
            cfg!(windows)
        );
        assert_eq!(
            super::same_model(
                "C:/Users/Demo/models/café",
                Path::new(r"C:\Users\Demo\models\CAFÉ")
            ),
            cfg!(windows)
        );
    }
}
