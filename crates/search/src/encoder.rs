//! Text embeddings inside the binary: the recipe the retired Python helper (`tools/embed.py`, removed in #769) used, without Python.
//!
//! A model directory holds `manifest.json`, `model.onnx` and `tokenizer.json`. The model and tokenizer are hashed and checked against
//! the manifest, then loaded from the very bytes that were hashed (no window to swap a file between check and load). Recipe: optional
//! prefix, truncation at `max_length`, padding to the longest text of a batch of 8, attention-mask mean or CLS pooling,
//! L2 normalization. A batch takes the texts in the given order, except for passages of an order-invariant recipe, which are
//! batched by similar length (#1267); vectors always come back in the given order. Queries run on a 2-thread session (one short text, low steady latency); documents run on one or more bulk sessions sharing the configured bulk thread budget (#1268). Same graph and batches, so both give the same vectors.
//! Each session holds its own copy of the weights, so it is made on first use (#517): a daemon that only answers queries never
//! pays for the passage session, and a process that only embeds passages never pays for the query one.
//!
//! A manifest with `"runtime": "llama.cpp"` holds `model.gguf` instead (llama.rs, builds with `--features llama` only).
use crate::manifest::{ModelManifest, OnnxPooling};
use anyhow::{Context, Result, anyhow, bail};
use ort::session::{Session, SessionInputValue};
use ort::value::TensorRef;
#[cfg(any(feature = "llama", test))]
use std::borrow::Cow;
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};
use tokenizers::{PaddingParams, Tokenizer, TruncationParams};

pub const DIM: usize = 384;
/// The ONNX Runtime plugin id: its policy key, folder (`<state>/plugins/onnxruntime/`) and receipt (`installed.json`, #649).
pub const ORT_PLUGIN_ID: &str = "onnxruntime";
/// The ONNX Runtime plugin ABI version expected by this engine.
pub const ORT_ABI_VERSION: u32 = 1;
/// Platform-specific ONNX Runtime shared library file name.
#[cfg(windows)]
pub const ORT_ASSET: &str = "onnxruntime.dll";
#[cfg(target_os = "macos")]
pub const ORT_ASSET: &str = "libonnxruntime.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
pub const ORT_ASSET: &str = "libonnxruntime.so";

const MAX_TEXT_BYTES: usize = 64_000;
const MAX_TEXTS: usize = 10_000;
/// Texts per inference call. A dynamic int8 model quantizes activations per batch, so this is part of its recipe: changing it,
/// or which texts share a batch, changes its vectors.
const ONNX_BATCH: usize = 8;

/// Equal-width vectors in one buffer (`len() * dim()` values): one allocation per batch instead of one per text.
#[derive(Debug, Default, Clone)]
pub struct Vectors {
    data: Vec<f32>,
    dim: usize,
}
impl Vectors {
    pub fn with_capacity(dim: usize, rows: usize) -> Self {
        Vectors {
            data: Vec::with_capacity(dim.saturating_mul(rows)),
            dim,
        }
    }
    pub fn dim(&self) -> usize {
        self.dim
    }
    pub fn len(&self) -> usize {
        self.data.len().checked_div(self.dim).unwrap_or(0)
    }
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
    pub fn row(&self, i: usize) -> &[f32] {
        &self.data[i * self.dim..(i + 1) * self.dim]
    }
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &[f32]> {
        self.data.chunks_exact(self.dim.max(1))
    }
    /// Append one vector; the first one of a default-made set fixes the width.
    pub fn push(&mut self, v: &[f32]) -> Result<()> {
        if self.dim == 0 {
            self.dim = v.len();
        }
        if v.is_empty() || v.len() != self.dim {
            bail!("invalid embedding output");
        }
        self.data.extend_from_slice(v);
        Ok(())
    }
    /// Append all vectors of `other` (same width, or `self` empty).
    pub fn append(&mut self, other: &Vectors) -> Result<()> {
        if self.dim == 0 {
            self.dim = other.dim;
        }
        if other.dim != self.dim {
            bail!("invalid embedding output");
        }
        self.data.extend_from_slice(&other.data);
        Ok(())
    }
}

pub struct Encoded {
    pub vectors: Vectors,
    pub truncated_at_limit: usize,
}

#[cfg(any(feature = "llama", test))]
impl Encoded {
    /// Adopt the runtime's flat output after checking its shape and components.
    pub(crate) fn from_flat(
        dimension: usize,
        expected: usize,
        data: Vec<f32>,
        cut: &[u8],
    ) -> Result<Self> {
        if dimension == 0
            || dimension.checked_mul(expected) != Some(data.len())
            || cut.len() != expected
            || data.iter().any(|a| !a.is_finite())
        {
            bail!("invalid embedding output");
        }
        Ok(Self {
            vectors: Vectors {
                data,
                dim: dimension,
            },
            truncated_at_limit: cut.iter().filter(|&&c| c != 0).count(),
        })
    }
}

/// An ONNX session and the inputs its graph takes, read once when the session is made.
struct OnnxSession {
    session: Session,
    inputs: Vec<(Input, String)>,
}
#[derive(Clone, Copy)]
enum Input {
    Ids,
    Mask,
    TokenTypes,
}

pub struct Encoder {
    m: ModelManifest,
    /// SHA-256 of `manifest.json`: the model identity stored next to every vector.
    pub model_sha256: String,
    /// Batch passages by similar length ([`Self::set_length_bucketing`]).
    length_bucketing: bool,
    backend: Backend,
}
#[allow(clippy::large_enum_variant)]
enum Backend {
    Onnx {
        tokenizer: Box<Tokenizer>,
        /// The model folder: a session is made from `model.onnx`, hashed again, when first needed.
        dir: PathBuf,
        query: Option<OnnxSession>,
        bulk: Vec<OnnxSession>,
        bulk_last_used: Option<std::time::Instant>,
    },
    #[cfg(feature = "llama")]
    Llama(Box<LlamaSlots>),
}

/// A GGUF model on the CPU (queries, and documents whenever the GPU is not used) and, in a bulk process of a Vulkan build,
/// the same model on the GPU for documents (#657).
#[cfg(feature = "llama")]
struct LlamaSlots {
    model_dir: PathBuf,
    file: PathBuf,
    /// Made on first use when a GPU may take the documents, otherwise at load (as before).
    cpu: Option<crate::llama::Gguf>,
    gpu: crate::device::Slot<crate::llama::Gguf>,
    gpu_last_used: Option<std::time::Instant>,
}

/// The model files a manifest of this runtime must list and hash.
pub fn files(runtime: &str) -> &'static [&'static str] {
    if runtime == "llama.cpp" {
        &["model.gguf"]
    } else {
        &["model.onnx", "tokenizer.json"]
    }
}

/// Verify a file's SHA-256 against `expected` using a fixed 64 KiB read buffer and symlink checks (#226).
pub(crate) fn verify_file_hash(path: &Path, expected: &str, name: &str) -> Result<()> {
    use footnote_core::Sha256;
    use std::io::Read as _;

    footnote_core::no_links(path)?;
    let mut file =
        footnote_core::state::open_regular_read(path).with_context(|| format!("read {name}"))?;
    let mut digest = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("read {name}"))?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    if footnote_core::hex_lower(&digest.finalize()) != expected {
        bail!("model artifact hash mismatch: {name}");
    }
    Ok(())
}

/// Verify one model file against the manifest by streaming without allocating the entire file into RAM (#226).
#[cfg(any(feature = "llama", test))]
fn verify_file_streaming(model: &Path, m: &ModelManifest, name: &str) -> Result<()> {
    let expected = &m
        .files
        .get(name)
        .context("manifest lists no hash for a model file")?
        .sha256;
    verify_file_hash(&model.join(name), expected, name)
}

/// One model file, hashed against the manifest; the bytes that were hashed.
fn verified_file(model: &Path, m: &ModelManifest, name: &str) -> Result<Vec<u8>> {
    use std::io::Read as _;

    let path = model.join(name);
    footnote_core::no_links(&path)?;
    let mut file =
        footnote_core::state::open_regular_read(&path).with_context(|| format!("read {name}"))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("read {name}"))?;
    let expected = &m
        .files
        .get(name)
        .context("manifest lists no hash for a model file")?
        .sha256;
    if &footnote_core::hash(&bytes) != expected {
        bail!("model artifact hash mismatch: {name}");
    }
    Ok(bytes)
}

/// Threads for bulk (passage) embedding; 0 means half the logical processors. The docs embedding worker, the only one
/// running on the machine, sets every physical core but the one it leaves free.
pub static BULK_THREADS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn bulk_threads() -> usize {
    match BULK_THREADS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => (std::thread::available_parallelism().map_or(4, |n| n.get()) / 2).max(2),
        n => n,
    }
}

/// Worker sessions for bulk (passage) ONNX embedding; 0 chooses automatically from logical CPU count (#1268).
pub static BULK_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

const MAX_BULK_WORKERS: usize = 8;

/// Compute `(workers, threads_per_worker)` for bulk ONNX embedding.
///
/// Auto mode (`configured_workers == 0`) keeps a single session on hosts with `<= 12` logical CPUs
/// so solo-dev laptops pay zero extra session RSS, and shards across up to 2 workers on larger hosts
/// (up to 4 when the bulk thread budget is `>= 24`), halving peak RSS vs 4 workers while capturing
/// ~1.8x throughput. Explicit `BULK_WORKERS` scales up to 8.
fn compute_bulk_topology(
    configured_workers: usize,
    total_bulk_threads: usize,
    logical_cpus: usize,
) -> (usize, usize) {
    let total = total_bulk_threads.max(1);
    if configured_workers == 0 {
        if logical_cpus <= 12 {
            (1, total)
        } else {
            let max_auto = if total >= 24 { 4 } else { 2 };
            let workers = (total / 4).clamp(1, max_auto);
            let threads_per_worker = (total / workers).max(2);
            (workers, threads_per_worker)
        }
    } else {
        let workers = configured_workers.clamp(1, total.min(MAX_BULK_WORKERS));
        let threads_per_worker = (total / workers).max(1);
        (workers, threads_per_worker)
    }
}

/// Configured `(workers, threads_per_worker)` topology for bulk ONNX embedding (#1268).
pub fn bulk_topology() -> (usize, usize) {
    let configured = BULK_WORKERS.load(std::sync::atomic::Ordering::Relaxed);
    let logical_cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
    compute_bulk_topology(configured, bulk_threads(), logical_cpus)
}

#[cfg(feature = "llama")]
fn load_cpu(file: &Path, m: &ModelManifest) -> Result<crate::llama::Gguf> {
    let g = crate::llama::Gguf::load(file, &m.pooling, m.max_length)?;
    if g.dimension() != m.dimension {
        bail!("unsupported embedding recipe");
    }
    Ok(g)
}

