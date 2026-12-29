//! Which device embeds documents (#657).
//!
//! A GPU is used only once ggml's Vulkan module is installed (`gpu_backend`, a download apart from the engine; #677), and only a *bulk* process (the docs embedding worker, `rebuild-embeddings`)
//! asks for it: queries, the daemon and every other command stay on the CPU and never create a Vulkan instance. The choice itself is
//! plain data (`pick`), so it is tested here without a GPU. Nothing about the device is stored in the index: a GPU vector and a CPU
//! vector of the same text agree to a cosine of at least 0.999, so one index may mix them.
use std::path::{Path, PathBuf};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

/// Free video memory a device needs before the model goes on it (weights, activations, the driver's own use).
pub const MIN_FREE_BYTES: u64 = 1 << 30;

/// A first batch of fewer documents than this is embedded on the CPU without starting the GPU: loading the model onto the device
/// and building its pipelines costs about a second, which the CPU spends on about a dozen chunks.
///
/// On Apple Silicon unified memory (Metal), weight and tensor buffers are shared with the CPU with zero PCIe copy overhead,
/// but Metal still pays shader-library compilation and pipeline warmup on first load, so the same threshold avoids paying
/// startup cost for small batches.
pub const MIN_FIRST_BATCH: usize = 16;

/// One device the backend found, as plain data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Index in the backend's device list, what the model loader takes.
    pub index: usize,
    pub name: String,
    /// Backend name reported by ggml ("Vulkan" on Windows/Linux, "Metal" on macOS).
    pub backend: String,
    /// A discrete GPU. On Windows/Linux, integrated GPUs share the CPU's memory and power and are never chosen; on macOS,
    /// Apple Silicon unified-memory Metal devices report `false` and are accepted.
    pub discrete: bool,
    /// Free device memory in bytes (on Metal, remaining recommended working-set headroom).
    pub memory_free: u64,
}

/// The best usable GPU for embedding, or why there is none (a sentence for the status line).
///
/// On Windows and Linux this picks the discrete Vulkan GPU with the most free memory (integrated GPUs are never chosen).
/// On macOS this picks the Metal device with at least [`MIN_FREE_BYTES`] of free / recommended-working-set memory, including
/// Apple Silicon unified-memory GPUs (`discrete == false`).
pub fn pick(devices: &[Candidate]) -> Result<&Candidate, String> {
    pick_for_os(devices, cfg!(target_os = "macos"))
}

fn best_rocm(devices: &[Candidate]) -> Option<&Candidate> {
    devices
        .iter()
        .filter(|d| d.backend == "ROCm" && d.discrete && d.memory_free >= MIN_FREE_BYTES)
        .max_by_key(|d| d.memory_free)
}

/// Prefer a registered ROCm device when explicitly requested, retaining the usual fallback.
pub fn pick_rocm_or_default(devices: &[Candidate]) -> Result<&Candidate, String> {
    best_rocm(devices).map(Ok).unwrap_or_else(|| pick(devices))
}

/// Device selection for the isolated bulk embedding path and its benchmark.
pub fn pick_for_bulk(devices: &[Candidate]) -> Result<&Candidate, String> {
    if prefer_rocm() {
        pick_rocm_or_default(devices)
    } else {
        pick(devices)
    }
}

#[cfg(all(windows, feature = "gpu-module"))]
pub(crate) fn rocm_requested() -> bool {
    std::env::var("FOOTNOTE_EMBED_DEVICE")
        .is_ok_and(|value| value.trim().eq_ignore_ascii_case("rocm"))
}

fn prefer_rocm() -> bool {
    #[cfg(all(windows, feature = "gpu-module"))]
    {
        rocm_requested()
            && footnote_core::state::state_dir().is_ok_and(|s| crate::llama::rocm_available(&s))
    }
    #[cfg(not(all(windows, feature = "gpu-module")))]
    false
}

fn pick_for_os(devices: &[Candidate], is_macos: bool) -> Result<&Candidate, String> {
    if is_macos {
        let metal: Vec<&Candidate> = devices.iter().filter(|d| d.backend == "Metal").collect();
        if metal.is_empty() {
            return Err("no Metal device found".into());
        }
        return metal
            .into_iter()
            .filter(|d| d.memory_free >= MIN_FREE_BYTES)
            .max_by_key(|d| (d.discrete, d.memory_free))
            .ok_or_else(|| "the GPU has less than 1 GiB of free memory".into());
    }

    let vulkan: Vec<&Candidate> = devices.iter().filter(|d| d.backend == "Vulkan").collect();
    if vulkan.is_empty() {
        return Err("no Vulkan device found".into());
    }
    let discrete: Vec<&Candidate> = vulkan.iter().copied().filter(|d| d.discrete).collect();
    if discrete.is_empty() {
        return Err("only an integrated GPU, which is not used".into());
    }
    discrete
        .into_iter()
        .filter(|d| d.memory_free >= MIN_FREE_BYTES)
        .max_by_key(|d| d.memory_free)
        .ok_or_else(|| "the GPU has less than 1 GiB of free memory".into())
}

/// The plugin id of ggml's Vulkan module in the plugin manager (#388): its policy key and its receipt folder.
pub const GPU_PLUGIN_ID: &str = "gpu-vulkan";
/// The plugin ABI this engine loads; a module installed for another ABI is refused.
pub const PLUGIN_ABI_VERSION: u32 = 1;

pub use footnote_core::plugin_verify::current_platform;

/// The GPU add-on's install receipt: `<plugins dir>/gpu-vulkan/installed.json` (honoring overrides).
pub fn gpu_plugin_receipt_path(state: &Path) -> PathBuf {
    footnote_core::plugin_verify::receipt_path(state, GPU_PLUGIN_ID)
}

/// Why the company policy forbids the GPU add-on (`plugins` rules, #388), or `None` when it does not. An unreadable policy
/// forbids it.
fn plugin_policy_refusal_at(policy_file: Option<PathBuf>) -> Option<String> {
    footnote_core::plugin_verify::check_plugin_policy_at(policy_file, GPU_PLUGIN_ID)
        .err()
        .map(|e| e.to_string())
}

fn policy_gpu_disabled_reason() -> Option<&'static str> {
    policy_gpu_disabled_reason_at(footnote_core::config::policy_path())
}

