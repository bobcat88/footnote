//! GGUF embedding models through the optional GGUF runtime (#458).
//!
//! The engine does not link llama.cpp. The runtime (`crates/gguf-runtime`: llama.cpp behind the C ABI in its `abi.rs`) is a
//! signed plugin installed in `<state>/plugins/gguf-runtime/`: the runtime library, `llama`, `ggml` and `ggml-base`, and the one
//! ggml CPU module chosen for this processor. Before the first load in a process, every file is checked against the install
//! receipt (plugin id, engine version, ABI, platform, SHA-256) and the company policy, and a folder holding any other library is
//! refused; only then are the libraries loaded, by full path, each one's imports before it. Without the runtime, nothing here
//! loads and the ONNX models work as before.
//!
//! Models load on demand and write row-major f32 embeddings through the runtime ABI.
//! The Vulkan module (`<state>/gpu/`, plugin `gpu-vulkan`) is passed to the runtime, verified, in a bulk process that may
//! use a GPU.
#[path = "../../gguf-runtime/src/abi.rs"]
mod abi;
#[cfg(all(windows, feature = "gpu-module"))]
mod rocm;

use anyhow::{Context, Result, anyhow, bail, ensure};
use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::Mutex;

/// The runtime's plugin id: its policy key, its folder and its receipt (`plugins/gguf-runtime/installed.json`).
pub const RUNTIME_PLUGIN_ID: &str = "gguf-runtime";
/// The runtime ABI this engine loads.
pub const RUNTIME_ABI_VERSION: u32 = abi::ABI_VERSION;

/// Where a model runs. `Cpu` keeps every weight and every operation on the CPU (the runtime also empties the device list when
/// the Vulkan module is registered, #629).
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

/// Validate worker tuning bounds before loading weights or creating a context.
pub(crate) fn validate_tuning(tuning: Tuning) -> Result<()> {
    if !(1..=MAX_SEQS).contains(&tuning.seqs) || tuning.threads == 0 {
        bail!("unsupported tuning for a GGUF model");
    }
    Ok(())
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            threads: crate::encoder::bulk_threads(),
            seqs: 1,
        }
    }
}

// --- The CPU module for this processor ---------------------------------------------------------------------------------------

/// The instruction-set features ggml's x86 CPU modules are built for, with ggml's own score weights
/// (`ggml-cpu/arch/x86/cpu-feats.cpp`): among the modules this processor runs, ggml would load the highest score.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feat {
    Fma,
    F16c,
    Sse42,
    Bmi2,
    Avx,
    Avx2,
    AvxVnni,
    /// AVX-512 F, CD, VL, DQ and BW, as ggml requires them together.
    Avx512,
    Avx512Vbmi,
    Avx512Bf16,
    Avx512Vnni,
    AmxTile,
    AmxInt8,
}

impl Feat {
    const fn weight(self) -> u32 {
        match self {
            Feat::Fma => 1,
            Feat::F16c => 1 << 1,
            Feat::Sse42 => 1 << 2,
            Feat::Bmi2 => 1 << 3,
            Feat::Avx => 1 << 4,
            Feat::Avx2 => 1 << 5,
            Feat::AvxVnni => 1 << 6,
            Feat::Avx512 => 1 << 7,
            Feat::Avx512Vbmi => 1 << 8,
            Feat::Avx512Bf16 => 1 << 9,
            Feat::Avx512Vnni => 1 << 10,
            Feat::AmxTile => 0,
            Feat::AmxInt8 => 1 << 11,
        }
    }
}

/// ggml's x86 CPU modules (`GGML_CPU_ALL_VARIANTS`, ggml/src/CMakeLists.txt) and the features each needs. MSVC builds leave out
/// the ones marked `false` (no F16C/FMA macros, BF16 or AMX intrinsics), so the Windows runtime has nine modules.
const X86_VARIANTS: &[(&str, bool, &[Feat])] = {
    use Feat::{
        AmxInt8, AmxTile, Avx, Avx2, Avx512, Avx512Bf16, Avx512Vbmi, Avx512Vnni, AvxVnni, Bmi2,
        F16c, Fma, Sse42,
    };
    &[
        ("x64", true, &[]),
        ("sse42", true, &[Sse42]),
        ("sandybridge", true, &[Sse42, Avx]),
        ("ivybridge", false, &[Sse42, Avx, F16c]),
        ("piledriver", false, &[Sse42, Avx, F16c, Fma]),
        ("haswell", true, &[Sse42, Avx, F16c, Fma, Avx2, Bmi2]),
        (
            "skylakex",
            true,
            &[Sse42, Avx, F16c, Fma, Avx2, Bmi2, Avx512],
        ),
        (
            "cannonlake",
            true,
            &[Sse42, Avx, F16c, Fma, Avx2, Bmi2, Avx512, Avx512Vbmi],
        ),
        (
            "cascadelake",
            true,
            &[Sse42, Avx, F16c, Fma, Avx2, Bmi2, Avx512, Avx512Vnni],
        ),
        (
            "icelake",
            true,
            &[
                Sse42, Avx, F16c, Fma, Avx2, Bmi2, Avx512, Avx512Vbmi, Avx512Vnni,
            ],
        ),
        (
            "cooperlake",
            false,
            &[
                Sse42, Avx, F16c, Fma, Avx2, Bmi2, Avx512, Avx512Vnni, Avx512Bf16,
            ],
        ),
        (
            "zen4",
            false,
            &[
                Sse42, Avx, F16c, Fma, Avx2, Bmi2, Avx512, Avx512Vbmi, Avx512Vnni, Avx512Bf16,
            ],
        ),
        (
            "alderlake",
            true,
            &[Sse42, Avx, F16c, Fma, Avx2, Bmi2, AvxVnni],
        ),
        (
            "sapphirerapids",
            false,
            &[
                Sse42, Avx, F16c, Fma, Avx2, Bmi2, Avx512, Avx512Vbmi, Avx512Vnni, Avx512Bf16,
                AmxTile, AmxInt8,
            ],
        ),
    ]
};

/// The CPU module variants the runtime of this platform ships.
pub fn cpu_variants() -> Vec<&'static str> {
    if !cfg!(target_arch = "x86_64") {
        return Vec::new();
    }
    X86_VARIANTS
        .iter()
        .filter(|(_, msvc, _)| *msvc || !cfg!(target_env = "msvc"))
        .map(|(name, _, _)| *name)
        .collect()
}

/// The variant ggml would pick among `available` for a processor with `has`: the highest score whose features are all there.
pub fn select_variant(
    available: &[&'static str],
    has: impl Fn(Feat) -> bool,
) -> Option<&'static str> {
    X86_VARIANTS
        .iter()
        .filter(|(name, _, _)| available.contains(name))
        .filter(|(_, _, feats)| feats.iter().all(|f| has(*f)))
        .max_by_key(|(_, _, feats)| 1 + feats.iter().map(|f| f.weight()).sum::<u32>())
        .map(|(name, _, _)| *name)
}

/// Whether this processor (and its operating system, for the AVX and AVX-512 register state) has `f`. Stricter than ggml's own
/// check, which does not ask the operating system.
#[cfg(target_arch = "x86_64")]
pub fn host_has(f: Feat) -> bool {
    match f {
        Feat::Fma => std::is_x86_feature_detected!("fma"),
        Feat::F16c => std::is_x86_feature_detected!("f16c"),
        Feat::Sse42 => std::is_x86_feature_detected!("sse4.2"),
        Feat::Bmi2 => std::is_x86_feature_detected!("bmi2"),
        Feat::Avx => std::is_x86_feature_detected!("avx"),
        Feat::Avx2 => std::is_x86_feature_detected!("avx2"),
        Feat::AvxVnni => std::is_x86_feature_detected!("avxvnni"),
        Feat::Avx512 => {
            std::is_x86_feature_detected!("avx512f")
                && std::is_x86_feature_detected!("avx512cd")
                && std::is_x86_feature_detected!("avx512vl")
                && std::is_x86_feature_detected!("avx512dq")
                && std::is_x86_feature_detected!("avx512bw")
        }
        Feat::Avx512Vbmi => std::is_x86_feature_detected!("avx512vbmi"),
        Feat::Avx512Bf16 => std::is_x86_feature_detected!("avx512bf16"),
        Feat::Avx512Vnni => std::is_x86_feature_detected!("avx512vnni"),
        // AMX detection is not stable in Rust 1.100: an AMX processor gets the best AVX-512 module instead of `sapphirerapids`
        // (Linux only), which it also runs.
        Feat::AmxTile | Feat::AmxInt8 => false,
    }
}

#[cfg(not(target_arch = "x86_64"))]
pub fn host_has(_: Feat) -> bool {
    false
}

/// The CPU module variant this machine needs, `None` on a platform the runtime does not ship for.
pub fn host_cpu_variant() -> Option<&'static str> {
    select_variant(&cpu_variants(), host_has)
}

/// The file name of CPU module `variant` (`ggml-cpu-haswell.dll` on Windows, `libggml-cpu-haswell.so` on Linux/macOS).
fn cpu_module_file_for(variant: &str, is_windows: bool) -> String {
    if is_windows {
        format!("ggml-cpu-{variant}.dll")
    } else {
        // ggml builds backend modules as CMake MODULEs, which are `.so` on both Linux and macOS.
        format!("libggml-cpu-{variant}.so")
    }
}