#[cfg(feature = "llama")]
fn load_verified_gpu(
    model_dir: &Path,
    file: &Path,
    m: &ModelManifest,
    device_index: usize,
) -> Result<crate::llama::Gguf, String> {
    verify_file_streaming(model_dir, m, "model.gguf").map_err(|e| format!("{e:#}"))?;
    let g = crate::llama::Gguf::load_placed(
        file,
        &m.pooling,
        m.max_length,
        crate::llama::GPU_TUNING,
        crate::llama::Place::Gpu(device_index),
    )
    .map_err(|e| format!("{e:#}"))?;
    if g.dimension() != m.dimension {
        return Err("the GPU model has another embedding width".into());
    }
    Ok(g)
}

#[cfg(any(feature = "llama", test))]
fn rocm_policy_refusal_for_slot(
    device_name: &str,
    check_policy: impl FnOnce() -> Result<(), footnote_core::plugin_verify::PolicyRefusal>,
) -> Option<&'static str> {
    if !device_name.ends_with("(ROCm)") {
        return None;
    }
    match check_policy() {
        Ok(()) => None,
        Err(footnote_core::plugin_verify::PolicyRefusal::Unreadable(_)) => {
            Some("ROCm disabled by company policy (unreadable)")
        }
        Err(footnote_core::plugin_verify::PolicyRefusal::Forbidden { .. }) => {
            Some("ROCm disabled by company policy")
        }
    }
}

#[cfg(feature = "llama")]
impl LlamaSlots {
    /// Why documents are on the CPU, for the status line.
    fn why_cpu(&self) -> String {
        if let Some(reason) = crate::device::off_reason() {
            reason
        } else if !crate::device::gpu_allowed() {
            "queries and one-off commands stay on the CPU".into()
        } else {
            self.gpu
                .why_off()
                .unwrap_or("too few documents to be worth starting the GPU")
                .to_string()
        }
    }

    /// The documents on the GPU, or `None` to send them to the CPU: the process may not use the GPU, there is no usable device, or
    /// the GPU failed (a message goes to stderr once, and the CPU takes over for good).
    fn on_gpu(&mut self, texts: &[String], m: &ModelManifest) -> Option<Encoded> {
        if !crate::device::gpu_allowed()
            || (self.gpu.is_untried() && texts.len() < crate::device::MIN_FIRST_BATCH)
        {
            return None;
        }
        let model_dir = &self.model_dir;
        let file = &self.file;
        self.gpu.open(
            || crate::llama::gpu_candidates().map_err(|e| format!("{e:#}")),
            |d| {
                let slot_name = format!("{} ({})", d.name, d.backend);
                if let Some(why) = rocm_policy_refusal_for_slot(&slot_name, || {
                    footnote_core::plugin_verify::check_plugin_policy("gpu-rocm")
                }) {
                    return Err(why.into());
                }
                load_verified_gpu(model_dir, file, m, d.index)
            },
        );
        if let crate::device::Slot::On(_, name) = &self.gpu
            && let Some(why) = rocm_policy_refusal_for_slot(name, || {
                footnote_core::plugin_verify::check_plugin_policy("gpu-rocm")
            })
        {
            eprintln!("footnote: GPU embedding unavailable ({why}); embedding on the CPU");
            self.gpu = crate::device::Slot::Off(why.into());
            self.gpu_last_used = None;
            return None;
        }
        let done = self.gpu.run(|g| {
            g.embed_many_into_vectors(texts)
                .map_err(|e| format!("{e:#}"))
        });
        if done.is_some() {
            // Drop cached CPU weights once the GPU session is active so both copies do not stay in RAM (#687).
            self.cpu = None;
            self.gpu_last_used = Some(std::time::Instant::now());
        } else if self.gpu.why_off().is_some() {
            // Slot turned Off on open or run failure; clear any stale timestamp.
            self.gpu_last_used = None;
        }
        done
    }

    fn encode(
        &mut self,
        m: &ModelManifest,
        texts: &[String],
        prefix: &str,
        kind: &str,
    ) -> Result<Encoded> {
        let prefixed = with_prefix(prefix, texts);
        if kind == "passage"
            && let Some(done) = self.on_gpu(&prefixed, m)
        {
            return Ok(done);
        }
        if self.cpu.is_none() {
            verify_file_streaming(&self.model_dir, m, "model.gguf")?;
            self.cpu = Some(load_cpu(&self.file, m)?);
        }
        let g = self.cpu.as_mut().context("CPU model")?;
        let encoded = g.embed_many_into_vectors(&prefixed)?;
        if kind == "passage" {
            crate::device::record(format!("CPU ({})", self.why_cpu()));
        }
        Ok(encoded)
    }
}

/// Verify `<state>/plugins/onnxruntime/<asset>` against company policy, its `installed.json` receipt,
/// symlink safety (`no_links`), and its recorded SHA-256 without writing (#649, #685).
#[cfg(any(feature = "ort-dynamic", test))]
fn verify_ort_plugin_at(state: &Path, lib_path: &Path, policy_file: Option<PathBuf>) -> Result<()> {
    footnote_core::plugin_verify::verify_single_file_plugin_at(
        state,
        ORT_PLUGIN_ID,
        ORT_ABI_VERSION,
        env!("CARGO_PKG_VERSION"),
        lib_path,
        policy_file,
    )
    .map(|_| ())
    .map_err(|e| anyhow!("{e}"))
}

/// Check company policy for `onnxruntime` (used both pre-load and post-load in `ort_env`, #685).
#[cfg(any(feature = "ort-dynamic", test))]
pub(crate) fn check_ort_policy_at(policy_file: Option<PathBuf>) -> Result<()> {
    footnote_core::plugin_verify::check_plugin_policy_at(policy_file, ORT_PLUGIN_ID)
        .map_err(|e| anyhow!("{e}"))
}

/// Resolve the ONNX Runtime dynamic library path for `ort-dynamic` builds:
/// `ORT_DYLIB_PATH` override (restricted to debug/test builds, still checking policy and `no_links`)
/// or verified `<state>/plugins/onnxruntime/<asset>` (#649, #685).
#[cfg(any(feature = "ort-dynamic", test))]
pub(crate) fn resolve_ort_dylib_at(
    state: &Path,
    policy_file: Option<PathBuf>,
    env_override: Option<&std::ffi::OsStr>,
) -> Result<PathBuf> {
    resolve_ort_dylib_with_override_policy(
        state,
        policy_file,
        env_override,
        cfg!(any(debug_assertions, test)),
    )
}

#[cfg(any(feature = "ort-dynamic", test))]
fn resolve_ort_dylib_with_override_policy(
    state: &Path,
    policy_file: Option<PathBuf>,
    env_override: Option<&std::ffi::OsStr>,
    allow_env_override: bool,
) -> Result<PathBuf> {
    check_ort_policy_at(policy_file.clone())?;

    if let Some(raw) = env_override.filter(|s| !s.is_empty()) {
        if !allow_env_override {
            bail!(
                "ORT_DYLIB_PATH override is only permitted in debug/test builds; install the signed `{ORT_PLUGIN_ID}` plugin instead"
            );
        }
        let path = PathBuf::from(raw);
        footnote_core::no_links(&path).context("ORT_DYLIB_PATH failed symlink check")?;
        let meta = std::fs::symlink_metadata(&path)
            .with_context(|| format!("ORT_DYLIB_PATH does not exist: {}", path.display()))?;
        if !meta.is_file() {
            bail!("ORT_DYLIB_PATH is not a regular file: {}", path.display());
        }
        return Ok(path);
    }

    let lib_path = footnote_core::state::plugins_dir(state)
        .join(ORT_PLUGIN_ID)
        .join(ORT_ASSET);
    verify_ort_plugin_at(state, &lib_path, policy_file).with_context(|| {
        format!(
            "ONNX Runtime plugin is not installed or failed verification; run `footnote plugins install {ORT_PLUGIN_ID} --yes`"
        )
    })?;
    Ok(lib_path)
}

/// Process-wide ONNX Runtime environment, shared by every model.
///
/// Only successful initialization is cached: transient errors (missing plugin, unreadable policy,
/// load failures) are never permanently latched, and `plugin_policy` is re-checked on every call
/// in `ort-dynamic` builds (#685).
pub fn ort_env() -> Result<&'static ort::environment::Environment> {
    #[cfg(feature = "ort-dynamic")]
    check_ort_policy_at(footnote_core::config::policy_path())?;

    // ONNX Runtime allows one environment per process, shared by every model.
    static ENV: Mutex<Option<&'static ort::environment::Environment>> = Mutex::new(None);
    let mut slot = ENV.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(env) = *slot {
        return Ok(env);
    }

    let created = init_ort_env()?;
    let env: &'static ort::environment::Environment = Box::leak(Box::new(created));
    *slot = Some(env);
    Ok(env)
}

fn init_ort_env() -> Result<ort::environment::Environment> {
    #[cfg(feature = "ort-dynamic")]
    {
        let state = footnote_core::state::state_dir()?;
        let env_override = std::env::var_os("ORT_DYLIB_PATH");
        let dylib = resolve_ort_dylib_at(
            &state,
            footnote_core::config::policy_path(),
            env_override.as_deref(),
        )?;
        let abs = std::path::absolute(&dylib)
            .with_context(|| format!("resolve absolute path for {}", dylib.display()))?;
        #[cfg(windows)]
        let _preloaded = footnote_core::plugin_verify::preload_library_restricted(&abs)?;
        #[cfg(not(windows))]
        footnote_core::plugin_verify::restrict_dll_search().context("restrict DLL search order")?;
        ort::init_from(&abs)
            .map_err(err)?
            .with_telemetry(false)
            .build()
            .map_err(err)
    }
    #[cfg(not(feature = "ort-dynamic"))]
    {
        ort::init().with_telemetry(false).build().map_err(err)
    }
}

/// The model's tokenizer, from the very bytes that were hashed, truncating and padding as the manifest says.
fn onnx_tokenizer(model: &Path, m: &ModelManifest) -> Result<Tokenizer> {
    let mut tokenizer =
        Tokenizer::from_bytes(verified_file(model, m, "tokenizer.json")?).map_err(err)?;
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length: m.max_length,
            ..Default::default()
        }))
        .map_err(err)?;
    let pad_token = m.pad_token.clone().unwrap_or_else(|| "<pad>".into());
    let pad_id = tokenizer
        .token_to_id(&pad_token)
        .with_context(|| format!("pad token not in vocabulary: {pad_token}"))?;
    tokenizer.with_padding(Some(PaddingParams {
        pad_id,
        pad_token,
        ..Default::default()
    }));
    Ok(tokenizer)
}

/// Build an ONNX session from already-verified `model.onnx` bytes.
fn onnx_session_from_bytes(bytes: &[u8], threads: usize) -> Result<OnnxSession> {
    let env = ort_env()?;
    let session = Session::builder(env)
        .map_err(err)?
        .with_intra_threads(threads)
        .map_err(err)?
        .with_inter_threads(1)
        .map_err(err)?
        .commit_from_memory(bytes)
        .map_err(err)?;
    let inputs = session
        .inputs()
        .iter()
        .map(|i| {
            let kind = match i.name() {
                "input_ids" => Input::Ids,
                "attention_mask" => Input::Mask,
                "token_type_ids" => Input::TokenTypes,
                other => bail!("unexpected model input: {other}"),
            };
            Ok((kind, i.name().to_string()))
        })
        .collect::<Result<_>>()?;
    Ok(OnnxSession { session, inputs })
}

