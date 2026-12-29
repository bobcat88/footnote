//! The optional GGUF runtime (#458): GGUF embedding models through llama.cpp, in a shared library the engine loads on demand.
//! Called in-process, Jina v5 nano encodes a query in about 26 ms at p95, the same vectors as `llama-server`.
//!
//! The engine reaches this library only through the C ABI in `abi.rs`, after it has checked every file of the installed plugin
//! (receipt, engine version, ABI, platform, SHA-256). This library then registers ggml's backend modules: the one CPU module the
//! plugin installed for this machine, from the plugin's folder, and the Vulkan module when the engine passes its verified path.
//!
//! Recipe, the one the bench lab used: prefix, tokenize without special tokens, add the model's special tokens, the model's
//! pooling, L2 normalization. Over `max_length - 4` tokens, keep the first ones, detokenize, and tokenize that again with the
//! special tokens. Several texts can share one decode (`seqs`, one sequence id per text, one pooled vector per sequence; #629).
pub mod abi;

use anyhow::{Context, Result, anyhow, bail};
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::context::params::{LlamaContextParams, LlamaPoolingType};
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::model::params::LlamaModelParams;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    mem::ManuallyDrop,
    num::NonZeroU32,
    path::Path,
    ptr::NonNull,
    sync::{OnceLock, RwLock},
};

const CTX: u32 = 1024;

/// More sequences per decode would grow the compute buffer (attention is computed over the whole batch) for no measured gain.
pub const MAX_SEQS: usize = 64;

/// The engine version this runtime belongs to (build.rs), NUL-terminated for the ABI.
const ENGINE_VERSION: &str = concat!(env!("FOOTNOTE_ENGINE_VERSION"), "\0");

/// Token capacity of one micro-batch (`n_batch` / `n_ubatch`) for `seqs` concurrent sequences.
#[must_use]
pub fn token_budget(seqs: usize) -> usize {
    (seqs.saturating_mul(512)).max(CTX as usize)
}

/// The context parameters of one tuning, each converted with a check: an `as` cast would wrap a large count into a small or
/// negative one, and a zero context would silently become `None`.
struct CtxSizes {
    threads: i32,
    n_ctx: NonZeroU32,
    seqs: u32,
    budget: u32,
}

fn context_sizes(threads: usize, seqs: usize) -> Result<CtxSizes> {
    if !(1..=MAX_SEQS).contains(&seqs) || threads == 0 {
        bail!("unsupported tuning for a GGUF model");
    }
    let seqs32 = u32::try_from(seqs).context("sequences per decode")?;
    Ok(CtxSizes {
        threads: i32::try_from(threads).context("thread count")?,
        n_ctx: CTX
            .checked_mul(seqs32)
            .and_then(NonZeroU32::new)
            .context("context size")?,
        seqs: seqs32,
        budget: u32::try_from(token_budget(seqs)).context("token budget")?,
    })
}

/// Partition token lengths into contiguous decode groups bounded by `seqs` and `budget`.
///
/// Every group takes at least one item so a single text up to `CTX` tokens always makes progress.
#[must_use]
pub fn plan_groups(lengths: &[usize], seqs: usize, budget: usize) -> Vec<std::ops::Range<usize>> {
    let max_seqs = seqs.max(1);
    let mut groups = Vec::new();
    let mut start = 0;
    while start < lengths.len() {
        let (mut end, mut tokens) = (start, 0usize);
        while end < lengths.len()
            && end - start < max_seqs
            && (end == start || tokens.saturating_add(lengths[end]) <= budget)
        {
            tokens = tokens.saturating_add(lengths[end]);
            end += 1;
        }
        groups.push(start..end);
        start = end;
    }
    groups
}

/// A loaded GGUF model and its context. It owns both: the context borrows the model, so the model is kept behind a pointer and
/// freed after the context in `Drop`. A resident daemon drops encoders after `idle_seconds` unused (#515), which frees the
/// weights (#517).
pub struct Gguf {
    /// Borrows `*model`; dropped first, in `Gguf::drop`.
    ctx: ManuallyDrop<LlamaContext<'static>>,
    /// Frees the model when the field drops, after `Gguf::drop` has dropped the context.
    model: ModelGuard,
    batch: LlamaBatch<'static>,
    batch_cap: usize,
    token_scratch: Vec<llama_cpp_2::token::LlamaToken>,
    /// The special tokens the model puts before and after a text.
    specials: (
        Vec<llama_cpp_2::token::LlamaToken>,
        Vec<llama_cpp_2::token::LlamaToken>,
    ),
    /// Separator tokens placed between `query` and `doc` for cross-encoder (`pooling = "rank"`) pairs.
    pair_sep: Vec<llama_cpp_2::token::LlamaToken>,
    /// True when loaded with `pooling = "rank"` (raw logits, `dimension == 1`).
    is_rank: bool,
    max_len: usize,
    /// Texts per decode, and the tokens one decode may hold (`n_ubatch`).
    seqs: usize,
    budget: usize,
    pub dimension: usize,
}

/// Owns a model that was moved to the heap so a context can borrow it for `'static`. Freeing lives in `Drop`, so every exit from
/// `load` (an error, a panic) releases the weights without a hand-written cleanup on each path.
struct ModelGuard(NonNull<LlamaModel>);

impl ModelGuard {
    fn new(model: LlamaModel) -> Self {
        Self(NonNull::from(Box::leak(Box::new(model))))
    }
}