/// The file name of CPU module `variant` (`ggml-cpu-haswell.dll`, `libggml-cpu-haswell.so`).
pub fn cpu_module_file(variant: &str) -> String {
    cpu_module_file_for(variant, cfg!(windows))
}

/// The runtime library (`footnote_gguf.dll`), the file the receipt's `sha256` and `path` describe.
pub fn runtime_library_file() -> String {
    abi::library_name()
}

/// The llama.cpp libraries beside it, in load order.
pub fn runtime_dependency_files() -> Vec<String> {
    abi::dependency_names()
}

/// The runtime's folder: `<plugins dir>/gguf-runtime/` (honoring `FOOTNOTE_PLUGINS_DIR` / `FOOTNOTE_RUNTIME_DIR`).
pub fn runtime_dir(state: &Path) -> PathBuf {
    footnote_core::state::plugins_dir(state).join(RUNTIME_PLUGIN_ID)
}

/// The runtime's install receipt.
pub fn runtime_receipt_path(state: &Path) -> PathBuf {
    runtime_dir(state).join("installed.json")
}

/// An engine that runs on across a plugin update (an agent session serving in-process) still has its old version (#1087).
const RESTART_HINT: &str =
    "if the plugin was just updated, restart this agent session to pick up the updated plugin";

// --- Verify before load ------------------------------------------------------------------------------------------------------

/// The verified runtime: its folder and its libraries, in load order (the CPU module last; ggml loads it itself). A
/// standalone provider is its library alone, with an empty `cpu_module`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedRuntime {
    pub dir: PathBuf,
    pub load_order: Vec<PathBuf>,
    pub cpu_module: String,
    pub version: String,
}

/// Check the receipt against this engine and every file against the receipt, without loading or writing anything: the company
/// policy, plugin id, ABI, engine version, platform; exactly the runtime library, its three llama.cpp libraries and one CPU module
/// this processor runs (a standalone provider: the runtime library alone); each file's SHA-256; and no other library in the
/// folder (ggml would load it as a backend).
pub fn verify_runtime(state: &Path) -> Result<VerifiedRuntime> {
    verify_runtime_for(state, env!("CARGO_PKG_VERSION"), host_has)
}

fn check_runtime_policy_at(policy_file: Option<PathBuf>) -> Result<()> {
    footnote_core::plugin_verify::check_plugin_policy_at(policy_file, RUNTIME_PLUGIN_ID)
        .map_err(|e| anyhow!("plugin {RUNTIME_PLUGIN_ID} is refused: {e}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RuntimeStamp {
    len: u64,
    modified: std::time::SystemTime,
    device: u64,
    file: u64,
}

#[cfg(any(unix, windows))]
fn runtime_stamp(path: &Path) -> Result<RuntimeStamp> {
    footnote_core::no_links(path)?;
    let file = footnote_core::state::open_regular_read(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "{} is not a regular file", path.display());
    #[cfg(unix)]
    let (device, index) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(windows)]
    let (device, index) = {
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        struct FileInfo {
            attributes: u32,
            creation_time: [u32; 2],
            access_time: [u32; 2],
            write_time: [u32; 2],
            volume: u32,
            size_high: u32,
            size_low: u32,
            links: u32,
            index_high: u32,
            index_low: u32,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetFileInformationByHandle(
                handle: *mut std::ffi::c_void,
                info: *mut FileInfo,
            ) -> i32;
        }
        let mut info = std::mem::MaybeUninit::<FileInfo>::uninit();
        // SAFETY: the file handle is live and points to writable FileInfo storage.
        ensure!(
            unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } != 0,
            "cannot identify {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        // SAFETY: the successful call initialized all fields.
        let info = unsafe { info.assume_init() };
        (
            u64::from(info.volume),
            (u64::from(info.index_high) << 32) | u64::from(info.index_low),
        )
    };
    Ok(RuntimeStamp {
        len: meta.len(),
        modified: meta.modified()?,
        device,
        file: index,
    })
}

#[cfg(not(any(unix, windows)))]
fn runtime_stamp(_path: &Path) -> Result<RuntimeStamp> {
    bail!("runtime verification caching is unsupported on this platform")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RuntimeVerifyKey {
    dir: PathBuf,
    engine: String,
    cpu: Vec<bool>,
    receipt: RuntimeStamp,
    receipt_json: serde_json::Value,
    entries: Vec<std::ffi::OsString>,
    files: Vec<(String, RuntimeStamp)>,
}

/// The last verified runtime, so an unchanged one is not hashed again.
type VerifyCache = Mutex<Option<RuntimeVerifyKey>>;

static VERIFIED_RUNTIME: VerifyCache = Mutex::new(None);

#[cfg(test)]
thread_local! {
    static VERIFY_HASHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn verify_runtime_for(
    state: &Path,
    engine: &str,
    has: impl Fn(Feat) -> bool,
) -> Result<VerifiedRuntime> {
    verify_runtime_cached(&VERIFIED_RUNTIME, state, engine, has)
}

fn verify_runtime_cached(
    cache: &VerifyCache,
    state: &Path,
    engine: &str,
    has: impl Fn(Feat) -> bool,
) -> Result<VerifiedRuntime> {
    let id = RUNTIME_PLUGIN_ID;
    check_runtime_policy_at(footnote_core::config::policy_path())?;
    let receipt = footnote_core::plugin_verify::read_receipt(state, id).with_context(|| {
        format!(
            "the GGUF runtime is not installed or its receipt is invalid; `footnote plugins install {id} --yes` installs it"
        )
    })?;
    footnote_core::plugin_verify::validate_receipt_fields(
        &receipt,
        id,
        RUNTIME_ABI_VERSION,
        engine,
        crate::device::current_platform(),
    )
    .with_context(|| {
        let restart = if receipt.version == engine {
            String::new()
        } else {
            format!("; {RESTART_HINT}")
        };
        format!(
            "plugin {id} failed receipt verification; run `footnote plugins upgrade --yes`{restart}"
        )
    })?;
    let r = &receipt.raw;

    // Every file the receipt records: the runtime library (`sha256`) and the companions (`files`).
    let library = runtime_library_file();
    let mut recorded: Vec<(String, String)> = vec![(library.clone(), receipt.sha256.clone())];
    for f in r["files"].as_array().into_iter().flatten() {
        let name = f["name"]
            .as_str()
            .with_context(|| format!("the install receipt of {id} lists a file without a name"))?;
        let sha = f["sha256"].as_str().with_context(|| {
            format!("the install receipt of {id} lists {name} without a SHA-256")
        })?;
        ensure!(
            !recorded.iter().any(|(n, _)| n == name),
            "the install receipt of {id} lists {name} twice"
        );
        recorded.push((name.to_string(), sha.to_string()));
    }
    // A selected provider that records no other file is one self-contained library: it has no llama.cpp files to require.
    let standalone = r["provider"]
        .as_str()
        .is_some_and(|p| !p.is_empty() && p != id)
        && r["files"].as_array().is_some_and(Vec::is_empty);
    let (deps, cpu_name) = if standalone {
        (Vec::new(), String::new())
    } else {
        let deps = runtime_dependency_files();
        let cpu: Vec<&str> = recorded
            .iter()
            .map(|(n, _)| n.as_str())
            .filter(|n| !deps.iter().any(|d| d == n) && *n != library)
            .collect();
        let [cpu_name] = cpu[..] else {
            bail!(
                "plugin {id} must hold exactly one CPU module, its receipt lists {}; reinstall it",
                cpu.len()
            );
        };
        let variant = cpu_variants()
            .into_iter()
            .find(|v| cpu_module_file(v) == cpu_name)
            .with_context(|| format!("plugin {id} lists an unknown CPU module {cpu_name}"))?;
        ensure!(
            select_variant(&[variant], &has).is_some(),
            "plugin {id} holds the {variant} CPU module, which this processor does not run; reinstall it (`footnote plugins remove {id}`, then install it again)"
        );
        for dep in &deps {
            ensure!(
                recorded.iter().any(|(n, _)| n == dep),
                "plugin {id} is missing {dep} in its receipt; reinstall it"
            );
        }
        let cpu_name = cpu_name.to_string();
        (deps, cpu_name)
    };

    let dir = std::path::absolute(runtime_dir(state))?;
    footnote_core::no_links(&dir)?;
    // A library the receipt does not list would be loaded by ggml's module scan: refuse the folder.
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        footnote_core::no_links(&entry.path())?;
        let entry_name = entry.file_name();
        let name = entry_name.to_string_lossy().into_owned();
        entries.push(entry_name);
        if footnote_core::plugin_verify::is_host_shared_lib_name(&name) {
            ensure!(
                recorded.iter().any(|(n, _)| *n == name),
                "plugin {id} folder {} holds {name}, which its receipt does not list; not loading it",
                dir.display()
            );
        }
    }
    entries.sort();
    let receipt_path = runtime_receipt_path(state);
    let receipt_stamp = runtime_stamp(&receipt_path)?;
    ensure!(
        (receipt_stamp.len, Some(receipt_stamp.modified)) == receipt.stamp,
        "plugin {id} receipt changed during verification"
    );
    let mut files = Vec::with_capacity(recorded.len());
    for (name, sha) in &recorded {
        ensure!(
            footnote_core::plugin_verify::is_valid_sha256(&sha.to_ascii_lowercase()),
            "the install receipt of {id} has an unreadable SHA-256 for {name}"
        );
        let path = dir.join(name);
        let stamp = runtime_stamp(&path)
            .with_context(|| format!("plugin {id} is missing its file {}", path.display()))?;
        files.push((name.clone(), stamp));
    }
    let cpu_features = [
        Feat::Fma,
        Feat::F16c,
        Feat::Sse42,
        Feat::Bmi2,
        Feat::Avx,
        Feat::Avx2,
        Feat::AvxVnni,
        Feat::Avx512,
        Feat::Avx512Vbmi,
        Feat::Avx512Bf16,
        Feat::Avx512Vnni,
        Feat::AmxTile,
        Feat::AmxInt8,
    ];
    let key = RuntimeVerifyKey {
        dir: dir.canonicalize()?,
        engine: engine.to_owned(),
        cpu: cpu_features.into_iter().map(&has).collect(),
        receipt: receipt_stamp,
        receipt_json: receipt.raw.clone(),
        entries,
        files,
    };
    let hit = cache.lock().unwrap_or_else(|e| e.into_inner()).as_ref() == Some(&key);
    if !hit {
        for (name, sha) in &recorded {
            let path = dir.join(name);
            #[cfg(test)]
            VERIFY_HASHES.with(|n| n.set(n.get() + 1));
            footnote_core::plugin_verify::verify_file_sha256(&path, &sha.to_ascii_lowercase())
                .map_err(|e| {
                    anyhow!(
                        "plugin {id} verification failed for {}: {e:#}; reinstall it",
                        path.display()
                    )
                })?;
        }
        ensure!(
            runtime_stamp(&receipt_path)? == key.receipt,
            "plugin {id} receipt changed during verification"
        );
        for (name, stamp) in &key.files {
            ensure!(
                runtime_stamp(&dir.join(name))? == *stamp,
                "plugin {id} file {name} changed during verification"
            );
        }
        *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(key);
    }
    let mut load_order: Vec<PathBuf> = deps.iter().map(|d| dir.join(d)).collect();
    load_order.push(dir.join(&library));
    Ok(VerifiedRuntime {
        dir,
        load_order,
        cpu_module: cpu_name,
        version: receipt.version,
    })
}

// --- Load -------------------------------------------------------------------------------------------------------------------

/// The runtime's functions, resolved once. The libraries stay loaded for the life of the process.
struct Runtime {
    dir: PathBuf,
    init: abi::InitFn,
    init_ex: Option<abi::InitExFn>,
    string_free: abi::StringFreeFn,
    devices: abi::DevicesFn,
    inspect: abi::InspectFn,
    load: abi::LoadFn,
    embed: abi::EmbedFn,
    rank: abi::RankFn,
    free: abi::FreeFn,
    vulkan_tried: std::sync::atomic::AtomicBool,
    #[cfg(all(windows, feature = "gpu-module"))]
    register_rocm: Option<abi::RegisterRocmFn>,
    #[cfg(all(windows, feature = "gpu-module"))]
    rocm: std::sync::OnceLock<std::result::Result<rocm::Bundle, String>>,
}

/// The loaded runtime. Only success is kept: a process that started before the runtime was installed finds it at the next use.
static RUNTIME: Mutex<Option<&'static Runtime>> = Mutex::new(None);

fn runtime() -> Result<&'static Runtime> {
    runtime_with(crate::device::gpu_allowed())
}

fn ensure_vulkan_initialized(
    rt: &Runtime,
    allow_vulkan: bool,
    find_gpu: impl FnOnce() -> Option<PathBuf>,
) -> Result<()> {
    use std::sync::atomic::Ordering;
    if allow_vulkan
        && !rt.vulkan_tried.load(Ordering::Acquire)
        && let Some(vk) = find_gpu()
    {
        let dir = c_path(&rt.dir)?;
        let vk_c = c_path(&vk)?;
        rt.initialize(&dir, Some(&vk_c))?;
        rt.vulkan_tried.store(true, Ordering::Release);
    }
    Ok(())
}

fn runtime_with(allow_vulkan: bool) -> Result<&'static Runtime> {
    // Re-check policy on every call, including post-load, so a newly added forbid rule applies immediately (#685).
    check_runtime_policy_at(footnote_core::config::policy_path())?;
    let mut slot = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rt) = *slot {
        ensure_vulkan_initialized(rt, allow_vulkan, crate::device::gpu_backend)?;
        return Ok(rt);
    }
    let state = footnote_core::state::state_dir()?;
    let verified = verify_runtime(&state).context("the GGUF runtime cannot be used")?;
    let rt: &'static Runtime = Box::leak(Box::new(open(&verified, allow_vulkan)?));
    *slot = Some(rt);
    Ok(rt)
}