/// An ONNX session over `model.onnx`, loaded from the very bytes that were hashed (no window to swap the file).
fn onnx_session(model: &Path, m: &ModelManifest, threads: usize) -> Result<OnnxSession> {
    let bytes = verified_file(model, m, "model.onnx")?;
    let session = onnx_session_from_bytes(&bytes, threads)?;
    drop(bytes);
    // Return freed ModelProto / graph-optimization heap buffers to the OS on glibc Linux (#403).
    crate::semantic::trim_allocator_heap();
    Ok(session)
}

/// Lazily allocate missing bulk worker sessions up to `target_workers`, verifying `model.onnx`
/// SHA-256 once for the whole batch (#1268).
fn ensure_bulk_sessions(
    dir: &Path,
    m: &ModelManifest,
    bulk: &mut Vec<OnnxSession>,
    target_workers: usize,
    threads_per_worker: usize,
) -> Result<()> {
    if bulk.len() >= target_workers {
        return Ok(());
    }
    let missing = target_workers - bulk.len();
    let bytes = verified_file(dir, m, "model.onnx")?;
    for _ in 0..missing {
        bulk.push(onnx_session_from_bytes(&bytes, threads_per_worker)?);
    }
    drop(bytes);
    // Return freed ModelProto / graph-optimization heap buffers to the OS on glibc Linux (#403).
    crate::semantic::trim_allocator_heap();
    Ok(())
}

fn err(e: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{e}")
}

/// Each text behind its prefix, in the given order (borrowing untouched when `prefix` is empty).
#[cfg(any(feature = "llama", test))]
#[must_use]
fn with_prefix<'a>(prefix: &str, texts: &'a [String]) -> Cow<'a, [String]> {
    if prefix.is_empty() {
        Cow::Borrowed(texts)
    } else {
        Cow::Owned(texts.iter().map(|t| format!("{prefix}{t}")).collect())
    }
}

impl Encoder {
    pub fn load(model: &Path) -> Result<Self> {
        let manifest_bytes = footnote_core::bounded_read(&model.join("manifest.json"))?;
        let m: ModelManifest =
            serde_json::from_slice(&manifest_bytes).context("embedding manifest")?;
        if m.runtime == "llama.cpp" {
            return Self::load_gguf(model, m, &manifest_bytes);
        }
        if m.runtime != "onnx" {
            bail!("unsupported embedding runtime: {}", m.runtime);
        }
        m.validate_onnx()?;
        let tokenizer = onnx_tokenizer(model, &m)?;
        crate::semantic::trim_allocator_heap();
        Ok(Self {
            model_sha256: footnote_core::hash(&manifest_bytes),
            length_bucketing: m.batch_order_invariant(),
            backend: Backend::Onnx {
                tokenizer: Box::new(tokenizer),
                dir: model.to_path_buf(),
                query: None,
                bulk: Vec::new(),
                bulk_last_used: None,
            },
            m,
        })
    }

    /// [`Self::load`] for a caller about to embed passages: an ONNX model's tokenizer parse and bulk session build run side
    /// by side instead of one after the other (#1075). Both files are still hashed against the manifest; GGUF loads as usual.
    pub fn load_for_passages(model: &Path) -> Result<Self> {
        let manifest_bytes = footnote_core::bounded_read(&model.join("manifest.json"))?;
        let m: ModelManifest =
            serde_json::from_slice(&manifest_bytes).context("embedding manifest")?;
        if m.runtime != "onnx" {
            return Self::load(model);
        }
        m.validate_onnx()?;
        let (_, threads_per_worker) = bulk_topology();
        let (tokenizer, session) = std::thread::scope(|s| {
            let session = s.spawn(|| onnx_session(model, &m, threads_per_worker));
            (onnx_tokenizer(model, &m), session.join())
        });
        let session = session.map_err(|_| anyhow!("model session thread panicked"))?;
        Ok(Self {
            model_sha256: footnote_core::hash(&manifest_bytes),
            length_bucketing: m.batch_order_invariant(),
            backend: Backend::Onnx {
                tokenizer: Box::new(tokenizer?),
                dir: model.to_path_buf(),
                query: None,
                bulk: vec![session?],
                bulk_last_used: Some(std::time::Instant::now()),
            },
            m,
        })
    }

    #[cfg(feature = "llama")]
    fn load_gguf(model: &Path, m: ModelManifest, manifest_bytes: &[u8]) -> Result<Self> {
        m.validate_llama()?;
        verify_file_streaming(model, &m, "model.gguf")?;
        // shortcut: llama.cpp reads the file again after the hash check (it takes a path, not bytes), so a file swapped in that
        // window is not caught; the model directory is the user's own. Upgrade by loading from a verified copy if that changes.
        let file = model.join("model.gguf");
        // A bulk process that may use the GPU loads the CPU copy only if the GPU fails: the weights are not held twice for nothing.
        let cpu = if crate::device::gpu_allowed() {
            None
        } else {
            Some(load_cpu(&file, &m)?)
        };
        Ok(Self {
            model_sha256: footnote_core::hash(manifest_bytes),
            // llama.cpp decodes one text at a time: no padding to save.
            length_bucketing: false,
            backend: Backend::Llama(Box::new(LlamaSlots {
                model_dir: model.to_path_buf(),
                file,
                cpu,
                gpu: crate::device::Slot::Untried,
                gpu_last_used: None,
            })),
            m,
        })
    }
    #[cfg(not(feature = "llama"))]
    fn load_gguf(_: &Path, _: ModelManifest, _: &[u8]) -> Result<Self> {
        bail!("this build has no llama.cpp support; rebuild with --features llama")
    }

    pub fn dimension(&self) -> usize {
        self.m.dimension
    }

    /// Override whether ONNX passages are batched by similar length (on by default only when
    /// [`ModelManifest::batch_order_invariant`]). Turning it on for a dynamically quantized model changes its vectors, so
    /// only measurements and tests should; GGUF models ignore it.
    pub fn set_length_bucketing(&mut self, on: bool) {
        self.length_bucketing = on;
    }

    /// Which ONNX sessions `(query, bulk)` this encoder has allocated so far (`(false, false)` for GGUF).
    pub fn loaded_sessions(&self) -> (bool, bool) {
        match &self.backend {
            Backend::Onnx { query, bulk, .. } => (query.is_some(), !bulk.is_empty()),
            #[cfg(feature = "llama")]
            Backend::Llama(_) => (false, false),
        }
    }

    /// Drop idle bulk resources if unused for at least `max_idle`: all `bulk` ONNX sessions (keeping
    /// `query` resident, #687, #1268) or an active GGUF GPU session (resetting `Slot::On` to
    /// `Slot::Untried`, never resetting `Slot::Off`, #817).
    pub fn drop_idle_bulk(&mut self, max_idle: std::time::Duration) -> bool {
        match &mut self.backend {
            Backend::Onnx {
                bulk,
                bulk_last_used,
                ..
            } => {
                let dropped = drop_idle_onnx_slot(bulk, bulk_last_used, max_idle);
                if dropped {
                    crate::semantic::trim_allocator_heap();
                }
                dropped
            }
            #[cfg(feature = "llama")]
            Backend::Llama(slots) => {
                drop_idle_gpu_slot(&mut slots.gpu, &mut slots.gpu_last_used, max_idle)
            }
        }
    }

    pub fn encode(&mut self, texts: &[String], kind: &str) -> Result<Encoded> {
        let prefix = match kind {
            "query" => &self.m.query_prefix,
            "passage" => &self.m.passage_prefix,
            _ => bail!("kind must be query or passage"),
        };
        if texts.is_empty()
            || texts.len() > MAX_TEXTS
            || texts.iter().any(|t| t.len() > MAX_TEXT_BYTES)
        {
            bail!("embedding input bound exceeded");
        }
        match &mut self.backend {
            Backend::Onnx {
                tokenizer,
                dir,
                query,
                bulk,
                bulk_last_used,
            } => encode_onnx(
                &self.m,
                tokenizer,
                dir,
                query,
                bulk,
                bulk_last_used,
                texts,
                prefix,
                kind,
                self.length_bucketing && kind == "passage",
            ),
            #[cfg(feature = "llama")]
            Backend::Llama(slots) => slots.encode(&self.m, texts, prefix, kind),
        }
    }
}

/// Drop all idle `bulk` ONNX sessions if unused for at least `max_idle`, clearing the timestamp.
fn drop_idle_onnx_slot<S>(
    bulk: &mut Vec<S>,
    bulk_last_used: &mut Option<std::time::Instant>,
    max_idle: std::time::Duration,
) -> bool {
    if !bulk.is_empty() && bulk_last_used.is_some_and(|t| t.elapsed() >= max_idle) {
        bulk.clear();
        *bulk_last_used = None;
        return true;
    }
    false
}

/// Refresh the bulk idle timer only for passage work, so query traffic reusing the loaded bulk
/// session cannot pin it open past `max_idle` (#1284).
fn refresh_bulk_last_used(
    slot: OnnxSlotTarget,
    kind: &str,
    bulk_last_used: &mut Option<std::time::Instant>,
) {
    if slot == OnnxSlotTarget::Bulk && kind == "passage" {
        *bulk_last_used = Some(std::time::Instant::now());
    }
}

fn needs_token_types(inputs: &[(Input, String)]) -> bool {
    inputs.iter().any(|(k, _)| matches!(k, Input::TokenTypes))
}

/// Fill `token_types` with zeros only when the session graph expects `token_type_ids` (#1284).
fn fill_token_types(token_types: &mut Vec<i64>, needed: bool, rows: usize, len: usize) {
    token_types.clear();
    if needed {
        token_types.resize(rows * len, 0i64);
    }
}

