//! GGUF embedding models through llama.cpp, compiled in (`--features llama`):
//! called in-process, Jina v5 nano encodes a query in about 26 ms at p95, the same vectors as `llama-server`.
//!
//! Recipe, the one the bench lab used: prefix, cut to `max_length - 4` tokens (tokenize without special tokens, keep the first ones,
//! detokenize), tokenize again with the model's special tokens, the model's pooling, L2 normalization. Several texts can share one
//! decode (`Tuning::seqs`, one sequence id per text, one pooled vector per sequence; #629).
use anyhow::{Context, Result, anyhow, bail};
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::context::params::{LlamaContextParams, LlamaPoolingType};
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::model::params::LlamaModelParams;
use std::{mem::ManuallyDrop, num::NonZeroU32, path::Path, ptr::NonNull, sync::OnceLock};

const CTX: u32 = 1024;

/// Where a model runs. `Cpu` keeps every weight and every operation on the CPU: in a build with Vulkan, `n_gpu_layers(0)` alone
/// still lets the scheduler send big matrix products to the GPU (#629 measured 55 chunks/s from a "CPU" arm), so the device list
/// is emptied too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Cpu,
    /// A backend device index from `gpu_candidates`.
    Gpu(usize),
}

/// Threads and texts per decode for a model on the GPU: the CPU only feeds it, so it keeps almost every core free (the point of
/// the offload). One text per decode, as on the CPU: in llama.cpp, non-causal encoders (`eurobert` / `jina-v5-nano`) require
/// `n_ubatch >= n_tokens` and compute a single `n_tokens x n_tokens` attention mask across the whole batch (`[TAG_NO_CACHE_PAD]`).
/// Naive multi-chunk batching (`seqs = 4..32`, `budget = seqs * 512`) regressed on the RX 6800 (`0.57-0.99x`; #657, #76 / INF-31),
/// and even capped `budget = 1024` + length-sorted packing + multi-context + overlapped tokenization stayed below the `1.5x` gate
/// on realistic Footnote docs chunks, so production stays `seqs = 1`.
pub const GPU_TUNING: Tuning = Tuning {
    threads: 2,
    seqs: 1,
};

/// What a worker may tune: how many threads one decode uses, and how many texts share one decode (#629).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    pub threads: usize,
    /// Texts per decode, 1 to `MAX_SEQS`. Each text keeps its own sequence id and its own pooled vector.
    pub seqs: usize,
}

/// More sequences per decode would grow the compute buffer (attention is computed over the whole batch) for no measured gain.
pub const MAX_SEQS: usize = 64;

/// Token capacity of one micro-batch (`n_batch` / `n_ubatch`) for `seqs` concurrent sequences.
#[must_use]
pub(crate) fn token_budget(seqs: usize) -> usize {
    (seqs.saturating_mul(512)).max(CTX as usize)
}

/// Validate worker tuning bounds before loading weights or creating a context.
pub(crate) fn validate_tuning(tuning: Tuning) -> Result<()> {
    if !(1..=MAX_SEQS).contains(&tuning.seqs) || tuning.threads == 0 {
        bail!("unsupported tuning for a GGUF model");
    }
    Ok(())
}

/// The context parameters of one tuning, each converted with a check: an `as` cast would wrap a large count into a small or
/// negative one, and a zero context would silently become `None`.
struct CtxSizes {
    threads: i32,
    n_ctx: NonZeroU32,
    seqs: u32,
    budget: u32,
}

fn context_sizes(tuning: Tuning) -> Result<CtxSizes> {
    let seqs = u32::try_from(tuning.seqs).context("sequences per decode")?;
    Ok(CtxSizes {
        threads: i32::try_from(tuning.threads).context("thread count")?,
        n_ctx: CTX
            .checked_mul(seqs)
            .and_then(NonZeroU32::new)
            .context("context size")?,
        seqs,
        budget: u32::try_from(token_budget(tuning.seqs)).context("token budget")?,
    })
}