impl Drop for ModelGuard {
    fn drop(&mut self) {
        // SAFETY: the pointer came from `Box::leak` in `new` and is freed only here; the context that borrowed it is dropped
        // first by `Gguf::drop`, or was never made.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

impl Drop for Gguf {
    fn drop(&mut self) {
        // SAFETY: the context is the model's only borrower and is dropped once, here, before the `model` field's guard frees it.
        unsafe { ManuallyDrop::drop(&mut self.ctx) };
    }
}

/// Whether ggml's Vulkan backend is registered in this process.
fn vulkan_registered() -> bool {
    // SAFETY: a NUL-terminated name; ggml returns null when no backend has it.
    !unsafe { llama_cpp_sys_2::ggml_backend_reg_by_name(c"Vulkan".as_ptr()) }.is_null()
}

/// Whether ggml's Metal backend is registered in this process.
fn metal_registered() -> bool {
    // SAFETY: a NUL-terminated name; ggml returns null when no backend has it.
    !unsafe { llama_cpp_sys_2::ggml_backend_reg_by_name(c"Metal".as_ptr()) }.is_null()
}

fn gpu_backend_registered() -> bool {
    vulkan_registered() || metal_registered() || rocm_registered()
}

fn rocm_registered() -> bool {
    // SAFETY: a NUL-terminated name; HIP registers as ROCm in ggml.
    !unsafe { llama_cpp_sys_2::ggml_backend_reg_by_name(c"ROCm".as_ptr()) }.is_null()
}

fn should_empty_devices_for_cpu(gpu_index: Option<usize>, gpu_registered: bool) -> bool {
    gpu_index.is_none() && gpu_registered
}

fn model_params_for(gpu_index: Option<usize>, gpu_registered: bool) -> Result<LlamaModelParams> {
    let params = LlamaModelParams::default();
    match gpu_index {
        // Without a GPU backend there is no other device: the parameters stay what they always were.
        None if !should_empty_devices_for_cpu(gpu_index, gpu_registered) => {
            Ok(params.with_n_gpu_layers(0))
        }
        None => params
            .with_n_gpu_layers(0)
            .with_devices(&[])
            .map_err(|e| anyhow!("llama.cpp devices: {e}")),
        Some(index) => params
            .with_n_gpu_layers(999)
            .with_devices(&[index])
            .map_err(|e| anyhow!("llama.cpp devices: {e}")),
    }
}

/// Where a model runs. On the CPU every weight and every operation stays there: with Vulkan or Metal registered,
/// `n_gpu_layers(0)` alone still lets the scheduler send big matrix products to the GPU (#629 measured 55 chunks/s from a
/// "CPU" arm), so the device list is emptied too.
fn model_params(gpu_index: Option<usize>) -> Result<LlamaModelParams> {
    model_params_for(gpu_index, gpu_backend_registered())
}

/// The devices llama.cpp found, as JSON for the engine's `device::pick`.
fn devices_json() -> Result<String> {
    use llama_cpp_2::{LlamaBackendDeviceType as T, list_llama_ggml_backend_devices};
    backend()?;
    let rows: Vec<serde_json::Value> = {
        let _registry_guard = REGISTRY_LOCK.read().unwrap_or_else(|e| e.into_inner());
        list_llama_ggml_backend_devices()
    }
    .into_iter()
    .map(|d| {
        serde_json::json!({
            "index": d.index,
            "name": if d.description.is_empty() { d.name.clone() } else { d.description.clone() },
            "backend": d.backend,
            "discrete": d.device_type == T::Gpu,
            "memory_free": d.memory_free as u64,
        })
    })
    .collect();
    Ok(serde_json::to_string(&rows)?)
}

/// The backend `footnote_gguf_init` made.
static BACKEND: OnceLock<Result<LlamaBackend, String>> = OnceLock::new();
/// Serializes ggml's backend registry: late GPU registration takes a write lock; readers take a read lock.
/// Lock order is strictly `BACKEND` -> `REGISTRY_LOCK`.
static REGISTRY_LOCK: RwLock<()> = RwLock::new(());
static VULKAN_TRIED: AtomicBool = AtomicBool::new(false);

fn try_register_vulkan_with(
    registry_lock: &RwLock<()>,
    tried: &AtomicBool,
    vulkan: Option<&Path>,
    is_registered: impl FnOnce() -> bool,
    load: impl FnOnce(&Path) -> bool,
) {
    let Some(vk) = vulkan else {
        return;
    };
    if tried.load(Ordering::Acquire) {
        return;
    }
    let _guard = registry_lock.write().unwrap_or_else(|e| e.into_inner());
    if !tried.load(Ordering::Relaxed) {
        if !is_registered() && !load(vk) {
            eprintln!(
                "footnote: the GPU backend at {} did not start (no Vulkan driver, or the module does not load); embedding on the CPU",
                vk.display()
            );
        }
        tried.store(true, Ordering::Release);
    }
}

fn backend() -> Result<&'static LlamaBackend> {
    BACKEND
        .get()
        .context("the GGUF runtime was not initialized")?
        .as_ref()
        .map_err(|e| anyhow!("llama.cpp backend: {e}"))
}

/// Register the modules and make the backend, once. A subsequent call with a Vulkan path still registers Vulkan if the first
/// call initialized CPU-only.
fn init(backend_dir: &Path, vulkan: Option<&Path>, verbose: bool) -> Result<()> {
    let res = BACKEND.get_or_init(|| {
        // Loading a module and the Vulkan backend's device list both log, before `void_logs` below can silence them.
        if !verbose {
            llama_cpp_2::send_logs_to_tracing(
                llama_cpp_2::LogOptions::default().with_logs_enabled(false),
            );
        }
        load_modules(backend_dir, vulkan).map_err(|e| format!("{e:#}"))?;
        let mut b = LlamaBackend::init().map_err(|e| e.to_string())?;
        if !verbose {
            b.void_logs(); // llama.cpp would otherwise print to stderr on every call
        }
        Ok(b)
    });
    if res.is_ok() {
        try_register_vulkan_with(
            &REGISTRY_LOCK,
            &VULKAN_TRIED,
            vulkan,
            vulkan_registered,
            load_vulkan_module,
        );
    }
    res.as_ref()
        .map(|_| ())
        .map_err(|e| anyhow!("llama.cpp backend: {e}"))
}

/// Registers ggml's backend modules (#677): the CPU one from the runtime's folder, then the Vulkan one, which the engine passes
/// only to a bulk process that may use a GPU, so a query never starts the Vulkan driver. A Vulkan module that does not load (no
/// `vulkan-1.dll`, a mismatched build) leaves the CPU, as a GPU without room does.
fn load_modules(backend_dir: &Path, vulkan: Option<&Path>) -> Result<()> {
    load_cpu_modules(backend_dir)?;
    try_register_vulkan_with(
        &REGISTRY_LOCK,
        &VULKAN_TRIED,
        vulkan,
        vulkan_registered,
        load_vulkan_module,
    );
    Ok(())
}

#[cfg(windows)]
const DLL_SEARCH: u32 = {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
};

#[cfg(windows)]
fn restrict_dll_search() -> std::io::Result<()> {
    use windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories;
    // SAFETY: these are documented flags for the process default DLL search order.
    if unsafe { SetDefaultDllDirectories(DLL_SEARCH) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn check_ggml_backend_path(val: Option<&std::ffi::OsStr>) -> Result<()> {
    anyhow::ensure!(
        val.is_none(),
        "unset GGML_BACKEND_PATH to load Footnote's verified backends"
    );
    Ok(())
}

fn load_cpu_modules(dir: &Path) -> Result<()> {
    #[cfg(windows)]
    restrict_dll_search()
        .context("restrict DLL search to the application directory and System32")?;

    // Even ggml's directory-specific loader reads this separate module override.
    check_ggml_backend_path(std::env::var_os("GGML_BACKEND_PATH").as_deref())?;
    anyhow::ensure!(
        dir.is_absolute() && dir.is_dir(),
        "no trusted ggml backend directory found"
    );
    let path = CString::new(
        dir.to_str()
            .context("ggml backend directory is not UTF-8")?,
    )?;
    // SAFETY: the NUL-terminated UTF-8 path names the runtime's own, verified directory.
    unsafe { llama_cpp_sys_2::ggml_backend_load_all_from_path(path.as_ptr()) };
    // SAFETY: ggml takes a NUL-terminated name and returns null when the backend is absent.
    let cpu = unsafe { llama_cpp_sys_2::ggml_backend_reg_by_name(c"CPU".as_ptr()) };
    // llama_backend_init would otherwise fall back to ggml's unrestricted module scan if no backend loaded.
    anyhow::ensure!(
        !cpu.is_null(),
        "no ggml CPU backend loaded from {} (the installed CPU module does not run on this processor; reinstall the GGUF runtime)",
        dir.display()
    );
    Ok(())
}

#[cfg(windows)]
fn load_vulkan_module(path: &Path) -> bool {
    load_windows_module(path, DLL_SEARCH, c"Vulkan")
}

#[cfg(windows)]
fn load_windows_module(path: &Path, search: u32, backend: &CStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        GetThreadErrorMode, SEM_FAILCRITICALERRORS, SetThreadErrorMode,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW};

    // ggml_backend_load accepts a narrow path on Windows. Use the wide loader so the checked path is the one opened.
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    if !path.is_absolute() || wide.contains(&0) {
        return false;
    }
    wide.push(0);
    // Missing dependencies should trigger fallback without a Windows error dialog.
    // SAFETY: this validated absolute path is NUL-terminated UTF-16.
    let module = unsafe {
        let mode = GetThreadErrorMode();
        let quiet = SetThreadErrorMode(mode | SEM_FAILCRITICALERRORS, std::ptr::null_mut()) != 0;
        let module = LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), search);
        if quiet {
            SetThreadErrorMode(mode, std::ptr::null_mut());
        }
        module
    };
    if module.is_null() {
        return false;
    }
    // SAFETY: the handle is live and the export name is NUL-terminated.
    if let Some(init) = unsafe { GetProcAddress(module, c"ggml_backend_init".as_ptr().cast()) } {
        // SAFETY: the matching ggml module exports ggml_backend_init with this ABI.
        let reg = unsafe {
            let init: unsafe extern "C" fn() -> llama_cpp_sys_2::ggml_backend_reg_t =
                std::mem::transmute(init);
            init()
        };
        // The pinned ggml-backend-impl.h defines the first field as `int api_version`.
        const GGML_BACKEND_API_VERSION: c_int = 3;
        // SAFETY: when non-null, init returned a pointer to the module's backend registration.
        if !reg.is_null() && unsafe { reg.cast::<c_int>().read() } == GGML_BACKEND_API_VERSION {
            // SAFETY: the matching ABI supports getting this registration's NUL-terminated name.
            let name = unsafe { llama_cpp_sys_2::ggml_backend_reg_name(reg) };
            if !name.is_null() && unsafe { CStr::from_ptr(name) } == backend {
                // SAFETY: the registration matches ggml's ABI. Keep the module mapped for the process lifetime.
                unsafe { llama_cpp_sys_2::ggml_backend_register(reg) };
                return true;
            }
        }
    }
    // SAFETY: this reference has not been registered and is still owned by this function.
    unsafe { FreeLibrary(module) };
    false
}