/// Reset an active (`Slot::On`) GPU slot back to `Slot::Untried` once idle for at least `max_idle`,
/// preserving `Slot::Off` so failed or unavailable GPUs stay disabled for the process (#817).
#[cfg(any(feature = "llama", test))]
fn drop_idle_gpu_slot<G>(
    gpu: &mut crate::device::Slot<G>,
    gpu_last_used: &mut Option<std::time::Instant>,
    max_idle: std::time::Duration,
) -> bool {
    if matches!(gpu, crate::device::Slot::On(..))
        && gpu_last_used.is_some_and(|t| t.elapsed() >= max_idle)
    {
        *gpu = crate::device::Slot::Untried;
        *gpu_last_used = None;
        return true;
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OnnxSlotTarget {
    Query,
    Bulk,
}

fn select_onnx_slot(
    kind: &str,
    batch_len: usize,
    has_query: bool,
    has_bulk: bool,
) -> OnnxSlotTarget {
    let reuse_query_for_tiny_passage =
        kind == "passage" && batch_len <= 2 && has_query && !has_bulk;
    let reuse_bulk_for_query = kind != "passage" && !has_query && has_bulk;
    if (kind == "passage" && !reuse_query_for_tiny_passage) || reuse_bulk_for_query {
        OnnxSlotTarget::Bulk
    } else {
        OnnxSlotTarget::Query
    }
}

/// The order texts are batched in: the given one, or with `bucket` longest first, so a batch pads to a length close to its
/// own texts'. Byte length stands in for token length (no second tokenizer pass); the sort is stable, so runs agree.
fn batch_order(texts: &[String], bucket: bool) -> Vec<usize> {
    let mut order: Vec<usize> = (0..texts.len()).collect();
    if bucket && texts.len() > ONNX_BATCH {
        order.sort_by_key(|&i| std::cmp::Reverse(texts[i].len()));
    }
    order
}

/// Run `texts` through `run` in batches of [`ONNX_BATCH`] and put every row back at its text's position. `run` gets the
/// indices of one batch, fills the buffer with one `dim`-wide row per index, in that order, and returns how many texts it cut.
fn encode_in_batches(
    texts: &[String],
    dim: usize,
    bucket: bool,
    mut run: impl FnMut(&[usize], &mut Vec<f32>) -> Result<usize>,
) -> Result<Encoded> {
    if dim == 0 {
        bail!("invalid embedding output");
    }
    let mut data = vec![0.0f32; texts.len() * dim];
    let mut rows = Vec::with_capacity(ONNX_BATCH * dim);
    let mut truncated = 0;
    for part in batch_order(texts, bucket).chunks(ONNX_BATCH) {
        rows.clear();
        truncated += run(part, &mut rows)?;
        if rows.len() != part.len() * dim || rows.iter().any(|a| !a.is_finite()) {
            bail!("invalid embedding output");
        }
        for (&i, row) in part.iter().zip(rows.chunks_exact(dim)) {
            data[i * dim..][..dim].copy_from_slice(row);
        }
    }
    Ok(Encoded {
        vectors: Vectors { data, dim },
        truncated_at_limit: truncated,
    })
}

/// Pool one sequence's `[len, dim]` hidden states into a single L2-normalized `f32` vector in `f64` precision.
fn pool_onnx_row(
    pooling: OnnxPooling,
    seq_hidden: &[f32],
    mask: &[u32],
    active_len: i64,
    pooled: &mut [f64],
    out: &mut Vec<f32>,
) -> Result<()> {
    let dim = pooled.len();
    if dim == 0
        || seq_hidden.is_empty()
        || mask.len().checked_mul(dim) != Some(seq_hidden.len())
        || active_len <= 0
    {
        bail!("invalid embedding output");
    }
    match pooling {
        OnnxPooling::AttentionMaskMeanL2 => {
            pooled.fill(0.0);
            for (t, &m) in mask.iter().enumerate() {
                if m != 0 {
                    let row = &seq_hidden[t * dim..][..dim];
                    pooled
                        .iter_mut()
                        .zip(row)
                        .for_each(|(a, &x)| *a += f64::from(x));
                }
            }
            pooled.iter_mut().for_each(|a| *a /= active_len as f64);
        }
        OnnxPooling::ClsL2 => {
            let row = &seq_hidden[..dim];
            pooled
                .iter_mut()
                .zip(row)
                .for_each(|(a, &x)| *a = f64::from(x));
        }
    }
    if pooled.iter().any(|a| !a.is_finite()) {
        bail!("invalid embedding output");
    }
    let norm = pooled.iter().map(|a| a * a).sum::<f64>().sqrt().max(1e-12);
    out.extend(pooled.iter().map(|a| (a / norm) as f32));
    Ok(())
}

/// Run `texts` through `run` in [`ONNX_BATCH`]-sized chunks striped round-robin across `workers`,
/// scattering every row back to its caller index. Single-worker or single-chunk inputs run inline
/// with zero thread-spawn overhead (#1268).
fn encode_in_batches_striped<W: Send>(
    texts: &[String],
    dim: usize,
    bucket: bool,
    workers: &mut [W],
    run: impl Fn(&mut W, &[usize], &mut Vec<f32>) -> Result<usize> + Sync,
) -> Result<Encoded> {
    if dim == 0 {
        bail!("invalid embedding output");
    }
    let order = batch_order(texts, bucket);
    let chunks: Vec<&[usize]> = order.chunks(ONNX_BATCH).collect();
    if workers.len() <= 1 || chunks.len() <= 1 {
        let mut data = vec![0.0f32; texts.len() * dim];
        let mut rows = Vec::with_capacity(ONNX_BATCH * dim);
        let mut truncated = 0;
        let worker = workers
            .first_mut()
            .context("no embedding worker session available")?;
        for part in chunks {
            rows.clear();
            truncated += run(worker, part, &mut rows)?;
            if rows.len() != part.len() * dim || rows.iter().any(|a| !a.is_finite()) {
                bail!("invalid embedding output");
            }
            for (&i, row) in part.iter().zip(rows.chunks_exact(dim)) {
                data[i * dim..][..dim].copy_from_slice(row);
            }
        }
        return Ok(Encoded {
            vectors: Vectors { data, dim },
            truncated_at_limit: truncated,
        });
    }

    type ChunkOutput<'a> = (&'a [usize], Vec<f32>, usize);
    let active_workers = workers.len().min(chunks.len());
    let chunks_ref = &chunks;
    let run_ref = &run;
    let worker_results: Vec<Result<Vec<ChunkOutput<'_>>>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(active_workers);
        for (worker_idx, worker) in workers.iter_mut().take(active_workers).enumerate() {
            handles.push(scope.spawn(move || {
                let mut local = Vec::with_capacity(chunks_ref.len().div_ceil(active_workers));
                for &part in chunks_ref.iter().skip(worker_idx).step_by(active_workers) {
                    let mut rows = Vec::with_capacity(part.len() * dim);
                    let cut = run_ref(worker, part, &mut rows)?;
                    if rows.len() != part.len() * dim || rows.iter().any(|a| !a.is_finite()) {
                        bail!("invalid embedding output");
                    }
                    local.push((part, rows, cut));
                }
                Ok(local)
            }));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(anyhow!("embedding worker thread panicked")))
            })
            .collect()
    });

    let mut data = vec![0.0f32; texts.len() * dim];
    let mut truncated = 0;
    for result in worker_results {
        for (part, rows, cut) in result? {
            truncated += cut;
            for (&i, row) in part.iter().zip(rows.chunks_exact(dim)) {
                data[i * dim..][..dim].copy_from_slice(row);
            }
        }
    }
    Ok(Encoded {
        vectors: Vectors { data, dim },
        truncated_at_limit: truncated,
    })
}

/// Reusable per-worker scratch buffers for [`run_onnx_chunk`].
struct ChunkScratch {
    pooled: Vec<f64>,
    prefixed: Vec<String>,
    lengths: Vec<i64>,
    ids: Vec<i64>,
    mask: Vec<i64>,
    token_types: Vec<i64>,
}

impl ChunkScratch {
    fn new(dim: usize) -> Self {
        Self {
            pooled: vec![0.0f64; dim],
            prefixed: Vec::with_capacity(ONNX_BATCH),
            lengths: Vec::with_capacity(ONNX_BATCH),
            ids: Vec::new(),
            mask: Vec::new(),
            token_types: Vec::new(),
        }
    }
}