fn policy_gpu_disabled_reason_at(policy_file: Option<PathBuf>) -> Option<&'static str> {
    match footnote_core::config::policy_arc_at(policy_file.clone()) {
        Err(_) => return Some("disabled by company policy (unreadable)"),
        Ok(policy)
            if policy
                .get("library.embed_gpu")
                .is_some_and(|f| f["value"].as_bool() == Some(false)) =>
        {
            return Some("disabled by company policy");
        }
        Ok(_) => {}
    }
    match footnote_core::plugin_verify::check_plugin_policy_at(policy_file, GPU_PLUGIN_ID) {
        Err(footnote_core::plugin_verify::PolicyRefusal::Unreadable(_)) => {
            Some("disabled by company policy (unreadable)")
        }
        Err(footnote_core::plugin_verify::PolicyRefusal::Forbidden { .. }) => {
            Some("disabled by company policy")
        }
        Ok(()) => None,
    }
}

/// `FOOTNOTE_EMBED_DEVICE=cpu` or `library.embed_gpu = false` keeps document embedding on the CPU even in a build and on a
/// machine that could use a GPU. Anything else (unset, `auto`, `gpu`) lets a GPU be used when one is found.
pub fn gpu_disabled_by_setting() -> bool {
    disabled(std::env::var("FOOTNOTE_EMBED_DEVICE").ok().as_deref())
        || policy_gpu_disabled_reason().is_some()
        || footnote_core::state::state_dir()
            .ok()
            .is_some_and(|s| gpu_disabled_in_settings(&s))
}

/// Whether GPU embedding is disabled by environment variable, company policy, or `library.embed_gpu = false` in `state`.
pub fn gpu_disabled_in(state: &Path) -> bool {
    gpu_disabled_in_at(
        state,
        std::env::var("FOOTNOTE_EMBED_DEVICE").ok().as_deref(),
        footnote_core::config::policy_path(),
    )
}

fn gpu_disabled_in_at(
    state: &Path,
    device_override: Option<&str>,
    policy_file: Option<PathBuf>,
) -> bool {
    disabled(device_override)
        || policy_gpu_disabled_reason_at(policy_file).is_some()
        || gpu_disabled_in_settings(state)
}

fn gpu_disabled_in_settings(state: &Path) -> bool {
    footnote_core::config::product_settings(state, "library")
        .ok()
        .is_some_and(|s| s["embed_gpu"].as_bool() == Some(false))
}

/// The reason from the environment variable or company policy alone: no state folder is known.
fn env_or_policy_reason_at(
    device_override: Option<&str>,
    policy_file: Option<PathBuf>,
) -> Option<String> {
    if disabled(device_override) {
        return Some("FOOTNOTE_EMBED_DEVICE=cpu".into());
    }
    policy_gpu_disabled_reason_at(policy_file).map(Into::into)
}

/// Human-readable reason when GPU embedding is turned off by env var, company policy, or user setting.
pub fn disabled_reason(state: &Path) -> Option<String> {
    disabled_reason_at(
        state,
        std::env::var("FOOTNOTE_EMBED_DEVICE").ok().as_deref(),
        footnote_core::config::policy_path(),
    )
}

fn disabled_reason_at(
    state: &Path,
    device_override: Option<&str>,
    policy_file: Option<PathBuf>,
) -> Option<String> {
    if let Some(reason) = env_or_policy_reason_at(device_override, policy_file) {
        return Some(reason);
    }
    if gpu_disabled_in_settings(state) {
        return Some("library.embed_gpu is off".into());
    }
    None
}

fn disabled(setting: Option<&str>) -> bool {
    setting.is_some_and(|v| v.trim().eq_ignore_ascii_case("cpu"))
}