#[cfg(not(windows))]
fn load_vulkan_module(path: &Path) -> bool {
    // ggml would resolve a relative path or a bare name against the working directory or the loader's search path.
    if !path.is_absolute() {
        return false;
    }
    let Ok(path) = CString::new(path.to_string_lossy().as_bytes()) else {
        return false;
    };
    // SAFETY: a NUL-terminated path; ggml returns null when the module does not load and registers it otherwise.
    !unsafe { llama_cpp_sys_2::ggml_backend_load(path.as_ptr()) }.is_null()
}

/// Read a GGUF's metadata (loads the weights, on the CPU) as JSON. Refuses a file without an embedding pooling type: a chat model
/// or a reranker would otherwise import fine and fail at the first recall.
fn inspect(path: &Path) -> Result<String> {
    let b = backend()?;
    let model = {
        let _registry_guard = REGISTRY_LOCK.read().unwrap_or_else(|e| e.into_inner());
        LlamaModel::load_from_file(b, path, &model_params(None)?)
            .map_err(|e| anyhow!("not a GGUF model llama.cpp can load: {e}"))?
    };
    let meta = |key: &str| model.meta_val_str(key).ok();
    let arch = meta("general.architecture").context("GGUF without general.architecture")?;
    let pooling = match meta(&format!("{arch}.pooling_type")).as_deref() {
        Some("1") => "mean",
        Some("2") => "cls",
        Some("3") => "last",
        _ => bail!(
            "{arch} model declares no embedding pooling: not an embedding model (or one llama.cpp cannot pool)"
        ),
    };
    let context: usize = meta(&format!("{arch}.context_length"))
        .and_then(|c| c.parse().ok())
        .unwrap_or(512);
    Ok(serde_json::json!({
        "name": meta("general.name").unwrap_or_default(),
        "pooling": pooling,
        "dimension": usize::try_from(model.n_embd_out()).context("embedding width")?,
        "context": context,
    })
    .to_string())
}

impl Gguf {
    /// `pooling` is the manifest's: "last", "mean", "cls" or "rank". The file must already be verified by the caller.
    pub fn load(
        path: &Path,
        pooling: &str,
        max_len: usize,
        threads: usize,
        seqs: usize,
        gpu_index: Option<usize>,
    ) -> Result<Self> {
        let sizes = context_sizes(threads, seqs)?;
        let is_rank = pooling == "rank";
        let pooling = match pooling {
            "last" => LlamaPoolingType::Last,
            "mean" => LlamaPoolingType::Mean,
            "cls" => LlamaPoolingType::Cls,
            "rank" => LlamaPoolingType::Rank,
            _ => bail!("unsupported pooling for a GGUF model"),
        };
        if !(8..=CTX as usize).contains(&max_len) {
            bail!("unsupported max_length for a GGUF model");
        }
        let b = backend()?;
        let _registry_guard = REGISTRY_LOCK.read().unwrap_or_else(|e| e.into_inner());
        let guard = ModelGuard::new(
            LlamaModel::load_from_file(b, path, &model_params(gpu_index)?)
                .map_err(|e| anyhow!("load GGUF model: {e}"))?,
        );
        // SAFETY: the model lives until the guard drops, which `Gguf` orders after its context; on an early return or a panic
        // below the guard frees it here, and nothing else borrows it by then.
        let model: &'static LlamaModel = unsafe { guard.0.as_ref() };
        // An encoder decode needs every token of the batch in one micro-batch, so the micro-batch bounds the tokens per decode.
        let params = LlamaContextParams::default()
            .with_n_ctx(Some(sizes.n_ctx))
            .with_n_seq_max(sizes.seqs)
            .with_n_batch(sizes.budget)
            .with_n_ubatch(sizes.budget)
            .with_n_threads(sizes.threads)
            .with_n_threads_batch(sizes.threads)
            .with_embeddings(true)
            .with_pooling_type(pooling);
        let raw_dim = validate_embedding_dimension(model.n_embd_out())?;
        let dimension = if is_rank { 1 } else { raw_dim };
        let vocab = model.vocab();
        let specials = special_frame(
            &vocab.tokenize(b"a", true, false),
            &vocab.tokenize(b"a", false, false),
        )
        .context("the GGUF tokenizer does not keep a text's tokens between its special tokens")?;
        let is_xlmr_pair = model
            .meta_val_str("tokenizer.ggml.padding_token_id")
            .ok()
            .as_deref()
            == Some("1")
            && model
                .meta_val_str("tokenizer.ggml.seperator_token_id")
                .ok()
                .as_deref()
                .zip(
                    model
                        .meta_val_str("tokenizer.ggml.eos_token_id")
                        .ok()
                        .as_deref(),
                )
                .is_some_and(|(sep, eos)| sep == eos);
        let pair_sep = detect_pair_sep(&specials.1, is_xlmr_pair);
        let ctx = model
            .new_context(b, params)
            .map_err(|e| anyhow!("llama.cpp context: {e}"))?;
        drop(_registry_guard);
        Ok(Self {
            ctx: ManuallyDrop::new(ctx),
            model: guard,
            batch: LlamaBatch::new(1, 1),
            batch_cap: 1,
            token_scratch: Vec::new(),
            specials,
            pair_sep,
            is_rank,
            max_len,
            seqs,
            budget: token_budget(seqs),
            dimension,
        })
    }

    /// The tokens of one text, and whether it was cut at `max_length`.
    fn tokens(&mut self, text: &str) -> Result<(Vec<llama_cpp_2::token::LlamaToken>, bool)> {
        // SAFETY: the model guard remains live for this call and outlives the context.
        let model = unsafe { self.model.0.as_ref() };
        let vocab = model.vocab();
        self.token_scratch.clear();
        self.token_scratch.reserve(text.len() / 2);
        vocab.tokenize_into(text.as_bytes(), &mut self.token_scratch, false, false);
        let limit = self.max_len - 4;
        let (before, after) = &self.specials;
        let (tokens, cut) = match frame_if_fits(&self.token_scratch, limit, before, after) {
            Some(tokens) => (tokens, false),
            None => {
                let truncated = vocab.detokenize(&self.token_scratch[..limit], false, false);
                (vocab.tokenize(&truncated, true, false), true)
            }
        };
        if tokens.is_empty() || tokens.len() > CTX as usize {
            bail!("embedding input bound exceeded");
        }
        Ok((tokens, cut))
    }

    /// One unit vector per text, in order, `seqs` texts per decode (as many as fit the token budget).
    fn embed_many_into(&mut self, texts: &[&str], out: &mut [f32], flags: &mut [u8]) -> Result<()> {
        anyhow::ensure!(!self.is_rank, "cannot embed with a ranker model");
        let mut all = Vec::with_capacity(texts.len());
        for t in texts {
            all.push(self.tokens(t)?);
        }
        let lengths: Vec<usize> = all.iter().map(|(t, _)| t.len()).collect();
        let dim = self.dimension;
        for range in plan_groups(&lengths, self.seqs, self.budget) {
            let start = range.start * dim;
            let end = range.end * dim;
            self.decode_group(&all[range.clone()], &mut out[start..end], &mut flags[range])?;
        }
        Ok(())
    }

