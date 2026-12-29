//! Opt-in local cross-encoder reranker (#1101, ADR 0006 update).
//!
//! Default OFF: callers invoke this module only when a user or caller explicitly configures a
//! reranker model. Zero files are touched and zero backends (ONNX Runtime or Vulkan/GGUF) are
//! initialized when unused. Supports:
//! - GGUF (`runtime == "llama.cpp"`, `pooling == "rank"`, `dimension == 1`) with discrete GPU
//!   selection via [`crate::device::pick`] and graceful CPU fallback.
//! - ONNX (`runtime == "onnx"`, `pooling == "rank"`) on CPU with length-sorted micro-batches of 5.
//!
//! Ranking uses fixed z-score blending (`z_hyb + w * z_ce`) over the top `pool` candidates so
//! calibrated hybrid margins are preserved rather than discarded.
use crate::manifest::ModelManifest;
use anyhow::{Context, Result, anyhow, bail, ensure};
use ort::session::{Session, SessionInputValue};
use ort::value::Tensor;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;
use tokenizers::{
    EncodeInput, PaddingParams, Tokenizer, TruncationDirection, TruncationParams,
    TruncationStrategy,
};

/// Default number of top hybrid candidates passed to an opt-in reranker.
pub const DEFAULT_POOL: usize = 10;
/// Hard upper bound on candidates passed to an opt-in reranker.
pub const MAX_POOL: usize = 20;
/// Default z-score blend weight when neither caller nor manifest specifies one.
pub const DEFAULT_WEIGHT: f64 = 1.0;
/// Length-sorted ONNX micro-batch size (matches `crates/search/tests/reranker_bench.rs` and ADR 0006).
const ONNX_BATCH_SIZE: usize = 5;
/// Maximum CPU intra-op threads for ONNX cross-encoder inference.
const ONNX_MAX_THREADS: usize = 8;

/// Configuration for one opt-in rerank pass.
#[derive(Clone, Debug, PartialEq)]
pub struct RerankConfig {
    pub model_dir: PathBuf,
    pub pool: usize,
    pub weight: Option<f64>,
}

/// Calibrated raw-logit abstention preset metadata for a known cross-encoder model (#1107).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibratedAbstentionPreset {
    /// Model catalog name (e.g. `"mmarco-mminilm-l12"`).
    pub model: &'static str,
    /// Calibrated raw `rerank_logit` threshold when measured and blind-transfer validated.
    /// `None` means abstention AUROC is measured but no calibrated operating-point `tau` exists yet.
    pub min_rerank_logit: Option<f32>,
    /// Measured abstention AUROC on `fr_en_memory_eval_v1` (`docs/assets/optin-reranker-1101.json`).
    pub fr_en_auroc: f64,
    /// Checked-in artifact/ADR source documenting these figures.
    pub source: &'static str,
}

/// Model-specific calibrated abstention presets backed by checked-in benchmark artifacts (#1107).
///
/// Only `mmarco-mminilm-l12` has a measured blind-transfer threshold (`tau = -3.60`, ADR 0006).
/// `bge-reranker-v2-m3` has a measured `fr_en_memory_eval_v1` AUROC (`0.990278`) in
/// `docs/assets/optin-reranker-1101.json` but no calibrated `tau` operating point yet; callers must
/// supply an explicit `--min-rerank-logit` until a threshold sweep receipt is recorded.
pub const CALIBRATED_ABSTENTION_PRESETS: &[CalibratedAbstentionPreset] = &[
    CalibratedAbstentionPreset {
        model: "mmarco-mminilm-l12",
        min_rerank_logit: Some(-3.60),
        fr_en_auroc: 0.971_667,
        source: "docs/adr/0006-cross-encoder-reranker.md; docs/assets/optin-reranker-1101.json",
    },
    CalibratedAbstentionPreset {
        model: "bge-reranker-v2-m3",
        min_rerank_logit: None,
        fr_en_auroc: 0.990_278,
        source: "docs/assets/optin-reranker-1101.json",
    },
];

/// Look up the checked-in abstention calibration record for a reranker model name.
#[must_use]
pub fn calibrated_abstention_preset(model: &str) -> Option<CalibratedAbstentionPreset> {
    CALIBRATED_ABSTENTION_PRESETS
        .iter()
        .copied()
        .find(|p| p.model == model)
}

/// Summary metadata attached to a reranked response.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RerankOutcome {
    pub model: String,
    pub device: String,
    pub pool: usize,
    pub weight: f64,
    pub rerank_ms: f64,
    pub cold_load: bool,
    pub truncated: usize,
}