/// Partition token lengths into contiguous decode groups bounded by `seqs` and `budget`.
///
/// Every group takes at least one item so a single text up to `CTX` tokens always makes progress.
#[must_use]
pub(crate) fn plan_groups(
    lengths: &[usize],
    seqs: usize,
    budget: usize,
) -> Vec<std::ops::Range<usize>> {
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

impl Default for Tuning {
    fn default() -> Self {
        Self {
            threads: crate::encoder::bulk_threads(),
            seqs: 1,
        }
    }
}

/// A loaded GGUF model and its context. It owns both: the context borrows the model, so the model is kept behind a pointer and
/// freed after the context in `Drop`. A resident daemon drops encoders after `idle_seconds` unused (#515); the model was leaked
/// before, which kept its weights (about 200 MB for Jina v5 nano) resident for the life of the process (#517).
pub struct Gguf {
    /// Borrows `*model`; dropped first, in `Gguf::drop`.
    ctx: ManuallyDrop<LlamaContext<'static>>,
    /// Frees the model when the field drops, after `Gguf::drop` has dropped the context.
    model: ModelGuard,
    max_len: usize,
    /// Texts per decode, and the tokens one decode may hold (`n_ubatch`).
    seqs: usize,
    budget: usize,
    pub dimension: usize,
}

// SAFETY: `LlamaModel` is Send and Sync and `LlamaContext` is Send (llama-cpp-2); the model pointer is owned by this value alone.
unsafe impl Send for Gguf {}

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

fn model_params(place: Place) -> Result<LlamaModelParams> {
    let params = LlamaModelParams::default();
    match place {
        // Without the Vulkan module there is no other device: the parameters stay what they always were.
        Place::Cpu if !crate::device::gpu_installed() => Ok(params.with_n_gpu_layers(0)),
        Place::Cpu => params
            .with_n_gpu_layers(0)
            .with_devices(&[])
            .map_err(|e| anyhow!("llama.cpp devices: {e}")),
        Place::Gpu(index) => params
            .with_n_gpu_layers(999)
            .with_devices(&[index])
            .map_err(|e| anyhow!("llama.cpp devices: {e}")),
    }
}

/// The devices llama.cpp found, as plain data for `device::pick`. Creates the Vulkan instance on first use in a process that
/// allowed it (`device::allow_gpu_for_bulk`); otherwise the list holds the CPU only.
pub fn gpu_candidates() -> Result<Vec<crate::device::Candidate>> {
    use llama_cpp_2::{LlamaBackendDeviceType as T, list_llama_ggml_backend_devices};
    backend()?;
    Ok(list_llama_ggml_backend_devices()
        .into_iter()
        .map(|d| crate::device::Candidate {
            index: d.index,
            name: if d.description.is_empty() {
                d.name.clone()
            } else {
                d.description.clone()
            },
            backend: d.backend,
            discrete: d.device_type == T::Gpu,
            memory_free: d.memory_free as u64,
        })
        .collect())
}

fn backend() -> Result<&'static LlamaBackend> {
    backend_with_logs(false)
}

/// Initialize the shared backend with llama.cpp logs enabled when the benchmark requests them.
#[doc(hidden)]
pub fn backend_with_logs(verbose: bool) -> Result<&'static LlamaBackend> {
    static B: OnceLock<Result<LlamaBackend, String>> = OnceLock::new();
    B.get_or_init(|| {
        // Loading a module and the Vulkan backend's device list both log, before `void_logs` below can silence them.
        if !verbose {
            llama_cpp_2::send_logs_to_tracing(
                llama_cpp_2::LogOptions::default().with_logs_enabled(false),
            );
        }
        #[cfg(feature = "gpu-module")]
        load_modules().map_err(|e| format!("{e:#}"))?;
        let mut b = LlamaBackend::init().map_err(|e| e.to_string())?;
        if !verbose {
            b.void_logs(); // llama.cpp would otherwise print to stderr on every call
        }
        Ok(b)
    })
    .as_ref()
    .map_err(|e| anyhow!("llama.cpp backend: {e}"))
}

/// Registers ggml's backend modules (#677): the CPU ones from beside the executable (a release) or from where the build put them
/// (a dev build), then the Vulkan one, only in a bulk process that may use a GPU, so a query never starts the Vulkan driver.
/// A Vulkan module that does not load (no `vulkan-1.dll`, a mismatched build) leaves the CPU, as a GPU without room does.
#[cfg(feature = "gpu-module")]
fn load_modules() -> Result<()> {
    let beside_exe = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.to_path_buf()))
        .filter(|dir| has_cpu_module(dir));
    load_cpu_modules(beside_exe.as_deref())?;
    // SAFETY: a NUL-terminated name; ggml returns null when no backend has it.
    let registered =
        !unsafe { llama_cpp_sys_2::ggml_backend_reg_by_name(c"Vulkan".as_ptr()) }.is_null();
    if registered || !crate::device::gpu_allowed() {
        return Ok(());
    }
    let Some(vk) = crate::device::gpu_backend() else {
        return Ok(());
    };
    if !load_vulkan_module(&vk) {
        eprintln!(
            "footnote: the GPU backend at {} did not start (no Vulkan driver, or the module does not load); embedding on the CPU",
            vk.display()
        );
    }
    Ok(())
}