    /// One raw finite cross-encoder logit per `(query, doc)` pair (no L2 normalization).
    fn rank_many_into(
        &mut self,
        query: &str,
        docs: &[&str],
        out: &mut [f32],
        flags: &mut [u8],
    ) -> Result<()> {
        anyhow::ensure!(self.is_rank, "cannot rank with an embedding model");
        // SAFETY: the model guard remains live for this call and outlives the context.
        let model = unsafe { self.model.0.as_ref() };
        let vocab = model.vocab();
        let q_raw = vocab.tokenize(query.as_bytes(), false, false);
        let mut all = Vec::with_capacity(docs.len());
        for d in docs {
            self.token_scratch.clear();
            self.token_scratch.reserve(d.len() / 2);
            vocab.tokenize_into(d.as_bytes(), &mut self.token_scratch, false, false);
            let (tokens, cut) = frame_pair(
                &self.specials.0,
                &q_raw,
                &self.pair_sep,
                &self.token_scratch,
                &self.specials.1,
                self.max_len,
            );
            if tokens.is_empty() || tokens.len() > CTX as usize {
                bail!("ranking input bound exceeded");
            }
            all.push((tokens, cut));
        }
        let lengths: Vec<usize> = all.iter().map(|(t, _)| t.len()).collect();
        for range in plan_groups(&lengths, self.seqs, self.budget) {
            self.decode_rank_group(
                &all[range.clone()],
                &mut out[range.clone()],
                &mut flags[range],
            )?;
        }
        Ok(())
    }

    fn decode_rank_group(
        &mut self,
        group: &[(Vec<llama_cpp_2::token::LlamaToken>, bool)],
        out: &mut [f32],
        flags: &mut [u8],
    ) -> Result<()> {
        let total: usize = group.iter().map(|(t, _)| t.len()).sum();
        if total > self.batch_cap {
            self.batch = LlamaBatch::new(total, 1);
            self.batch_cap = total;
        }
        self.batch.clear();
        for (i, (tokens, _)) in group.iter().enumerate() {
            self.batch
                .add_sequence(tokens, i32::try_from(i)?, true)
                .map_err(|e| anyhow!("{e}"))?;
        }
        self.ctx.clear_kv_cache();
        self.ctx
            .decode(&mut self.batch)
            .map_err(|e| anyhow!("llama.cpp decode: {e}"))?;
        for (i, ((dst, flag), (_, cut))) in out.iter_mut().zip(flags).zip(group).enumerate() {
            let v = self
                .ctx
                .embeddings_seq_ith(i32::try_from(i)?)
                .map_err(|_| anyhow!("no rank score output"))?;
            let logit = *v.first().context("empty rank score output")?;
            if !logit.is_finite() {
                bail!("invalid rank score output");
            }
            *dst = logit;
            *flag = u8::from(*cut);
        }
        Ok(())
    }

    fn decode_group(
        &mut self,
        group: &[(Vec<llama_cpp_2::token::LlamaToken>, bool)],
        out: &mut [f32],
        flags: &mut [u8],
    ) -> Result<()> {
        let total: usize = group.iter().map(|(t, _)| t.len()).sum();
        if total > self.batch_cap {
            self.batch = LlamaBatch::new(total, 1);
            self.batch_cap = total;
        }
        self.batch.clear();
        for (i, (tokens, _)) in group.iter().enumerate() {
            self.batch
                .add_sequence(tokens, i32::try_from(i)?, true)
                .map_err(|e| anyhow!("{e}"))?;
        }
        self.ctx.clear_kv_cache();
        // `llama_context::decode` delegates to `encode` automatically for non-causal models
        // without KV memory (EuroBERT / Jina v5 nano, EmbeddingGemma), whereas calling `encode`
        // directly on causal decoder models (Qwen3, Harrier, Jina v5 small) crashes inside
        // llama.cpp with a null memory context.
        self.ctx
            .decode(&mut self.batch)
            .map_err(|e| anyhow!("llama.cpp decode: {e}"))?;
        for (i, ((dst, flag), (_, cut))) in out
            .chunks_exact_mut(self.dimension)
            .zip(flags)
            .zip(group)
            .enumerate()
        {
            let v = self
                .ctx
                .embeddings_seq_ith(i32::try_from(i)?)
                .map_err(|_| anyhow!("no pooled embedding"))?;
            if v.len() != self.dimension {
                bail!("invalid embedding output");
            }
            let norm = v
                .iter()
                .map(|x| (*x as f64).powi(2))
                .sum::<f64>()
                .sqrt()
                .max(1e-12);
            for (dst, &x) in dst.iter_mut().zip(v) {
                *dst = (f64::from(x) / norm) as f32;
            }
            if dst.iter().any(|a| !a.is_finite()) {
                bail!("invalid embedding output");
            }
            *flag = u8::from(*cut);
        }
        Ok(())
    }
}

/// Split `framed` (a probe text tokenized with special tokens) around `raw` (the same text without them): what the model puts
/// before and after every text. llama.cpp adds them around the same content tokens for every tokenizer type.
fn special_frame<T: Clone + PartialEq>(framed: &[T], raw: &[T]) -> Option<(Vec<T>, Vec<T>)> {
    if raw.is_empty() {
        return None;
    }
    let at = framed.windows(raw.len()).position(|w| w == raw)?;
    Some((framed[..at].to_vec(), framed[at + raw.len()..].to_vec()))
}

/// `raw` between its special tokens, or `None` when `raw` alone is over `limit` and must be cut first. The special tokens do
/// not count against `limit`.
fn frame_if_fits<T: Clone>(raw: &[T], limit: usize, before: &[T], after: &[T]) -> Option<Vec<T>> {
    (raw.len() <= limit).then(|| [before, raw, after].concat())
}

/// Pair separator between query and document tokens: XLM-R/RoBERTa uses `[sep, sep]` (e.g. `[2, 2]`),
/// while BERT-style models use `[sep]`.
fn detect_pair_sep<T: Clone>(after: &[T], is_xlmr_pair: bool) -> Vec<T> {
    if is_xlmr_pair && after.len() == 1 {
        vec![after[0].clone(), after[0].clone()]
    } else {
        after.to_vec()
    }
}

/// Frame `[before..., query..., pair_sep..., doc..., after...]` within `max_len`, capping query to
/// half the available budget so long queries never crowd out the entire passage.
fn frame_pair<T: Clone>(
    before: &[T],
    q: &[T],
    pair_sep: &[T],
    d: &[T],
    after: &[T],
    max_len: usize,
) -> (Vec<T>, bool) {
    let overhead = before.len() + pair_sep.len() + after.len();
    let avail = max_len.saturating_sub(overhead);
    let q_cap = avail / 2;
    let (q_slice, q_cut) = if q.len() > q_cap {
        (&q[..q_cap], true)
    } else {
        (q, false)
    };
    let d_cap = avail.saturating_sub(q_slice.len());
    let (d_slice, d_cut) = if d.len() > d_cap {
        (&d[..d_cap], true)
    } else {
        (d, false)
    };
    let mut out = Vec::with_capacity(overhead + q_slice.len() + d_slice.len());
    out.extend_from_slice(before);
    out.extend_from_slice(q_slice);
    out.extend_from_slice(pair_sep);
    out.extend_from_slice(d_slice);
    out.extend_from_slice(after);
    (out, q_cut || d_cut)
}

/// Validate that the GGUF model reports a positive embedding dimension (#685).
fn validate_embedding_dimension(raw: i32) -> Result<usize> {
    let dim = usize::try_from(raw).context("embedding width")?;
    anyhow::ensure!(dim > 0, "invalid embedding width: 0");
    Ok(dim)
}