/// Parse the runtime's `engine_version()` C string, rejecting a null pointer (#685).
///
/// # Safety
/// `raw` is either null or a valid NUL-terminated C string.
unsafe fn parse_engine_version(raw: *const c_char) -> Result<String> {
    ensure!(
        !raw.is_null(),
        "the GGUF runtime returned a null engine version"
    );
    // SAFETY: `raw` was checked non-null and the caller guarantees NUL-termination.
    Ok(unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned())
}

/// RAII guard that unloads opened library handles in reverse order if `open()` fails (#685).
struct LoadedLibs(Vec<sys::Lib>);

impl LoadedLibs {
    fn commit(mut self) {
        self.0.clear();
    }
}

impl Drop for LoadedLibs {
    fn drop(&mut self) {
        for lib in self.0.drain(..).rev() {
            sys::unload(lib);
        }
    }
}

/// Load the verified libraries, check the runtime's ABI and engine version, then initialize it with its own folder for the CPU
/// module and, when `allow_vulkan` is true, the verified Vulkan module.
fn open(v: &VerifiedRuntime, allow_vulkan: bool) -> Result<Runtime> {
    let mut loaded = LoadedLibs(Vec::with_capacity(v.load_order.len()));
    for path in &v.load_order {
        let handle = sys::load(path)
            .with_context(|| format!("the GGUF runtime library {} did not load", path.display()))?;
        loaded.0.push(handle);
    }
    let lib = *loaded.0.last().context("the GGUF runtime has no library")?;
    // SAFETY: each symbol is looked up by its NUL-terminated name in abi.rs and has the signature abi.rs gives it; on success,
    // `loaded.commit()` keeps the libraries loaded for the life of the process.
    let rt = unsafe {
        let abi_version = std::mem::transmute::<*const c_void, abi::AbiVersionFn>(sys::symbol(
            lib,
            abi::SYM_ABI_VERSION,
        )?);
        let got = abi_version();
        ensure!(
            got == RUNTIME_ABI_VERSION,
            "the GGUF runtime has ABI {got}; this engine needs ABI {RUNTIME_ABI_VERSION}; run `footnote plugins upgrade --yes`"
        );
        let engine_version = std::mem::transmute::<*const c_void, abi::EngineVersionFn>(
            sys::symbol(lib, abi::SYM_ENGINE_VERSION)?,
        );
        let built_for = parse_engine_version(engine_version())?;
        ensure!(
            built_for == env!("CARGO_PKG_VERSION"),
            "the GGUF runtime was built for engine {built_for}, not {}; run `footnote plugins upgrade --yes`; {RESTART_HINT}",
            env!("CARGO_PKG_VERSION")
        );
        let init =
            std::mem::transmute::<*const c_void, abi::InitFn>(sys::symbol(lib, abi::SYM_INIT)?);
        let init_ex = sys::symbol(lib, abi::SYM_INIT_EX)
            .ok()
            .map(|symbol| std::mem::transmute::<*const c_void, abi::InitExFn>(symbol));
        let vulkan = if allow_vulkan {
            crate::device::gpu_backend()
                .map(|p| c_path(&p))
                .transpose()?
        } else {
            None
        };
        let rt = Runtime {
            dir: v.dir.clone(),
            init,
            init_ex,
            string_free: std::mem::transmute::<*const c_void, abi::StringFreeFn>(sys::symbol(
                lib,
                abi::SYM_STRING_FREE,
            )?),
            devices: std::mem::transmute::<*const c_void, abi::DevicesFn>(sys::symbol(
                lib,
                abi::SYM_DEVICES,
            )?),
            inspect: std::mem::transmute::<*const c_void, abi::InspectFn>(sys::symbol(
                lib,
                abi::SYM_INSPECT,
            )?),
            load: std::mem::transmute::<*const c_void, abi::LoadFn>(sys::symbol(
                lib,
                abi::SYM_LOAD,
            )?),
            embed: std::mem::transmute::<*const c_void, abi::EmbedFn>(sys::symbol(
                lib,
                abi::SYM_EMBED,
            )?),
            rank: std::mem::transmute::<*const c_void, abi::RankFn>(sys::symbol(
                lib,
                abi::SYM_RANK,
            )?),
            free: std::mem::transmute::<*const c_void, abi::FreeFn>(sys::symbol(
                lib,
                abi::SYM_FREE,
            )?),
            vulkan_tried: std::sync::atomic::AtomicBool::new(vulkan.is_some()),
            #[cfg(all(windows, feature = "gpu-module"))]
            register_rocm: sys::symbol(lib, abi::SYM_REGISTER_ROCM)
                .ok()
                .map(|symbol| std::mem::transmute::<*const c_void, abi::RegisterRocmFn>(symbol)),
            #[cfg(all(windows, feature = "gpu-module"))]
            rocm: std::sync::OnceLock::new(),
        };
        rt.initialize(&c_path(&v.dir)?, vulkan.as_deref())?;
        rt
    };
    loaded.commit();
    Ok(rt)
}