impl RerankOutcome {
    /// Serialize the outcome to JSON for CLI, batch, and MCP responses.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| {
            json!({
                "model": self.model,
                "device": self.device,
                "pool": self.pool,
                "weight": self.weight,
                "rerank_ms": self.rerank_ms,
                "cold_load": self.cold_load,
                "truncated": self.truncated,
            })
        })
    }
}

#[derive(Default, Deserialize)]
struct OnnxConfig {
    #[serde(default)]
    pad_token_id: Option<u32>,
    #[serde(default)]
    max_position_embeddings: Option<usize>,
}

struct OnnxReranker {
    tokenizer: Tokenizer,
    session: Session,
    input_names: Vec<String>,
    pad_id: i64,
    max_length: usize,
}

impl OnnxReranker {
    fn load(model_dir: &Path, m: &ModelManifest) -> Result<Self> {
        let model_bytes = read_verified_file(model_dir, m, "model.onnx")?;
        let tok_bytes = read_verified_file(model_dir, m, "tokenizer.json")?;
        let cfg_bytes = if m.file_hash("config.json").is_some() {
            Some(read_verified_file(model_dir, m, "config.json")?)
        } else {
            let cfg_path = model_dir.join("config.json");
            if std::fs::symlink_metadata(&cfg_path).is_ok() {
                footnote_core::no_links(&cfg_path)?;
                Some(footnote_core::bounded_read(&cfg_path)?)
            } else {
                None
            }
        };
        let cfg: OnnxConfig = cfg_bytes
            .as_deref()
            .and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or_default();

        let mut tokenizer =
            Tokenizer::from_bytes(&tok_bytes).map_err(|e| anyhow!("load tokenizer: {e}"))?;
        let effective_max = cfg
            .max_position_embeddings
            .map_or(m.max_length, |max_pos| max_pos.min(m.max_length))
            .clamp(1, 1024);
        tokenizer.with_padding(None::<PaddingParams>);
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: effective_max,
                strategy: TruncationStrategy::LongestFirst,
                direction: TruncationDirection::Right,
                stride: 0,
            }))
            .map_err(|e| anyhow!("configure truncation: {e}"))?;

        let pad_id = cfg
            .pad_token_id
            .or_else(|| {
                m.pad_token
                    .as_deref()
                    .and_then(|tok| tokenizer.token_to_id(tok))
            })
            .or_else(|| tokenizer.token_to_id("<pad>"))
            .or_else(|| tokenizer.token_to_id("[PAD]"))
            .unwrap_or(0) as i64;

        let threads = crate::encoder::bulk_threads().min(ONNX_MAX_THREADS);
        let session = Session::builder(crate::encoder::ort_env()?)
            .map_err(|e| anyhow!("create ONNX session builder: {e}"))?
            .with_intra_threads(threads)
            .map_err(|e| anyhow!("set ONNX intra threads: {e}"))?
            .with_inter_threads(1)
            .map_err(|e| anyhow!("set ONNX inter threads: {e}"))?
            .commit_from_memory(&model_bytes)
            .map_err(|e| anyhow!("load ONNX reranker: {e}"))?;
        drop(model_bytes);
        crate::semantic::trim_allocator_heap();

        let input_names: Vec<String> = session
            .inputs()
            .iter()
            .map(|i| i.name().to_string())
            .collect();
        Ok(Self {
            tokenizer,
            session,
            input_names,
            pad_id,
            max_length: effective_max,
        })
    }

    fn score_pairs(&mut self, query: &str, docs: &[&str]) -> Result<(Vec<f32>, Vec<u8>)> {
        if docs.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        #[cfg(feature = "ort-dynamic")]
        crate::encoder::check_ort_policy_at(footnote_core::config::policy_path())?;
        let pairs: Vec<EncodeInput> = docs
            .iter()
            .map(|&d| EncodeInput::Dual(query.into(), d.into()))
            .collect();
        let encodings = self
            .tokenizer
            .encode_batch(pairs, true)
            .map_err(|e| anyhow!("tokenize rerank batch: {e}"))?;
        let n = encodings.len();

        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| (encodings[i].get_ids().len(), i));

        let mut logits = vec![0.0f32; n];
        let mut cut = vec![0u8; n];
        for chunk in order.chunks(ONNX_BATCH_SIZE) {
            let rows = chunk.len();
            let max_len = chunk
                .iter()
                .map(|&i| encodings[i].get_ids().len())
                .max()
                .unwrap_or(1)
                .clamp(1, self.max_length);

            let mut ids = vec![self.pad_id; rows * max_len];
            let mut mask = vec![0i64; rows * max_len];
            let mut type_ids = vec![0i64; rows * max_len];

            for (r, &orig_idx) in chunk.iter().enumerate() {
                let enc = &encodings[orig_idx];
                if !enc.get_overflowing().is_empty() {
                    cut[orig_idx] = 1;
                }
                let e_ids = enc.get_ids();
                let e_mask = enc.get_attention_mask();
                let e_types = enc.get_type_ids();
                let copy_len = e_ids.len().min(max_len);
                let base = r * max_len;
                for t in 0..copy_len {
                    ids[base + t] = e_ids[t] as i64;
                    mask[base + t] = e_mask[t] as i64;
                    type_ids[base + t] = e_types[t] as i64;
                }
            }

            let mut inputs: Vec<(Cow<str>, SessionInputValue)> =
                Vec::with_capacity(self.input_names.len());
            for name in &self.input_names {
                let data = match name.as_str() {
                    "input_ids" => ids.clone(),
                    "attention_mask" => mask.clone(),
                    "token_type_ids" => type_ids.clone(),
                    other => bail!("unexpected cross-encoder input tensor: {other}"),
                };
                inputs.push((
                    name.clone().into(),
                    Tensor::from_array(([rows, max_len], data))
                        .map_err(|e| anyhow!("build ONNX tensor {name}: {e}"))?
                        .into(),
                ));
            }

            let out = self
                .session
                .run(inputs)
                .map_err(|e| anyhow!("run ONNX reranker: {e}"))?;
            let first = out
                .values()
                .next()
                .context("ONNX reranker returned no output tensors")?;
            let (shape, raw) = first
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow!("extract ONNX logits: {e}"))?;
            let batch_logits = extract_rerank_logits(shape, raw, rows)?;
            for (&orig_idx, score) in chunk.iter().zip(batch_logits) {
                logits[orig_idx] = score;
            }
        }
        Ok((logits, cut))
    }
}