#[cfg(all(windows, feature = "gpu-module"))]
const DLL_SEARCH: u32 = {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
};

#[cfg(all(windows, feature = "gpu-module"))]
fn restrict_dll_search() -> std::io::Result<()> {
    use windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories;
    // SAFETY: these are documented flags for the process default DLL search order.
    if unsafe { SetDefaultDllDirectories(DLL_SEARCH) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(feature = "gpu-module")]
fn check_ggml_backend_path(val: Option<&std::ffi::OsStr>) -> Result<()> {
    anyhow::ensure!(
        val.is_none(),
        "unset GGML_BACKEND_PATH to load Footnote's bundled backends"
    );
    Ok(())
}

#[cfg(feature = "gpu-module")]
fn select_backend_dir<'a>(
    beside_exe: Option<&'a Path>,
    build_dir: Option<&'a Path>,
    allow_build_dir: bool,
) -> Result<&'a Path> {
    beside_exe
        .or_else(|| allow_build_dir.then_some(build_dir).flatten())
        .filter(|d| d.is_absolute() && d.is_dir())
        .context("no trusted ggml backend directory found")
}

#[cfg(feature = "gpu-module")]
fn load_cpu_modules(beside_exe: Option<&Path>) -> Result<()> {
    #[cfg(windows)]
    restrict_dll_search()
        .context("restrict DLL search to the application directory and System32")?;

    // Even ggml's directory-specific loader reads this separate module override.
    check_ggml_backend_path(std::env::var_os("GGML_BACKEND_PATH").as_deref())?;
    let build_dir = llama_cpp_sys_2::BACKENDS_DIR.map(Path::new);
    let dir = select_backend_dir(beside_exe, build_dir, cfg!(debug_assertions))?;
    let path = std::ffi::CString::new(
        dir.to_str()
            .context("ggml backend directory is not UTF-8")?,
    )?;
    // SAFETY: the NUL-terminated UTF-8 path names the executable's or the build's directory.
    unsafe { llama_cpp_sys_2::ggml_backend_load_all_from_path(path.as_ptr()) };
    // SAFETY: ggml takes a NUL-terminated name and returns null when the backend is absent.
    let cpu = unsafe { llama_cpp_sys_2::ggml_backend_reg_by_name(c"CPU".as_ptr()) };
    // llama_backend_init would otherwise fall back to ggml's unrestricted module scan if no backend loaded.
    anyhow::ensure!(
        !cpu.is_null(),
        "no ggml CPU backend loaded from {}",
        dir.display()
    );
    Ok(())
}

#[cfg(all(windows, feature = "gpu-module"))]
fn load_vulkan_module(path: &Path) -> bool {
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
    // Missing Vulkan dependencies should trigger CPU fallback without a Windows error dialog.
    // SAFETY: this validated absolute path is NUL-terminated UTF-16.
    let module = unsafe {
        let mode = GetThreadErrorMode();
        let quiet = SetThreadErrorMode(mode | SEM_FAILCRITICALERRORS, std::ptr::null_mut()) != 0;
        let module = LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), DLL_SEARCH);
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
        const GGML_BACKEND_API_VERSION: std::ffi::c_int = 3;
        // SAFETY: when non-null, init returned a pointer to the module's backend registration.
        if !reg.is_null()
            && unsafe { reg.cast::<std::ffi::c_int>().read() } == GGML_BACKEND_API_VERSION
        {
            // SAFETY: the registration matches ggml's ABI. Keep the module mapped for the process lifetime.
            unsafe { llama_cpp_sys_2::ggml_backend_register(reg) };
            return true;
        }
    }
    // SAFETY: this reference has not been registered and is still owned by this function.
    unsafe { FreeLibrary(module) };
    false
}