/// 32 bytes of OS entropy for one handshake.
fn handshake_nonce() -> Result<[u8; 32]> {
    let mut nonce = [0; 32];
    let hex = footnote_core::state::random_hex(nonce.len())?;
    for (byte, pair) in nonce.iter_mut().zip(hex.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
    }
    Ok(nonce)
}

fn c_path(p: &Path) -> Result<CString> {
    CString::new(p.to_str().context("path is not UTF-8")?).context("path holds a NUL")
}

impl Runtime {
    /// Initialize the runtime, with the host handshake when it exports `footnote_gguf_init_ex`.
    fn initialize(&self, dir: &CStr, vulkan: Option<&CStr>) -> Result<()> {
        let vulkan = vulkan.map_or(std::ptr::null(), CStr::as_ptr);
        let mut err = std::ptr::null_mut();
        let code = if let Some(init_ex) = self.init_ex {
            let nonce = handshake_nonce()?;
            let version = env!("CARGO_PKG_VERSION");
            let handshake = abi::FootnoteHostHandshake {
                version: abi::HANDSHAKE_VERSION,
                flags: 0,
                host_id: abi::HANDSHAKE_HOST_ID.as_ptr(),
                host_id_len: abi::HANDSHAKE_HOST_ID.len(),
                host_version: version.as_ptr(),
                host_version_len: version.len(),
                nonce: nonce.as_ptr(),
                nonce_len: nonce.len(),
            };
            // SAFETY: NUL-terminated paths, a handshake whose slices outlive the call, and a valid err out-pointer.
            unsafe { init_ex(dir.as_ptr(), vulkan, 0, &handshake, &mut err) }
        } else {
            // SAFETY: valid NUL-terminated paths and err out-pointer per the ABI.
            unsafe { (self.init)(dir.as_ptr(), vulkan, 0, &mut err) }
        };
        self.check(code, err)
    }

    /// `Ok` for `abi::OK`, otherwise the runtime's message (released here).
    fn check(&self, code: std::ffi::c_int, err: *mut c_char) -> Result<()> {
        if code == abi::OK {
            return Ok(());
        }
        Err(anyhow!(
            self.take(err)
                .unwrap_or_else(|| "the GGUF runtime failed".into())
        ))
    }

    /// Copy and release a string the runtime returned.
    fn take(&self, s: *mut c_char) -> Option<String> {
        if s.is_null() {
            return None;
        }
        // SAFETY: a NUL-terminated string the runtime returned and has not released.
        let text = unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned();
        // SAFETY: released once, by the runtime that allocated it.
        unsafe { (self.string_free)(s) };
        Some(text)
    }

    /// A JSON result.
    fn json(
        &self,
        call: impl FnOnce(*mut *mut c_char, *mut *mut c_char) -> std::ffi::c_int,
    ) -> Result<serde_json::Value> {
        let (mut out, mut err) = (std::ptr::null_mut(), std::ptr::null_mut());
        let code = call(&mut out, &mut err);
        let text = self.take(out);
        self.check(code, err)?;
        serde_json::from_str(&text.context("the GGUF runtime returned nothing")?)
            .context("the GGUF runtime returned invalid JSON")
    }
}

#[cfg(windows)]
mod sys {
    use anyhow::{Result, bail};
    use std::ffi::c_void;
    use std::path::Path;

    pub type Lib = *mut c_void;

    /// Load one verified library by full path. Its imports come from its own folder (the runtime's), then the application folder
    /// (the VC++ runtime) and System32; a missing import shows no error dialog.
    pub fn load(path: &Path) -> Result<Lib> {
        use windows_sys::Win32::System::LibraryLoader::{
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        };
        load_scoped(
            path,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                | LOAD_LIBRARY_SEARCH_APPLICATION_DIR
                | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }

    pub fn load_scoped(path: &Path, search: u32) -> Result<Lib> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::Diagnostics::Debug::{
            GetThreadErrorMode, SEM_FAILCRITICALERRORS, SetThreadErrorMode,
        };
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryExW;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if !path.is_absolute() || wide.contains(&0) {
            bail!("not an absolute path");
        }
        wide.push(0);
        // SAFETY: a NUL-terminated absolute UTF-16 path and documented flags; the thread error mode is restored.
        let module = unsafe {
            let mode = GetThreadErrorMode();
            let quiet =
                SetThreadErrorMode(mode | SEM_FAILCRITICALERRORS, std::ptr::null_mut()) != 0;
            let module = LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), search);
            if quiet {
                SetThreadErrorMode(mode, std::ptr::null_mut());
            }
            module
        };
        if module.is_null() {
            bail!("{}", std::io::Error::last_os_error());
        }
        Ok(module)
    }

    #[cfg(feature = "gpu-module")]
    pub fn module_already_loaded(name: &str) -> bool {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: NUL-terminated UTF-16 DLL basename; GetModuleHandleW does not acquire a reference.
        !unsafe { GetModuleHandleW(wide.as_ptr()) }.is_null()
    }

    pub fn symbol(lib: Lib, name: &[u8]) -> Result<*const c_void> {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
        // SAFETY: a live module handle and a NUL-terminated export name.
        match unsafe { GetProcAddress(lib, name.as_ptr()) } {
            Some(f) => Ok(f as *const c_void),
            None => bail!(
                "the GGUF runtime does not export {}",
                String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name))
            ),
        }
    }

    pub fn unload(lib: Lib) {
        use windows_sys::Win32::Foundation::FreeLibrary;
        if !lib.is_null() {
            // SAFETY: `lib` is a live module handle returned by `LoadLibraryExW`.
            unsafe {
                FreeLibrary(lib);
            }
        }
    }
}

#[cfg(unix)]
mod sys {
    use anyhow::{Result, bail};
    use std::ffi::{CStr, CString, c_void};
    use std::path::Path;

    pub type Lib = *mut c_void;

    /// Load one verified library by full path. A library it needs that was loaded before (by its SONAME) is reused.
    pub fn load(path: &Path) -> Result<Lib> {
        use std::os::unix::ffi::OsStrExt;
        if !path.is_absolute() {
            bail!("not an absolute path");
        }
        let c = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: a NUL-terminated absolute path.
        let lib = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            // SAFETY: dlerror returns null or a NUL-terminated message.
            let why = unsafe { libc::dlerror() };
            let why = if why.is_null() {
                "unknown error".into()
            } else {
                // SAFETY: non-null, NUL-terminated.
                unsafe { CStr::from_ptr(why) }
                    .to_string_lossy()
                    .into_owned()
            };
            bail!("{why}");
        }
        Ok(lib)
    }

    pub fn symbol(lib: Lib, name: &[u8]) -> Result<*const c_void> {
        // SAFETY: a live handle and a NUL-terminated name.
        let f = unsafe { libc::dlsym(lib, name.as_ptr().cast()) };
        if f.is_null() {
            bail!(
                "the GGUF runtime does not export {}",
                String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name))
            );
        }
        Ok(f.cast_const())
    }

    pub fn unload(lib: Lib) {
        if !lib.is_null() {
            // SAFETY: `lib` is a live handle returned by `dlopen`.
            unsafe {
                libc::dlclose(lib);
            }
        }
    }
}

// --- The model API -----------------------------------------------------------------------------------------------------------

#[cfg(all(windows, feature = "gpu-module"))]
pub(crate) fn rocm_available(state: &Path) -> bool {
    rocm::available(state)
}