fn extract_rerank_logits(shape: &[i64], raw: &[f32], rows: usize) -> Result<Vec<f32>> {
    let cols = match shape {
        [r] if *r >= 0 && *r as usize == rows => 1usize,
        [r, c] if *r >= 0 && *r as usize == rows && (*c == 1 || *c == 2) => *c as usize,
        [r, c] if *r >= 0 && *r as usize == rows && *c >= 0 => {
            bail!("unsupported cross-encoder num_labels={c}")
        }
        _ => bail!("unexpected logit output shape: {shape:?} for rows={rows}"),
    };
    let expected = rows
        .checked_mul(cols)
        .ok_or_else(|| anyhow!("logit output size overflow for shape {shape:?}"))?;
    ensure!(
        raw.len() == expected,
        "unexpected logit element count: got {} for shape {shape:?} (expected {expected})",
        raw.len()
    );
    let mut scores = Vec::with_capacity(rows);
    for r in 0..rows {
        let score = match cols {
            1 => raw[r],
            2 => raw[r * 2 + 1] - raw[r * 2],
            _ => unreachable!("cols validated to 1 or 2"),
        };
        ensure!(score.is_finite(), "non-finite logit from ONNX reranker");
        scores.push(score);
    }
    Ok(scores)
}

enum Backend {
    Onnx(Box<OnnxReranker>),
    #[cfg(feature = "llama")]
    Gguf {
        model: crate::llama::Gguf,
        on_gpu: bool,
        model_path: PathBuf,
        expected_sha256: String,
        max_length: usize,
    },
}

struct CachedReranker {
    manifest_sha: String,
    model_name: String,
    device: String,
    weight: f64,
    backend: Backend,
}

impl CachedReranker {
    fn is_on_gpu(&self) -> bool {
        match &self.backend {
            Backend::Onnx(_) => false,
            #[cfg(feature = "llama")]
            Backend::Gguf { on_gpu, .. } => *on_gpu,
        }
    }
}

#[cfg(any(feature = "llama", test))]
fn reranker_gpu_allowed(
    disabled_by_setting: bool,
    is_macos: bool,
    has_gpu_backend: impl FnOnce() -> bool,
) -> bool {
    !disabled_by_setting && (is_macos || has_gpu_backend())
}

fn warm_entry_is_reusable(
    cached_manifest_sha: &str,
    requested_manifest_sha: &str,
    on_gpu: bool,
    gpu_disabled: impl FnOnce() -> bool,
) -> bool {
    cached_manifest_sha == requested_manifest_sha && !(on_gpu && gpu_disabled())
}