#[cfg(all(not(windows), feature = "gpu-module"))]
fn load_vulkan_module(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else {
        return false;
    };
    // SAFETY: a NUL-terminated path; ggml returns null when the module does not load and registers it otherwise.
    !unsafe { llama_cpp_sys_2::ggml_backend_load(path.as_ptr()) }.is_null()
}

#[cfg(feature = "gpu-module")]
fn is_cpu_module_name(name: &str) -> bool {
    #[cfg(windows)]
    {
        name == "ggml-cpu.dll" || (name.starts_with("ggml-cpu-") && name.ends_with(".dll"))
    }
    #[cfg(target_os = "macos")]
    {
        name == "libggml-cpu.dylib"
            || (name.starts_with("libggml-cpu-") && name.ends_with(".dylib"))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        name == "libggml-cpu.so" || (name.starts_with("libggml-cpu-") && name.ends_with(".so"))
    }
}

#[cfg(feature = "gpu-module")]
fn has_cpu_module(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let file = e.file_name();
            let name = file.to_string_lossy();
            is_cpu_module_name(&name) && e.path().is_file()
        })
}

/// What a GGUF file declares about itself, to import it as an embedding model (#556).
pub struct GgufInfo {
    pub name: String,
    /// "mean", "cls" or "last": the pooling `Gguf::load` takes.
    pub pooling: String,
    pub dimension: usize,
    pub context: usize,
}

/// Read a GGUF's metadata (loads the weights, on the CPU). Refuses a file without an embedding pooling type: a chat model or a
/// reranker would otherwise import fine and fail at the first recall.
pub fn inspect(path: &Path) -> Result<GgufInfo> {
    let model = LlamaModel::load_from_file(
        backend()?,
        path,
        &LlamaModelParams::default().with_n_gpu_layers(0),
    )
    .map_err(|e| anyhow!("not a GGUF model llama.cpp can load: {e}"))?;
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
    Ok(GgufInfo {
        name: meta("general.name").unwrap_or_default(),
        pooling: pooling.into(),
        dimension: usize::try_from(model.n_embd_out()).context("embedding width")?,
        context: meta(&format!("{arch}.context_length"))
            .and_then(|c| c.parse().ok())
            .unwrap_or(512),
    })
}

impl Gguf {
    /// `pooling` is the manifest's: "last" or "mean". The file must already be verified by the caller.
    pub fn load(path: &Path, pooling: &str, max_len: usize) -> Result<Self> {
        Self::load_tuned(path, pooling, max_len, Tuning::default())
    }

    pub fn load_tuned(path: &Path, pooling: &str, max_len: usize, tuning: Tuning) -> Result<Self> {
        Self::load_placed(path, pooling, max_len, tuning, Place::Cpu)
    }

    pub fn load_placed(
        path: &Path,
        pooling: &str,
        max_len: usize,
        tuning: Tuning,
        place: Place,
    ) -> Result<Self> {
        validate_tuning(tuning)?;
        let pooling = match pooling {
            "last" => LlamaPoolingType::Last,
            "mean" => LlamaPoolingType::Mean,
            "cls" => LlamaPoolingType::Cls,
            _ => bail!("unsupported pooling for a GGUF model"),
        };
        if !(8..=CTX as usize).contains(&max_len) {
            bail!("unsupported max_length for a GGUF model");
        }
        let b = backend()?;
        let guard = ModelGuard::new(
            LlamaModel::load_from_file(b, path, &model_params(place)?)
                .map_err(|e| anyhow!("load GGUF model: {e}"))?,
        );
        // SAFETY: the model lives until the guard drops, which `Gguf` orders after its context; on an early return or a panic
        // below the guard frees it here, and nothing else borrows it by then.
        let model: &'static LlamaModel = unsafe { guard.0.as_ref() };
        let sizes = context_sizes(tuning)?;
        // An encoder decode needs every token of the batch in one micro-batch, so the micro-batch bounds the tokens per decode.
        let budget = token_budget(tuning.seqs);
        let params = LlamaContextParams::default()
            .with_n_ctx(Some(sizes.n_ctx))
            .with_n_seq_max(sizes.seqs)
            .with_n_batch(sizes.budget)
            .with_n_ubatch(sizes.budget)
            .with_n_threads(sizes.threads)
            .with_n_threads_batch(sizes.threads)
            .with_embeddings(true)
            .with_pooling_type(pooling);
        let dimension = usize::try_from(model.n_embd_out()).context("embedding width")?;
        let ctx = model
            .new_context(b, params)
            .map_err(|e| anyhow!("llama.cpp context: {e}"))?;
        Ok(Self {
            ctx: ManuallyDrop::new(ctx),
            model: guard,
            max_len,
            seqs: tuning.seqs,
            budget,
            dimension,
        })
    }