fn gpu_module_file_name() -> String {
    format!(
        "{}ggml-vulkan{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

/// Expected path for ggml's Vulkan module: `<gpu dir>/ggml-vulkan.dll` on Windows (honoring
/// `FOOTNOTE_RUNTIME_DIR` or sibling `../gpu` of `FOOTNOTE_PLUGINS_DIR`).
pub fn gpu_module_path(state: &Path) -> PathBuf {
    footnote_core::state::gpu_dir(state).join(gpu_module_file_name())
}

/// ggml's Vulkan module, downloaded apart from the engine (#677): `<state dir>/gpu/ggml-vulkan.dll`, when it is there.
pub fn gpu_backend() -> Option<PathBuf> {
    backend_in(&footnote_core::state::state_dir().ok()?, true)
}

/// Where `footnote gpu enable` records the module's verified SHA-256 (#482): the module's path with `.sha256` appended.
pub fn gpu_module_hash_path(module: &Path) -> PathBuf {
    footnote_core::plugin_verify::hash_sidecar_path(module)
}

/// The SHA-256 recorded beside `module`, when the sidecar is a plain file holding 64 hex digits.
pub fn recorded_gpu_module_hash(module: &Path) -> Option<String> {
    footnote_core::plugin_verify::read_hash_sidecar(module)
}

/// The receipt's size and write time, so an edited receipt is checked again.
type Stamp = (u64, Option<std::time::SystemTime>);

/// Read the GPU add-on's receipt: a plain file, not reached through a link, at most 64 KiB of JSON.
fn read_gpu_receipt(
    state: &Path,
) -> Result<(footnote_core::plugin_verify::PluginReceipt, Stamp), String> {
    let receipt = footnote_core::plugin_verify::read_receipt(state, GPU_PLUGIN_ID)
        .map_err(|e| format!("{e:#}"))?;
    let stamp = receipt.stamp;
    Ok((receipt, stamp))
}

/// Check the receipt against this engine and the module's recorded hash; the error names what differs.
fn check_gpu_receipt(
    r: &footnote_core::plugin_verify::PluginReceipt,
    recorded: &str,
) -> Result<(), String> {
    footnote_core::plugin_verify::validate_receipt_fields(
        r,
        GPU_PLUGIN_ID,
        PLUGIN_ABI_VERSION,
        env!("CARGO_PKG_VERSION"),
        current_platform(),
    )
    .map_err(|e| format!("{e:#}"))?;
    if r.sha256 != recorded {
        return Err(format!(
            "SHA-256 mismatch: the receipt records {} but the module's recorded hash is {recorded}",
            r.sha256
        ));
    }
    if let Some(pinned) = option_env!("FOOTNOTE_PLUGIN_PINNED_SHA256_GPU_VULKAN")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        && r.sha256 != pinned
    {
        return Err(format!(
            "SHA-256 {} is not the one pinned in this engine ({pinned})",
            r.sha256
        ));
    }
    Ok(())
}

/// The cache key of one module check: the file's path, size and write time, its recorded hash, and the receipt's stamp.
type VerdictKey = (PathBuf, u64, Option<std::time::SystemTime>, String, Stamp);

/// What one module check found.
type Verdict = (VerdictKey, bool);

/// The last module check: a process hashes an unchanged module once, not on every call (status, every batch).
static VERIFIED: Mutex<Option<Verdict>> = Mutex::new(None);

/// The Vulkan module in `state`, only when the company policy allows plugin `gpu-vulkan`, its install receipt matches this
/// engine (id, ABI, version, platform) and the module's recorded SHA-256 (#388), and the module is a plain file whose bytes
/// match that hash (#482). Anything else is not loaded: documents stay on the CPU and a message says why. Never writes.
/// `library.embed_gpu = false` is the user's switch, checked by `gpu_allowed`, not here.
pub fn gpu_backend_in(state: &Path) -> Option<PathBuf> {
    backend_in(state, false)
}

/// `gpu_backend_in`; with `warn`, the caller that is about to load the module hears on stderr why it will not.
fn backend_in(state: &Path, warn: bool) -> Option<PathBuf> {
    backend_in_at(state, warn, footnote_core::config::policy_path())
}

fn backend_in_at(state: &Path, warn: bool, policy_file: Option<PathBuf>) -> Option<PathBuf> {
    backend_in_with(gpu_module_path(state), warn, policy_file, || {
        read_gpu_receipt(state)
    })
}

fn backend_in_with(
    module_path: PathBuf,
    warn: bool,
    policy_file: Option<PathBuf>,
    read_receipt: impl FnOnce() -> Result<(footnote_core::plugin_verify::PluginReceipt, Stamp), String>,
) -> Option<PathBuf> {
    let path = std::path::absolute(module_path).ok()?;
    footnote_core::no_links(&path).ok()?;
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    // The policy is read on every call, before the cached hash check, so a rule added after install applies at once.
    if let Some(why) = plugin_policy_refusal_at(policy_file) {
        if warn {
            eprintln!(
                "footnote: not loading the GPU backend at {}: {why}; embedding on the CPU",
                path.display()
            );
        }
        return None;
    }
    let Some(expected) = recorded_gpu_module_hash(&path) else {
        if warn {
            eprintln!(
                "footnote: the GPU backend at {} has no recorded SHA-256; not loading it, embedding on the CPU (run `footnote gpu enable` again)",
                path.display()
            );
        }
        return None;
    };
    let stamp = match read_receipt()
        .and_then(|(r, stamp)| check_gpu_receipt(&r, &expected).map(|()| stamp))
    {
        Ok(stamp) => stamp,
        Err(why) => {
            if warn {
                eprintln!(
                    "footnote: not loading the GPU backend at {}: {why}; embedding on the CPU (run `footnote plugins upgrade --yes` or `footnote gpu enable` again)",
                    path.display()
                );
            }
            return None;
        }
    };
    let key = (
        path.clone(),
        meta.len(),
        meta.modified().ok(),
        expected,
        stamp,
    );
    let mut last = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
    let ok = match last.as_ref() {
        Some((k, ok)) if *k == key => *ok,
        _ => {
            let ok = match crate::encoder::verify_file_hash(&path, &key.3, "ggml-vulkan module") {
                Ok(()) => true,
                Err(e) => {
                    if warn {
                        eprintln!(
                            "footnote: the GPU backend at {} does not match its recorded SHA-256 ({e:#}); not loading it, embedding on the CPU (run `footnote gpu enable` again)",
                            path.display()
                        );
                    }
                    false
                }
            };
            *last = Some((key, ok));
            ok
        }
    };
    ok.then_some(path)
}

/// Whether this engine can reach a GPU backend at all: on macOS Metal is built into the GGUF runtime; on Windows and Linux
/// it may load the GPU module (`--features gpu-module`), the Vulkan module is installed, and so is the GGUF runtime (#458).
pub fn gpu_installed() -> bool {
    gpu_installed_with(
        if cfg!(target_os = "macos") {
            GpuPlatform::MacOs
        } else {
            GpuPlatform::Other {
                has_gpu_module_feature: cfg!(feature = "gpu-module"),
            }
        },
        || footnote_core::state::state_dir().is_ok_and(|s| gpu_backend_in(&s).is_some()),
        crate::gguf_runtime_ready,
    )
}

#[derive(Clone, Copy)]
enum GpuPlatform {
    MacOs,
    Other { has_gpu_module_feature: bool },
}

fn gpu_installed_with(
    platform: GpuPlatform,
    has_vulkan_backend: impl FnOnce() -> bool,
    runtime_ready: impl FnOnce() -> bool,
) -> bool {
    match platform {
        GpuPlatform::MacOs => runtime_ready(),
        GpuPlatform::Other {
            has_gpu_module_feature,
        } => has_gpu_module_feature && has_vulkan_backend() && runtime_ready(),
    }
}

/// Whether GPU embedding is persistently disabled by company policy or `library.embed_gpu = false` in `state`
/// (ignoring the transient `FOOTNOTE_EMBED_DEVICE` environment variable).
pub fn gpu_persistently_disabled_in(state: &Path) -> bool {
    policy_gpu_disabled_reason().is_some() || gpu_disabled_in_settings(state)
}

static BULK: AtomicBool = AtomicBool::new(false);

/// A process that embeds documents in bulk calls this once, before it loads the model: only then may a GPU be used (and the
/// Vulkan module loaded, which creates the Vulkan instance).
pub fn allow_gpu_for_bulk() {
    BULK.store(true, Ordering::Relaxed);
}

/// Whether this process may initialize a GPU and put the document model on it.
pub fn gpu_allowed() -> bool {
    BULK.load(Ordering::Relaxed)
        && !gpu_disabled_by_setting()
        && (gpu_installed() || (prefer_rocm() && crate::gguf_runtime_ready()))
}

/// The GPU copy of a model, and what became of the attempt to make one. `G` is the loaded model (a stub in the tests).
pub enum Slot<G> {
    Untried,
    On(G, String),
    /// No device, a failed load or a failed decode: the CPU embeds from here on, for this process. The reason is the status line.
    Off(String),
}

impl<G> Slot<G> {
    /// Try the GPU once: `found` is the backend's device list (or why it could not be listed), `load` puts the model on the
    /// chosen device. If a preferred ROCm model fails to load, try the default GPU.
    pub fn open(
        &mut self,
        found: impl FnOnce() -> Result<Vec<Candidate>, String>,
        load: impl FnMut(&Candidate) -> Result<G, String>,
    ) {
        if !matches!(self, Slot::Untried) {
            return;
        }
        let opened = found().and_then(|list| open_gpu(&list, prefer_rocm(), load));
        *self = match opened {
            Ok((g, name)) => Slot::On(g, name),
            Err(why) => {
                eprintln!("footnote: GPU embedding unavailable ({why}); embedding on the CPU");
                Slot::Off(why)
            }
        };
    }

    /// Run `work` on the GPU model. `None` means "do it on the CPU": there is no GPU model, or `work` failed (the slot turns
    /// `Off`, with a message, and stays off).
    pub fn run<R>(&mut self, work: impl FnOnce(&mut G) -> Result<R, String>) -> Option<R> {
        let Slot::On(g, name) = self else {
            return None;
        };
        match work(g) {
            Ok(done) => {
                record(format!("GPU {name}"));
                Some(done)
            }
            Err(why) => {
                eprintln!("footnote: GPU embedding failed ({why}); embedding on the CPU");
                *self = Slot::Off(why);
                None
            }
        }
    }

    /// No attempt was made yet.
    pub fn is_untried(&self) -> bool {
        matches!(self, Slot::Untried)
    }

    /// Why documents are not on the GPU, when they are not.
    pub fn why_off(&self) -> Option<&str> {
        match self {
            Slot::Off(why) => Some(why),
            _ => None,
        }
    }
}

fn open_gpu<G>(
    devices: &[Candidate],
    prefer_rocm: bool,
    mut load: impl FnMut(&Candidate) -> Result<G, String>,
) -> Result<(G, String), String> {
    let mut load = |device: &Candidate| {
        load(device).map(|model| (model, format!("{} ({})", device.name, device.backend)))
    };
    if prefer_rocm && let Some(rocm) = best_rocm(devices) {
        match load(rocm) {
            Ok(opened) => return Ok(opened),
            Err(why) => {
                eprintln!("footnote: ROCm model load failed ({why}); trying Vulkan");
                return pick(devices)
                    .and_then(&mut load)
                    .map_err(|fallback| format!("ROCm: {why}; fallback: {fallback}"));
            }
        }
    }
    pick(devices).and_then(load)
}

/// Why documents stay on the CPU when the Vulkan module was never downloaded.
pub const NOT_INSTALLED: &str = "the GPU backend is not installed";

static USED: Mutex<Option<String>> = Mutex::new(None);

/// What embedded the last batch of documents in this process: "GPU <name> (Vulkan)" or "CPU (<why not the GPU>)".
pub fn record(used: String) {
    if let Ok(mut u) = USED.lock() {
        *u = Some(used);
    }
}

pub fn used() -> Option<String> {
    USED.lock().ok().and_then(|u| u.clone())
}

/// Why documents cannot use the GPU before any device is probed: the backend is not installed, or the environment variable,
/// company policy or `library.embed_gpu` turns it off. `None` when nothing rules the GPU out. Has no side effects.
pub fn off_reason() -> Option<String> {
    off_reason_in(
        gpu_installed()
            || (BULK.load(Ordering::Relaxed) && prefer_rocm() && crate::gguf_runtime_ready()),
        footnote_core::state::state_dir().ok().as_deref(),
        std::env::var("FOOTNOTE_EMBED_DEVICE").ok().as_deref(),
        footnote_core::config::policy_path(),
    )
}

fn off_reason_in(
    installed: bool,
    state: Option<&Path>,
    device_override: Option<&str>,
    policy_file: Option<PathBuf>,
) -> Option<String> {
    let off = match state {
        Some(state) => disabled_reason_at(state, device_override, policy_file),
        None => env_or_policy_reason_at(device_override, policy_file),
    };
    off.or_else(|| (!installed).then(|| NOT_INSTALLED.into()))
}

/// The device document embedding would use now, for `footnote status` and `footnote models`: `("gpu", name)` or
/// `("cpu", reason)`. Probes the machine without mutating the process-wide bulk GPU flag.
pub fn describe() -> (&'static str, String) {
    describe_with(off_reason(), || {
        #[cfg(feature = "llama")]
        {
            crate::llama::probe_gpu_candidates().map_err(|e| format!("{e:#}"))
        }
        #[cfg(not(feature = "llama"))]
        {
            Ok(Vec::new())
        }
    })
}

fn describe_with(
    off: Option<String>,
    probe: impl FnOnce() -> Result<Vec<Candidate>, String>,
) -> (&'static str, String) {
    if let Some(why) = off {
        return ("cpu", why);
    }
    #[cfg(feature = "llama")]
    {
        match probe() {
            Ok(found) => match pick(&found) {
                Ok(d) => return ("gpu", format!("{} ({})", d.name, d.backend)),
                Err(why) => return ("cpu", why),
            },
            Err(e) => return ("cpu", format!("the GPU backend did not start: {e}")),
        }
    }
    #[cfg(not(feature = "llama"))]
    let _ = probe;
    #[allow(unreachable_code)]
    ("cpu", String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(index: usize, backend: &str, discrete: bool, gib_free: f64) -> Candidate {
        Candidate {
            index,
            name: format!("device {index}"),
            backend: backend.into(),
            discrete,
            memory_free: (gib_free * (1u64 << 30) as f64) as u64,
        }
    }

    #[test]
    fn the_discrete_gpu_is_chosen_over_the_integrated_one() {
        // the maintainer's machine: Vulkan0 is the RX 6800, Vulkan1 the Intel iGPU, then the CPU backend
        let found = [
            dev(0, "Vulkan", true, 15.0),
            dev(1, "Vulkan", false, 20.0),
            dev(2, "CPU", false, 40.0),
        ];
        assert_eq!(pick_for_os(&found, false).unwrap().index, 0);
    }

    #[test]
    fn the_integrated_gpu_alone_is_not_used() {
        let found = [dev(0, "Vulkan", false, 20.0), dev(1, "CPU", false, 40.0)];
        assert!(
            pick_for_os(&found, false)
                .unwrap_err()
                .contains("integrated")
        );
    }

    #[test]
    fn no_vulkan_device_means_the_cpu() {
        assert!(
            pick_for_os(&[], false)
                .unwrap_err()
                .contains("no Vulkan device")
        );
        assert!(
            pick_for_os(&[dev(0, "CPU", false, 40.0)], false)
                .unwrap_err()
                .contains("no Vulkan device")
        );
        // a CUDA or Metal device is not used on Windows/Linux
        assert!(pick_for_os(&[dev(0, "CUDA", true, 20.0)], false).is_err());
        assert!(pick_for_os(&[dev(0, "Metal", false, 24.0)], false).is_err());
    }

    #[test]
    fn explicit_rocm_preference_falls_back_to_vulkan() {
        let both = [dev(0, "Vulkan", true, 15.0), dev(1, "ROCm", true, 8.0)];
        assert_eq!(pick_rocm_or_default(&both).unwrap().index, 1);
        let insufficient = [dev(0, "Vulkan", true, 15.0), dev(1, "ROCm", true, 0.4)];
        assert_eq!(pick_rocm_or_default(&insufficient).unwrap().index, 0);
        assert_eq!(pick(&both).unwrap().index, 0);
    }

    #[test]
    fn open_gpu_handles_rocm_selection_fallback_and_double_failure() {
        let both = [dev(0, "Vulkan", true, 15.0), dev(1, "ROCm", true, 8.0)];

        let mut tried = Vec::new();
        let (idx, label) = open_gpu(&both, true, |d| {
            tried.push(d.index);
            Ok(d.index)
        })
        .unwrap();
        assert_eq!(
            (idx, label.as_str(), tried.as_slice()),
            (1, "device 1 (ROCm)", [1].as_slice())
        );

        let mut tried = Vec::new();
        let (idx, label) = open_gpu(&both, true, |d| {
            tried.push(d.index);
            if d.backend == "ROCm" {
                Err("rocm load boom".into())
            } else {
                Ok(d.index)
            }
        })
        .unwrap();
        assert_eq!(
            (idx, label.as_str(), tried.as_slice()),
            (0, "device 0 (Vulkan)", [1, 0].as_slice())
        );

        let err =
            open_gpu::<usize>(&both, true, |d| Err(format!("{} failed", d.backend))).unwrap_err();
        assert!(err.contains("ROCm:") && err.contains("fallback:"), "{err}");

        let mut tried = Vec::new();
        let (idx, label) = open_gpu(&both, false, |d| {
            tried.push(d.index);
            Ok(d.index)
        })
        .unwrap();
        assert_eq!(
            (idx, label.as_str(), tried.as_slice()),
            (0, "device 0 (Vulkan)", [0].as_slice())
        );
    }

    #[test]
    fn a_gpu_with_no_room_is_left_alone() {
        let found = [dev(0, "Vulkan", true, 0.4)];
        assert!(pick_for_os(&found, false).unwrap_err().contains("1 GiB"));
    }

    #[test]
    fn macos_selects_unified_memory_metal_device() {
        let found = [dev(0, "Metal", false, 16.0), dev(1, "CPU", false, 32.0)];
        let chosen = pick_for_os(&found, true).unwrap();
        assert_eq!(chosen.index, 0);
        assert_eq!(chosen.backend, "Metal");
    }

    #[test]
    fn macos_metal_memory_floor_rejects_low_working_set() {
        let found = [dev(0, "Metal", false, 0.5), dev(1, "CPU", false, 32.0)];
        let err = pick_for_os(&found, true).unwrap_err();
        assert!(err.contains("1 GiB"), "unexpected error: {err}");
    }

    #[test]
    fn metal_is_platform_gated_and_vulkan_rejected_on_macos() {
        let metal_only = [dev(0, "Metal", false, 24.0)];
        assert!(
            pick_for_os(&metal_only, false)
                .unwrap_err()
                .contains("no Vulkan device")
        );
        assert_eq!(pick_for_os(&metal_only, true).unwrap().index, 0);

        let vulkan_only = [dev(0, "Vulkan", true, 16.0)];
        assert!(
            pick_for_os(&vulkan_only, true)
                .unwrap_err()
                .contains("no Metal device")
        );
        assert_eq!(pick_for_os(&vulkan_only, false).unwrap().index, 0);
    }

    fn gpu_list() -> Result<Vec<Candidate>, String> {
        if cfg!(target_os = "macos") {
            Ok(vec![dev(0, "Metal", false, 16.0)])
        } else {
            Ok(vec![
                dev(0, "Vulkan", true, 15.0),
                dev(1, "Vulkan", false, 20.0),
            ])
        }
    }

    #[test]
    fn a_working_gpu_takes_the_documents() {
        let mut slot: Slot<&str> = Slot::Untried;
        let mut loaded_on = None;
        slot.open(gpu_list, |d| {
            loaded_on = Some(d.index);
            Ok("model")
        });
        assert_eq!(loaded_on, Some(0));
        assert_eq!(slot.run(|g| Ok(g.len())), Some(5));
        assert!(slot.why_off().is_none());
    }

    #[test]
    fn no_device_falls_back_without_loading_anything() {
        let mut slot: Slot<()> = Slot::Untried;
        slot.open(
            || Ok(vec![dev(0, "CPU", false, 40.0)]),
            |_| panic!("nothing to load on"),
        );
        let expected = if cfg!(target_os = "macos") {
            "no Metal device"
        } else {
            "no Vulkan device"
        };
        assert!(slot.why_off().unwrap().contains(expected));
        assert_eq!(slot.run(|_| Ok(1)), None);
    }

    #[test]
    fn a_backend_that_cannot_start_falls_back() {
        let mut slot: Slot<()> = Slot::Untried;
        slot.open(|| Err("the Vulkan loader is missing".into()), |_| Ok(()));
        assert_eq!(slot.why_off(), Some("the Vulkan loader is missing"));
    }

    #[test]
    fn a_failed_load_falls_back_and_is_not_retried() {
        let mut slot: Slot<()> = Slot::Untried;
        slot.open(gpu_list, |_| Err("out of device memory".into()));
        assert_eq!(slot.why_off(), Some("out of device memory"));
        // a second `open` does not try again, even with a loader that would now work
        slot.open(gpu_list, |_| Ok(()));
        assert_eq!(slot.why_off(), Some("out of device memory"));
    }

    #[test]
    fn a_failed_decode_sends_this_and_every_later_batch_to_the_cpu() {
        let mut slot: Slot<u32> = Slot::Untried;
        slot.open(gpu_list, |_| Ok(0));
        assert_eq!(slot.run(|_| Ok("first")), Some("first"));
        assert_eq!(slot.run::<()>(|_| Err("device lost".into())), None);
        assert_eq!(slot.why_off(), Some("device lost"));
        assert_eq!(slot.run(|_| Ok("second")), None);
    }

    #[test]
    fn the_roomiest_discrete_gpu_wins() {
        let found = [dev(0, "Vulkan", true, 6.0), dev(1, "Vulkan", true, 15.0)];
        assert_eq!(pick(&found).unwrap().index, 1);
    }

    #[test]
    fn the_setting_turns_the_gpu_off_and_nothing_else_does() {
        assert!(disabled(Some("cpu")));
        assert!(disabled(Some(" CPU ")));
        for v in [None, Some(""), Some("auto"), Some("gpu"), Some("cuda")] {
            assert!(!disabled(v), "{v:?}");
        }
    }

    #[test]
    fn a_process_that_did_not_ask_never_gets_a_gpu() {
        // The flag is process-wide and other tests run in this process, so only the default is asserted here.
        if !BULK.load(Ordering::Relaxed) {
            assert!(!gpu_allowed());
        }
    }

    /// Resolve the GPU module path strictly inside `state`, ignoring ambient env overrides.
    fn test_gpu_module_path(state: &Path) -> PathBuf {
        let path = footnote_core::state::gpu_dir_with(state, |_| None).join(gpu_module_file_name());
        assert!(
            path.starts_with(state),
            "test GPU module path escapes {}: {}",
            state.display(),
            path.display()
        );
        path
    }

    /// Resolve the GPU plugin receipt path strictly inside `state`, ignoring ambient env overrides.
    fn test_gpu_receipt_path(state: &Path) -> PathBuf {
        let path = footnote_core::state::plugins_dir_with(state, |_| None)
            .join(GPU_PLUGIN_ID)
            .join("installed.json");
        assert!(
            path.starts_with(state),
            "test GPU receipt path escapes {}: {}",
            state.display(),
            path.display()
        );
        path
    }

    /// Read a receipt directly from an injected test path without consulting ambient env overrides.
    fn read_gpu_receipt_at(
        path: &Path,
    ) -> Result<(footnote_core::plugin_verify::PluginReceipt, Stamp), String> {
        footnote_core::no_links(path).map_err(|e| format!("{e:#}"))?;
        let file = footnote_core::state::open_regular_read(path).map_err(|e| format!("{e:#}"))?;
        let meta = file.metadata().map_err(|e| format!("{e:#}"))?;
        if !meta.is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        use std::io::Read as _;
        let max = footnote_core::plugin_verify::MAX_RECEIPT_BYTES;
        let mut bytes = Vec::new();
        file.take(max + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("{e:#}"))?;
        if bytes.len() as u64 > max {
            return Err(format!("{} exceeds MAX_RECEIPT_BYTES", path.display()));
        }
        let raw: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| format!("{e:#}"))?;
        let text = |key: &str| {
            raw.get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("install receipt {} has no {key}", path.display()))
        };
        let receipt = footnote_core::plugin_verify::PluginReceipt {
            id: text("id")?,
            version: text("version")?,
            abi_version: raw
                .get("abi_version")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| format!("install receipt {} has no abi_version", path.display()))?,
            platform: text("platform")?,
            sha256: text("sha256")?.to_ascii_lowercase(),
            raw,
            stamp: (meta.len(), meta.modified().ok()),
        };
        let stamp = receipt.stamp;
        Ok((receipt, stamp))
    }

    /// Write the plugin manager's install receipt for the GPU add-on, with the given fields.
    fn write_receipt(state: &Path, version: &str, abi: u32, platform: &str, sha256: &str) {
        let path = test_gpu_receipt_path(state);
        assert!(path.starts_with(state));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let receipt = serde_json::json!({
            "id": GPU_PLUGIN_ID, "name": "Vulkan GPU acceleration", "platform": platform,
            "version": version, "abi_version": abi, "sha256": sha256, "size_bytes": 6,
            "source": "test", "path": test_gpu_module_path(state), "installed_at": 1, "verified_at": 1,
            "signature_key_id": null,
        });
        std::fs::write(path, receipt.to_string()).unwrap();
    }

    /// A module, its recorded hash and a receipt matching this engine, as `footnote gpu enable` leaves them.
    fn install_module(state: &Path, bytes: &[u8]) -> PathBuf {
        let file = test_gpu_module_path(state);
        assert!(file.starts_with(state));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, bytes).unwrap();
        let sum = footnote_core::hash(bytes);
        let hash_path = gpu_module_hash_path(&file);
        assert!(hash_path.starts_with(state));
        std::fs::write(hash_path, format!("{sum}\n")).unwrap();
        write_receipt(
            state,
            env!("CARGO_PKG_VERSION"),
            PLUGIN_ABI_VERSION,
            current_platform(),
            &sum,
        );
        file
    }

    /// A temporary state folder and a company policy file path (absent until written).
    fn state_with_policy() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().canonicalize().unwrap().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let policy = temp.path().join("policy.json");
        (temp, state, policy)
    }

    fn gpu_backend_in_at(state: &Path, policy: &Path) -> Option<PathBuf> {
        let module = test_gpu_module_path(state);
        let receipt = test_gpu_receipt_path(state);
        backend_in_with(module, false, Some(policy.to_path_buf()), || {
            read_gpu_receipt_at(&receipt)
        })
    }

    #[test]
    fn the_vulkan_module_is_found_only_where_it_is_installed() {
        let (_t, state, policy) = state_with_policy();
        assert_eq!(gpu_backend_in_at(&state, &policy), None);
        let file = install_module(&state, b"module");
        assert_eq!(gpu_backend_in_at(&state, &policy), Some(file.clone()));
        // A second call with the module unchanged gives the same answer from the cached check.
        assert_eq!(gpu_backend_in_at(&state, &policy), Some(file));
    }

    #[test]
    fn a_vulkan_module_that_differs_from_its_recorded_hash_is_not_loaded() {
        let (_t, state, policy) = state_with_policy();
        let file = install_module(&state, b"module");
        assert_eq!(gpu_backend_in_at(&state, &policy), Some(file.clone()));
        std::fs::write(&file, b"another module").unwrap();
        assert_eq!(gpu_backend_in_at(&state, &policy), None);
    }

    #[test]
    fn a_vulkan_module_without_a_matching_receipt_is_not_loaded() {
        let (_t, state, policy) = state_with_policy();
        let file = install_module(&state, b"module");
        let sum = footnote_core::hash(b"module");
        let engine = env!("CARGO_PKG_VERSION");
        assert_eq!(gpu_backend_in_at(&state, &policy), Some(file.clone()));

        let receipt_path = test_gpu_receipt_path(&state);
        assert!(receipt_path.starts_with(&state));
        std::fs::remove_file(&receipt_path).unwrap();
        assert_eq!(gpu_backend_in_at(&state, &policy), None, "missing receipt");

        let other_sum = footnote_core::hash(b"other");
        let bad = [
            (
                "ABI",
                engine,
                PLUGIN_ABI_VERSION + 1,
                current_platform(),
                sum.as_str(),
            ),
            (
                "engine version",
                "0.9.0",
                PLUGIN_ABI_VERSION,
                current_platform(),
                sum.as_str(),
            ),
            (
                "platform",
                engine,
                PLUGIN_ABI_VERSION,
                "plan9-mips",
                sum.as_str(),
            ),
            (
                "SHA-256",
                engine,
                PLUGIN_ABI_VERSION,
                current_platform(),
                other_sum.as_str(),
            ),
        ];
        for (what, version, abi, platform, sha) in bad {
            write_receipt(&state, version, abi, platform, sha);
            assert_eq!(gpu_backend_in_at(&state, &policy), None, "{what} mismatch");
            let (r, _) = read_gpu_receipt_at(&receipt_path).unwrap();
            let why = check_gpu_receipt(&r, &sum).unwrap_err();
            assert!(why.contains(what), "{what}: {why}");
        }

        std::fs::write(&receipt_path, "{not json").unwrap();
        assert_eq!(
            gpu_backend_in_at(&state, &policy),
            None,
            "malformed receipt"
        );

        // The matching receipt again: loaded, and the file was never rewritten by a load.
        write_receipt(&state, engine, PLUGIN_ABI_VERSION, current_platform(), &sum);
        let before = std::fs::read(&receipt_path).unwrap();
        assert_eq!(gpu_backend_in_at(&state, &policy), Some(file));
        assert_eq!(std::fs::read(&receipt_path).unwrap(), before);
    }

    #[test]
    fn a_policy_forbidding_the_plugin_after_install_stops_the_load() {
        let (_t, state, policy) = state_with_policy();
        let file = install_module(&state, b"module");
        assert_eq!(gpu_backend_in_at(&state, &policy), Some(file.clone()));
        assert!(!gpu_disabled_in_at(&state, None, Some(policy.clone())));
        for rule in [
            r#"{"plugins": {"gpu-vulkan": {"action": "forbid", "reason": "managed"}}}"#,
            r#"{"plugins": {"*": {"action": "forbid"}}}"#,
            r#"{"plugins": {"gpu-vulkan": {"action": "maybe"}}}"#,
        ] {
            std::fs::write(&policy, rule).unwrap();
            assert_eq!(gpu_backend_in_at(&state, &policy), None, "{rule}");
            assert!(
                gpu_disabled_in_at(&state, None, Some(policy.clone())),
                "{rule}"
            );
            let reason = disabled_reason_at(&state, None, Some(policy.clone())).unwrap();
            assert!(reason.contains("policy"), "{rule}: {reason}");
        }
        std::fs::write(
            &policy,
            r#"{"plugins": {"gpu-vulkan": {"action": "allow"}}}"#,
        )
        .unwrap();
        assert_eq!(gpu_backend_in_at(&state, &policy), Some(file));
    }

    #[test]
    fn a_vulkan_module_with_no_recorded_hash_is_not_loaded() {
        let (_t, state, policy) = state_with_policy();
        let file = test_gpu_module_path(&state);
        assert!(file.starts_with(&state));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"module").unwrap();
        assert_eq!(gpu_backend_in_at(&state, &policy), None);
        let hash_path = gpu_module_hash_path(&file);
        assert!(hash_path.starts_with(&state));
        std::fs::write(hash_path, "not a hash").unwrap();
        assert_eq!(gpu_backend_in_at(&state, &policy), None);
    }

    #[test]
    fn the_vulkan_module_is_rejected_through_a_linked_directory() {
        let (_t, state, policy) = state_with_policy();
        let real_dir = state.join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let module = test_gpu_module_path(&state);
        std::fs::File::create(real_dir.join(module.file_name().unwrap())).unwrap();
        let gpu = module.parent().unwrap();
        assert!(gpu.starts_with(&state));
        #[cfg(windows)]
        {
            let output = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(gpu)
                .arg(&real_dir)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, gpu).unwrap();
        assert!(module.is_file());
        assert_eq!(gpu_backend_in_at(&state, &policy), None);
    }

    #[test]
    fn a_symlink_is_rejected_as_the_vulkan_module() {
        let (_t, state, policy) = state_with_policy();
        let target = state.join("empty");
        std::fs::File::create(&target).unwrap();
        let module = test_gpu_module_path(&state);
        assert!(module.starts_with(&state));
        std::fs::create_dir_all(module.parent().unwrap()).unwrap();
        #[cfg(windows)]
        if let Err(err) = std::os::windows::fs::symlink_file(&target, &module) {
            assert_eq!(err.raw_os_error(), Some(1314), "{err}");
            eprintln!("skipped: Windows did not grant permission to create a file symlink");
            return;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &module).unwrap();
        assert!(module.is_file());
        assert_eq!(gpu_backend_in_at(&state, &policy), None);
    }

    #[test]
    fn gpu_policy_lock_overrides_malformed_library_settings() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("library.json"), "[").unwrap();

        let policy_path = temp.path().join("policy.json");
        std::fs::write(
            &policy_path,
            r#"{"library.embed_gpu": {"value": false, "reason": "managed"}}"#,
        )
        .unwrap();

        assert!(gpu_disabled_in_at(&state, None, Some(policy_path.clone())));
        let reason =
            disabled_reason_at(&state, None, Some(policy_path)).expect("expected policy reason");
        assert!(reason.contains("policy"), "unexpected reason: {reason}");
    }

    #[test]
    fn malformed_policy_file_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();

        let policy_path = temp.path().join("policy.json");
        std::fs::write(&policy_path, "{not json").unwrap();

        assert!(gpu_disabled_in_at(&state, None, Some(policy_path.clone())));
        let reason =
            disabled_reason_at(&state, None, Some(policy_path)).expect("expected policy reason");
        assert!(reason.contains("policy"), "unexpected reason: {reason}");
    }

    #[test]
    fn off_reason_names_the_policy_not_the_environment_variable() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let policy_path = temp.path().join("policy.json");
        std::fs::write(
            &policy_path,
            r#"{"library.embed_gpu": {"value": false, "reason": "managed"}}"#,
        )
        .unwrap();

        for installed in [false, true] {
            for state in [Some(state.as_path()), None] {
                let reason = off_reason_in(installed, state, None, Some(policy_path.clone()))
                    .expect("expected a reason");
                assert!(reason.contains("policy"), "unexpected reason: {reason}");
            }
        }
    }

    #[test]
    fn off_reason_without_a_state_folder_does_not_invent_the_environment_variable() {
        let temp = tempfile::tempdir().unwrap();
        let policy_path = temp.path().join("policy.json");
        std::fs::write(&policy_path, "{}").unwrap();
        assert_eq!(
            off_reason_in(true, None, None, Some(policy_path.clone())),
            None
        );
        assert_eq!(
            off_reason_in(false, None, None, Some(policy_path.clone())).as_deref(),
            Some(NOT_INSTALLED)
        );
        assert_eq!(
            off_reason_in(true, None, Some("cpu"), Some(policy_path)).as_deref(),
            Some("FOOTNOTE_EMBED_DEVICE=cpu")
        );
    }

    #[test]
    fn describe_does_not_mutate_bulk_flag() {
        const CHILD: &str = "FOOTNOTE_DEVICE_TEST_DESCRIBE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let t = tempfile::tempdir().unwrap();
            let state = t.path().canonicalize().unwrap().join("state");
            std::fs::create_dir_all(&state).unwrap();
            install_module(&state, b"fake-vulkan");
            // Also install a fake GGUF runtime receipt so `gpu_installed()` is true and `describe()` probes.
            #[cfg(feature = "llama")]
            {
                let dir = crate::llama::runtime_dir(&state);
                assert!(
                    dir.starts_with(&state),
                    "runtime dir escapes test state: {}",
                    dir.display()
                );
                let receipt_path = crate::llama::runtime_receipt_path(&state);
                assert!(
                    receipt_path.starts_with(&state),
                    "runtime receipt path escapes test state: {}",
                    receipt_path.display()
                );
                std::fs::create_dir_all(&dir).unwrap();
                let mut files = Vec::new();
                let mut names = crate::llama::runtime_dependency_files();
                if let Some(variant) = crate::llama::host_cpu_variant() {
                    names.push(crate::llama::cpu_module_file(variant));
                }
                for name in &names {
                    let bytes = format!("{name} bytes");
                    std::fs::write(dir.join(name), &bytes).unwrap();
                    files.push(serde_json::json!({
                        "name": name,
                        "sha256": footnote_core::hash(bytes.as_bytes()),
                        "size_bytes": bytes.len(),
                    }));
                }
                let library = crate::llama::runtime_library_file();
                std::fs::write(dir.join(&library), b"runtime library").unwrap();
                let receipt = serde_json::json!({
                    "id": crate::llama::RUNTIME_PLUGIN_ID,
                    "name": "GGUF runtime (llama.cpp)",
                    "platform": current_platform(),
                    "version": env!("CARGO_PKG_VERSION"),
                    "abi_version": crate::llama::RUNTIME_ABI_VERSION,
                    "sha256": footnote_core::hash(b"runtime library"),
                    "size_bytes": 15,
                    "source": "test",
                    "path": dir.join(&library),
                    "installed_at": 0,
                    "verified_at": 0,
                    "signature_key_id": null,
                    "manifest_verified": false,
                    "files": files,
                });
                std::fs::write(&receipt_path, receipt.to_string()).unwrap();
            }
            // SAFETY: child process runs this single test with no concurrent env readers.
            unsafe { std::env::set_var("FOOTNOTE_STATE_DIR", &state) };
            assert!(!BULK.load(Ordering::Relaxed));
            let _ = describe_with(None, || {
                Ok(vec![Candidate {
                    index: 0,
                    name: "Mock GPU".into(),
                    backend: if cfg!(target_os = "macos") {
                        "Metal".into()
                    } else {
                        "Vulkan".into()
                    },
                    discrete: true,
                    memory_free: 2 * MIN_FREE_BYTES,
                }])
            });
            assert!(
                !BULK.load(Ordering::Relaxed),
                "device::describe_with() must not mutate global BULK"
            );
            if cfg!(any(target_os = "macos", feature = "gpu-module")) {
                assert!(off_reason().is_none(), "{:?}", off_reason());
                let _ = describe();
                assert!(
                    !BULK.load(Ordering::Relaxed),
                    "device::describe() must not mutate global BULK"
                );
            }
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "device::tests::describe_does_not_mutate_bulk_flag",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("FOOTNOTE_EMBED_DEVICE")
            .env_remove("FOOTNOTE_POLICY_FILE")
            .env_remove("FOOTNOTE_RUNTIME_DIR")
            .env_remove("FOOTNOTE_PLUGINS_DIR")
            .env_remove("FOOTNOTE_MODELS_DIR")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn macos_metal_is_not_blocked_by_missing_vulkan_module() {
        assert!(gpu_installed_with(GpuPlatform::MacOs, || false, || true));
        assert!(!gpu_installed_with(GpuPlatform::MacOs, || false, || false));
        assert!(!gpu_installed_with(
            GpuPlatform::Other {
                has_gpu_module_feature: true
            },
            || false,
            || true
        ));
        assert!(gpu_installed_with(
            GpuPlatform::Other {
                has_gpu_module_feature: true
            },
            || true,
            || true
        ));
    }

    #[test]
    fn gpu_backend_honors_runtime_and_sibling_plugins_overrides_and_refuses_links() {
        const CHILD: &str = "FOOTNOTE_DEVICE_OVERRIDE_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            let tmp = tempfile::tempdir().unwrap();
            let empty_state = tmp.path().canonicalize().unwrap().join("empty-state");
            std::fs::create_dir_all(&empty_state).unwrap();
            match mode.as_str() {
                "valid" => {
                    let expected = std::path::absolute(gpu_module_path(&empty_state)).unwrap();
                    assert_eq!(gpu_backend_in(&empty_state), Some(expected));
                }
                "refused" => {
                    assert_eq!(gpu_backend_in(&empty_state), None);
                }
                other => panic!("unexpected child mode: {other}"),
            }
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let rt_root = tmp.path().canonicalize().unwrap().join("shared-runtime");
        std::fs::create_dir_all(&rt_root).unwrap();
        // Install GPU module and receipt into `rt_root` (a state-shaped root with gpu/ and plugins/).
        let module = install_module(&rt_root, b"verified-vulkan-module");
        assert!(module.starts_with(rt_root.join("gpu")));

        let run_child = |mode: &str, env_var: &str, val: &Path| {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "device::tests::gpu_backend_honors_runtime_and_sibling_plugins_overrides_and_refuses_links",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env_remove("FOOTNOTE_EMBED_DEVICE")
                .env("FOOTNOTE_POLICY_FILE", tmp.path().join("no-policy.json"))
                .env_remove("FOOTNOTE_RUNTIME_DIR")
                .env_remove("FOOTNOTE_PLUGINS_DIR")
                .env_remove("FOOTNOTE_MODELS_DIR")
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

        // Works via FOOTNOTE_RUNTIME_DIR and via sibling ../gpu of FOOTNOTE_PLUGINS_DIR.
        run_child("valid", "FOOTNOTE_RUNTIME_DIR", &rt_root);
        run_child("valid", "FOOTNOTE_PLUGINS_DIR", &rt_root.join("plugins"));

        // Linked gpu/ sibling under a fresh root with real plugins/ must be refused by no_links.
        let link_root = tmp.path().canonicalize().unwrap().join("link-gpu-root");
        std::fs::create_dir_all(link_root.join("plugins").join(GPU_PLUGIN_ID)).unwrap();
        std::fs::copy(
            rt_root
                .join("plugins")
                .join(GPU_PLUGIN_ID)
                .join("installed.json"),
            link_root
                .join("plugins")
                .join(GPU_PLUGIN_ID)
                .join("installed.json"),
        )
        .unwrap();
        let link_gpu = link_root.join("gpu");
        #[cfg(windows)]
        {
            let ok = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_gpu)
                .arg(rt_root.join("gpu"))
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(rt_root.join("gpu"), &link_gpu).unwrap();
        }
        run_child(
            "refused",
            "FOOTNOTE_PLUGINS_DIR",
            &link_root.join("plugins"),
        );

        // Tampered module in override dir must be refused.
        std::fs::write(&module, b"tampered-vulkan-module").unwrap();
        run_child("refused", "FOOTNOTE_RUNTIME_DIR", &rt_root);
    }
}