#[cfg(feature = "llama")]
fn reranker_gpu_enabled() -> bool {
    reranker_gpu_allowed(
        crate::device::gpu_disabled_by_setting(),
        cfg!(target_os = "macos"),
        || crate::device::gpu_backend().is_some(),
    )
}

static RERANKERS: Mutex<Option<HashMap<PathBuf, CachedReranker>>> = Mutex::new(None);

/// Drop every loaded reranker session and free its weights. Returns how many rerankers were unloaded.
pub fn unload() -> usize {
    RERANKERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .map_or(0, |map| {
            let n = map.len();
            map.clear();
            n
        })
}

fn read_verified_file(model_dir: &Path, m: &ModelManifest, name: &str) -> Result<Vec<u8>> {
    use std::io::Read as _;

    let path = model_dir.join(name);
    footnote_core::no_links(&path)?;
    let mut file =
        footnote_core::state::open_regular_read(&path).with_context(|| format!("read {name}"))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("read {name}"))?;
    let expected = m
        .file_hash(name)
        .with_context(|| format!("reranker manifest lists no sha256 for {name}"))?;
    ensure!(
        footnote_core::hash(&bytes) == expected.to_ascii_lowercase(),
        "reranker artifact hash mismatch: {name}"
    );
    Ok(bytes)
}

#[cfg(feature = "llama")]
fn load_gguf_backend(model_dir: &Path, m: &ModelManifest) -> Result<(Backend, String)> {
    let model_path = model_dir.join("model.gguf");
    footnote_core::no_links(&model_path)?;
    let expected = m
        .file_hash("model.gguf")
        .context("reranker manifest lists no sha256 for model.gguf")?
        .to_ascii_lowercase();
    crate::encoder::verify_file_hash(&model_path, &expected, "model.gguf")?;

    let gpu_choice = if reranker_gpu_enabled() {
        crate::llama::probe_gpu_candidates()
            .ok()
            .and_then(|devs| crate::device::pick(&devs).ok().cloned())
    } else {
        None
    };

    if let Some(dev) = gpu_choice {
        match crate::llama::Gguf::load_rank_placed(
            &model_path,
            m.max_length,
            crate::llama::GPU_TUNING,
            crate::llama::Place::Gpu(dev.index),
        ) {
            Ok(model) => {
                let device = format!("{}:{}", dev.backend.to_ascii_lowercase(), dev.name);
                return Ok((
                    Backend::Gguf {
                        model,
                        on_gpu: true,
                        model_path,
                        expected_sha256: expected,
                        max_length: m.max_length,
                    },
                    device,
                ));
            }
            Err(e) => {
                eprintln!(
                    "footnote: reranker GPU load on {} failed ({e:#}); falling back to CPU",
                    dev.name
                );
            }
        }
    }

    let model = crate::llama::Gguf::load_rank_placed(
        &model_path,
        m.max_length,
        crate::llama::Tuning::default(),
        crate::llama::Place::Cpu,
    )?;
    Ok((
        Backend::Gguf {
            model,
            on_gpu: false,
            model_path,
            expected_sha256: expected,
            max_length: m.max_length,
        },
        "cpu".into(),
    ))
}

fn load_reranker(
    canon_dir: &Path,
    manifest_sha: String,
    m: &ModelManifest,
) -> Result<CachedReranker> {
    let model_name = canon_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "reranker".into());
    let weight = m.rerank_weight.unwrap_or(DEFAULT_WEIGHT);
    let (backend, device) = match m.runtime.as_str() {
        "onnx" => (
            Backend::Onnx(Box::new(OnnxReranker::load(canon_dir, m)?)),
            "cpu".into(),
        ),
        #[cfg(feature = "llama")]
        "llama.cpp" => load_gguf_backend(canon_dir, m)?,
        #[cfg(not(feature = "llama"))]
        "llama.cpp" => {
            bail!(
                "reranker `{model_name}` runs through llama.cpp, which this build does not include"
            );
        }
        other => bail!("unsupported reranker runtime: {other}"),
    };
    Ok(CachedReranker {
        manifest_sha,
        model_name,
        device,
        weight,
        backend,
    })
}

fn validate_config(cfg: &RerankConfig) -> Result<()> {
    ensure!(
        (2..=MAX_POOL).contains(&cfg.pool),
        "rerank_pool must be between 2 and {MAX_POOL}, got {}",
        cfg.pool
    );
    if let Some(w) = cfg.weight {
        ensure!(
            w.is_finite() && w > 0.0 && w <= 10.0,
            "rerank weight must be finite and in (0.0, 10.0], got {w}"
        );
    }
    Ok(())
}