#[cfg(all(windows, feature = "gpu-module"))]
fn register_rocm(rt: &Runtime, state: &Path) -> Result<rocm::Bundle> {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    let register = rt
        .register_rocm
        .context("the GGUF runtime has no ROCm support")?;
    let bundle = rocm::verify(state)?;
    for name in rocm::DEPENDENCIES.iter().copied().chain([rocm::MODULE]) {
        ensure!(
            !sys::module_already_loaded(name),
            "a DLL named {name} is already loaded"
        );
    }
    let mut loaded = LoadedLibs(Vec::with_capacity(rocm::DEPENDENCIES.len()));
    for name in rocm::DEPENDENCIES {
        let handle = sys::load_scoped(
            &bundle.dir.join(name),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
        .with_context(|| format!("could not preload ROCm dependency {name}"))?;
        loaded.0.push(handle);
    }
    let module = c_path(&bundle.dir.join(rocm::MODULE))?;
    let mut err = std::ptr::null_mut();
    // SAFETY: the module and its dependency bundle are verified and the path is absolute and NUL-terminated.
    let code = unsafe { register(module.as_ptr(), &mut err) };
    rt.check(code, err)?;
    loaded.commit();
    Ok(bundle)
}

/// The devices llama.cpp found, as plain data for `device::pick`. Creates the Vulkan instance on first use in a process that
/// allowed it (`device::allow_gpu_for_bulk`); otherwise the list holds the CPU only.
pub fn gpu_candidates() -> Result<Vec<crate::device::Candidate>> {
    let allowed = crate::device::gpu_allowed();
    let rt = runtime_with(allowed)?;
    #[cfg(all(windows, feature = "gpu-module"))]
    if allowed
        && crate::device::rocm_requested()
        && let Ok(state) = footnote_core::state::state_dir()
        && rocm::available(&state)
    {
        rt.rocm.get_or_init(|| {
            register_rocm(rt, &state).map_err(|why| {
                eprintln!("footnote: ROCm embedding unavailable ({why:#}); trying Vulkan");
                format!("{why:#}")
            })
        });
    }
    list_gpu_candidates(rt)
}

/// Probe GPU candidates without mutating the process-wide `BULK` flag (used by `device::describe`).
pub(crate) fn probe_gpu_candidates() -> Result<Vec<crate::device::Candidate>> {
    gpu_candidates_with(true)
}

fn gpu_candidates_with(allow_vulkan: bool) -> Result<Vec<crate::device::Candidate>> {
    list_gpu_candidates(runtime_with(allow_vulkan)?)
}

fn list_gpu_candidates(rt: &Runtime) -> Result<Vec<crate::device::Candidate>> {
    // SAFETY: valid out-pointers per the ABI.
    let rows = rt.json(|out, err| unsafe { (rt.devices)(out, err) })?;
    rows.as_array()
        .context("the GGUF runtime's device list is not a list")?
        .iter()
        .map(|d| {
            Ok(crate::device::Candidate {
                index: usize::try_from(d["index"].as_u64().context("device index")?)?,
                name: d["name"].as_str().unwrap_or_default().to_string(),
                backend: d["backend"].as_str().unwrap_or_default().to_string(),
                discrete: d["discrete"].as_bool().unwrap_or(false),
                memory_free: d["memory_free"].as_u64().unwrap_or(0),
            })
        })
        .collect()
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
    let rt = runtime()?;
    let p = c_path(path)?;
    // SAFETY: a NUL-terminated path and valid out-pointers per the ABI.
    let v = rt.json(|out, err| unsafe { (rt.inspect)(p.as_ptr(), out, err) })?;
    Ok(GgufInfo {
        name: v["name"].as_str().unwrap_or_default().to_string(),
        pooling: v["pooling"].as_str().context("pooling")?.to_string(),
        dimension: usize::try_from(v["dimension"].as_u64().context("embedding width")?)?,
        context: usize::try_from(v["context"].as_u64().unwrap_or(512))?,
    })
}

/// A loaded GGUF model and its context, owned by the runtime and released on drop. A resident daemon drops encoders after
/// `idle_seconds` unused (#515), which frees the weights (#517).
pub struct Gguf {
    handle: NonNull<c_void>,
    rt: &'static Runtime,
    dimension: usize,
}

// SAFETY: the handle is owned by this value alone and used through `&mut self`, one thread at a time; llama.cpp's model is Send
// and its context is Send.
unsafe impl Send for Gguf {}

impl Drop for Gguf {
    fn drop(&mut self) {
        // SAFETY: a live handle from `footnote_gguf_load`, released once.
        unsafe { (self.rt.free)(self.handle.as_ptr()) };
    }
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
        let rt = runtime()?;
        let (p, pool) = (c_path(path)?, CString::new(pooling)?);
        let gpu = match place {
            Place::Cpu => -1,
            Place::Gpu(i) => i64::try_from(i).context("device index")?,
        };
        let (mut handle, mut dimension, mut err) =
            (std::ptr::null_mut(), 0usize, std::ptr::null_mut());
        // SAFETY: NUL-terminated strings and valid out-pointers per the ABI.
        let code = unsafe {
            (rt.load)(
                p.as_ptr(),
                pool.as_ptr(),
                max_len,
                tuning.threads,
                tuning.seqs,
                gpu,
                &mut handle,
                &mut dimension,
                &mut err,
            )
        };
        rt.check(code, err)?;
        let handle = NonNull::new(handle).context("the GGUF runtime returned no model")?;
        Ok(Self {
            handle,
            rt,
            dimension,
        })
    }

    /// Load a cross-encoder GGUF model with `pooling = "rank"`. The file must already be verified by the caller.
    /// Passing `Place::Gpu(_)` initializes the verified Vulkan backend if present and allowed.
    pub fn load_rank_placed(
        path: &Path,
        max_len: usize,
        tuning: Tuning,
        place: Place,
    ) -> Result<Self> {
        validate_tuning(tuning)?;
        let rt = runtime_with(matches!(place, Place::Gpu(_)))?;
        let (p, pool) = (c_path(path)?, CString::new("rank")?);
        let gpu = match place {
            Place::Cpu => -1,
            Place::Gpu(i) => i64::try_from(i).context("device index")?,
        };
        let (mut handle, mut dimension, mut err) =
            (std::ptr::null_mut(), 0usize, std::ptr::null_mut());
        // SAFETY: NUL-terminated strings and valid out-pointers per the ABI.
        let code = unsafe {
            (rt.load)(
                p.as_ptr(),
                pool.as_ptr(),
                max_len,
                tuning.threads,
                tuning.seqs,
                gpu,
                &mut handle,
                &mut dimension,
                &mut err,
            )
        };
        rt.check(code, err)?;
        let handle = NonNull::new(handle).context("the GGUF runtime returned no model")?;
        ensure!(
            dimension == 1,
            "expected cross-encoder output dimension 1, got {dimension}"
        );
        Ok(Self {
            handle,
            rt,
            dimension,
        })
    }

    /// Score `(query, doc)` pairs with a loaded `pooling = "rank"` cross-encoder.
    /// Returns raw finite logits and truncation flags (`1` if truncated at `max_len`).
    pub fn rank_many(&mut self, query: &str, docs: &[&str]) -> Result<(Vec<f32>, Vec<u8>)> {
        let n = docs.len();
        if n == 0 {
            return Ok((Vec::new(), Vec::new()));
        }
        // Re-check policy on every inference so a `forbid` rule added after load stops it at once (#722).
        check_runtime_policy_at(footnote_core::config::policy_path())?;
        let ptrs: Vec<*const u8> = docs.iter().map(|d| d.as_ptr()).collect();
        let lens: Vec<usize> = docs.iter().map(|d| d.len()).collect();
        let mut scores = vec![0f32; n];
        let mut cut = vec![0u8; n];
        let mut err = std::ptr::null_mut();
        // SAFETY: `query` and `n` doc slices outlive the call, output buffers hold `n` elements and are distinct,
        // and `self.handle` is accessed exclusively through `&mut self`.
        let code = unsafe {
            (self.rt.rank)(
                self.handle.as_ptr(),
                query.as_ptr(),
                query.len(),
                ptrs.as_ptr(),
                lens.as_ptr(),
                n,
                scores.as_mut_ptr(),
                cut.as_mut_ptr(),
                &mut err,
            )
        };
        self.rt.check(code, err)?;
        ensure!(
            scores.iter().all(|s| s.is_finite()),
            "the GGUF runtime returned a non-finite ranking logit"
        );
        Ok((scores, cut))
    }

    /// Width reported by the runtime for this handle.
    pub fn dimension(&self) -> usize {
        self.dimension
    }

    /// Embed the already-prefixed texts into a single row-major buffer.
    pub fn embed_many_into_vectors<S: AsRef<str>>(
        &mut self,
        texts: &[S],
    ) -> Result<crate::encoder::Encoded> {
        let n = texts.len();
        let dim = self.dimension;
        if n == 0 {
            return crate::encoder::Encoded::from_flat(dim, 0, Vec::new(), &[]);
        }
        // A loaded CPU or GPU model is not a licence: a `forbid` rule added after load stops it at once (#722).
        check_runtime_policy_at(footnote_core::config::policy_path())?;
        let ptrs: Vec<*const u8> = texts.iter().map(|t| t.as_ref().as_ptr()).collect();
        let lens: Vec<usize> = texts.iter().map(|t| t.as_ref().len()).collect();
        let mut vectors = vec![0f32; n.checked_mul(dim).context("embedding output size")?];
        let mut cut = vec![0u8; n];
        let mut err = std::ptr::null_mut();
        // SAFETY: `n` text pointers and lengths that outlive the call, room for `n * dimension` values and `n` flags, and a live
        // handle used through `&mut self`.
        let code = unsafe {
            (self.rt.embed)(
                self.handle.as_ptr(),
                ptrs.as_ptr(),
                lens.as_ptr(),
                n,
                vectors.as_mut_ptr(),
                cut.as_mut_ptr(),
                &mut err,
            )
        };
        self.rt.check(code, err)?;
        crate::encoder::Encoded::from_flat(dim, n, vectors, &cut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use footnote_core::plugin_verify::is_shared_lib_name;

    fn all(f: &[Feat]) -> impl Fn(Feat) -> bool + '_ {
        move |x| f.contains(&x)
    }

    #[test]
    fn the_cpu_module_is_the_one_ggml_would_pick() {
        use Feat::{Avx, Avx2, Avx512, Avx512Vbmi, Avx512Vnni, AvxVnni, Bmi2, F16c, Fma, Sse42};
        let windows = [
            "x64",
            "sse42",
            "sandybridge",
            "haswell",
            "skylakex",
            "cannonlake",
            "cascadelake",
            "icelake",
            "alderlake",
        ];
        let haswell = [Sse42, Avx, F16c, Fma, Avx2, Bmi2];
        assert_eq!(select_variant(&windows, all(&[])), Some("x64"));
        assert_eq!(select_variant(&windows, all(&[Sse42])), Some("sse42"));
        assert_eq!(
            select_variant(&windows, all(&[Sse42, Avx])),
            Some("sandybridge")
        );
        // F16C alone does not reach haswell, and ivybridge is not in an MSVC build.
        assert_eq!(
            select_variant(&windows, all(&[Sse42, Avx, F16c])),
            Some("sandybridge")
        );
        assert_eq!(select_variant(&windows, all(&haswell)), Some("haswell"));
        let alder = [Sse42, Avx, F16c, Fma, Avx2, Bmi2, AvxVnni];
        assert_eq!(select_variant(&windows, all(&alder)), Some("alderlake"));
        let ice = [
            Sse42, Avx, F16c, Fma, Avx2, Bmi2, Avx512, Avx512Vbmi, Avx512Vnni,
        ];
        assert_eq!(select_variant(&windows, all(&ice)), Some("icelake"));
        let cascade = [Sse42, Avx, F16c, Fma, Avx2, Bmi2, Avx512, Avx512Vnni];
        assert_eq!(select_variant(&windows, all(&cascade)), Some("cascadelake"));
        // Only what was built can be chosen.
        assert_eq!(select_variant(&["x64", "sse42"], all(&ice)), Some("sse42"));
        assert_eq!(select_variant(&[], all(&ice)), None);
    }

    #[test]
    fn this_platform_names_its_cpu_modules() {
        let v = cpu_variants();
        if cfg!(all(target_arch = "x86_64", target_env = "msvc")) {
            assert_eq!(v.len(), 9, "{v:?}");
        }
        if cfg!(target_arch = "x86_64") {
            // Every x86-64 processor runs at least the baseline module.
            assert!(host_cpu_variant().is_some());
            assert!(cpu_module_file("haswell").contains("ggml-cpu-haswell"));
        }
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

    /// Write a fake runtime (bytes, not libraries) and its receipt into `state`, as `footnote plugins install` would, after
    /// `edit` changes the receipt.
    fn fake_install(
        state: &Path,
        version: &str,
        variant: &str,
        edit: impl FnOnce(&mut serde_json::Value),
    ) {
        let dir = runtime_dir(state);
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = Vec::new();
        let mut names = runtime_dependency_files();
        names.push(cpu_module_file(variant));
        for name in &names {
            let bytes = format!("{name} bytes");
            std::fs::write(dir.join(name), &bytes).unwrap();
            files.push(serde_json::json!({"name": name, "sha256": footnote_core::hash(bytes.as_bytes()), "size_bytes": bytes.len()}));
        }
        let library = runtime_library_file();
        std::fs::write(dir.join(&library), b"runtime library").unwrap();
        let mut receipt = serde_json::json!({
            "id": RUNTIME_PLUGIN_ID, "name": "GGUF runtime (llama.cpp)", "platform": crate::device::current_platform(),
            "version": version, "abi_version": RUNTIME_ABI_VERSION, "sha256": footnote_core::hash(b"runtime library"),
            "size_bytes": 15, "source": "test", "path": dir.join(&library), "installed_at": 0, "verified_at": 0,
            "signature_key_id": null, "manifest_verified": false, "files": files,
        });
        edit(&mut receipt);
        std::fs::write(runtime_receipt_path(state), receipt.to_string()).unwrap();
    }

    fn check(state: &Path) -> Result<VerifiedRuntime> {
        verify_runtime_for(state, "1.2.3", |_| true)
    }

    fn refused(state: &Path, says: &str) {
        let err = check(state).unwrap_err();
        assert!(
            format!("{err:#}").contains(says),
            "expected {says:?}: {err:#}"
        );
    }

    #[test]
    fn a_verified_runtime_lists_its_libraries_in_load_order() {
        let t = tempfile::tempdir().unwrap();
        refused(t.path(), "not installed");
        fake_install(t.path(), "1.2.3", "x64", |_| {});
        let v = check(t.path()).unwrap();
        let names: Vec<String> = v
            .load_order
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        let mut want = runtime_dependency_files();
        want.push(runtime_library_file());
        assert_eq!(names, want);
        assert_eq!(v.cpu_module, cpu_module_file("x64"));
        assert!(v.dir.is_absolute());
    }

    #[test]
    fn a_runtime_that_does_not_match_this_engine_is_refused_before_load() {
        type Edit = Box<dyn Fn(&mut serde_json::Value)>;
        let cases: Vec<(&str, Edit)> = vec![
            (
                "engine version mismatch",
                Box::new(|r| r["version"] = "1.2.2".into()),
            ),
            (
                "ABI version mismatch",
                Box::new(|r| r["abi_version"] = (RUNTIME_ABI_VERSION + 1).into()),
            ),
            (
                "platform mismatch",
                Box::new(|r| r["platform"] = "plan9-mips".into()),
            ),
            (
                "names another plugin",
                Box::new(|r| r["id"] = "gpu-vulkan".into()),
            ),
            (
                "exactly one CPU module",
                Box::new(|r| {
                    r["files"].as_array_mut().unwrap().pop();
                }),
            ),
            (
                "is missing",
                Box::new(|r| {
                    r["files"].as_array_mut().unwrap().remove(0);
                }),
            ),
            (
                "unreadable SHA-256",
                Box::new(|r| r["sha256"] = "ABC".into()),
            ),
        ];
        for (says, edit) in cases {
            let t = tempfile::tempdir().unwrap();
            fake_install(t.path(), "1.2.3", "x64", edit);
            refused(t.path(), says);
        }
    }

    #[test]
    fn a_version_mismatch_says_to_restart_the_agent_session() {
        let t = tempfile::tempdir().unwrap();
        fake_install(t.path(), "1.2.4", "x64", |_| {});
        refused(
            t.path(),
            "restart this agent session to pick up the updated plugin",
        );
        // Another refusal is not a matter of restarting.
        fake_install(t.path(), "1.2.3", "x64", |r| {
            r["platform"] = "plan9-mips".into()
        });
        let err = check(t.path()).unwrap_err();
        assert!(!format!("{err:#}").contains("restart"), "{err:#}");
    }

    #[test]
    fn a_tampered_file_or_a_stray_library_is_refused_before_load() {
        let t = tempfile::tempdir().unwrap();
        fake_install(t.path(), "1.2.3", "x64", |_| {});
        let dir = runtime_dir(t.path());
        // A changed dependency.
        let dep = dir.join(&runtime_dependency_files()[1]);
        std::fs::write(&dep, b"evil").unwrap();
        refused(t.path(), "SHA-256 mismatch");
        std::fs::write(&dep, format!("{} bytes", runtime_dependency_files()[1])).unwrap();
        check(t.path()).unwrap();
        // A library the receipt does not list: ggml's module scan would load it.
        std::fs::write(dir.join(cpu_module_file("haswell")), b"planted").unwrap();
        refused(t.path(), "does not list");
        std::fs::remove_file(dir.join(cpu_module_file("haswell"))).unwrap();
        let stray_case = if cfg!(windows) {
            "ggml-cpu-evil.DLL"
        } else {
            "libggml-cpu-evil.so.0"
        };
        std::fs::write(dir.join(stray_case), b"planted").unwrap();
        refused(t.path(), "does not list");
        std::fs::remove_file(dir.join(stray_case)).unwrap();
        // A missing file.
        std::fs::remove_file(dir.join(runtime_library_file())).unwrap();
        refused(t.path(), "missing its file");
    }

    #[test]
    fn verification_cache_invalidates_for_file_receipt_and_directory_changes() {
        let t = tempfile::tempdir().unwrap();
        fake_install(t.path(), "1.2.3", "x64", |_| {});
        VERIFY_HASHES.with(|n| n.set(0));
        // Its own cache: sibling tests running in parallel overwrite the process-wide one.
        let cache = VerifyCache::default();
        let check = |state| verify_runtime_cached(&cache, state, "1.2.3", |_| true);
        let refused = |state, says: &str| {
            let err = format!("{:#}", check(state).unwrap_err());
            assert!(err.contains(says), "expected {says:?}: {err}");
        };
        check(t.path()).unwrap();
        let count = VERIFY_HASHES.with(|n| n.get());
        assert!(count > 0);
        check(t.path()).unwrap();
        assert_eq!(VERIFY_HASHES.with(|n| n.get()), count);

        let dir = runtime_dir(t.path());
        std::fs::write(dir.join(&runtime_dependency_files()[0]), b"changed").unwrap();
        refused(t.path(), "SHA-256 mismatch");
        fake_install(t.path(), "1.2.3", "x64", |_| {});
        check(t.path()).unwrap();
        let count = VERIFY_HASHES.with(|n| n.get());
        let stray = dir.join(if cfg!(windows) {
            "stray.dll"
        } else {
            "stray.so"
        });
        std::fs::write(&stray, b"stray").unwrap();
        refused(t.path(), "does not list");
        std::fs::remove_file(stray).unwrap();
        let receipt = runtime_receipt_path(t.path());
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
        raw["version"] = "wrong".into();
        std::fs::write(receipt, raw.to_string()).unwrap();
        refused(t.path(), "engine version mismatch");
        assert_eq!(VERIFY_HASHES.with(|n| n.get()), count);
    }

    #[test]
    fn a_cpu_module_this_processor_cannot_run_is_refused() {
        let t = tempfile::tempdir().unwrap();
        fake_install(t.path(), "1.2.3", "haswell", |_| {});
        let err = verify_runtime_for(t.path(), "1.2.3", |f| f == Feat::Sse42).unwrap_err();
        assert!(format!("{err:#}").contains("does not run"), "{err:#}");
        assert!(verify_runtime_for(t.path(), "1.2.3", |_| true).is_ok());
    }

    #[test]
    fn post_load_policy_check_and_null_engine_version_fail_closed() {
        let t = tempfile::tempdir().unwrap();
        let policy = t.path().join("policy.json");
        std::fs::write(
            &policy,
            r#"{"plugins": {"gguf-runtime": {"action": "forbid", "reason": "no gguf"}}}"#,
        )
        .unwrap();
        let err = check_runtime_policy_at(Some(policy.clone()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no gguf"), "{err}");

        // Unreadable policy also fails closed.
        std::fs::write(&policy, b"{broken").unwrap();
        assert!(check_runtime_policy_at(Some(policy)).is_err());

        // Null engine_version() pointer must return an error rather than UB.
        // SAFETY: `parse_engine_version` explicitly accepts null pointers.
        let err = unsafe { parse_engine_version(std::ptr::null()) }
            .unwrap_err()
            .to_string();
        assert!(err.contains("null"), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn open_unloads_handles_on_missing_symbol_failure() {
        let kernel32 = PathBuf::from(r"C:\Windows\System32\kernel32.dll");
        if !kernel32.is_file() {
            return;
        }
        let v = VerifiedRuntime {
            dir: PathBuf::from(r"C:\Windows\System32"),
            load_order: vec![kernel32],
            cpu_module: String::new(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        let err = open(&v, false)
            .err()
            .expect("kernel32 lacks ABI symbol")
            .to_string();
        assert!(err.contains("footnote_gguf_abi_version"), "{err}");
    }

    #[test]
    fn cpu_module_file_uses_so_on_unix_and_dll_on_windows() {
        assert_eq!(cpu_module_file_for("haswell", true), "ggml-cpu-haswell.dll");
        assert_eq!(
            cpu_module_file_for("haswell", false),
            "libggml-cpu-haswell.so"
        );
    }

    #[test]
    fn verify_runtime_for_rejects_stray_so_on_macos_and_uppercase_dll() {
        assert!(is_shared_lib_name("libggml-cpu-evil.so", ".dylib", true));
        assert!(is_shared_lib_name("libggml-cpu-evil.so.0", ".dylib", true));
        assert!(is_shared_lib_name("libggml-cpu-evil.dylib", ".dylib", true));
        assert!(is_shared_lib_name("ggml-cpu-evil.DLL", ".dll", false));
        assert!(!is_shared_lib_name("installed.json", ".dylib", true));
    }

    /// A runtime folder holding `library` and `companions`, with a receipt that records them all.
    fn write_runtime(state: &Path, provider: Option<&str>, companions: &[String]) -> PathBuf {
        let dir = runtime_dir(state);
        std::fs::create_dir_all(&dir).unwrap();
        let library = runtime_library_file();
        std::fs::write(dir.join(&library), b"runtime library").unwrap();
        let files: Vec<_> = companions
            .iter()
            .map(|name| {
                std::fs::write(dir.join(name), name).unwrap();
                serde_json::json!({"name": name, "sha256": footnote_core::hash(name.as_bytes()), "size_bytes": name.len()})
            })
            .collect();
        let mut receipt = serde_json::json!({
            "id": RUNTIME_PLUGIN_ID,
            "platform": crate::device::current_platform(),
            "version": env!("CARGO_PKG_VERSION"),
            "abi_version": RUNTIME_ABI_VERSION,
            "sha256": footnote_core::hash(b"runtime library"),
            "files": files,
        });
        if let Some(provider) = provider {
            receipt["provider"] = provider.into();
        }
        std::fs::write(dir.join("installed.json"), receipt.to_string()).unwrap();
        dir
    }

    fn verify_fresh(state: &Path) -> Result<VerifiedRuntime> {
        verify_runtime_cached(
            &Mutex::new(None),
            state,
            env!("CARGO_PKG_VERSION"),
            host_has,
        )
    }

    #[test]
    fn a_standalone_provider_verifies_without_llama_cpp_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = write_runtime(tmp.path(), Some("sinew"), &[]);
        let verified = verify_fresh(tmp.path()).unwrap();
        assert_eq!(
            verified.load_order,
            [verified.dir.join(runtime_library_file())]
        );
        assert_eq!(verified.cpu_module, "");

        // A library the receipt does not record, and a changed library, are still refused.
        let stray = dir.join(&runtime_dependency_files()[0]);
        std::fs::write(&stray, b"stray").unwrap();
        let err = verify_fresh(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("does not list"), "{err:#}");
        std::fs::remove_file(stray).unwrap();
        std::fs::write(dir.join(runtime_library_file()), b"tampered").unwrap();
        let err = verify_fresh(tmp.path()).unwrap_err();
        assert!(err.to_string().contains("verification failed"), "{err:#}");
    }

    #[test]
    fn the_default_runtime_still_needs_every_llama_cpp_file() {
        for provider in [None, Some(""), Some(RUNTIME_PLUGIN_ID)] {
            let tmp = tempfile::tempdir().unwrap();
            write_runtime(tmp.path(), provider, &[]);
            let err = verify_fresh(tmp.path()).unwrap_err();
            assert!(
                err.to_string().contains("CPU module"),
                "{provider:?}: {err:#}"
            );
        }
        // A provider that records some companions is not standalone.
        let tmp = tempfile::tempdir().unwrap();
        write_runtime(tmp.path(), Some("sinew"), &runtime_dependency_files()[..1]);
        assert!(verify_fresh(tmp.path()).is_err());
    }

    /// A stand-in runtime compiled with the C compiler. `init` succeeds only when the runtime has no `init_ex`, and
    /// `init_ex` only for the exact handshake, so opening it shows which one the engine called.
    #[cfg(unix)]
    #[test]
    fn open_passes_the_handshake_to_init_ex_and_falls_back_to_init() {
        let dir = tempfile::tempdir().unwrap();
        let version = env!("CARGO_PKG_VERSION");
        let open_stub = |name: &str, init: i32, extra: &str| {
            let source = dir.path().join(format!("{name}.c"));
            let out = dir
                .path()
                .join(format!("{name}{}", std::env::consts::DLL_SUFFIX));
            let stubs: String = [
                "string_free",
                "devices",
                "inspect",
                "load",
                "embed_f32",
                "rank_f32",
                "free",
            ]
            .iter()
            .map(|n| format!("void footnote_gguf_{n}(void) {{}}\n"))
            .collect();
            std::fs::write(
                &source,
                format!(
                    "#include <stddef.h>\n#include <stdint.h>\n#include <string.h>\n\
                     uint32_t footnote_gguf_abi_version(void) {{ return {RUNTIME_ABI_VERSION}; }}\n\
                     const char *footnote_gguf_engine_version(void) {{ return \"{version}\"; }}\n\
                     int footnote_gguf_init(const char *d, const char *v, int verbose, char **err) {{ return {init}; }}\n\
                     {stubs}{extra}"
                ),
            )
            .unwrap();
            let status = std::process::Command::new("cc")
                .args(["-shared", "-fPIC", "-o"])
                .arg(&out)
                .arg(&source)
                .status()
                .unwrap();
            assert!(status.success());
            open(
                &VerifiedRuntime {
                    dir: dir.path().to_path_buf(),
                    load_order: vec![out],
                    cpu_module: String::new(),
                    version: version.to_string(),
                },
                false,
            )
        };
        let init_ex = format!(
            "typedef struct {{ uint32_t version, flags; const uint8_t *host_id; size_t host_id_len; \
             const uint8_t *host_version; size_t host_version_len; const uint8_t *nonce; size_t nonce_len; }} H;\n\
             int footnote_gguf_init_ex(const char *d, const char *v, int verbose, const H *h, char **err) {{\n\
             static const uint8_t zero[32];\n\
             return !(d && !v && !verbose && h && h->version == 1 && h->flags == 0\n\
             && h->host_id_len == 8 && !memcmp(h->host_id, \"footnote\", 8)\n\
             && h->host_version_len == {} && !memcmp(h->host_version, \"{version}\", {})\n\
             && h->nonce && h->nonce_len == 32 && memcmp(h->nonce, zero, 32)); }}\n",
            version.len(),
            version.len()
        );
        // `init` fails in this one: only a correct `init_ex` call opens it.
        open_stub("with_init_ex", 1, &init_ex).unwrap();
        open_stub("without_init_ex", 0, "").unwrap();
        assert!(open_stub("init_fails", 1, "").is_err());
    }

    #[test]
    fn every_handshake_has_its_own_nonce() {
        let (a, b) = (handshake_nonce().unwrap(), handshake_nonce().unwrap());
        assert!(a.len() >= abi::HANDSHAKE_MIN_NONCE_LEN);
        assert_ne!(a, b);
    }

    #[test]
    fn runtime_initializes_vulkan_when_allowed_after_cpu_init() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static SAW_VULKAN: AtomicBool = AtomicBool::new(false);

        unsafe extern "C" fn mock_init(
            _dir: *const c_char,
            vulkan: *const c_char,
            _verbose: std::ffi::c_int,
            _err: *mut *mut c_char,
        ) -> std::ffi::c_int {
            if !vulkan.is_null() {
                SAW_VULKAN.store(true, Ordering::Release);
            }
            abi::OK
        }
        unsafe extern "C" fn mock_string_free(_s: *mut c_char) {}
        unsafe extern "C" fn mock_devices(
            _out: *mut *mut c_char,
            _err: *mut *mut c_char,
        ) -> std::ffi::c_int {
            abi::OK
        }
        unsafe extern "C" fn mock_inspect(
            _path: *const c_char,
            _out: *mut *mut c_char,
            _err: *mut *mut c_char,
        ) -> std::ffi::c_int {
            abi::OK
        }
        unsafe extern "C" fn mock_load(
            _path: *const c_char,
            _pooling: *const c_char,
            _max_len: usize,
            _threads: usize,
            _seqs: usize,
            _gpu_index: i64,
            _model: *mut *mut c_void,
            _dimension: *mut usize,
            _err: *mut *mut c_char,
        ) -> std::ffi::c_int {
            abi::OK
        }
        unsafe extern "C" fn mock_embed(
            _model: *mut c_void,
            _texts: *const *const u8,
            _lens: *const usize,
            _n: usize,
            _vectors: *mut f32,
            _cut: *mut u8,
            _err: *mut *mut c_char,
        ) -> std::ffi::c_int {
            abi::OK
        }
        unsafe extern "C" fn mock_rank(
            _model: *mut c_void,
            _query: *const u8,
            _query_len: usize,
            _docs: *const *const u8,
            _doc_lens: *const usize,
            _n: usize,
            _scores: *mut f32,
            _cut: *mut u8,
            _err: *mut *mut c_char,
        ) -> std::ffi::c_int {
            abi::OK
        }
        unsafe extern "C" fn mock_free(_model: *mut c_void) {}

        let rt = Runtime {
            dir: PathBuf::from("runtime"),
            init: mock_init,
            init_ex: None,
            string_free: mock_string_free,
            devices: mock_devices,
            inspect: mock_inspect,
            load: mock_load,
            embed: mock_embed,
            rank: mock_rank,
            free: mock_free,
            vulkan_tried: AtomicBool::new(false),
            #[cfg(all(windows, feature = "gpu-module"))]
            register_rocm: None,
            #[cfg(all(windows, feature = "gpu-module"))]
            rocm: std::sync::OnceLock::new(),
        };
        ensure_vulkan_initialized(&rt, false, || Some(PathBuf::from("ggml-vulkan.dll"))).unwrap();
        assert!(!SAW_VULKAN.load(Ordering::Acquire));

        ensure_vulkan_initialized(&rt, true, || Some(PathBuf::from("ggml-vulkan.dll"))).unwrap();
        assert!(SAW_VULKAN.load(Ordering::Acquire));
        assert!(rt.vulkan_tried.load(Ordering::Acquire));

        // With `init_ex` exported, the late registration goes through it, not through `init`.
        static SAW_INIT_EX: AtomicBool = AtomicBool::new(false);
        unsafe extern "C" fn mock_init_ex(
            _dir: *const c_char,
            vulkan: *const c_char,
            _verbose: std::ffi::c_int,
            handshake: *const abi::FootnoteHostHandshake,
            _err: *mut *mut c_char,
        ) -> std::ffi::c_int {
            // SAFETY: the engine passes a handshake that lives for the call.
            let h = unsafe { &*handshake };
            if !vulkan.is_null() && h.nonce_len >= abi::HANDSHAKE_MIN_NONCE_LEN {
                SAW_INIT_EX.store(true, Ordering::Release);
            }
            abi::OK
        }
        let rt = Runtime {
            init_ex: Some(mock_init_ex),
            vulkan_tried: AtomicBool::new(false),
            ..rt
        };
        ensure_vulkan_initialized(&rt, true, || Some(PathBuf::from("ggml-vulkan.dll"))).unwrap();
        assert!(SAW_INIT_EX.load(Ordering::Acquire));
    }

    #[test]
    fn verify_runtime_honors_plugins_override_and_refuses_links_and_tampering() {
        const CHILD: &str = "FOOTNOTE_LLAMA_OVERRIDE_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            let tmp = tempfile::tempdir().unwrap();
            let empty_state = tmp.path().join("empty-state");
            std::fs::create_dir_all(&empty_state).unwrap();
            let variant = host_cpu_variant().expect("host cpu variant");
            match mode.as_str() {
                "valid" => {
                    let verified = verify_runtime(&empty_state)
                        .expect("valid gguf-runtime in override dir must verify");
                    assert_eq!(verified.cpu_module, cpu_module_file(variant));
                }
                "linked" | "tampered" => {
                    let err = verify_runtime(&empty_state)
                        .expect_err("linked or tampered gguf-runtime override must be refused");
                    let msg = format!("{err:#}");
                    if mode == "linked" {
                        assert!(
                            msg.contains("symlink") || msg.contains("reparse"),
                            "expected link refusal, got: {msg}"
                        );
                    } else {
                        assert!(
                            msg.contains("SHA-256") || msg.contains("hash"),
                            "expected hash mismatch, got: {msg}"
                        );
                    }
                }
                other => panic!("unexpected mode {other}"),
            }
            return;
        }

        let Some(variant) = host_cpu_variant() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let rt_root = tmp.path().join("shared-runtime");
        let gguf_dir = rt_root.join("plugins").join(RUNTIME_PLUGIN_ID);
        std::fs::create_dir_all(&gguf_dir).unwrap();

        let mut files = Vec::new();
        let mut companions = runtime_dependency_files();
        companions.push(cpu_module_file(variant));
        for name in &companions {
            let bytes = format!("{name} bytes");
            std::fs::write(gguf_dir.join(name), &bytes).unwrap();
            files.push(serde_json::json!({
                "name": name,
                "sha256": footnote_core::hash(bytes.as_bytes()),
                "size_bytes": bytes.len(),
            }));
        }
        let library = runtime_library_file();
        std::fs::write(gguf_dir.join(&library), b"runtime library").unwrap();
        let receipt = serde_json::json!({
            "id": RUNTIME_PLUGIN_ID,
            "name": "GGUF runtime (llama.cpp)",
            "platform": crate::device::current_platform(),
            "version": env!("CARGO_PKG_VERSION"),
            "abi_version": RUNTIME_ABI_VERSION,
            "sha256": footnote_core::hash(b"runtime library"),
            "size_bytes": 15,
            "source": "test",
            "path": gguf_dir.join(&library),
            "installed_at": 0,
            "verified_at": 0,
            "signature_key_id": null,
            "manifest_verified": false,
            "files": files,
        });
        std::fs::write(gguf_dir.join("installed.json"), receipt.to_string()).unwrap();

        let run_child = |mode: &str, env_var: &str, val: &Path| {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "llama::tests::verify_runtime_honors_plugins_override_and_refuses_links_and_tampering",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env_remove("FOOTNOTE_RUNTIME_DIR")
                .env_remove("FOOTNOTE_PLUGINS_DIR")
                .env_remove("FOOTNOTE_MODELS_DIR")
                .env("FOOTNOTE_POLICY_FILE", tmp.path().join("no-policy.json"))
                .env(env_var, val)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "mode={mode} env={env_var} failed\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_child("valid", "FOOTNOTE_RUNTIME_DIR", &rt_root);
        run_child("valid", "FOOTNOTE_PLUGINS_DIR", &rt_root.join("plugins"));

        let link_plugins = tmp.path().join("link-plugins");
        #[cfg(windows)]
        {
            let ok = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_plugins)
                .arg(rt_root.join("plugins"))
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(rt_root.join("plugins"), &link_plugins).unwrap();
        }
        run_child("linked", "FOOTNOTE_PLUGINS_DIR", &link_plugins);

        std::fs::write(gguf_dir.join(&library), b"tampered runtime").unwrap();
        run_child("tampered", "FOOTNOTE_RUNTIME_DIR", &rt_root);
    }
}