    fn model(&self) -> &LlamaModel {
        // SAFETY: owned by `self` and freed only in `drop`.
        unsafe { self.model.0.as_ref() }
    }

    /// One unit vector per text (`text` already carries its prefix) and whether it was cut at `max_length`.
    pub fn embed(&mut self, text: &str) -> Result<(Vec<f64>, bool)> {
        let mut one = self.embed_many(&[text])?;
        one.pop().context("no embedding")
    }

    /// The tokens of one text, and whether it was cut at `max_length`.
    fn tokens(&self, text: &str) -> Result<(Vec<llama_cpp_2::token::LlamaToken>, bool)> {
        let vocab = self.model().vocab();
        let mut cut = false;
        // Borrowed unless the text is cut: nearly every query and short chunk is tokenized without a copy.
        let mut text = std::borrow::Cow::Borrowed(text.as_bytes());
        if text.len() >= self.max_len - 4 {
            // every token covers at least one byte, so a shorter text always fits
            let plain = vocab.tokenize(&text, false, false);
            if plain.len() > self.max_len - 4 {
                text = std::borrow::Cow::Owned(vocab.detokenize(
                    &plain[..self.max_len - 4],
                    false,
                    false,
                ));
                cut = true;
            }
        }
        let tokens = vocab.tokenize(&text, true, true);
        if tokens.is_empty() || tokens.len() > CTX as usize {
            bail!("embedding input bound exceeded");
        }
        Ok((tokens, cut))
    }

    /// One unit vector per text, in order, `seqs` texts per decode (as many as fit the token budget).
    pub fn embed_many<S: AsRef<str>>(&mut self, texts: &[S]) -> Result<Vec<(Vec<f64>, bool)>> {
        let mut all = Vec::with_capacity(texts.len());
        for t in texts {
            all.push(self.tokens(t.as_ref())?);
        }
        let lengths: Vec<usize> = all.iter().map(|(t, _)| t.len()).collect();
        let mut out = Vec::with_capacity(all.len());
        for range in plan_groups(&lengths, self.seqs, self.budget) {
            self.decode_group(&all[range], &mut out)?;
        }
        Ok(out)
    }

    fn decode_group(
        &mut self,
        group: &[(Vec<llama_cpp_2::token::LlamaToken>, bool)],
        out: &mut Vec<(Vec<f64>, bool)>,
    ) -> Result<()> {
        let total: usize = group.iter().map(|(t, _)| t.len()).sum();
        let mut batch = LlamaBatch::new(total, 1);
        for (i, (tokens, _)) in group.iter().enumerate() {
            batch
                .add_sequence(tokens, i32::try_from(i)?, true)
                .map_err(|e| anyhow!("{e}"))?;
        }
        self.ctx.clear_kv_cache();
        // `llama_context::decode` delegates to `encode` automatically for non-causal models
        // without KV memory (EuroBERT / Jina v5 nano, EmbeddingGemma), whereas calling `encode`
        // directly on causal decoder models (Qwen3, Harrier, Jina v5 small) crashes inside
        // llama.cpp with a null memory context.
        self.ctx
            .decode(&mut batch)
            .map_err(|e| anyhow!("llama.cpp decode: {e}"))?;
        for (i, (_, cut)) in group.iter().enumerate() {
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
            let unit: Vec<f64> = v.iter().map(|x| *x as f64 / norm).collect();
            if unit.iter().any(|a| !a.is_finite()) {
                bail!("invalid embedding output");
            }
            out.push((unit, *cut));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(windows, feature = "gpu-module"))]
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
            let error = load_cpu_modules(Some(&trusted)).unwrap_err();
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
        assert!(!has_cpu_module(&trusted));
        std::fs::File::create(cwd.path().join(FIXTURE)).unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "llama::tests::windows_dll_search_ignores_the_working_directory",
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

    #[cfg(feature = "gpu-module")]
    #[test]
    fn check_ggml_backend_path_rejects_set_var() {
        assert!(check_ggml_backend_path(None).is_ok());
        let err = check_ggml_backend_path(Some(std::ffi::OsStr::new("/tmp/evil"))).unwrap_err();
        assert!(
            err.to_string().contains("unset GGML_BACKEND_PATH"),
            "{err:#}"
        );
    }