/// Pure z-score blend ordering (`z(base) + weight * z(logits)`), highest first with deterministic
/// tie-breaking by original candidate index.
pub fn z_blend_order(base_scores: &[f64], logits: &[f64], weight: f64) -> Vec<usize> {
    let n = base_scores.len();
    if n == 0 || logits.len() != n {
        return (0..n).collect();
    }
    let (b_mean, b_sd) = crate::semantic::zscore_stats(n, || base_scores.iter().copied());
    let (l_mean, l_sd) = crate::semantic::zscore_stats(n, || logits.iter().copied());
    let combined: Vec<f64> = base_scores
        .iter()
        .zip(logits.iter())
        .map(|(&b, &l)| (b - b_mean) / b_sd + weight * (l - l_mean) / l_sd)
        .collect();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_unstable_by(|&a, &b| combined[b].total_cmp(&combined[a]).then(a.cmp(&b)));
    order
}

#[cfg(any(feature = "llama", test))]
fn recover_entry_on_cpu<T, M, R>(
    map: &mut HashMap<PathBuf, T>,
    key: &Path,
    extract: impl FnOnce(T) -> Result<M>,
    load_and_run: impl FnOnce(M) -> Result<(T, R)>,
) -> Result<R> {
    let Some(removed) = map.remove(key) else {
        bail!("cached reranker missing during CPU recovery");
    };
    let meta = extract(removed)?;
    let (replacement, out) = load_and_run(meta)?;
    map.insert(key.to_path_buf(), replacement);
    Ok(out)
}

#[cfg(feature = "llama")]
fn recover_gguf_on_cpu(
    map: &mut HashMap<PathBuf, CachedReranker>,
    canon_dir: &Path,
    query: &str,
    docs: &[&str],
    gpu_err: anyhow::Error,
) -> Result<(Vec<f32>, Vec<u8>)> {
    eprintln!("footnote: reranker GPU run failed ({gpu_err:#}); falling back to CPU");
    recover_entry_on_cpu(
        map,
        canon_dir,
        |removed| {
            let CachedReranker {
                manifest_sha,
                model_name,
                weight,
                backend:
                    Backend::Gguf {
                        model: broken_gpu,
                        model_path,
                        expected_sha256,
                        max_length,
                        ..
                    },
                ..
            } = removed
            else {
                return Err(gpu_err);
            };
            // Drop the broken GPU model before loading CPU weights so no broken GPU entry stays cached.
            drop(broken_gpu);
            Ok((
                manifest_sha,
                model_name,
                weight,
                model_path,
                expected_sha256,
                max_length,
            ))
        },
        |(manifest_sha, model_name, weight, model_path, expected_sha256, max_length)| {
            footnote_core::no_links(&model_path)?;
            crate::encoder::verify_file_hash(&model_path, &expected_sha256, "model.gguf")?;
            let mut cpu = crate::llama::Gguf::load_rank_placed(
                &model_path,
                max_length,
                crate::llama::Tuning::default(),
                crate::llama::Place::Cpu,
            )?;
            let done = cpu.rank_many(query, docs)?;
            Ok((
                CachedReranker {
                    manifest_sha,
                    model_name,
                    device: "cpu".into(),
                    weight,
                    backend: Backend::Gguf {
                        model: cpu,
                        on_gpu: false,
                        model_path,
                        expected_sha256,
                        max_length,
                    },
                },
                done,
            ))
        },
    )
}

#[cfg(feature = "llama")]
fn check_gguf_runtime_policy() -> Result<()> {
    footnote_core::plugin_verify::check_plugin_policy(crate::llama::RUNTIME_PLUGIN_ID).map_err(
        |refusal| {
            anyhow!(
                "plugin {} is refused: {refusal}",
                crate::llama::RUNTIME_PLUGIN_ID
            )
        },
    )
}