/// Run a single `ONNX_BATCH`-sized chunk on one ONNX session and append pooled unit vectors to `rows_out`.
#[allow(clippy::too_many_arguments)]
fn run_onnx_chunk(
    m: &ModelManifest,
    pooling: OnnxPooling,
    tokenizer: &Tokenizer,
    onnx: &mut OnnxSession,
    has_token_types: bool,
    texts: &[String],
    prefix: &str,
    part: &[usize],
    scratch: &mut ChunkScratch,
    rows_out: &mut Vec<f32>,
) -> Result<usize> {
    let dim = m.dimension;
    let OnnxSession { session, inputs } = onnx;
    let source: Vec<&str> = if prefix.is_empty() {
        part.iter().map(|&i| texts[i].as_str()).collect()
    } else {
        scratch.prefixed.resize_with(part.len(), String::new);
        for (dst, &i) in scratch.prefixed.iter_mut().zip(part) {
            dst.clear();
            dst.push_str(prefix);
            dst.push_str(&texts[i]);
        }
        scratch.prefixed.iter().map(String::as_str).collect()
    };
    let tokens = tokenizer.encode_batch(source, true).map_err(err)?;
    if tokens.is_empty() || tokens[0].get_ids().is_empty() {
        bail!("invalid embedding output");
    }
    let (rows, len) = (tokens.len(), tokens[0].get_ids().len());
    scratch.lengths.clear();
    scratch.ids.clear();
    scratch.mask.clear();
    scratch.token_types.clear();
    for token in &tokens {
        scratch
            .ids
            .extend(token.get_ids().iter().map(|&x| i64::from(x)));
        let mut length = 0i64;
        for &value in token.get_attention_mask() {
            let value = i64::from(value);
            scratch.mask.push(value);
            length += value;
        }
        scratch.lengths.push(length);
    }
    fill_token_types(&mut scratch.token_types, has_token_types, rows, len);
    let truncated = scratch
        .lengths
        .iter()
        .filter(|&&n| n as usize >= m.max_length)
        .count();
    // At most the three named inputs above can exist. A fixed array keeps the
    // borrowed tensor views on the stack, with no per-chunk input allocation.
    let input = |kind: &Input| -> Result<SessionInputValue<'_>> {
        let data = match kind {
            Input::Ids => scratch.ids.as_slice(),
            Input::Mask => scratch.mask.as_slice(),
            Input::TokenTypes => scratch.token_types.as_slice(),
        };
        Ok(TensorRef::from_array_view(([rows, len], data))
            .map_err(err)?
            .into())
    };
    let out = match inputs.as_slice() {
        [] => session.run(&[] as &[SessionInputValue<'_>]),
        [(a, _)] => session.run([input(a)?]),
        [(a, _), (b, _)] => session.run([input(a)?, input(b)?]),
        [(a, _), (b, _), (c, _)] => session.run([input(a)?, input(b)?, input(c)?]),
        _ => bail!("too many ONNX model inputs"),
    }
    .map_err(err)?;
    let (shape, hidden) = out[0].try_extract_tensor::<f32>().map_err(err)?;
    if shape.len() != 3
        || shape[0] as usize != rows
        || shape[1] as usize != len
        || shape[2] as usize != dim
    {
        bail!("invalid embedding output");
    }
    // Pool and L2-normalize in f64 like the Python helper (numpy upcasts f32 * int64).
    for (r, &n) in scratch.lengths.iter().enumerate() {
        let mask = tokens[r].get_attention_mask();
        if mask.len() < len {
            bail!("invalid embedding output");
        }
        let seq_hidden = &hidden[r * len * dim..(r + 1) * len * dim];
        pool_onnx_row(
            pooling,
            seq_hidden,
            &mask[..len],
            n,
            &mut scratch.pooled,
            rows_out,
        )?;
    }
    Ok(truncated)
}

#[allow(clippy::too_many_arguments)]
fn encode_onnx(
    m: &ModelManifest,
    tokenizer: &Tokenizer,
    dir: &Path,
    query: &mut Option<OnnxSession>,
    bulk: &mut Vec<OnnxSession>,
    bulk_last_used: &mut Option<std::time::Instant>,
    texts: &[String],
    prefix: &str,
    kind: &str,
    bucket: bool,
) -> Result<Encoded> {
    let pooling = m.onnx_pooling().context("unsupported embedding recipe")?;
    // A warm resident session is not a licence: a `forbid` rule added after it loaded stops it at once (#722).
    #[cfg(feature = "ort-dynamic")]
    check_ort_policy_at(footnote_core::config::policy_path())?;
    let target = select_onnx_slot(kind, texts.len(), query.is_some(), !bulk.is_empty());
    let dim = m.dimension;
    if target == OnnxSlotTarget::Bulk {
        let (configured_workers, threads_per_worker) = bulk_topology();
        let chunks_len = texts.len().div_ceil(ONNX_BATCH);
        let target_workers = if kind == "passage" && texts.len() >= ONNX_BATCH * 2 {
            configured_workers.min(chunks_len)
        } else {
            1
        };
        ensure_bulk_sessions(dir, m, bulk, target_workers, threads_per_worker)?;
        refresh_bulk_last_used(target, kind, bulk_last_used);
        let active_workers = target_workers.min(bulk.len()).min(chunks_len);
        if active_workers > 1 {
            let mut workers: Vec<(&mut OnnxSession, ChunkScratch)> = bulk
                .iter_mut()
                .take(active_workers)
                .map(|s| (s, ChunkScratch::new(dim)))
                .collect();
            return encode_in_batches_striped(
                texts,
                dim,
                bucket,
                &mut workers,
                |w, part, rows_out| {
                    let has_token_types = needs_token_types(&w.0.inputs);
                    run_onnx_chunk(
                        m,
                        pooling,
                        tokenizer,
                        w.0,
                        has_token_types,
                        texts,
                        prefix,
                        part,
                        &mut w.1,
                        rows_out,
                    )
                },
            );
        }
        let session = &mut bulk[0];
        let has_token_types = needs_token_types(&session.inputs);
        let mut scratch = ChunkScratch::new(dim);
        return encode_in_batches(texts, dim, bucket, |part, rows_out| {
            run_onnx_chunk(
                m,
                pooling,
                tokenizer,
                session,
                has_token_types,
                texts,
                prefix,
                part,
                &mut scratch,
                rows_out,
            )
        });
    }
    // Queries, and tiny passage batches (<= 2 texts) when only the query session is loaded,
    // share the 2-thread query session so single-item writes in the resident daemon never
    // allocate the 128 MB bulk session (#669).
    let session = match query {
        Some(session) => session,
        None => query.insert(onnx_session(dir, m, 2)?),
    };
    let has_token_types = needs_token_types(&session.inputs);
    let mut scratch = ChunkScratch::new(dim);
    encode_in_batches(texts, dim, bucket, |part, rows_out| {
        run_onnx_chunk(
            m,
            pooling,
            tokenizer,
            session,
            has_token_types,
            texts,
            prefix,
            part,
            &mut scratch,
            rows_out,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_onnx_row_cls_extracts_token_zero_and_differs_from_mean() {
        let len = 3;
        let mut hidden = vec![0.0f32; len * DIM];
        // Token 0 (CLS): [3.0, 4.0, 0, ...] -> unit vector [0.6, 0.8, 0, ...]
        hidden[0] = 3.0;
        hidden[1] = 4.0;
        // Token 1 (active): [0.0, 0.0, 10.0, ...]
        hidden[DIM + 2] = 10.0;
        // Token 2 (padded): huge values that neither mode should include in CLS or mean.
        hidden[2 * DIM] = 999.0;
        hidden[2 * DIM + 1] = -999.0;
        let mask = [1u32, 1, 0];

        let mut pooled = [0.0f64; DIM];
        let mut cls_out = Vec::new();
        pool_onnx_row(
            OnnxPooling::ClsL2,
            &hidden,
            &mask,
            2,
            &mut pooled,
            &mut cls_out,
        )
        .unwrap();
        assert_eq!(cls_out.len(), DIM);
        assert!((cls_out[0] - 0.6).abs() < 1e-6, "{}", cls_out[0]);
        assert!((cls_out[1] - 0.8).abs() < 1e-6, "{}", cls_out[1]);
        assert_eq!(cls_out[2], 0.0);
        let cls_norm: f64 = cls_out.iter().map(|&v| f64::from(v).powi(2)).sum();
        assert!((cls_norm - 1.0).abs() < 1e-6, "norm_sq={cls_norm}");

        let mut mean_out = Vec::new();
        pool_onnx_row(
            OnnxPooling::AttentionMaskMeanL2,
            &hidden,
            &mask,
            2,
            &mut pooled,
            &mut mean_out,
        )
        .unwrap();
        assert_ne!(cls_out, mean_out);
        assert!(
            mean_out[2] > 0.8,
            "mean should include token 1: {}",
            mean_out[2]
        );
        let expected_mean_2 =
            (5.0f64 / (1.5f64.powi(2) + 2.0f64.powi(2) + 5.0f64.powi(2)).sqrt()) as f32;
        assert!((mean_out[2] - expected_mean_2).abs() < 1e-6);

        // Zero vector in CLS pooling normalizes with max(1e-12) instead of dividing by zero.
        let zeros = vec![0.0f32; len * DIM];
        let mut zero_out = Vec::new();
        pool_onnx_row(
            OnnxPooling::ClsL2,
            &zeros,
            &mask,
            2,
            &mut pooled,
            &mut zero_out,
        )
        .unwrap();
        assert!(zero_out.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn pool_onnx_row_rejects_zero_length_and_non_finite_values() {
        let mut pooled = [0.0f64; DIM];
        let mut out = Vec::new();

        for pooling in [OnnxPooling::ClsL2, OnnxPooling::AttentionMaskMeanL2] {
            assert!(pool_onnx_row(pooling, &[], &[], 0, &mut pooled, &mut out).is_err());
            let valid = vec![1.0f32; DIM];
            assert!(pool_onnx_row(pooling, &valid, &[0], 0, &mut pooled, &mut out).is_err());
            assert!(pool_onnx_row(pooling, &valid, &[1, 1], 2, &mut pooled, &mut out).is_err());

            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut hidden = vec![1.0f32; DIM];
                hidden[0] = bad;
                out.clear();
                assert!(
                    pool_onnx_row(pooling, &hidden, &[1], 1, &mut pooled, &mut out).is_err(),
                    "expected error for {pooling:?} with {bad}"
                );
            }
        }
    }

    #[test]
    fn verify_file_hash_streams_a_multi_chunk_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.bin");
        let data: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let golden = "e24bc62381f1224fbbb74688663f8f9743b9680b193edd666835e97b06e730eb";
        verify_file_hash(&path, golden, "model.bin").unwrap();
        let err = verify_file_hash(&path, &golden.replace('e', "f"), "model.bin").unwrap_err();
        assert!(err.to_string().contains("hash mismatch"), "{err}");
    }

    #[test]
    fn tiny_passage_reuses_loaded_query_session_without_allocating_bulk() {
        let Some(fixture) = onnx_fixture() else {
            return;
        };
        let mut enc = Encoder::load(&fixture).unwrap();
        assert_eq!(enc.loaded_sessions(), (false, false));

        let q = enc.encode(&["hello world".into()], "query").unwrap();
        assert_eq!(q.vectors.len(), 1);
        assert_eq!(enc.loaded_sessions(), (true, false));

        // 1 or 2 passage texts reuse the already-loaded query session.
        let p1 = enc.encode(&["single passage".into()], "passage").unwrap();
        assert_eq!(p1.vectors.len(), 1);
        assert_eq!(p1.vectors.row(0).len(), DIM);
        assert_eq!(enc.loaded_sessions(), (true, false));

        let p2 = enc
            .encode(
                &["first passage".into(), "second passage".into()],
                "passage",
            )
            .unwrap();
        assert_eq!(p2.vectors.len(), 2);
        assert_eq!(enc.loaded_sessions(), (true, false));

        // 3+ passage texts allocate the bulk session.
        let p3 = enc
            .encode(&["a".into(), "b".into(), "c".into()], "passage")
            .unwrap();
        assert_eq!(p3.vectors.len(), 3);
        assert_eq!(enc.loaded_sessions(), (true, true));

        // Cold passage encode without query loaded still allocates only bulk.
        let mut cold = Encoder::load(&fixture).unwrap();
        let p_cold = cold.encode(&["cold passage".into()], "passage").unwrap();
        assert_eq!(p_cold.vectors.len(), 1);
        assert_eq!(cold.loaded_sessions(), (false, true));

        // Idle bulk session is dropped without touching query (#687).
        assert!(enc.drop_idle_bulk(std::time::Duration::ZERO));
        assert_eq!(enc.loaded_sessions(), (true, false));
        assert!(!enc.drop_idle_bulk(std::time::Duration::ZERO));
    }

    #[test]
    fn streaming_hash_verifies_multi_buffer_file_and_rejects_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        // Exceed 64 KiB so the streaming loop exercises multiple reads + partial tail.
        let payload: Vec<u8> = (0..(150 * 1024 + 37)).map(|i| (i % 251) as u8).collect();
        let file_path = dir.path().join("model.gguf");
        std::fs::write(&file_path, &payload).unwrap();

        let digest = footnote_core::hash(&payload);
        let manifest: ModelManifest = serde_json::from_value(serde_json::json!({
            "files": { "model.gguf": { "sha256": digest } },
            "pooling": "mean",
            "query_prefix": "",
            "passage_prefix": "",
            "max_length": 512,
            "dimension": DIM,
            "runtime": "llama.cpp"
        }))
        .unwrap();

        verify_file_streaming(dir.path(), &manifest, "model.gguf").unwrap();

        let bad_manifest: ModelManifest = serde_json::from_value(serde_json::json!({
            "files": { "model.gguf": { "sha256": "0".repeat(64) } },
            "pooling": "mean",
            "query_prefix": "",
            "passage_prefix": "",
            "max_length": 512,
            "dimension": DIM,
            "runtime": "llama.cpp"
        }))
        .unwrap();
        let err = verify_file_streaming(dir.path(), &bad_manifest, "model.gguf")
            .unwrap_err()
            .to_string();
        assert!(err.contains("hash mismatch"), "{err}");
    }

    #[test]
    fn streaming_hash_rejects_symlinks_and_reparse_points() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let payload = b"gguf-bytes";
        std::fs::write(real_dir.join("model.gguf"), payload).unwrap();
        let manifest: ModelManifest = serde_json::from_value(serde_json::json!({
            "files": { "model.gguf": { "sha256": footnote_core::hash(payload) } },
            "pooling": "mean",
            "query_prefix": "",
            "passage_prefix": "",
            "max_length": 512,
            "dimension": DIM,
            "runtime": "llama.cpp"
        }))
        .unwrap();

        // Directory junction (unprivileged on Windows) / directory symlink (Unix).
        let linked_dir = dir.path().join("linked");
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                linked_dir.to_str().unwrap(),
                real_dir.to_str().unwrap(),
            ])
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real_dir, &linked_dir).is_ok();
        assert!(linked, "expected directory link creation to succeed");

        let err = verify_file_streaming(&linked_dir, &manifest, "model.gguf")
            .unwrap_err()
            .to_string();
        assert!(err.contains("symlinks/reparse points"), "{err}");

        // Direct file symlink when host OS privileges permit creating one.
        let sym_file = real_dir.join("link.gguf");
        #[cfg(windows)]
        let file_linked =
            std::os::windows::fs::symlink_file(real_dir.join("model.gguf"), &sym_file).is_ok();
        #[cfg(unix)]
        let file_linked =
            std::os::unix::fs::symlink(real_dir.join("model.gguf"), &sym_file).is_ok();
        if file_linked {
            let file_err = verify_file_hash(&sym_file, &footnote_core::hash(payload), "link.gguf")
                .unwrap_err()
                .to_string();
            assert!(file_err.contains("symlinks/reparse points"), "{file_err}");
        }
    }

    #[test]
    fn from_flat_adopts_the_buffer_and_counts_truncation() {
        let data = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
        let ptr = data.as_ptr();
        let encoded = Encoded::from_flat(3, 2, data, &[0, 1]).unwrap();
        assert_eq!(encoded.vectors.data.as_ptr(), ptr);
        assert_eq!(encoded.vectors.dim(), 3);
        assert_eq!(encoded.vectors.len(), 2);
        assert_eq!(encoded.vectors.row(0), &[1.0, 2.0, 3.0]);
        assert_eq!(encoded.vectors.row(1), &[4.0, 5.0, 6.0]);
        assert_eq!(encoded.truncated_at_limit, 1);
        assert_eq!(
            Encoded::from_flat(3, 1, vec![1.0, 2.0, 3.0], &[0])
                .unwrap()
                .truncated_at_limit,
            0
        );
        let empty = Encoded::from_flat(3, 0, vec![], &[]).unwrap();
        assert!(empty.vectors.is_empty());
        assert_eq!(empty.vectors.len(), 0);
        assert_eq!(empty.vectors.dim(), 3);
        assert_eq!(empty.truncated_at_limit, 0);
    }

    #[test]
    fn from_flat_rejects_bad_shape_or_non_finite_values() {
        for (dim, rows, data, flags) in [
            (0, 0, vec![], vec![]),
            (0, 1, vec![1.0, 2.0], vec![0]),
            (usize::MAX, 2, vec![], vec![0, 1]),
            (2, 1, vec![1.0, 2.0], vec![]),
            (2, 1, vec![1.0, 2.0], vec![0, 1]),
            (2, 1, vec![1.0], vec![0]),
            (2, 1, vec![1.0, 2.0, 3.0], vec![0]),
            (2, 1, vec![], vec![0]),
            (2, 1, vec![1.0, f32::NAN], vec![0]),
            (2, 1, vec![1.0, f32::INFINITY], vec![0]),
            (2, 1, vec![1.0, f32::NEG_INFINITY], vec![0]),
        ] {
            let err = Encoded::from_flat(dim, rows, data, &flags).err().unwrap();
            assert_eq!(err.to_string(), "invalid embedding output");
        }
    }

    #[test]
    fn with_prefix_puts_the_prefix_before_every_text_in_order() {
        let texts = vec!["a".to_string(), "".to_string(), "é b".to_string()];
        let prefixed = with_prefix("query: ", &texts);
        assert!(matches!(prefixed, Cow::Owned(_)));
        assert_eq!(
            prefixed.as_ref(),
            [
                "query: a".to_string(),
                "query: ".to_string(),
                "query: é b".to_string(),
            ]
        );
        let borrowed = with_prefix("", &texts);
        assert!(matches!(borrowed, Cow::Borrowed(_)));
        assert_eq!(borrowed.as_ref(), texts.as_slice());
    }

    fn mixed_texts(n: usize) -> Vec<String> {
        // Distinct, unsorted lengths with repeats: `i` is recoverable from the first word.
        (0..n)
            .map(|i| format!("{i} {}", "word ".repeat((i * 7) % 13)))
            .collect()
    }

    /// A stand-in model: each row carries its text's index; texts longer than 40 bytes count as cut.
    fn fake_encode(texts: &[String], bucket: bool) -> (Encoded, Vec<Vec<usize>>) {
        let mut batches = Vec::new();
        let encoded = encode_in_batches(texts, DIM, bucket, |part, rows| {
            batches.push(part.to_vec());
            for &i in part {
                let id: f32 = texts[i].split(' ').next().unwrap().parse().unwrap();
                rows.extend(std::iter::repeat_n(id, DIM));
            }
            Ok(part.iter().filter(|&&i| texts[i].len() > 40).count())
        })
        .unwrap();
        (encoded, batches)
    }

    #[test]
    fn batches_give_rows_and_cut_counts_in_caller_order() {
        for n in [0, 1, ONNX_BATCH, ONNX_BATCH + 1, 3 * ONNX_BATCH + 3, 64] {
            let texts = mixed_texts(n);
            let cut = texts.iter().filter(|t| t.len() > 40).count();
            for bucket in [false, true] {
                let (encoded, batches) = fake_encode(&texts, bucket);
                assert_eq!(encoded.vectors.len(), n, "{n} {bucket}");
                assert_eq!(encoded.truncated_at_limit, cut, "{n} {bucket}");
                for (i, row) in encoded.vectors.rows().enumerate() {
                    assert_eq!(row, [i as f32; DIM], "{n} {bucket} row {i}");
                }
                assert_eq!(batches.len(), n.div_ceil(ONNX_BATCH));
                assert!(batches.iter().all(|b| b.len() <= ONNX_BATCH));
            }
        }
    }

    #[test]
    fn input_order_is_kept_unless_bucketing_which_is_by_length_and_repeatable() {
        let texts = mixed_texts(3 * ONNX_BATCH + 3);
        let given: Vec<usize> = (0..texts.len()).collect();
        assert_eq!(fake_encode(&texts, false).1.concat(), given);

        let order = batch_order(&texts, true);
        assert_ne!(order, given);
        assert_eq!(order, batch_order(&texts, true));
        for pair in order.windows(2) {
            let (a, b) = (texts[pair[0]].len(), texts[pair[1]].len());
            assert!(a > b || (a == b && pair[0] < pair[1]), "{pair:?}");
        }
        // One batch pads to the same length whatever its order, so it is left alone.
        assert_eq!(batch_order(&texts[..ONNX_BATCH], true), given[..ONNX_BATCH]);
    }

    #[test]
    fn batches_reject_a_wrong_row_count_or_a_non_finite_value() {
        for bad in [vec![0.0; DIM - 1], vec![f32::NAN; DIM]] {
            let err = encode_in_batches(&["a".into()], DIM, true, |_, rows| {
                rows.extend_from_slice(&bad);
                Ok(0)
            })
            .err()
            .unwrap();
            assert_eq!(err.to_string(), "invalid embedding output");
        }
    }

    #[test]
    fn onnx_bucketing_follows_the_recipe_and_matches_input_order_when_invariant() {
        let Some(fixture) = onnx_fixture() else {
            return;
        };
        let mut enc = Encoder::load(&fixture).unwrap();
        let invariant = enc.m.batch_order_invariant();
        assert_eq!(enc.length_bucketing, invariant);
        let texts = mixed_texts(3 * ONNX_BATCH + 3);
        let first = enc.encode(&texts, "passage").unwrap();
        let again = enc.encode(&texts, "passage").unwrap();
        assert_eq!(first.vectors.data, again.vectors.data);
        if invariant {
            enc.set_length_bucketing(false);
            let unsorted = enc.encode(&texts, "passage").unwrap();
            assert_eq!(first.truncated_at_limit, unsorted.truncated_at_limit);
            for (a, b) in first.vectors.rows().zip(unsorted.vectors.rows()) {
                let cos: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
                assert!(cos >= 0.9999, "{cos}");
            }
        }
    }

    fn onnx_fixture() -> Option<PathBuf> {
        let fixture = std::env::var_os("FOOTNOTE_TEST_MODEL")
            .map(PathBuf::from)
            .filter(|p| p.join("manifest.json").is_file())
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../artifacts/models/minilm")
            });
        fixture.join("manifest.json").is_file().then_some(fixture)
    }

    #[test]
    fn onnx_multiple_batches_match_individual_chunks() {
        let Some(fixture) = onnx_fixture() else {
            return;
        };
        let mut enc = Encoder::load(&fixture).unwrap();
        let texts: Vec<String> = (0..ONNX_BATCH + 1)
            .map(|i| format!("document {i}"))
            .collect();
        let combined = enc.encode(&texts, "passage").unwrap();
        let first = enc.encode(&texts[..ONNX_BATCH], "passage").unwrap();
        let last = enc.encode(&texts[ONNX_BATCH..], "passage").unwrap();
        assert_eq!(
            combined.truncated_at_limit,
            first.truncated_at_limit + last.truncated_at_limit
        );
        assert_eq!(
            combined.vectors.data,
            [first.vectors.data, last.vectors.data].concat()
        );
    }

    #[test]
    fn encode_checks_kind_then_bounds_before_loading_a_session() {
        let Some(fixture) = onnx_fixture() else {
            return;
        };
        let mut enc = Encoder::load(&fixture).unwrap();

        let bad_kind = enc
            .encode(&["hello".to_string()], "document")
            .err()
            .unwrap()
            .to_string();
        assert_eq!(bad_kind, "kind must be query or passage");

        let empty_bad_kind = enc.encode(&[], "document").err().unwrap().to_string();
        assert_eq!(empty_bad_kind, "kind must be query or passage");

        let empty = enc.encode(&[], "query").err().unwrap().to_string();
        assert_eq!(empty, "embedding input bound exceeded");

        let too_long = enc
            .encode(&["a".repeat(MAX_TEXT_BYTES + 1)], "query")
            .err()
            .unwrap()
            .to_string();
        assert_eq!(too_long, "embedding input bound exceeded");

        let too_many = enc
            .encode(&vec![String::new(); MAX_TEXTS + 1], "passage")
            .err()
            .unwrap()
            .to_string();
        assert_eq!(too_many, "embedding input bound exceeded");

        assert_eq!(enc.loaded_sessions(), (false, false));
    }

    #[test]
    fn encode_gives_unit_finite_vectors_and_counts_texts_cut_at_the_limit() {
        let Some(fixture) = onnx_fixture() else {
            return;
        };
        let mut enc = Encoder::load(&fixture).unwrap();
        let texts = vec![
            "short".to_string(),
            "word ".repeat(2000),
            "short".to_string(),
        ];
        let encoded = enc.encode(&texts, "passage").unwrap();
        assert_eq!(encoded.vectors.len(), 3);
        for row in encoded.vectors.rows() {
            assert_eq!(row.len(), DIM);
            assert!(row.iter().all(|v| v.is_finite()));
            let norm = row
                .iter()
                .map(|&v| f64::from(v).powi(2))
                .sum::<f64>()
                .sqrt();
            assert!(
                (norm - 1.0).abs() < f64::from(f32::EPSILON),
                "unexpected norm {norm}"
            );
        }
        assert_eq!(encoded.truncated_at_limit, 1);
    }

    #[test]
    fn resolve_ort_dylib_verifies_plugin_receipt_and_rejects_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let policy = Some(tmp.path().join("policy.json"));
        let plugin_dir = state.join("plugins").join(ORT_PLUGIN_ID);
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let lib_path = plugin_dir.join(ORT_ASSET);
        let payload = b"fake-onnxruntime-library";
        std::fs::write(&lib_path, payload).unwrap();

        // Missing receipt must fail.
        assert!(resolve_ort_dylib_at(&state, policy.clone(), None).is_err());

        let receipt = serde_json::json!({
            "id": ORT_PLUGIN_ID,
            "version": env!("CARGO_PKG_VERSION"),
            "abi_version": ORT_ABI_VERSION,
            "platform": crate::device::current_platform(),
            "sha256": footnote_core::hash(payload),
        });
        std::fs::write(
            plugin_dir.join("installed.json"),
            serde_json::to_vec_pretty(&receipt).unwrap(),
        )
        .unwrap();

        let resolved = resolve_ort_dylib_at(&state, policy.clone(), None).unwrap();
        assert_eq!(resolved, lib_path);

        // Tampered library must fail SHA-256 verification.
        std::fs::write(&lib_path, b"tampered").unwrap();
        assert!(resolve_ort_dylib_at(&state, policy.clone(), None).is_err());

        // Restore valid payload and verify ORT_DYLIB_PATH override works.
        std::fs::write(&lib_path, payload).unwrap();
        let override_file = tmp.path().join("custom_ort.dll");
        std::fs::write(&override_file, b"custom").unwrap();
        let via_env =
            resolve_ort_dylib_at(&state, policy.clone(), Some(override_file.as_os_str())).unwrap();
        assert_eq!(via_env, override_file);

        // Symlinked override or plugin file must be rejected by no_links.
        let sym = tmp.path().join("sym_ort.dll");
        #[cfg(windows)]
        let sym_ok = std::os::windows::fs::symlink_file(&override_file, &sym).is_ok();
        #[cfg(unix)]
        let sym_ok = std::os::unix::fs::symlink(&override_file, &sym).is_ok();
        if sym_ok {
            let err = resolve_ort_dylib_at(&state, policy, Some(sym.as_os_str()))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("symlink") || err.contains("link"),
                "expected symlink error, got: {err}"
            );
        }
    }

    #[test]
    fn ort_dylib_override_is_blocked_in_release_and_under_forbid_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let missing_policy = Some(tmp.path().join("no-policy.json"));
        let override_file = tmp.path().join("custom_ort.dll");
        std::fs::write(&override_file, b"custom").unwrap();

        // Release mode (`allow_env_override = false`) must reject ORT_DYLIB_PATH.
        let err = resolve_ort_dylib_with_override_policy(
            &state,
            missing_policy.clone(),
            Some(override_file.as_os_str()),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("debug/test"),
            "expected debug/test restriction error, got: {err}"
        );

        // Even in debug/test mode, company policy `Forbid` must block ORT_DYLIB_PATH
        // and post-load `check_ort_policy_at` must fail closed.
        let policy_path = tmp.path().join("policy.json");
        std::fs::write(
            &policy_path,
            r#"{"plugins": {"onnxruntime": {"action": "forbid", "reason": "no ort"}}}"#,
        )
        .unwrap();
        let err = resolve_ort_dylib_with_override_policy(
            &state,
            Some(policy_path.clone()),
            Some(override_file.as_os_str()),
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("no ort"),
            "expected policy refusal, got: {err}"
        );

        let post_load_err = check_ort_policy_at(Some(policy_path))
            .unwrap_err()
            .to_string();
        assert!(post_load_err.contains("no ort"), "{post_load_err}");
    }

    #[test]
    fn encode_in_batches_supports_manifest_dimension_and_rejects_zero() {
        let texts = mixed_texts(ONNX_BATCH + 2);
        for dim in [1, 768] {
            let encoded = encode_in_batches(&texts, dim, true, |part, rows| {
                for &i in part {
                    let id: f32 = texts[i].split(' ').next().unwrap().parse().unwrap();
                    rows.extend((0..dim).map(|j| id + j as f32 * 0.01));
                }
                Ok(0)
            })
            .unwrap();
            assert_eq!(encoded.vectors.dim(), dim);
            assert_eq!(encoded.vectors.len(), texts.len());
            for (i, row) in encoded.vectors.rows().enumerate() {
                assert_eq!(row.len(), dim);
                assert_eq!(row[0], i as f32);
                assert_eq!(row[dim - 1], i as f32 + (dim - 1) as f32 * 0.01);
            }
        }
        let err = encode_in_batches(&["a".into()], 0, false, |_, _| Ok(0))
            .err()
            .unwrap();
        assert_eq!(err.to_string(), "invalid embedding output");
    }

    #[test]
    fn compute_bulk_topology_respects_host_size_and_caps() {
        // Solo-dev laptops (<= 12 logical CPUs) stay single-session in auto mode.
        assert_eq!(compute_bulk_topology(0, 1, 1), (1, 1));
        assert_eq!(compute_bulk_topology(0, 0, 12), (1, 1));
        assert_eq!(compute_bulk_topology(0, 4, 8), (1, 4));
        assert_eq!(compute_bulk_topology(0, 6, 12), (1, 6));

        // Large hosts (> 12 logical CPUs) shard into up to 2 workers (or 4 when total >= 24) with >= 2 threads each.
        assert_eq!(compute_bulk_topology(0, 0, 16), (1, 2));
        assert_eq!(compute_bulk_topology(0, 8, 16), (2, 4));
        assert_eq!(compute_bulk_topology(0, 12, 24), (2, 6));
        assert_eq!(compute_bulk_topology(0, 16, 24), (2, 8));
        assert_eq!(compute_bulk_topology(0, 32, 64), (4, 8));

        // Explicit worker count clamps to [1, min(total_bulk_threads.max(1), 8)].
        assert_eq!(compute_bulk_topology(1, 12, 24), (1, 12));
        assert_eq!(compute_bulk_topology(3, 12, 24), (3, 4));
        assert_eq!(compute_bulk_topology(4, 12, 12), (4, 3));
        assert_eq!(compute_bulk_topology(8, 12, 24), (8, 1));
        assert_eq!(compute_bulk_topology(16, 12, 24), (8, 1));
        assert_eq!(compute_bulk_topology(4, 2, 16), (2, 1));
        assert_eq!(compute_bulk_topology(2, 0, 16), (1, 1));
    }

    #[test]
    fn striped_batches_match_single_worker_bit_for_bit_and_reject_bad_output() {
        for n in [1, ONNX_BATCH, ONNX_BATCH + 1, 3 * ONNX_BATCH + 5, 64] {
            let texts = mixed_texts(n);
            for bucket in [false, true] {
                let (single, _) = fake_encode(&texts, bucket);
                let mut workers = vec![0usize, 1, 2, 3];
                let multi = encode_in_batches_striped(
                    &texts,
                    DIM,
                    bucket,
                    &mut workers,
                    |_, part, rows| {
                        for &i in part {
                            let id: f32 = texts[i].split(' ').next().unwrap().parse().unwrap();
                            rows.extend(std::iter::repeat_n(id, DIM));
                        }
                        Ok(part.iter().filter(|&&i| texts[i].len() > 40).count())
                    },
                )
                .unwrap();
                assert_eq!(multi.truncated_at_limit, single.truncated_at_limit);
                assert_eq!(multi.vectors.dim(), single.vectors.dim());
                assert_eq!(
                    multi
                        .vectors
                        .data
                        .iter()
                        .map(|v| v.to_bits())
                        .collect::<Vec<_>>(),
                    single
                        .vectors
                        .data
                        .iter()
                        .map(|v| v.to_bits())
                        .collect::<Vec<_>>(),
                    "n={n} bucket={bucket}"
                );
            }
        }

        // Batch-sensitive stand-in (models dynamic int8 quantization): every chunk must contain the exact
        // same texts in the exact same order as single-worker execution.
        let texts = mixed_texts(3 * ONNX_BATCH + 3);
        for bucket in [false, true] {
            let batch_hash = |part: &[usize]| -> f32 {
                part.iter().enumerate().fold(0.0f32, |acc, (pos, &idx)| {
                    acc + (pos + 1) as f32 * idx as f32
                })
            };
            let single = encode_in_batches(&texts, DIM, bucket, |part, rows| {
                let h = batch_hash(part);
                for &i in part {
                    rows.extend(std::iter::repeat_n(i as f32 + h * 1e-3, DIM));
                }
                Ok(part.iter().filter(|&&i| texts[i].len() > 40).count())
            })
            .unwrap();
            let mut workers = vec![0usize; 3];
            let multi =
                encode_in_batches_striped(&texts, DIM, bucket, &mut workers, |_, part, rows| {
                    let h = batch_hash(part);
                    for &i in part {
                        rows.extend(std::iter::repeat_n(i as f32 + h * 1e-3, DIM));
                    }
                    Ok(part.iter().filter(|&&i| texts[i].len() > 40).count())
                })
                .unwrap();
            assert_eq!(
                multi
                    .vectors
                    .data
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                single
                    .vectors
                    .data
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                "batch-sensitive bucket={bucket}"
            );
        }

        // Reject bad row count and non-finite outputs on worker threads too.
        let mut workers = vec![0usize; 2];
        for bad in [vec![0.0; DIM - 1], vec![f32::NAN; DIM]] {
            let err = encode_in_batches_striped(&texts, DIM, false, &mut workers, |_, _, rows| {
                rows.extend_from_slice(&bad);
                Ok(0)
            })
            .err()
            .unwrap();
            assert_eq!(err.to_string(), "invalid embedding output");
        }
    }

    #[test]
    fn query_reusing_bulk_does_not_refresh_bulk_last_used() {
        let mut bulk = vec![(), (), ()];
        let stale = std::time::Instant::now() - std::time::Duration::from_secs(60);
        let mut bulk_last_used = Some(stale);

        // Query reuses the loaded bulk session when query is None, preserving reuse semantics.
        let target = select_onnx_slot("query", 1, false, !bulk.is_empty());
        assert_eq!(target, OnnxSlotTarget::Bulk);
        refresh_bulk_last_used(target, "query", &mut bulk_last_used);
        assert_eq!(bulk_last_used, Some(stale));

        // Because query traffic did not refresh the timer, drop_idle_bulk reclaims all worker sessions.
        assert!(drop_idle_onnx_slot(
            &mut bulk,
            &mut bulk_last_used,
            std::time::Duration::from_secs(30),
        ));
        assert!(bulk.is_empty());
        assert!(bulk_last_used.is_none());

        // Passage work on the bulk slot does refresh bulk_last_used and keeps all workers alive.
        let mut active_bulk = vec![(), ()];
        let mut active_last_used = Some(stale);
        let passage_target = select_onnx_slot("passage", 4, false, !active_bulk.is_empty());
        assert_eq!(passage_target, OnnxSlotTarget::Bulk);
        refresh_bulk_last_used(passage_target, "passage", &mut active_last_used);
        assert!(active_last_used.unwrap() > stale);
        assert!(!drop_idle_onnx_slot(
            &mut active_bulk,
            &mut active_last_used,
            std::time::Duration::from_secs(30),
        ));
        assert_eq!(active_bulk.len(), 2);
    }

    #[test]
    fn fill_token_types_skips_allocation_when_model_omits_token_type_ids() {
        let without_types = vec![
            (Input::Ids, "input_ids".into()),
            (Input::Mask, "attention_mask".into()),
        ];
        assert!(!needs_token_types(&without_types));
        let mut buf = Vec::new();
        fill_token_types(&mut buf, needs_token_types(&without_types), 8, 128);
        assert!(buf.is_empty());
        assert_eq!(buf.capacity(), 0);

        let with_types = vec![
            (Input::Ids, "input_ids".into()),
            (Input::Mask, "attention_mask".into()),
            (Input::TokenTypes, "token_type_ids".into()),
        ];
        assert!(needs_token_types(&with_types));
        fill_token_types(&mut buf, needs_token_types(&with_types), 2, 4);
        assert_eq!(buf, vec![0i64; 8]);
    }

    #[test]
    fn encode_onnx_reuses_loaded_bulk_session_for_query() {
        assert_eq!(
            select_onnx_slot("query", 1, false, true),
            OnnxSlotTarget::Bulk,
            "when bulk ONNX session is already loaded and query is None, queries must reuse bulk instead of allocating a duplicate session"
        );
    }

    #[test]
    fn drop_idle_gpu_slot_resets_idle_on_and_retains_active() {
        let mut gpu = crate::device::Slot::On((), "Test GPU (Vulkan)".into());
        let mut last_used = Some(std::time::Instant::now());

        // Not yet idle: retained.
        assert!(!drop_idle_gpu_slot(
            &mut gpu,
            &mut last_used,
            std::time::Duration::from_secs(3600)
        ));
        assert!(matches!(gpu, crate::device::Slot::On(..)));
        assert!(last_used.is_some());

        // Missing timestamp on an active slot: retained.
        last_used = None;
        assert!(!drop_idle_gpu_slot(
            &mut gpu,
            &mut last_used,
            std::time::Duration::ZERO
        ));
        assert!(matches!(gpu, crate::device::Slot::On(..)));

        // Idle past threshold: reset to Untried and timestamp cleared.
        last_used = Some(std::time::Instant::now());
        assert!(drop_idle_gpu_slot(
            &mut gpu,
            &mut last_used,
            std::time::Duration::ZERO
        ));
        assert!(gpu.is_untried());
        assert!(last_used.is_none());

        // Already Untried: second drop is a no-op even with a timestamp.
        last_used = Some(std::time::Instant::now());
        assert!(!drop_idle_gpu_slot(
            &mut gpu,
            &mut last_used,
            std::time::Duration::ZERO
        ));
        assert!(gpu.is_untried());
    }

    #[test]
    fn drop_idle_gpu_slot_preserves_off() {
        let mut gpu: crate::device::Slot<()> = crate::device::Slot::Off("no device".into());
        let mut last_used = Some(std::time::Instant::now());

        assert!(!drop_idle_gpu_slot(
            &mut gpu,
            &mut last_used,
            std::time::Duration::ZERO
        ));
        assert_eq!(gpu.why_off(), Some("no device"));
        assert!(!gpu.is_untried());
    }

    #[cfg(feature = "llama")]
    fn gguf_fixture(payload: &[u8]) -> (tempfile::TempDir, ModelManifest) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("model.gguf"), payload).unwrap();
        let manifest: ModelManifest = serde_json::from_value(serde_json::json!({
            "files": { "model.gguf": { "sha256": footnote_core::hash(payload) } },
            "pooling": "mean",
            "query_prefix": "",
            "passage_prefix": "",
            "max_length": 512,
            "dimension": DIM,
            "runtime": "llama.cpp"
        }))
        .unwrap();
        (dir, manifest)
    }

    #[cfg(feature = "llama")]
    #[test]
    fn llama_slots_encode_reverifies_hash_before_lazy_cpu_load() {
        let (dir, manifest) = gguf_fixture(b"original-gguf-payload");
        let file = dir.path().join("model.gguf");
        let mut slots = LlamaSlots {
            model_dir: dir.path().to_path_buf(),
            file: file.clone(),
            cpu: None,
            gpu: crate::device::Slot::Untried,
            gpu_last_used: None,
        };

        // Simulate tampering after idle unload before the next lazy CPU reload.
        std::fs::write(&file, b"tampered-gguf-payload").unwrap();

        for kind in ["query", "passage"] {
            let err = slots
                .encode(&manifest, &["hello".into()], "", kind)
                .err()
                .unwrap()
                .to_string();
            assert!(
                err.contains("model artifact hash mismatch: model.gguf"),
                "expected hash mismatch for kind={kind}, got: {err}"
            );
            assert!(slots.cpu.is_none());
        }
    }

    #[cfg(feature = "llama")]
    #[test]
    fn llama_slots_gpu_reload_reverifies_hash_before_load_placed() {
        let (dir, manifest) = gguf_fixture(b"original-gguf-payload");
        let file = dir.path().join("model.gguf");
        let mut slots = LlamaSlots {
            model_dir: dir.path().to_path_buf(),
            file: file.clone(),
            cpu: None,
            gpu: crate::device::Slot::Untried,
            gpu_last_used: None,
        };

        // Simulate tampering after idle GPU drop before the next lazy GPU reload.
        std::fs::write(&file, b"tampered-gguf-payload").unwrap();

        let backend = if cfg!(target_os = "macos") {
            "Metal"
        } else {
            "Vulkan"
        };
        let model_dir = &slots.model_dir;
        let model_file = &slots.file;
        slots.gpu.open(
            || {
                Ok(vec![crate::device::Candidate {
                    index: 0,
                    name: "Test GPU".into(),
                    backend: backend.into(),
                    discrete: true,
                    memory_free: 2 * crate::device::MIN_FREE_BYTES,
                }])
            },
            |d| load_verified_gpu(model_dir, model_file, &manifest, d.index),
        );

        let why = slots.gpu.why_off().expect("tampered GPU reload must fail");
        assert!(
            why.contains("model artifact hash mismatch: model.gguf"),
            "expected hash mismatch, got: {why}"
        );
    }

    #[test]
    fn resolve_ort_dylib_honors_plugins_override_and_refuses_links_and_tampering() {
        const CHILD: &str = "FOOTNOTE_ORT_OVERRIDE_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            let tmp = tempfile::tempdir().unwrap();
            let empty_state = tmp.path().join("empty-state");
            std::fs::create_dir_all(&empty_state).unwrap();
            let missing_policy = Some(tmp.path().join("no-policy.json"));
            match mode.as_str() {
                "valid" => {
                    let got = resolve_ort_dylib_with_override_policy(
                        &empty_state,
                        missing_policy,
                        None,
                        false,
                    )
                    .expect("verified ORT plugin in FOOTNOTE_PLUGINS_DIR must resolve");
                    assert_eq!(
                        got,
                        footnote_core::state::plugins_dir(&empty_state)
                            .join(ORT_PLUGIN_ID)
                            .join(ORT_ASSET)
                    );
                }
                "refused" => {
                    assert!(
                        resolve_ort_dylib_with_override_policy(
                            &empty_state,
                            missing_policy,
                            None,
                            false
                        )
                        .is_err()
                    );
                }
                other => panic!("unexpected child mode: {other}"),
            }
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("shared-plugins");
        let ort_dir = plugins.join(ORT_PLUGIN_ID);
        std::fs::create_dir_all(&ort_dir).unwrap();
        let lib = ort_dir.join(ORT_ASSET);
        let payload = b"fake-ort-dylib";
        std::fs::write(&lib, payload).unwrap();
        let receipt = serde_json::json!({
            "id": ORT_PLUGIN_ID,
            "version": env!("CARGO_PKG_VERSION"),
            "abi_version": ORT_ABI_VERSION,
            "platform": footnote_core::plugin_verify::current_platform(),
            "sha256": footnote_core::hash(payload),
        });
        std::fs::write(ort_dir.join("installed.json"), receipt.to_string()).unwrap();

        let run_child = |mode: &str, dir: &Path| {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "encoder::tests::resolve_ort_dylib_honors_plugins_override_and_refuses_links_and_tampering",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env("FOOTNOTE_PLUGINS_DIR", dir)
                .env_remove("FOOTNOTE_RUNTIME_DIR")
                .env_remove("FOOTNOTE_MODELS_DIR")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "mode={mode} failed\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_child("valid", &plugins);

        let link_plugins = tmp.path().join("link-plugins");
        #[cfg(windows)]
        {
            let ok = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_plugins)
                .arg(&plugins)
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&plugins, &link_plugins).unwrap();
        }
        run_child("refused", &link_plugins);

        std::fs::write(&lib, b"tampered-ort-dylib").unwrap();
        run_child("refused", &plugins);
    }

    #[test]
    fn rocm_policy_refusal_only_gates_rocm_slots() {
        use footnote_core::plugin_verify::PolicyRefusal;
        assert_eq!(
            rocm_policy_refusal_for_slot("AMD Radeon (Vulkan)", || {
                panic!("Vulkan slot must not query gpu-rocm policy")
            }),
            None
        );
        assert_eq!(
            rocm_policy_refusal_for_slot("Apple M4 (Metal)", || {
                panic!("Metal slot must not query gpu-rocm policy")
            }),
            None
        );
        assert_eq!(
            rocm_policy_refusal_for_slot("AMD Radeon RX 7900 (ROCm)", || Ok(())),
            None
        );
        assert_eq!(
            rocm_policy_refusal_for_slot("AMD Radeon RX 7900 (ROCm)", || {
                Err(PolicyRefusal::Forbidden {
                    plugin_id: "gpu-rocm".into(),
                    reason: "policy".into(),
                })
            }),
            Some("ROCm disabled by company policy")
        );
        assert_eq!(
            rocm_policy_refusal_for_slot("AMD Radeon RX 7900 (ROCm)", || {
                Err(PolicyRefusal::Unreadable("bad json".into()))
            }),
            Some("ROCm disabled by company policy (unreadable)")
        );
    }
}