/// Compute `n * dim` with overflow and `isize::MAX` byte-size checking for the C ABI embedding output buffer (#685).
fn checked_output_len(n: usize, dim: usize) -> Result<usize> {
    anyhow::ensure!(dim > 0, "invalid embedding width: 0");
    let total = n
        .checked_mul(dim)
        .context("embedding output size overflow")?;
    anyhow::ensure!(
        total
            .checked_mul(std::mem::size_of::<f32>())
            .is_some_and(|b| b <= isize::MAX as usize),
        "embedding output size exceeds isize::MAX"
    );
    Ok(total)
}

// --- The C ABI (abi.rs) ---------------------------------------------------------------------------------------------------

/// A runtime-owned C string for the engine; `footnote_gguf_string_free` releases it.
fn to_c(s: &str) -> *mut c_char {
    CString::new(s.replace('\0', " "))
        .unwrap_or_default()
        .into_raw()
}

/// Run `f`, store its error (or a panic) in `*err`, and return `OK` or `ERR`. No panic unwinds into the engine.
fn guarded(err: *mut *mut c_char, f: impl FnOnce() -> Result<()>) -> c_int {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(anyhow!("the GGUF runtime panicked")));
    match result {
        Ok(()) => abi::OK,
        Err(e) => {
            if !err.is_null() {
                // SAFETY: the engine passes a valid, writable pointer.
                unsafe { *err = to_c(&format!("{e:#}")) };
            }
            abi::ERR
        }
    }
}

/// A required, NUL-terminated UTF-8 argument.
///
/// # Safety
/// `s` is null or a NUL-terminated string that outlives the call.
unsafe fn arg<'a>(s: *const c_char, what: &str) -> Result<&'a str> {
    anyhow::ensure!(!s.is_null(), "{what} is missing");
    // SAFETY: the caller's contract.
    unsafe { CStr::from_ptr(s) }
        .to_str()
        .with_context(|| format!("{what} is not UTF-8"))
}

/// Store `value` in `*out`.
///
/// # Safety
/// `out` is null or valid for one write.
unsafe fn put<T>(out: *mut T, value: T) -> Result<()> {
    anyhow::ensure!(!out.is_null(), "an output argument is missing");
    // SAFETY: the caller's contract.
    unsafe { out.write(value) };
    Ok(())
}

/// Validate that `len` elements of `T` fit within `isize::MAX` bytes and that non-empty pointers are non-null and aligned.
fn validate_raw_slice<T>(ptr: *const T, len: usize, what: &str) -> Result<()> {
    anyhow::ensure!(
        len.checked_mul(std::mem::size_of::<T>())
            .is_some_and(|b| b <= isize::MAX as usize),
        "{what} size exceeds isize::MAX"
    );
    if len == 0 {
        return Ok(());
    }
    anyhow::ensure!(!ptr.is_null(), "{what} is missing");
    anyhow::ensure!(ptr.is_aligned(), "{what} is not properly aligned");
    Ok(())
}

/// Build a shared slice from a C ABI pointer after checking null, alignment, and `isize::MAX` byte size.
///
/// # Safety
/// If `len > 0`, `ptr` must be valid for reads of `len` initialized `T` values for `'a`.
unsafe fn raw_slice<'a, T>(ptr: *const T, len: usize, what: &str) -> Result<&'a [T]> {
    validate_raw_slice(ptr, len, what)?;
    if len == 0 {
        return Ok(&[]);
    }
    // SAFETY: validated non-null, aligned, and `len * size_of::<T>() <= isize::MAX`; caller guarantees validity.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// Build a mutable slice from a C ABI pointer after checking null, alignment, and `isize::MAX` byte size.
///
/// # Safety
/// If `len > 0`, `ptr` must be valid for exclusive reads/writes of `len` initialized `T` values for `'a`.
unsafe fn raw_slice_mut<'a, T>(ptr: *mut T, len: usize, what: &str) -> Result<&'a mut [T]> {
    validate_raw_slice(ptr, len, what)?;
    if len == 0 {
        return Ok(&mut []);
    }
    // SAFETY: validated non-null, aligned, and `len * size_of::<T>() <= isize::MAX`; caller guarantees validity.
    Ok(unsafe { std::slice::from_raw_parts_mut(ptr, len) })
}

#[unsafe(no_mangle)]
pub extern "C" fn footnote_gguf_abi_version() -> u32 {
    abi::ABI_VERSION
}

#[unsafe(no_mangle)]
pub extern "C" fn footnote_gguf_engine_version() -> *const c_char {
    ENGINE_VERSION.as_ptr().cast()
}

/// # Safety
/// `s` is null or a string this runtime returned, released once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn footnote_gguf_string_free(s: *mut c_char) {
    if !s.is_null() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: the caller's contract: `s` came from `CString::into_raw`.
            drop(unsafe { CString::from_raw(s) });
        }));
    }
}

/// # Safety
/// See `abi::InitFn`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn footnote_gguf_init(
    backend_dir: *const c_char,
    vulkan: *const c_char,
    verbose: c_int,
    err: *mut *mut c_char,
) -> c_int {
    guarded(err, || {
        // SAFETY: the ABI's contract.
        let dir = unsafe { arg(backend_dir, "backend directory") }?;
        let vk = if vulkan.is_null() {
            None
        } else {
            // SAFETY: the ABI's contract.
            Some(Path::new(unsafe { arg(vulkan, "Vulkan module path") }?))
        };
        init(Path::new(dir), vk, verbose != 0)
    })
}

/// # Safety
/// See `abi::RegisterRocmFn`.
#[cfg(all(windows, feature = "rocm"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn footnote_gguf_register_rocm(
    module: *const c_char,
    err: *mut *mut c_char,
) -> c_int {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    guarded(err, || {
        backend()?;
        // SAFETY: the ABI's contract.
        let path = Path::new(unsafe { arg(module, "ROCm module path") }?);
        anyhow::ensure!(
            path.is_absolute() && path.file_name().is_some_and(|n| n == "ggml-hip.dll"),
            "expected the absolute path to ggml-hip.dll"
        );
        let _registry_guard = REGISTRY_LOCK.write().unwrap_or_else(|e| e.into_inner());
        anyhow::ensure!(
            rocm_registered()
                || load_windows_module(
                    path,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                    c"ROCm",
                ),
            "could not register the ROCm module at {}",
            path.display()
        );
        Ok(())
    })
}

/// # Safety
/// See `abi::DevicesFn`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn footnote_gguf_devices(
    out: *mut *mut c_char,
    err: *mut *mut c_char,
) -> c_int {
    guarded(err, || {
        let json = devices_json()?;
        // SAFETY: the ABI's contract.
        unsafe { put(out, to_c(&json)) }
    })
}

/// # Safety
/// See `abi::InspectFn`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn footnote_gguf_inspect(
    path: *const c_char,
    out: *mut *mut c_char,
    err: *mut *mut c_char,
) -> c_int {
    guarded(err, || {
        // SAFETY: the ABI's contract.
        let path = unsafe { arg(path, "model path") }?;
        let json = inspect(Path::new(path))?;
        // SAFETY: the ABI's contract.
        unsafe { put(out, to_c(&json)) }
    })
}

/// # Safety
/// See `abi::LoadFn`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn footnote_gguf_load(
    path: *const c_char,
    pooling: *const c_char,
    max_len: usize,
    threads: usize,
    seqs: usize,
    gpu_index: i64,
    model: *mut *mut c_void,
    dimension: *mut usize,
    err: *mut *mut c_char,
) -> c_int {
    guarded(err, || {
        // SAFETY: the ABI's contract.
        let (path, pooling) = unsafe { (arg(path, "model path")?, arg(pooling, "pooling")?) };
        let gpu = usize::try_from(gpu_index).ok();
        let g = Gguf::load(Path::new(path), pooling, max_len, threads, seqs, gpu)?;
        let dim = g.dimension;
        // SAFETY: the ABI's contract.
        unsafe { put(dimension, dim) }?;
        let handle = Box::into_raw(Box::new(g)).cast::<c_void>();
        // SAFETY: the ABI's contract.
        if let Err(e) = unsafe { put(model, handle) } {
            // SAFETY: `handle` came from `Box::into_raw` just above and was not handed out.
            drop(unsafe { Box::from_raw(handle.cast::<Gguf>()) });
            return Err(e);
        }
        Ok(())
    })
}