/// Score `(query, doc)` pairs with the configured reranker and return raw logits, truncation flags,
/// and timing/device metadata.
pub fn score_pairs(
    cfg: &RerankConfig,
    query: &str,
    docs: &[&str],
) -> Result<(Vec<f32>, Vec<u8>, RerankOutcome)> {
    validate_config(cfg)?;
    footnote_core::no_links(&cfg.model_dir)?;
    let canon_dir = std::fs::canonicalize(&cfg.model_dir)
        .with_context(|| format!("resolve reranker directory {}", cfg.model_dir.display()))?;
    let manifest_path = canon_dir.join("manifest.json");
    footnote_core::no_links(&manifest_path)?;
    let manifest_bytes = footnote_core::bounded_read(&manifest_path)?;
    let manifest_sha = footnote_core::hash(&manifest_bytes);
    let manifest_text = std::str::from_utf8(&manifest_bytes)
        .with_context(|| format!("{} is not UTF-8", manifest_path.display()))?;
    let manifest = ModelManifest::parse(manifest_text)?;
    manifest.validate_reranker()?;

    let mut guard = RERANKERS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let warm = map.get(&canon_dir).is_some_and(|entry| {
        warm_entry_is_reusable(
            &entry.manifest_sha,
            &manifest_sha,
            entry.is_on_gpu(),
            crate::device::gpu_disabled_by_setting,
        )
    });
    let cold_load = if warm {
        false
    } else {
        // Remove and drop any stale or GPU-disabled entry before loading its replacement so
        // it cannot stay cached if reloading fails.
        map.remove(&canon_dir);
        let loaded = load_reranker(&canon_dir, manifest_sha, &manifest)?;
        map.insert(canon_dir.clone(), loaded);
        true
    };
    let (model_name, weight) = {
        let entry = map
            .get(&canon_dir)
            .context("cached reranker missing after load")?;
        (entry.model_name.clone(), cfg.weight.unwrap_or(entry.weight))
    };

    let t0 = Instant::now();
    let (logits, cut, device) = if docs.is_empty() {
        let entry = map
            .get(&canon_dir)
            .context("cached reranker missing after load")?;
        (Vec::new(), Vec::new(), entry.device.clone())
    } else {
        let run: Result<(Vec<f32>, Vec<u8>, String), Option<anyhow::Error>> = {
            let entry = map
                .get_mut(&canon_dir)
                .context("cached reranker missing after load")?;
            match &mut entry.backend {
                Backend::Onnx(onnx) => match onnx.score_pairs(query, docs) {
                    Ok((l, c)) => Ok((l, c, entry.device.clone())),
                    Err(e) => return Err(e),
                },
                #[cfg(feature = "llama")]
                Backend::Gguf { model, on_gpu, .. } => {
                    if let Err(e) = check_gguf_runtime_policy() {
                        return Err(e);
                    }
                    match model.rank_many(query, docs) {
                        Ok((l, c)) => Ok((l, c, entry.device.clone())),
                        Err(e) if *on_gpu => Err(Some(e)),
                        Err(e) => return Err(e),
                    }
                }
            }
        };
        match run {
            Ok(done) => done,
            #[cfg(feature = "llama")]
            Err(Some(e)) => {
                check_gguf_runtime_policy()?;
                let (l, c) = recover_gguf_on_cpu(map, &canon_dir, query, docs, e)?;
                (l, c, "cpu".into())
            }
            #[cfg(not(feature = "llama"))]
            Err(Some(e)) => return Err(e),
            Err(None) => unreachable!("non-recoverable errors returned early"),
        }
    };
    let rerank_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let truncated = cut.iter().filter(|&&c| c != 0).count();
    let outcome = RerankOutcome {
        model: model_name,
        device,
        pool: docs.len(),
        weight,
        rerank_ms,
        cold_load,
        truncated,
    };
    Ok((logits, cut, outcome))
}