    #[cfg(feature = "gpu-module")]
    #[test]
    fn select_backend_dir_gates_build_dir_on_debug_and_validates_paths() {
        let dir = tempfile::tempdir().unwrap();
        let build_dir = dir.path();

        // Release mode (allow_build_dir == false) rejects build_dir fallback.
        let err = select_backend_dir(None, Some(build_dir), false).unwrap_err();
        assert!(
            err.to_string()
                .contains("no trusted ggml backend directory found"),
            "{err:#}"
        );

        // Debug mode (allow_build_dir == true) accepts build_dir fallback.
        assert_eq!(
            select_backend_dir(None, Some(build_dir), true).unwrap(),
            build_dir
        );

        // Rejects relative and non-directory paths.
        assert!(select_backend_dir(Some(Path::new("relative/dir")), None, true).is_err());
        let file = build_dir.join("not-a-dir");
        std::fs::File::create(&file).unwrap();
        assert!(select_backend_dir(Some(&file), None, true).is_err());
    }

    #[cfg(feature = "gpu-module")]
    #[test]
    fn has_cpu_module_requires_platform_shared_library_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        #[cfg(windows)]
        let valid_name = "ggml-cpu-x64.dll";
        #[cfg(target_os = "macos")]
        let valid_name = "libggml-cpu-apple.dylib";
        #[cfg(all(not(windows), not(target_os = "macos")))]
        let valid_name = "libggml-cpu-x86_64.so";

        // Directory named like a CPU module must be rejected.
        std::fs::create_dir(root.join(valid_name)).unwrap();
        assert!(!has_cpu_module(root));
        std::fs::remove_dir(root.join(valid_name)).unwrap();

        // Non-matching extensions must be rejected.
        std::fs::File::create(root.join("ggml-cpu.pdb")).unwrap();
        std::fs::File::create(root.join("ggml-cpu.txt")).unwrap();
        assert!(!has_cpu_module(root));

        // Real platform-named file must be accepted.
        std::fs::File::create(root.join(valid_name)).unwrap();
        assert!(has_cpu_module(root));
    }

    #[test]
    fn gpu_tuning_stays_single_sequence_and_valid() {
        // INF-31 (#76): multi-chunk Vulkan batching stayed below the 1.5x gate on realistic docs chunks.
        assert_eq!(
            GPU_TUNING,
            Tuning {
                threads: 2,
                seqs: 1
            }
        );
        validate_tuning(GPU_TUNING).unwrap();
        assert_eq!(token_budget(GPU_TUNING.seqs), CTX as usize);
    }

    #[test]
    fn context_sizes_are_checked_not_truncated() {
        let ok = context_sizes(Tuning {
            threads: 4,
            seqs: MAX_SEQS,
        })
        .unwrap();
        assert_eq!(ok.threads, 4);
        assert_eq!(ok.n_ctx.get(), CTX * MAX_SEQS as u32);
        assert_eq!(ok.seqs, MAX_SEQS as u32);
        assert_eq!(ok.budget as usize, token_budget(MAX_SEQS));
        // `as i32` used to turn this into a negative thread count.
        assert!(
            context_sizes(Tuning {
                threads: i32::MAX as usize + 1,
                seqs: 1
            })
            .is_err()
        );
        // `as u32` used to wrap this to a small context, and a zero product became `None` instead of an error.
        assert!(
            context_sizes(Tuning {
                threads: 1,
                seqs: u32::MAX as usize + 1
            })
            .is_err()
        );
    }

    #[test]
    fn validate_tuning_rejects_invalid_bounds() {
        assert!(
            validate_tuning(Tuning {
                threads: 0,
                seqs: 1
            })
            .is_err()
        );
        assert!(
            validate_tuning(Tuning {
                threads: 2,
                seqs: 0
            })
            .is_err()
        );
        assert!(
            validate_tuning(Tuning {
                threads: 2,
                seqs: MAX_SEQS + 1
            })
            .is_err()
        );
        assert!(
            validate_tuning(Tuning {
                threads: 1,
                seqs: MAX_SEQS
            })
            .is_ok()
        );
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

        // Single-sequence mode (GPU_TUNING default) emits one item per decode in exact order.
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
}