/// # Safety
/// See `abi::EmbedFn`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn footnote_gguf_embed_f32(
    model: *mut c_void,
    texts: *const *const u8,
    lens: *const usize,
    n: usize,
    vectors: *mut f32,
    cut: *mut u8,
    err: *mut *mut c_char,
) -> c_int {
    guarded(err, || {
        anyhow::ensure!(!model.is_null(), "no GGUF model");
        if n == 0 {
            return Ok(());
        }
        anyhow::ensure!(
            !texts.is_null() && !lens.is_null() && !vectors.is_null() && !cut.is_null(),
            "an embedding argument is missing"
        );
        // SAFETY: a live handle from `footnote_gguf_load`, used by one thread at a time (the engine's `Gguf` is not `Sync`).
        let g = unsafe { &mut *model.cast::<Gguf>() };
        // SAFETY: the ABI's contract: `n` pointers and `n` lengths.
        let (ptrs, sizes) = unsafe {
            (
                raw_slice(texts, n, "texts")?,
                raw_slice(lens, n, "text lengths")?,
            )
        };
        let mut owned = Vec::with_capacity(n);
        for (&p, &len) in ptrs.iter().zip(sizes) {
            anyhow::ensure!(!p.is_null() || len == 0, "a text is missing");
            // SAFETY: the ABI's contract: `len` readable bytes at `p` when `len > 0`.
            let bytes = unsafe { raw_slice(p, len, "a text")? };
            owned.push(std::str::from_utf8(bytes).context("a text is not UTF-8")?);
        }
        let total = checked_output_len(n, g.dimension)?;
        // SAFETY: the ABI requires initialized, distinct output buffers for these values and flags.
        let (out, flags) = unsafe {
            (
                raw_slice_mut(vectors, total, "embedding output")?,
                raw_slice_mut(cut, n, "truncation flags")?,
            )
        };
        g.embed_many_into(&owned, out, flags)
    })
}

/// # Safety
/// See `abi::RankFn`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn footnote_gguf_rank_f32(
    model: *mut c_void,
    query: *const u8,
    query_len: usize,
    docs: *const *const u8,
    doc_lens: *const usize,
    n: usize,
    scores: *mut f32,
    cut: *mut u8,
    err: *mut *mut c_char,
) -> c_int {
    guarded(err, || {
        anyhow::ensure!(!model.is_null(), "no GGUF model");
        if n == 0 {
            return Ok(());
        }
        anyhow::ensure!(
            (!query.is_null() || query_len == 0)
                && !docs.is_null()
                && !doc_lens.is_null()
                && !scores.is_null()
                && !cut.is_null(),
            "a ranking argument is missing"
        );
        // SAFETY: a live handle from `footnote_gguf_load`, used by one thread at a time.
        let g = unsafe { &mut *model.cast::<Gguf>() };
        // SAFETY: the ABI's contract: `query_len` readable bytes at `query` when `query_len > 0`.
        let q_bytes = unsafe { raw_slice(query, query_len, "query")? };
        let q_str = std::str::from_utf8(q_bytes).context("query is not UTF-8")?;
        // SAFETY: the ABI's contract: `n` pointers and `n` lengths.
        let (ptrs, sizes) = unsafe {
            (
                raw_slice(docs, n, "documents")?,
                raw_slice(doc_lens, n, "document lengths")?,
            )
        };
        let mut owned = Vec::with_capacity(n);
        for (&p, &len) in ptrs.iter().zip(sizes) {
            anyhow::ensure!(!p.is_null() || len == 0, "a document is missing");
            // SAFETY: the ABI's contract: `len` readable bytes at `p` when `len > 0`.
            let bytes = unsafe { raw_slice(p, len, "a document")? };
            owned.push(std::str::from_utf8(bytes).context("a document is not UTF-8")?);
        }
        // SAFETY: the ABI requires initialized, distinct output buffers for `n` scores and flags.
        let (out, flags) = unsafe {
            (
                raw_slice_mut(scores, n, "score output")?,
                raw_slice_mut(cut, n, "truncation flags")?,
            )
        };
        g.rank_many_into(q_str, &owned, out, flags)
    })
}