/// Rerank up to `cfg.pool` leading elements of `hits` in place using z-score blending
/// (`z_hyb + w * z_ce`), attaching `rerank_logit` to each scored hit.
pub fn rerank_hits(
    cfg: &RerankConfig,
    query: &str,
    hits: &mut [Value],
    text_of: impl Fn(&Value) -> String,
    base_score_of: impl Fn(&Value, usize) -> f64,
) -> Result<RerankOutcome> {
    validate_config(cfg)?;
    if hits.is_empty() {
        let model = cfg
            .model_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "reranker".into());
        return Ok(RerankOutcome {
            model,
            device: "none".into(),
            pool: 0,
            weight: cfg.weight.unwrap_or(DEFAULT_WEIGHT),
            rerank_ms: 0.0,
            cold_load: false,
            truncated: 0,
        });
    }
    let k = cfg.pool.min(hits.len());
    let owned_texts: Vec<String> = hits[..k].iter().map(text_of).collect();
    let doc_refs: Vec<&str> = owned_texts.iter().map(String::as_str).collect();
    let base_scores: Vec<f64> = hits[..k]
        .iter()
        .enumerate()
        .map(|(i, h)| base_score_of(h, i))
        .collect();
    let (logits, _cut, outcome) = score_pairs(cfg, query, &doc_refs)?;
    for (hit, &logit) in hits[..k].iter_mut().zip(logits.iter()) {
        if let Some(obj) = hit.as_object_mut() {
            obj.insert("rerank_logit".into(), json!(logit));
        }
    }
    if k >= 2 {
        let logits_f64: Vec<f64> = logits.iter().map(|&l| f64::from(l)).collect();
        let order = z_blend_order(&base_scores, &logits_f64, outcome.weight);
        let original: Vec<Value> = hits[..k].to_vec();
        for (dst, src_idx) in hits[..k].iter_mut().zip(order) {
            *dst = original[src_idx].clone();
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn z_blend_order_preserves_calibrated_margins_and_breaks_ties_deterministically() {
        // Hybrid has a decisive top hit; reranker barely separates candidates -> hybrid wins.
        let base = [3.5, 0.2, 0.1, 0.0];
        let ce = [0.0, 0.1, 0.05, 0.0];
        let order = z_blend_order(&base, &ce, 0.5);
        assert_eq!(order[0], 0);

        // Identical logits produce exact original hybrid order (zero NaN).
        let tied = z_blend_order(&[2.0, 1.0, 0.0], &[4.2, 4.2, 4.2], 1.0);
        assert_eq!(tied, vec![0, 1, 2]);

        // Identical base scores rank strictly by logit descending.
        let by_ce = z_blend_order(&[1.0, 1.0, 1.0], &[-2.0, 3.0, 0.5], 1.0);
        assert_eq!(by_ce, vec![1, 2, 0]);

        // Constant scores and logits preserve original index order.
        assert_eq!(z_blend_order(&[1.0, 1.0], &[0.0, 0.0], 1.0), vec![0, 1]);
    }

    #[test]
    fn validate_config_enforces_pool_and_weight_bounds() {
        let dir = PathBuf::from("dummy");
        assert!(
            validate_config(&RerankConfig {
                model_dir: dir.clone(),
                pool: 1,
                weight: None,
            })
            .is_err()
        );
        assert!(
            validate_config(&RerankConfig {
                model_dir: dir.clone(),
                pool: MAX_POOL + 1,
                weight: None,
            })
            .is_err()
        );
        assert!(
            validate_config(&RerankConfig {
                model_dir: dir.clone(),
                pool: DEFAULT_POOL,
                weight: Some(f64::NAN),
            })
            .is_err()
        );
        assert!(
            validate_config(&RerankConfig {
                model_dir: dir,
                pool: DEFAULT_POOL,
                weight: Some(1.0),
            })
            .is_ok()
        );
    }

    #[test]
    fn unload_is_safe_when_empty() {
        assert_eq!(unload(), 0);
    }

    #[test]
    fn rerank_hits_handles_empty_slice_without_loading_model() {
        let cfg = RerankConfig {
            model_dir: PathBuf::from("does-not-exist"),
            pool: DEFAULT_POOL,
            weight: None,
        };
        let mut hits: Vec<Value> = Vec::new();
        let out = rerank_hits(&cfg, "query", &mut hits, |_| String::new(), |_, _| 0.0).unwrap();
        assert_eq!(out.pool, 0);
        assert_eq!(out.rerank_ms, 0.0);
        assert!(!out.cold_load);
        assert_eq!(out.device, "none");
    }

    #[test]
    fn rerank_refuses_embedding_manifest_before_loading_weights() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(
            t.path().join("manifest.json"),
            r#"{"runtime":"onnx","pooling":"attention-mask-mean-l2","max_length":512,"dimension":384}"#,
        )
        .unwrap();
        let cfg = RerankConfig {
            model_dir: t.path().to_path_buf(),
            pool: DEFAULT_POOL,
            weight: None,
        };
        let err = score_pairs(&cfg, "q", &["d"]).unwrap_err();
        assert!(format!("{err:#}").contains("embedding"), "{err:#}");
    }

    #[test]
    fn calibrated_abstention_presets_match_checked_in_artifacts() {
        let mmarco = calibrated_abstention_preset("mmarco-mminilm-l12").unwrap();
        assert_eq!(mmarco.min_rerank_logit, Some(-3.60));
        assert!((mmarco.fr_en_auroc - 0.971_667).abs() < 1e-9);
        assert!(mmarco.source.contains("0006-cross-encoder-reranker.md"));

        let bge = calibrated_abstention_preset("bge-reranker-v2-m3").unwrap();
        assert_eq!(bge.min_rerank_logit, None);
        assert!((bge.fr_en_auroc - 0.990_278).abs() < 1e-9);
        assert!(bge.source.contains("optin-reranker-1101.json"));

        assert!(calibrated_abstention_preset("unknown-model").is_none());
    }

    #[test]
    fn reranker_gpu_allowed_checks_setting_macos_and_backend() {
        assert!(!reranker_gpu_allowed(true, true, || panic!(
            "must short-circuit when disabled"
        )));
        assert!(!reranker_gpu_allowed(true, false, || panic!(
            "must short-circuit when disabled"
        )));
        assert!(reranker_gpu_allowed(false, true, || false));
        assert!(reranker_gpu_allowed(false, true, || true));
        assert!(reranker_gpu_allowed(false, false, || true));
        assert!(!reranker_gpu_allowed(false, false, || false));
    }

    #[test]
    fn warm_entry_reuses_only_matching_and_permitted_gpu() {
        assert!(warm_entry_is_reusable("sha1", "sha1", true, || false));
        assert!(!warm_entry_is_reusable("sha1", "sha1", true, || true));
        assert!(warm_entry_is_reusable("sha1", "sha1", false, || panic!(
            "CPU entry should not query GPU setting"
        )));
        assert!(!warm_entry_is_reusable("sha1", "sha2", true, || false));
        assert!(!warm_entry_is_reusable("sha1", "sha2", false, || false));
    }

    #[test]
    fn extract_rerank_logits_validates_shape_and_length() {
        assert_eq!(
            extract_rerank_logits(&[2], &[1.5, -0.5], 2).unwrap(),
            vec![1.5, -0.5]
        );
        assert_eq!(
            extract_rerank_logits(&[2, 1], &[1.5, -0.5], 2).unwrap(),
            vec![1.5, -0.5]
        );
        assert_eq!(
            extract_rerank_logits(&[2, 2], &[0.5, 2.0, 3.0, 1.0], 2).unwrap(),
            vec![1.5, -2.0]
        );

        assert!(extract_rerank_logits(&[], &[], 1).is_err());
        assert!(extract_rerank_logits(&[2, 1, 1], &[1.0, 2.0], 2).is_err());
        assert!(extract_rerank_logits(&[2, 2, 1], &[1.0, 2.0, 3.0, 4.0], 2).is_err());
        assert!(extract_rerank_logits(&[2, 3], &[0.0; 6], 2).is_err());
        assert!(extract_rerank_logits(&[3], &[1.0, 2.0, 3.0], 2).is_err());
        assert!(extract_rerank_logits(&[-1], &[1.0], 1).is_err());
        assert!(extract_rerank_logits(&[2, -1], &[1.0, 2.0], 2).is_err());
        assert!(extract_rerank_logits(&[2], &[1.0], 2).is_err());
        assert!(extract_rerank_logits(&[2, 2], &[1.0, 2.0, 3.0], 2).is_err());
        assert!(extract_rerank_logits(&[2, 1], &[1.0, 2.0, 3.0], 2).is_err());
        assert!(extract_rerank_logits(&[1, 1], &[f32::NAN], 1).is_err());
        assert!(extract_rerank_logits(&[1, 2], &[0.0, f32::INFINITY], 1).is_err());
    }

    #[test]
    fn recover_entry_on_cpu_removes_failed_gpu_entry_and_inserts_only_on_success() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let key = PathBuf::from("reranker");
        let dropped = Arc::new(AtomicBool::new(false));
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let mut map = HashMap::new();
        map.insert(key.clone(), ("gpu", Some(Guard(dropped.clone()))));
        let err = recover_entry_on_cpu(
            &mut map,
            &key,
            |(_dev, guard)| {
                drop(guard);
                Ok(())
            },
            |()| -> Result<((&str, Option<Guard>), ())> {
                assert!(
                    dropped.load(Ordering::SeqCst),
                    "broken GPU entry must be dropped before loading CPU"
                );
                bail!("cpu load failed")
            },
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("cpu load failed"));
        assert!(
            !map.contains_key(&key),
            "broken GPU entry must not remain cached"
        );

        let dropped_ok = Arc::new(AtomicBool::new(false));
        map.insert(key.clone(), ("gpu", Some(Guard(dropped_ok.clone()))));
        let out = recover_entry_on_cpu(
            &mut map,
            &key,
            |(_dev, guard)| {
                drop(guard);
                Ok(())
            },
            |()| {
                assert!(dropped_ok.load(Ordering::SeqCst));
                Ok((("cpu", None), 42))
            },
        )
        .unwrap();
        assert_eq!(out, 42);
        assert_eq!(map.get(&key).map(|(dev, _)| *dev), Some("cpu"));
    }
}