/// # Safety
/// See `abi::FreeFn`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn footnote_gguf_free(model: *mut c_void) {
    if !model.is_null() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: the handle came from `footnote_gguf_load` and is released once.
            drop(unsafe { Box::from_raw(model.cast::<Gguf>()) });
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_dll_search_ignores_the_working_directory() {
        use windows_sys::Win32::Foundation::ERROR_MOD_NOT_FOUND;
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

        const CHILD: &str = "FOOTNOTE_DLL_SEARCH_TEST_CHILD";
        const FIXTURE: &str = "footnote-dll-search-test-283.dll";
        const CHECKED: &str = "checked Windows DLL search policy";
        if std::env::var_os(CHILD).is_some() {
            let cwd = std::env::current_dir().unwrap();
            let trusted = cwd.join("trusted");
            let error = load_cpu_modules(&trusted).unwrap_err();
            let expected = if std::env::var_os("GGML_BACKEND_PATH").is_some() {
                "unset GGML_BACKEND_PATH"
            } else {
                "no ggml CPU backend loaded"
            };
            assert!(error.to_string().contains(expected), "{error:#}");
            let name: Vec<_> = FIXTURE.encode_utf16().chain([0]).collect();
            // SAFETY: the name is NUL-terminated and the only fixture of this name is an empty file.
            assert!(unsafe { LoadLibraryW(name.as_ptr()) }.is_null());
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(ERROR_MOD_NOT_FOUND as i32)
            );
            assert!(!load_vulkan_module(&cwd.join(FIXTURE)));
            println!("{CHECKED}");
            return;
        }

        // The DLL search policy lasts for the process, so run this case in its own process.
        let cwd = tempfile::tempdir().unwrap();
        let trusted = cwd.path().join("trusted");
        std::fs::create_dir(&trusted).unwrap();
        std::fs::File::create(trusted.join("ggml-cpu.pdb")).unwrap();
        std::fs::File::create(cwd.path().join(FIXTURE)).unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "tests::windows_dll_search_ignores_the_working_directory",
                "--nocapture",
            ])
            .current_dir(cwd.path())
            .env(CHILD, "1")
            .env_remove("GGML_BACKEND_PATH");
        for override_path in [None, Some(FIXTURE)] {
            if let Some(path) = override_path {
                command.env("GGML_BACKEND_PATH", path);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains(CHECKED));
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn vulkan_module_refuses_relative_paths_and_bare_names() {
        for path in [
            "libggml-vulkan.so",
            "./libggml-vulkan.so",
            "../gpu/libggml-vulkan.so",
            "gpu/libggml-vulkan.so",
            "",
        ] {
            assert!(!load_vulkan_module(Path::new(path)), "{path:?}");
        }
    }

    #[test]
    fn special_frame_splits_a_probe_around_its_raw_tokens() {
        assert_eq!(
            special_frame(&[1, 7, 8, 2], &[7, 8]),
            Some((vec![1], vec![2]))
        );
        assert_eq!(special_frame(&[7, 2], &[7]), Some((vec![], vec![2])));
        assert_eq!(special_frame(&[1, 7], &[7]), Some((vec![1], vec![])));
        assert_eq!(special_frame(&[7], &[7]), Some((vec![], vec![])));
        assert_eq!(special_frame(&[1, 2], &[7]), None);
        assert_eq!(special_frame::<i32>(&[1, 2], &[]), None);
    }

    #[test]
    fn only_the_raw_token_count_decides_the_cut() {
        // At the limit nothing is cut, even though the special tokens go past it.
        assert_eq!(
            frame_if_fits(&[7, 8, 9], 3, &[1], &[2]),
            Some(vec![1, 7, 8, 9, 2])
        );
        // One token over is cut, however few bytes the text had.
        assert_eq!(frame_if_fits(&[7, 8, 9, 10], 3, &[1], &[2]), None);
        // No token and no special token stays empty, which `tokens` refuses.
        assert_eq!(frame_if_fits::<i32>(&[], 3, &[], &[]), Some(vec![]));
    }

    #[test]
    fn pair_framing_handles_xlmr_double_sep_bert_single_sep_and_truncation() {
        assert_eq!(detect_pair_sep(&[2], true), vec![2, 2]);
        assert_eq!(detect_pair_sep(&[102], false), vec![102]);
        assert_eq!(detect_pair_sep(&[2, 3], true), vec![2, 3]);

        // XLM-R framing: [0] q [2, 2] d [2].
        let (tokens, cut) = frame_pair(&[0], &[11, 12], &[2, 2], &[21, 22, 23], &[2], 16);
        assert_eq!(tokens, vec![0, 11, 12, 2, 2, 21, 22, 23, 2]);
        assert!(!cut);

        // Long query caps at avail/2 so passage keeps the rest.
        let (tokens, cut) = frame_pair(
            &[0],
            &[1, 2, 3, 4, 5, 6, 7],
            &[2, 2],
            &[21, 22, 23, 24, 25],
            &[2],
            12,
        );
        // avail = 12 - 4 = 8; q_cap = 4 -> q=[1,2,3,4], d_cap = 4 -> d=[21,22,23,24]
        assert_eq!(tokens, vec![0, 1, 2, 3, 4, 2, 2, 21, 22, 23, 24, 2]);
        assert!(cut);

        // Short query lets passage use all remaining room.
        let (tokens, cut) = frame_pair(&[101], &[11], &[102], &[21, 22, 23, 24, 25], &[102], 8);
        // avail = 8 - 3 = 5; q_cap = 2 -> q=[11], d_cap = 4 -> d=[21,22,23,24]
        assert_eq!(tokens, vec![101, 11, 102, 21, 22, 23, 24, 102]);
        assert!(cut);
    }

    #[test]
    fn check_ggml_backend_path_rejects_set_var() {
        assert!(check_ggml_backend_path(None).is_ok());
        let err = check_ggml_backend_path(Some(std::ffi::OsStr::new("/tmp/evil"))).unwrap_err();
        assert!(
            err.to_string().contains("unset GGML_BACKEND_PATH"),
            "{err:#}"
        );
    }

    #[test]
    fn the_abi_reports_its_version_and_engine() {
        assert_eq!(footnote_gguf_abi_version(), abi::ABI_VERSION);
        // SAFETY: a static NUL-terminated string.
        let v = unsafe { CStr::from_ptr(footnote_gguf_engine_version()) };
        assert_eq!(v.to_str().unwrap(), env!("FOOTNOTE_ENGINE_VERSION"));
        assert_ne!(env!("FOOTNOTE_ENGINE_VERSION"), "0.0.0");
    }

    #[test]
    fn a_call_before_init_fails_with_a_message_not_a_crash() {
        let mut out = std::ptr::null_mut();
        let mut err = std::ptr::null_mut();
        // SAFETY: valid arguments per the ABI.
        let code = unsafe { footnote_gguf_devices(&mut out, &mut err) };
        if BACKEND.get().is_none() {
            assert_eq!(code, abi::ERR);
            // SAFETY: the runtime set a string.
            let msg = unsafe { CStr::from_ptr(err) }
                .to_string_lossy()
                .into_owned();
            assert!(msg.contains("not initialized"), "{msg}");
            // SAFETY: returned by this runtime, released once.
            unsafe { footnote_gguf_string_free(err) };
        }
    }

    #[test]
    fn context_sizes_are_checked_not_truncated() {
        let ok = context_sizes(4, MAX_SEQS).unwrap();
        assert_eq!(ok.threads, 4);
        assert_eq!(ok.n_ctx.get(), CTX * MAX_SEQS as u32);
        assert_eq!(ok.seqs, MAX_SEQS as u32);
        assert_eq!(ok.budget as usize, token_budget(MAX_SEQS));
        // `as i32` used to turn this into a negative thread count.
        assert!(context_sizes(i32::MAX as usize + 1, 1).is_err());
        assert!(context_sizes(0, 1).is_err());
        assert!(context_sizes(2, 0).is_err());
        assert!(context_sizes(2, MAX_SEQS + 1).is_err());
    }

    #[test]
    fn token_budget_floors_at_ctx_and_scales_linearly() {
        assert_eq!(token_budget(1), 1024);
        assert_eq!(token_budget(2), 1024);
        assert_eq!(token_budget(4), 2048);
        assert_eq!(token_budget(8), 4096);
    }

    #[test]
    fn plan_groups_respects_seqs_budget_order_and_oversized_items() {
        assert!(plan_groups(&[], 4, 1024).is_empty());

        // Single-sequence mode (the GPU tuning) emits one item per decode in exact order.
        let lens = [120, 340, 512, 80];
        assert_eq!(plan_groups(&lens, 1, 1024), vec![0..1, 1..2, 2..3, 3..4]);

        // Multi-sequence mode packs up to `seqs` and `budget` without reordering.
        let mixed = [300, 300, 300, 300, 200, 200];
        assert_eq!(plan_groups(&mixed, 4, 1024), vec![0..3, 3..6]);
        assert_eq!(plan_groups(&mixed, 2, 1024), vec![0..2, 2..4, 4..6]);

        // An item larger than budget still makes forward progress as a singleton group.
        assert_eq!(
            plan_groups(&[600, 1200, 300], 4, 1024),
            vec![0..1, 1..2, 2..3]
        );
    }

    #[test]
    fn dimension_and_output_len_bounds_and_null_free_are_safe() {
        assert!(validate_embedding_dimension(0).is_err());
        assert!(validate_embedding_dimension(-8).is_err());
        assert_eq!(validate_embedding_dimension(384).unwrap(), 384);

        assert!(checked_output_len(usize::MAX, 384).is_err());
        assert!(
            checked_output_len(isize::MAX as usize / std::mem::size_of::<f32>() + 1, 1).is_err()
        );
        assert!(checked_output_len(4, 0).is_err());
        assert_eq!(checked_output_len(4, 384).unwrap(), 1536);

        let over_isize = isize::MAX as usize / std::mem::size_of::<f32>() + 1;
        let mut buf = [0u32; 4];
        // SAFETY: `buf` is a live 16-byte stack allocation, so byte offset 1 stays strictly
        // within it; the misaligned `*mut f32` is never dereferenced and is only rejected by
        // `raw_slice`/`raw_slice_mut`.
        let misaligned = unsafe { buf.as_mut_ptr().cast::<u8>().add(1) }.cast::<f32>();
        let aligned = [1.0f32, 2.0f32];
        let mut aligned_mut = [0.0f32; 2];
        // SAFETY: all invalid cases are rejected before constructing a slice; valid cases point to live arrays.
        unsafe {
            assert!(
                raw_slice(std::ptr::null::<u8>(), 0, "empty")
                    .unwrap()
                    .is_empty()
            );
            assert!(raw_slice(std::ptr::null::<u8>(), 1, "missing").is_err());
            assert!(raw_slice(misaligned.cast_const(), 1, "misaligned").is_err());
            assert!(raw_slice_mut(misaligned, 1, "misaligned").is_err());
            assert!(raw_slice(aligned.as_ptr(), over_isize, "too big").is_err());
            assert!(raw_slice_mut(aligned_mut.as_mut_ptr(), over_isize, "too big").is_err());
            assert_eq!(raw_slice(aligned.as_ptr(), 2, "ok").unwrap(), &[1.0, 2.0]);
            assert_eq!(
                raw_slice_mut(aligned_mut.as_mut_ptr(), 2, "ok")
                    .unwrap()
                    .len(),
                2
            );
        }

        // SAFETY: null pointers are explicitly documented no-ops.
        unsafe {
            footnote_gguf_string_free(std::ptr::null_mut());
            footnote_gguf_free(std::ptr::null_mut());
        }
    }

    #[test]
    fn cpu_fallback_empties_devices_when_metal_or_vulkan_registered() {
        assert!(!should_empty_devices_for_cpu(None, false));
        assert!(should_empty_devices_for_cpu(None, true));
        assert!(!should_empty_devices_for_cpu(Some(0), true));
        assert!(model_params_for(None, true).is_ok());
        assert!(model_params_for(None, false).is_ok());
    }

    #[test]
    fn vulkan_registration_remains_available_after_cpu_only_init() {
        let lock = RwLock::new(());
        let tried = AtomicBool::new(false);
        let mut loaded = Vec::new();
        // First call: CPU-only (`vulkan = None`). Must not lock out a later Vulkan call.
        try_register_vulkan_with(
            &lock,
            &tried,
            None,
            || false,
            |_| {
                panic!("should not load when vulkan is None");
            },
        );
        assert!(!tried.load(Ordering::Acquire));

        // Second call: bulk GPU allowed (`vulkan = Some(...)`). Must attempt load once.
        let vk = Path::new("ggml-vulkan.dll");
        try_register_vulkan_with(
            &lock,
            &tried,
            Some(vk),
            || false,
            |p| {
                loaded.push(p.to_path_buf());
                true
            },
        );
        assert_eq!(loaded, vec![vk.to_path_buf()]);
        assert!(tried.load(Ordering::Acquire));
    }

    #[test]
    fn second_vulkan_caller_waits_for_first_registration_to_finish() {
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        let lock = Arc::new(RwLock::new(()));
        let tried = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(AtomicBool::new(false));
        let first_done = Arc::new(AtomicBool::new(false));
        let second_done_early = Arc::new(AtomicBool::new(false));

        let t1 = {
            let lock = Arc::clone(&lock);
            let tried = Arc::clone(&tried);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            let first_done = Arc::clone(&first_done);
            std::thread::spawn(move || {
                try_register_vulkan_with(
                    &lock,
                    &tried,
                    Some(Path::new("ggml-vulkan.dll")),
                    || false,
                    |_| {
                        entered.wait();
                        while !release.load(Ordering::Acquire) {
                            std::thread::yield_now();
                        }
                        first_done.store(true, Ordering::Release);
                        true
                    },
                );
            })
        };

        entered.wait();
        let t2 = {
            let lock = Arc::clone(&lock);
            let tried = Arc::clone(&tried);
            let first_done = Arc::clone(&first_done);
            let second_done_early = Arc::clone(&second_done_early);
            std::thread::spawn(move || {
                try_register_vulkan_with(
                    &lock,
                    &tried,
                    Some(Path::new("ggml-vulkan.dll")),
                    || false,
                    |_| panic!("second caller must not load vulkan again"),
                );
                if !first_done.load(Ordering::Acquire) {
                    second_done_early.store(true, Ordering::Release);
                }
            })
        };

        std::thread::sleep(Duration::from_millis(50));
        release.store(true, Ordering::Release);
        t1.join().unwrap();
        t2.join().unwrap();
        assert!(
            !second_done_early.load(Ordering::Acquire),
            "second caller returned before first registration completed"
        );
        assert!(tried.load(Ordering::Acquire));
    }

    #[test]
    fn vulkan_registration_waits_for_active_reader() {
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        let lock = Arc::new(RwLock::new(()));
        let tried = Arc::new(AtomicBool::new(false));
        let reader_holding = Arc::new(Barrier::new(2));
        let writer_entered_early = Arc::new(AtomicBool::new(false));
        let reader_released = Arc::new(AtomicBool::new(false));

        let reader = {
            let lock = Arc::clone(&lock);
            let reader_holding = Arc::clone(&reader_holding);
            let reader_released = Arc::clone(&reader_released);
            std::thread::spawn(move || {
                let _guard = lock.read().unwrap_or_else(|e| e.into_inner());
                reader_holding.wait();
                std::thread::sleep(Duration::from_millis(50));
                reader_released.store(true, Ordering::Release);
            })
        };

        reader_holding.wait();
        let writer = {
            let lock = Arc::clone(&lock);
            let tried = Arc::clone(&tried);
            let reader_released = Arc::clone(&reader_released);
            let writer_entered_early = Arc::clone(&writer_entered_early);
            std::thread::spawn(move || {
                try_register_vulkan_with(
                    &lock,
                    &tried,
                    Some(Path::new("ggml-vulkan.dll")),
                    || false,
                    |_| {
                        if !reader_released.load(Ordering::Acquire) {
                            writer_entered_early.store(true, Ordering::Release);
                        }
                        true
                    },
                );
            })
        };

        reader.join().unwrap();
        writer.join().unwrap();
        assert!(
            !writer_entered_early.load(Ordering::Acquire),
            "writer entered load while reader still held registry lock"
        );
        assert!(tried.load(Ordering::Acquire));
    }

    #[test]
    fn vulkan_registration_and_readers_never_overlap() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;

        for _ in 0..64 {
            let lock = Arc::new(RwLock::new(()));
            let tried = Arc::new(AtomicBool::new(false));
            let active_readers = Arc::new(AtomicUsize::new(0));
            let writer_active = Arc::new(AtomicBool::new(false));
            let overlap = Arc::new(AtomicBool::new(false));
            let load_calls = Arc::new(AtomicUsize::new(0));

            std::thread::scope(|s| {
                for _ in 0..4 {
                    let lock = Arc::clone(&lock);
                    let active_readers = Arc::clone(&active_readers);
                    let writer_active = Arc::clone(&writer_active);
                    let overlap = Arc::clone(&overlap);
                    s.spawn(move || {
                        for _ in 0..20 {
                            let _guard = lock.read().unwrap_or_else(|e| e.into_inner());
                            active_readers.fetch_add(1, Ordering::AcqRel);
                            if writer_active.load(Ordering::Acquire) {
                                overlap.store(true, Ordering::Release);
                            }
                            std::thread::yield_now();
                            if writer_active.load(Ordering::Acquire) {
                                overlap.store(true, Ordering::Release);
                            }
                            active_readers.fetch_sub(1, Ordering::AcqRel);
                        }
                    });
                }

                for _ in 0..2 {
                    let lock = Arc::clone(&lock);
                    let tried = Arc::clone(&tried);
                    let active_readers = Arc::clone(&active_readers);
                    let writer_active = Arc::clone(&writer_active);
                    let overlap = Arc::clone(&overlap);
                    let load_calls = Arc::clone(&load_calls);
                    s.spawn(move || {
                        try_register_vulkan_with(
                            &lock,
                            &tried,
                            Some(Path::new("ggml-vulkan.dll")),
                            || false,
                            |_| {
                                load_calls.fetch_add(1, Ordering::AcqRel);
                                writer_active.store(true, Ordering::Release);
                                if active_readers.load(Ordering::Acquire) > 0 {
                                    overlap.store(true, Ordering::Release);
                                }
                                std::thread::yield_now();
                                if active_readers.load(Ordering::Acquire) > 0 {
                                    overlap.store(true, Ordering::Release);
                                }
                                writer_active.store(false, Ordering::Release);
                                true
                            },
                        );
                    });
                }
            });

            assert!(!overlap.load(Ordering::Acquire));
            assert_eq!(load_calls.load(Ordering::Acquire), 1);
            assert!(tried.load(Ordering::Acquire));
        }
    }
}
