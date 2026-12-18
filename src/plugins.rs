//! Engine plugins (#388): optional parts of the engine that are downloaded apart from it, with consent, from the project's
//! own release, and checked before they are placed and before they are used.
//!
//! Each engine version carries the manifest of the plugins it can use (`catalog`). A plugin is installed by:
//!
//! 1. checking the company policy (`plugins` in `policy.json`: forbid, allow or pre-approve);
//! 2. asking for consent: without `--yes` (or a pre-approval) nothing is fetched and the offer is returned instead;
//! 3. reading the release over HTTPS, its `.sha256` and its Ed25519 `.sig` (#560), and refusing a checksum the signature
//!    does not cover or that differs from a SHA-256 pinned in the engine, before the file itself is downloaded;
//! 4. when the release publishes `plugins-manifest.json`, checking its signature and refusing an entry for this plugin that
//!    is missing, repeated or differs (name, version, ABI, SHA-256), also before the download; a manifest without its
//!    `.sig`, or a `.sig` without its manifest, is refused;
//! 5. downloading to `<file>.part` (no more than the manifest's size), checking the file's size, SHA-256 and signature
//!    again, and renaming it into place;
//! 6. recording `<file>.sha256` beside it and the install receipt `<state>/plugins/<id>/installed.json`.
//!
//! A plugin can have several files (the GGUF runtime, #458: its library, llama.cpp's and the one CPU module for this processor):
//! each one has its own `.sha256`, `.sig` and manifest entry, every one is checked before the first is downloaded, and the
//! receipt records each file's SHA-256.
//!
//! Offline machines install from a file (`--from`), with its `.sig` beside it or given with `--sig`; no request is made. The
//! other files of a plugin are read from the same folder, each with its `.sig` beside it.
//! Every change takes `<state>/plugins-change.lock`. Before use, `verify_readonly` checks the policy, the receipt against
//! this engine (ABI, version, platform) and the file against the receipt (SHA-256), and refuses anything that differs; it
//! never writes. The search engine runs the same checks for the GPU module before each load
//! (`footnote_search::device::gpu_backend_in`), from the constants it shares with this module.
use anyhow::{Context, Result, bail, ensure};
use footnote_core::config::{PluginPolicyAction, PluginPolicyRule};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The Vulkan GPU embedding add-on (#677), the first plugin.
pub const GPU_VULKAN: &str = footnote_search::device::GPU_PLUGIN_ID;
/// The GGUF runtime (#458): llama.cpp for GGUF embedding models, loaded by the engine only after its files are verified.
#[cfg(feature = "llama")]
pub const GGUF_RUNTIME: &str = footnote_search::llama::RUNTIME_PLUGIN_ID;
/// The optional PDFium plugin (#650): in-process digital PDF text extraction without a Python `.venv`.
#[cfg(feature = "library")]
pub const PDFIUM: &str = footnote_library::pdf::PDFIUM_PLUGIN_ID;
#[cfg(not(feature = "library"))]
pub const PDFIUM: &str = "pdfium";
/// The optional ONNX Runtime plugin (#649): dynamic ONNX Runtime library for `ort-dynamic` builds.
pub const ONNXRUNTIME: &str = footnote_search::encoder::ORT_PLUGIN_ID;
/// The optional C++ tree-sitter grammar plugin (#386): dynamic C++ parsing without linking `tree-sitter-cpp`.
#[cfg(feature = "code")]
pub const LANG_CPP: &str = footnote_code::LANG_CPP_PLUGIN_ID;
#[cfg(not(feature = "code"))]
pub const LANG_CPP: &str = "lang-cpp";
/// The plugin ABI this engine loads.
pub const ABI_VERSION: u32 = footnote_search::device::PLUGIN_ABI_VERSION;
#[cfg(feature = "library")]
const PDFIUM_ABI_VERSION: u32 = footnote_library::pdf::PDFIUM_ABI_VERSION;
#[cfg(not(feature = "library"))]
const PDFIUM_ABI_VERSION: u32 = 1;
const ONNXRUNTIME_ABI_VERSION: u32 = footnote_search::encoder::ORT_ABI_VERSION;
#[cfg(feature = "code")]
const LANG_CPP_ABI_VERSION: u32 = footnote_code::LANG_CPP_ABI_VERSION;
#[cfg(not(feature = "code"))]
const LANG_CPP_ABI_VERSION: u32 = 1;
/// This build's platform, as release files name it.
pub use footnote_search::device::current_platform;

const RELEASE_API_BASE: &str = "https://gitlab.com/api/v4/projects/johanproust%2Ffootnote/releases";
const RELEASE_PAGE_BASE: &str = "https://gitlab.com/johanproust/footnote/-/releases";
const USER_AGENT: &str = "footnote-plugins";
const MAX_RECEIPT_BYTES: u64 = 16 * 1024;
/// The signed list of the plugin files a release ships (`scripts/plugins_manifest.py`).
const MANIFEST_NAME: &str = "plugins-manifest.json";
const MANIFEST_FORMAT: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;

#[cfg(windows)]
const GPU_ASSET: &str = "ggml-vulkan.dll";
#[cfg(target_os = "macos")]
const GPU_ASSET: &str = "libggml-vulkan.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const GPU_ASSET: &str = "libggml-vulkan.so";

#[cfg(windows)]
const PDFIUM_ASSET: &str = "pdfium.dll";
#[cfg(target_os = "macos")]
const PDFIUM_ASSET: &str = "libpdfium.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const PDFIUM_ASSET: &str = "libpdfium.so";

#[cfg(feature = "code")]
const LANG_CPP_ASSET: &str = footnote_code::LANG_CPP_ASSET;
#[cfg(all(not(feature = "code"), windows, target_arch = "aarch64"))]
const LANG_CPP_ASSET: &str = "footnote-lang-cpp-aarch64-pc-windows-msvc.dll";
#[cfg(all(not(feature = "code"), windows, not(target_arch = "aarch64")))]
const LANG_CPP_ASSET: &str = "footnote-lang-cpp-x86_64-pc-windows-msvc.dll";
#[cfg(all(not(feature = "code"), target_os = "macos", target_arch = "aarch64"))]
const LANG_CPP_ASSET: &str = "footnote-lang-cpp-aarch64-apple-darwin.dylib";
#[cfg(all(not(feature = "code"), target_os = "macos", target_arch = "x86_64"))]
const LANG_CPP_ASSET: &str = "footnote-lang-cpp-x86_64-apple-darwin.dylib";
#[cfg(all(
    not(feature = "code"),
    unix,
    not(target_os = "macos"),
    target_arch = "aarch64"
))]
const LANG_CPP_ASSET: &str = "footnote-lang-cpp-aarch64-unknown-linux-gnu.so";
#[cfg(all(
    not(feature = "code"),
    unix,
    not(target_os = "macos"),
    not(target_arch = "aarch64")
))]
const LANG_CPP_ASSET: &str = "footnote-lang-cpp-x86_64-unknown-linux-gnu.so";

/// Estimated download size of the PDFium shared library (ADR 0017: 7.47 MiB on Windows).
const PDFIUM_ESTIMATED_BYTES: u64 = 7_830_000;
/// Estimated download size of the ONNX Runtime shared library (#649).
const ONNXRUNTIME_ESTIMATED_BYTES: u64 = 18_000_000;
/// Estimated download size of the C++ tree-sitter grammar shared library (#386).
const LANG_CPP_ESTIMATED_BYTES: u64 = 3_600_000;

/// Where a plugin's file goes in the state folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    /// `<state>/gpu/<asset>`, where the search engine looks for the GPU module.
    GpuModule,
    /// `<state>/plugins/<id>/<asset>`.
    PluginDir,
}

/// One entry of the plugin manifest compiled into the engine.
#[derive(Debug, Clone)]
pub struct PluginSpec {
    pub id: &'static str,
    pub name: &'static str,
    /// What the plugin does for the user.
    pub purpose: &'static str,
    /// Why it is offered on this machine.
    pub trigger: &'static str,
    pub platform: &'static str,
    /// The release file name; also the name signed in its `.sig`.
    pub asset_name: &'static str,
    /// Other release files placed beside `asset_name` in the plugin's folder, each with its own `.sha256`, `.sig` and manifest
    /// entry under this id (#458).
    pub companions: &'static [&'static str],
    /// The release the plugin comes from: the engine's own version.
    pub version: String,
    pub abi_version: u32,
    pub estimated_bytes: u64,
    /// A SHA-256 fixed at build time: the file must have it, whatever the release says.
    pub pinned_sha256: Option<&'static str>,
    pub install_kind: InstallKind,
    pub release_base_url: &'static str,
    /// The background job that reports the download's progress.
    pub job_kind: &'static str,
}

impl PluginSpec {
    /// Where the plugin's file is placed.
    pub fn binary_path(&self, state: &Path) -> PathBuf {
        match self.install_kind {
            InstallKind::GpuModule => footnote_search::device::gpu_module_path(state),
            InstallKind::PluginDir => plugin_dir(state, self.id).join(self.asset_name),
        }
    }

    /// Every release file of the plugin: the main one, then its companions.
    pub fn files(&self) -> Vec<&'static str> {
        std::iter::once(self.asset_name)
            .chain(self.companions.iter().copied())
            .collect()
    }

    /// Where release file `name` of this plugin is placed: beside the main file.
    fn file_path(&self, state: &Path, name: &str) -> PathBuf {
        self.binary_path(state).with_file_name(name)
    }

    /// The GitLab Releases API address of this plugin's release. Debug builds let local tests point elsewhere.
    pub fn release_api_url(&self) -> String {
        #[cfg(debug_assertions)]
        if let Some(url) = std::env::var("FOOTNOTE_GPU_RELEASE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            return url;
        }
        format!("{}/v{}", self.release_base_url, self.version)
    }

    /// The release page a person can open to see where the plugin comes from.
    fn release_page(&self) -> String {
        format!("{RELEASE_PAGE_BASE}/v{}", self.version)
    }

    fn verification(&self) -> String {
        let keys: Vec<String> = crate::signing::runtime_pinned_keys()
            .iter()
            .filter_map(|k| crate::signing::unhex(k))
            .map(|raw| crate::signing::key_id(&raw))
            .collect();
        let base = format!(
            "the file's SHA-256 and its Ed25519 signature by a pinned Footnote release key (key id {}) are checked before the file is placed; the recorded SHA-256, engine version, ABI and company policy are checked again before each load or use",
            keys.join(", ")
        );
        match self.pinned_sha256 {
            Some(_) => format!("{base}; SHA-256 pinned in this engine"),
            None => base,
        }
    }

    /// The id and file name are plain names, so neither can reach outside the state folder.
    fn validate(&self) -> Result<()> {
        ensure!(safe_name(self.id), "unexpected plugin id {:?}", self.id);
        let files = self.files();
        for (i, name) in files.iter().enumerate() {
            ensure!(safe_name(name), "unexpected plugin file name {name:?}");
            ensure!(
                *name != "installed.json" && !files[..i].contains(name),
                "plugin file name {name:?} is used twice"
            );
        }
        Ok(())
    }
}

/// Lowercase ASCII letters, digits, `-`, `_` and `.`; no `..`, no leading dot, at most 128 bytes.
fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && !s.contains("..")
        && s.bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.'))
}

/// A SHA-256 for the GPU module fixed at build time (`FOOTNOTE_PLUGIN_PINNED_SHA256_GPU_VULKAN`), when it is 64 lowercase hex.
fn pinned_gpu_sha256() -> Option<&'static str> {
    option_env!("FOOTNOTE_PLUGIN_PINNED_SHA256_GPU_VULKAN")
        .filter(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// The GPU add-on's manifest entry for release `version`.
pub(crate) fn gpu_spec(version: &str) -> PluginSpec {
    PluginSpec {
        id: GPU_VULKAN,
        name: "Vulkan GPU acceleration",
        purpose: "Accelerate Library document embeddings on a discrete Vulkan GPU (~6x faster bulk indexing)",
        trigger: "Discrete GPU with Vulkan driver present",
        platform: current_platform(),
        asset_name: GPU_ASSET,
        version: version.to_string(),
        abi_version: ABI_VERSION,
        companions: &[],
        estimated_bytes: 44_000_000,
        pinned_sha256: pinned_gpu_sha256(),
        install_kind: InstallKind::GpuModule,
        release_base_url: RELEASE_API_BASE,
        job_kind: "gpu.download",
    }
}

/// The GGUF runtime's files on this machine: its library, then llama.cpp's libraries and the CPU module this processor runs
/// (`None` on a platform the runtime is not built for). Computed once; the names live for the process.
#[cfg(feature = "llama")]
fn gguf_files() -> Option<(&'static str, &'static [&'static str])> {
    use footnote_search::llama as rt;
    static FILES: std::sync::OnceLock<Option<(&'static str, &'static [&'static str])>> =
        std::sync::OnceLock::new();
    *FILES.get_or_init(|| {
        let variant = rt::host_cpu_variant()?;
        let library: &'static str = rt::runtime_library_file().leak();
        let mut companions: Vec<&'static str> = rt::runtime_dependency_files()
            .into_iter()
            .map(|s| &*s.leak())
            .collect();
        companions.push(rt::cpu_module_file(variant).leak());
        Some((library, companions.leak()))
    })
}

/// The download size of the GGUF runtime with one CPU module, measured on the 0.17.0 build (#458).
#[cfg(feature = "llama")]
const GGUF_ESTIMATED_BYTES: u64 = if cfg!(windows) { 5_100_000 } else { 7_100_000 };

/// The GGUF runtime's manifest entry for release `version`, `None` on a platform it is not built for.
#[cfg(feature = "llama")]
pub(crate) fn gguf_spec(version: &str) -> Option<PluginSpec> {
    let (library, companions) = gguf_files()?;
    Some(PluginSpec {
        id: GGUF_RUNTIME,
        name: "GGUF runtime (llama.cpp)",
        purpose: "Run GGUF embedding models (jina-v5-nano, imported .gguf files) through llama.cpp; the default ONNX models do not need it",
        trigger: "A GGUF embedding model was selected",
        platform: current_platform(),
        asset_name: library,
        companions,
        version: version.to_string(),
        abi_version: footnote_search::llama::RUNTIME_ABI_VERSION,
        estimated_bytes: GGUF_ESTIMATED_BYTES,
        pinned_sha256: None,
        install_kind: InstallKind::PluginDir,
        release_base_url: RELEASE_API_BASE,
        job_kind: "gguf.download",
    })
}

/// The PDFium plugin's manifest entry for release `version`.
pub(crate) fn pdfium_spec(version: &str) -> PluginSpec {
    PluginSpec {
        id: PDFIUM,
        name: "PDFium PDF extractor",
        purpose: "Extract text from digital PDFs in-process without a Python .venv",
        trigger: "A Library folder holds PDF documents and no local PDFium is installed",
        platform: current_platform(),
        asset_name: PDFIUM_ASSET,
        companions: &[],
        version: version.to_string(),
        abi_version: PDFIUM_ABI_VERSION,
        estimated_bytes: PDFIUM_ESTIMATED_BYTES,
        pinned_sha256: None,
        install_kind: InstallKind::PluginDir,
        release_base_url: RELEASE_API_BASE,
        job_kind: "pdfium.download",
    }
}

/// The ONNX Runtime plugin's manifest entry for release `version` (#649).
pub(crate) fn onnxruntime_spec(version: &str) -> PluginSpec {
    PluginSpec {
        id: ONNXRUNTIME,
        name: "ONNX Runtime",
        purpose: "Run built-in ONNX embedding models (bekko-a8m, gte-small) in ort-dynamic builds",
        trigger: "An ONNX embedding model is loaded in an ort-dynamic build",
        platform: current_platform(),
        asset_name: footnote_search::encoder::ORT_ASSET,
        companions: &[],
        version: version.to_string(),
        abi_version: ONNXRUNTIME_ABI_VERSION,
        estimated_bytes: ONNXRUNTIME_ESTIMATED_BYTES,
        pinned_sha256: None,
        install_kind: InstallKind::PluginDir,
        release_base_url: RELEASE_API_BASE,
        job_kind: "onnxruntime.download",
    }
}

/// The C++ tree-sitter grammar plugin's manifest entry for release `version` (#386).
pub(crate) fn lang_cpp_spec(version: &str) -> PluginSpec {
    PluginSpec {
        id: LANG_CPP,
        name: "C++ tree-sitter grammar",
        purpose: "Index C++ sources and headers (.cpp, .cc, .cxx, .hpp, .hh, .hxx) in Footnote Code without bundling tree-sitter-cpp",
        trigger: "A Code project holds C++ source or header files",
        platform: current_platform(),
        asset_name: LANG_CPP_ASSET,
        companions: &[],
        version: version.to_string(),
        abi_version: LANG_CPP_ABI_VERSION,
        estimated_bytes: LANG_CPP_ESTIMATED_BYTES,
        pinned_sha256: None,
        install_kind: InstallKind::PluginDir,
        release_base_url: RELEASE_API_BASE,
        job_kind: "lang-cpp.download",
    }
}

/// The plugins this engine knows.
pub fn catalog() -> Vec<PluginSpec> {
    let specs = vec![
        gpu_spec(env!("CARGO_PKG_VERSION")),
        pdfium_spec(env!("CARGO_PKG_VERSION")),
        onnxruntime_spec(env!("CARGO_PKG_VERSION")),
        lang_cpp_spec(env!("CARGO_PKG_VERSION")),
    ];
    #[cfg(feature = "llama")]
    let specs: Vec<PluginSpec> = specs
        .into_iter()
        .chain(gguf_spec(env!("CARGO_PKG_VERSION")))
        .collect();
    specs
}

fn find(id: &str) -> Result<PluginSpec> {
    ensure!(safe_name(id), "unexpected plugin id {id:?}");
    catalog().into_iter().find(|s| s.id == id).with_context(|| {
        format!("unknown plugin {id}; `footnote plugins list` names the plugins of this engine")
    })
}

/// Where trust comes from for one operation: the policy file and the release keys.
pub(crate) struct Ctx {
    pub policy_file: Option<PathBuf>,
    /// Release public keys (64 hex).
    pub pinned: Vec<String>,
    /// Revoked key ids.
    pub revoked: Vec<String>,
}

impl Ctx {
    /// The production policy file and the release keys trusted by this build.
    pub(crate) fn runtime() -> Self {
        Self {
            policy_file: footnote_core::config::policy_path(),
            pinned: crate::signing::runtime_pinned_keys(),
            revoked: crate::signing::REVOKED_RELEASE_KEY_IDS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }

    /// Check `sig_text` for the release file `asset` at `version` whose SHA-256 is `sha256`.
    fn verify_asset(
        &self,
        sig_text: &str,
        asset: &str,
        version: &str,
        sha256: &str,
    ) -> Result<crate::signing::VerifiedSignature> {
        let pinned: Vec<&str> = self.pinned.iter().map(String::as_str).collect();
        let revoked: Vec<&str> = self.revoked.iter().map(String::as_str).collect();
        crate::signing::verify_detached(sig_text, asset, version, sha256, &pinned, &revoked)
    }
}

// --- Policy -------------------------------------------------------------------------------------------------------------

/// The policy rule for `spec`. For the GPU add-on, `library.embed_gpu` forced to `false` forbids it too.
fn policy_rule(
    spec: &PluginSpec,
    policy_file: Option<PathBuf>,
) -> Result<Option<PluginPolicyRule>> {
    let rule = footnote_core::config::plugin_policy_at(policy_file.clone(), spec.id)?;
    if spec.id == GPU_VULKAN
        && rule
            .as_ref()
            .is_none_or(|r| r.action != PluginPolicyAction::Forbid)
        && let Some(forced) =
            footnote_core::config::policy_arc_at(policy_file)?.get("library.embed_gpu")
        && forced["value"] == json!(false)
    {
        return Ok(Some(PluginPolicyRule {
            action: PluginPolicyAction::Forbid,
            reason: forced["reason"].as_str().map(str::to_string),
        }));
    }
    Ok(rule)
}

fn ensure_allowed(spec: &PluginSpec, rule: Option<&PluginPolicyRule>) -> Result<()> {
    if let Some(r) = rule.filter(|r| r.action == PluginPolicyAction::Forbid) {
        bail!(
            "plugin {} is forbidden by your company policy: {}",
            spec.id,
            r.reason.as_deref().unwrap_or("no reason given")
        );
    }
    Ok(())
}

fn policy_json(rule: &Result<Option<PluginPolicyRule>>) -> Value {
    match rule {
        Ok(Some(r)) => json!({"action": r.action.as_str(), "reason": r.reason}),
        Ok(None) => json!({"action": "allow", "reason": null}),
        Err(e) => json!({"error": format!("{e:#}")}),
    }
}

// --- Locks ----------------------------------------------------------------------------------------------------------------

/// An exclusive lock on a file, released on drop.
#[derive(Debug)]
pub(crate) struct FileLock(pub(crate) std::fs::File);

impl Drop for FileLock {
    fn drop(&mut self) {
        // Explicitly unlock before closing so Linux `flock(2)` releases the shared open file description immediately even
        // if a concurrently forked child still holds a duplicated fd.
        let _ = self.0.unlock();
    }
}

/// Take the lock at `path` without waiting; `busy` is the error when someone else holds it.
pub(crate) fn lock_file(path: &Path, busy: &'static str) -> Result<FileLock> {
    footnote_core::no_links(path)?;
    if let Some(dir) = path.parent() {
        crate::state::ensure_private_dir(dir)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    lock.try_lock().context(busy)?;
    Ok(FileLock(lock))
}

/// The locks one plugin change holds: the GPU add-on's own lock for the GPU module (shared with `gpu restart`), then the
/// plugin lock.
pub(crate) struct ChangeLocks {
    _gpu: Option<FileLock>,
    _plugins: FileLock,
}

pub(crate) fn change_lock(state: &Path, spec: &PluginSpec) -> Result<ChangeLocks> {
    let gpu = match spec.install_kind {
        InstallKind::GpuModule => Some(crate::gpu::lock_change(state)?),
        InstallKind::PluginDir => None,
    };
    let plugins = lock_file(
        &state.join("plugins-change.lock"),
        "another plugin change is in progress",
    )?;
    Ok(ChangeLocks {
        _gpu: gpu,
        _plugins: plugins,
    })
}

// --- Files and receipts ---------------------------------------------------------------------------------------------------

fn plugin_dir(state: &Path, id: &str) -> PathBuf {
    state.join("plugins").join(id)
}

fn receipt_path(state: &Path, id: &str) -> PathBuf {
    if id == GPU_VULKAN {
        return footnote_search::device::gpu_plugin_receipt_path(state);
    }
    plugin_dir(state, id).join("installed.json")
}

/// What was installed, from where, and when it was last checked: `<state>/plugins/<id>/installed.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Receipt {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub version: String,
    pub abi_version: u32,
    pub sha256: String,
    pub size_bytes: u64,
    pub source: String,
    pub path: PathBuf,
    /// Unix seconds.
    pub installed_at: u64,
    /// Unix seconds of the last successful check.
    pub verified_at: u64,
    pub signature_key_id: Option<String>,
    /// Whether the release's signed `plugins-manifest.json` listed this file. Receipts written before it read as `false`.
    #[serde(default)]
    pub manifest_verified: bool,
    /// The plugin's other files (its companions) and their SHA-256 (#458). Receipts written before it read as none.
    #[serde(default)]
    pub files: Vec<ReceiptFile>,
}

/// One companion file of an installed plugin.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReceiptFile {
    pub name: String,
    pub sha256: String,
    pub size_bytes: u64,
}

/// Write `bytes` to `path` through a private `<path>.part` renamed over it, so a reader sees the old file or the new one.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    footnote_core::no_links(path)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".part");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let res = (|| -> Result<()> {
        let mut f = footnote_core::state::create_private_file_new(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path).with_context(|| format!("could not record {}", path.display()))
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Record a file's verified SHA-256 beside it (`<file>.sha256`, #482); the engine refuses a GPU module without it.
pub(crate) fn record_hash(file: &Path, sha256: &str) -> Result<()> {
    write_atomic(
        &footnote_search::device::gpu_module_hash_path(file),
        format!("{sha256}\n").as_bytes(),
    )
}

/// Remove a file's recorded hash and any half-written copy of it.
pub(crate) fn remove_hash(file: &Path) {
    let sidecar = footnote_search::device::gpu_module_hash_path(file);
    let _ = std::fs::remove_file(sidecar.with_extension("sha256.part"));
    let _ = std::fs::remove_file(sidecar);
}

fn write_receipt(state: &Path, receipt: &Receipt) -> Result<()> {
    crate::state::ensure_private_dir(&plugin_dir(state, &receipt.id))?;
    write_atomic(
        &receipt_path(state, &receipt.id),
        &serde_json::to_vec_pretty(receipt)?,
    )
}

/// The receipt of plugin `id`, `None` when there is none. A link, a folder or an unreadable file is an error.
pub(crate) fn read_receipt(state: &Path, id: &str) -> Result<Option<Receipt>> {
    let path = receipt_path(state, id);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        Ok(_) => {}
    }
    let bytes = read_small_file(&path, MAX_RECEIPT_BYTES)?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("install receipt {} is not valid", path.display()))
        .map(Some)
}

/// Remove plugin `id`'s receipt and its folder when nothing else is left in it.
pub(crate) fn forget_receipt(state: &Path, id: &str) {
    let path = receipt_path(state, id);
    let _ = std::fs::remove_file(path.with_extension("json.part"));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(plugin_dir(state, id));
    let _ = std::fs::remove_dir(state.join("plugins"));
}

/// A regular file of at most `max` bytes, not reached through a link.
fn read_small_file(path: &Path, max: u64) -> Result<Vec<u8>> {
    use std::io::Read as _;
    footnote_core::no_links(path)?;
    let meta =
        std::fs::symlink_metadata(path).with_context(|| format!("read {}", path.display()))?;
    ensure!(meta.is_file(), "{} is not a regular file", path.display());
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= max,
        "{} is larger than {max} bytes",
        path.display()
    );
    Ok(bytes)
}

/// The result of placing a plugin's file.
#[derive(Debug, Clone)]
pub(crate) struct Installed {
    pub path: PathBuf,
    pub sha256: String,
    pub cached: bool,
    pub signature_key_id: Option<String>,
    pub source: String,
    /// Whether the release's signed `plugins-manifest.json` listed this file.
    pub manifest_verified: bool,
    /// The companions placed beside it.
    pub files: Vec<ReceiptFile>,
}

impl Installed {
    fn to_json(&self, spec: &PluginSpec) -> Value {
        json!({
            "id": spec.id, "path": self.path, "version": spec.version, "sha256": self.sha256,
            "cached": self.cached, "signature_key_id": self.signature_key_id, "source": self.source,
            "manifest_verified": self.manifest_verified, "files": self.files,
        })
    }
}

/// Record `installed` as the receipt of `spec`.
fn record_install(state: &Path, spec: &PluginSpec, installed: &Installed) -> Result<()> {
    let size_bytes = std::fs::metadata(&installed.path)?.len();
    let now = footnote_core::now_secs();
    write_receipt(
        state,
        &Receipt {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
            platform: spec.platform.to_string(),
            version: spec.version.clone(),
            abi_version: spec.abi_version,
            sha256: installed.sha256.clone(),
            size_bytes,
            source: installed.source.clone(),
            path: installed.path.clone(),
            installed_at: now,
            verified_at: now,
            signature_key_id: installed.signature_key_id.clone(),
            manifest_verified: installed.manifest_verified,
            files: installed.files.clone(),
        },
    )
}

fn check_pinned(spec: &PluginSpec, got: &str) -> Result<()> {
    if let Some(pinned) = spec.pinned_sha256 {
        ensure!(
            got == pinned,
            "the SHA-256 of {} ({got}) is not the one pinned in this engine ({pinned}); nothing was kept",
            spec.asset_name
        );
    }
    Ok(())
}

// --- Install from the release ---------------------------------------------------------------------------------------------

/// The release addresses of one plugin file: the file, its `.sha256` and its `.sig`.
struct AssetLinks {
    name: &'static str,
    file: String,
    sha256: String,
    sig: String,
    /// The size GitLab gives, when it gives one.
    size: Option<u64>,
}

/// The release files of a plugin, and the release's signed plugin manifest.
struct ReleaseFiles {
    /// The main file first, then the companions.
    assets: Vec<AssetLinks>,
    /// The addresses of `plugins-manifest.json` and its `.sig`; `None` for a release published before the manifest.
    manifest: Option<(String, String)>,
}

/// `plugins-manifest.json` as `scripts/plugins_manifest.py` writes it.
#[derive(Debug, Clone, Deserialize)]
struct Manifest {
    format: u32,
    version: String,
    plugins: Vec<ManifestEntry>,
}

/// Shared release metadata and verified manifest cache across a multi-plugin upgrade batch.
#[derive(Default)]
struct ReleaseCache {
    releases: std::collections::HashMap<String, Value>,
    manifests: std::collections::HashMap<(String, String, String), Manifest>,
}

/// One plugin file of a release.
#[derive(Debug, Clone, Deserialize)]
struct ManifestEntry {
    id: String,
    platform: String,
    asset: String,
    version: String,
    abi_version: u32,
    size: u64,
    sha256: String,
}

fn release_files_cached(
    release_api_url: &str,
    spec: &PluginSpec,
    cache: &mut ReleaseCache,
) -> Result<ReleaseFiles> {
    let version = &spec.version;
    if !cache.releases.contains_key(release_api_url) {
        let raw = crate::models::get_text(release_api_url, USER_AGENT).with_context(|| {
            format!(
                "could not read release v{version} on GitLab (the release or its {} may not be published yet)",
                spec.name
            )
        })?;
        let release: Value =
            serde_json::from_str(&raw).context("GitLab release metadata is not valid JSON")?;
        cache.releases.insert(release_api_url.to_string(), release);
    }
    let release = &cache.releases[release_api_url];
    release_files_from(release, spec)
}

fn release_files_from(release: &Value, spec: &PluginSpec) -> Result<ReleaseFiles> {
    let version = &spec.version;
    let assets = crate::update::asset_links(release)
        .with_context(|| format!("release v{version} has no published assets yet"))?;
    let find = |wanted: &str| assets.iter().find(|a| a["name"].as_str() == Some(wanted));
    let url = |asset: &Value, of: &str, what: &str| -> Result<String> {
        let url =
            crate::update::asset_url(asset).with_context(|| format!("{of} {what} URL missing"))?;
        ensure!(
            crate::signing::valid_download_url(url),
            "unexpected download URL scheme for {of}: plugins come over HTTPS only"
        );
        Ok(url.to_string())
    };
    let mut links = Vec::new();
    for name in spec.files() {
        let file = find(name)
            .with_context(|| format!("release v{version} does not publish {name} yet"))?;
        let sha = find(&format!("{name}.sha256"))
            .with_context(|| format!("release v{version} publishes no checksum ({name}.sha256)"))?;
        let sig = find(&format!("{name}.sig"))
            .with_context(|| format!("release v{version} publishes no signature ({name}.sig)"))?;
        links.push((name, file, sha, sig));
    }
    let manifest = match (find(MANIFEST_NAME), find(&format!("{MANIFEST_NAME}.sig"))) {
        (None, None) => None,
        (Some(m), Some(s)) => Some((
            url(m, MANIFEST_NAME, "download")?,
            url(s, MANIFEST_NAME, "signature")?,
        )),
        (Some(_), None) => bail!(
            "release v{version} publishes {MANIFEST_NAME} without its signature ({MANIFEST_NAME}.sig); nothing was downloaded"
        ),
        (None, Some(_)) => bail!(
            "release v{version} publishes {MANIFEST_NAME}.sig without {MANIFEST_NAME}; nothing was downloaded"
        ),
    };
    // Every address is checked before any of them is requested.
    let assets = links
        .into_iter()
        .map(|(name, file, sha, sig)| {
            Ok(AssetLinks {
                name,
                file: url(file, name, "download")?,
                sha256: url(sha, name, "checksum")?,
                sig: url(sig, name, "signature")?,
                size: file["size"].as_u64().filter(|&s| s > 0),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ReleaseFiles { assets, manifest })
}

/// The release checksum of `name`; the main file's must be the SHA-256 pinned in the engine, when one is.
fn fetch_checksum(url: &str, spec: &PluginSpec, name: &str) -> Result<String> {
    let expected =
        crate::models::parse_checksum(&crate::signing::fetch_small_text(url, USER_AGENT)?)
            .with_context(|| format!("unreadable SHA-256 checksum for {name}"))?;
    if let Some(pinned) = spec.pinned_sha256.filter(|_| name == spec.asset_name) {
        ensure!(
            expected == pinned,
            "the release checksum of {name} ({expected}) is not the SHA-256 pinned in this engine ({pinned}); nothing was downloaded"
        );
    }
    Ok(expected)
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Fetch the release's `plugins-manifest.json` and its `.sig`, check the signature before reading any field, then its format
/// and version, caching verified manifests per `(manifest_url, sig_url, version)` in a batch.
fn verified_manifest_cached(
    (manifest_url, sig_url): &(String, String),
    spec: &PluginSpec,
    ctx: &Ctx,
    cache: &mut ReleaseCache,
) -> Result<Manifest> {
    let key = (manifest_url.clone(), sig_url.clone(), spec.version.clone());
    if let Some(cached) = cache.manifests.get(&key) {
        return Ok(cached.clone());
    }
    let raw = crate::signing::fetch_text_with_limit(manifest_url, USER_AGENT, MAX_MANIFEST_BYTES)?;
    let sig = crate::signing::fetch_small_text(sig_url, USER_AGENT)?;
    let manifest_sha = footnote_core::hash(raw.as_bytes());
    ctx.verify_asset(&sig, MANIFEST_NAME, &spec.version, &manifest_sha)
        .with_context(|| format!("the signature of {MANIFEST_NAME} is not valid"))?;
    let manifest: Manifest =
        serde_json::from_str(&raw).with_context(|| format!("{MANIFEST_NAME} is not valid"))?;
    ensure!(
        manifest.format == MANIFEST_FORMAT,
        "{MANIFEST_NAME} has format {}; this engine reads format {MANIFEST_FORMAT}",
        manifest.format
    );
    ensure!(
        manifest.version == spec.version,
        "{MANIFEST_NAME} is for version {}, not {}",
        manifest.version,
        spec.version
    );
    cache.manifests.insert(key, manifest.clone());
    Ok(manifest)
}

/// `spec`'s entry for release file `asset` in a verified manifest: there once, and in agreement with `spec` and with the signed
/// checksum `expected`. A single-file plugin has one entry; a plugin with companions has one per file.
fn manifest_entry(
    manifest: &Manifest,
    spec: &PluginSpec,
    asset: &str,
    expected: &str,
) -> Result<ManifestEntry> {
    let (id, platform) = (spec.id, spec.platform);
    let listed: Vec<&ManifestEntry> = manifest
        .plugins
        .iter()
        .filter(|e| e.id == id && e.platform == platform)
        .collect();
    ensure!(
        !listed.is_empty(),
        "{MANIFEST_NAME} lists no {id} for {platform}"
    );
    let entry = if spec.companions.is_empty() {
        ensure!(
            listed.len() == 1,
            "{MANIFEST_NAME} lists {id} for {platform} more than once"
        );
        listed[0]
    } else {
        let named: Vec<&ManifestEntry> = listed
            .iter()
            .copied()
            .filter(|e| e.asset == asset)
            .collect();
        ensure!(
            named.len() <= 1,
            "{MANIFEST_NAME} lists {asset} of {id} for {platform} more than once"
        );
        *named
            .first()
            .with_context(|| format!("{MANIFEST_NAME} lists no {asset} of {id} for {platform}"))?
    };
    ensure!(
        safe_name(&entry.id) && safe_name(&entry.asset),
        "{MANIFEST_NAME} names an unexpected plugin or file for {id}"
    );
    ensure!(
        entry.asset == asset,
        "{MANIFEST_NAME} names {} for {id}, not {asset}",
        entry.asset
    );
    ensure!(
        entry.version == spec.version,
        "{MANIFEST_NAME} lists {id} at version {}, not {}",
        entry.version,
        spec.version
    );
    ensure!(
        entry.abi_version == spec.abi_version,
        "{MANIFEST_NAME} lists {id} for ABI {}; this engine needs ABI {}",
        entry.abi_version,
        spec.abi_version
    );
    ensure!(entry.size > 0, "{MANIFEST_NAME} lists {id} with no size");
    ensure!(
        is_sha256(&entry.sha256),
        "{MANIFEST_NAME} lists {id} with an unreadable SHA-256"
    );
    ensure!(
        entry.sha256 == expected,
        "{MANIFEST_NAME} lists {id} with SHA-256 {}, but the release checksum is {expected}",
        entry.sha256
    );
    Ok(entry.clone())
}

/// One release file whose checksum, signature and manifest entry were checked before any download.
struct CheckedAsset<'a> {
    links: &'a AssetLinks,
    expected: String,
    sig_text: String,
    entry: Option<ManifestEntry>,
}

/// Download `spec` from its release at `release_api_url`, verify it and place it (see the module comment).
pub(crate) fn install_release(
    state: &Path,
    spec: &PluginSpec,
    release_api_url: &str,
    ctx: &Ctx,
) -> Result<Installed> {
    let mut cache = ReleaseCache::default();
    install_release_cached(state, spec, release_api_url, ctx, &mut cache)
}

fn install_release_cached(
    state: &Path,
    spec: &PluginSpec,
    release_api_url: &str,
    ctx: &Ctx,
    cache: &mut ReleaseCache,
) -> Result<Installed> {
    use crate::signing::fetch_small_text;
    spec.validate()?;
    ensure_allowed(spec, policy_rule(spec, ctx.policy_file.clone())?.as_ref())?;
    let _lock = change_lock(state, spec)?;
    ensure_idle_for_swap(state, spec)?;
    let files = release_files_cached(release_api_url, spec, cache)?;
    // Refuse a release whose signature does not cover a file's checksum before downloading anything.
    let mut checked = Vec::with_capacity(files.assets.len());
    for links in &files.assets {
        let name = links.name;
        let expected = fetch_checksum(&links.sha256, spec, name)?;
        let sig_text = fetch_small_text(&links.sig, USER_AGENT)?;
        ctx.verify_asset(&sig_text, name, &spec.version, &expected)
            .with_context(|| {
                format!("the signature of {name} is not valid; nothing was downloaded")
            })?;
        checked.push(CheckedAsset {
            links,
            expected,
            sig_text,
            entry: None,
        });
    }
    // `fetch_checksum` already held the main file's checksum to a SHA-256 pinned in the engine.
    if let Some(m) = &files.manifest {
        let manifest =
            verified_manifest_cached(m, spec, ctx, cache).context("nothing was downloaded")?;
        for c in &mut checked {
            c.entry = Some(
                manifest_entry(&manifest, spec, c.links.name, &c.expected)
                    .context("nothing was downloaded")?,
            );
        }
    }
    let manifest_verified = files.manifest.is_some();

    let to = spec.binary_path(state);
    let dir = to.parent().context("plugin directory")?;
    crate::state::ensure_private_dir(dir)?;
    // Verify and stage every file before swapping any file into the active plugin directory.
    let mut prepared = Vec::with_capacity(checked.len());
    let stage_res = (|| -> Result<()> {
        for c in &checked {
            let name = c.links.name;
            let dest = spec.file_path(state, name);
            let staged = dir.join(format!("{name}.staged"));
            let part = dir.join(format!("{name}.part"));
            let _ = std::fs::remove_file(&staged);
            let max_bytes = match &c.entry {
                Some(entry) => entry.size,
                None => c.links.size.map_or(512 * 1024 * 1024, |s| {
                    s.saturating_add(s / 10 + 1024 * 1024)
                }),
            };
            let expected = c.expected.as_str();
            let verify_file = |file: &Path, got: &str| {
                if let Some(entry) = &c.entry {
                    let size = std::fs::metadata(file)?.len();
                    ensure!(
                        size == entry.size,
                        "{name} is {size} bytes but {MANIFEST_NAME} lists {} bytes; nothing was kept",
                        entry.size
                    );
                }
                if name == spec.asset_name {
                    check_pinned(spec, got)?;
                }
                ctx.verify_asset(&c.sig_text, name, &spec.version, got)
                    .with_context(|| {
                        format!("the signature of {name} is not valid; nothing was kept")
                    })
            };
            // Reuse an already-placed file only if it still passes every check; otherwise stage into `.staged`.
            footnote_core::no_links(&dest)?;
            if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.is_file()) {
                let got = crate::models::sha256_file(&dest)?;
                if got == expected
                    && let Ok(checked_sig) = verify_file(&dest, &got)
                {
                    prepared.push((
                        name,
                        dest,
                        None,
                        crate::models::Fetched {
                            sha256: got,
                            checked: checked_sig,
                            cached: true,
                        },
                    ));
                    continue;
                }
            }
            let fetched = crate::models::fetch_verified(
                &crate::models::VerifiedDownload {
                    state,
                    job_kind: spec.job_kind,
                    label: name,
                    url: &c.links.file,
                    dest: &staged,
                    part: &part,
                    max_bytes,
                    expected: Some(expected),
                    remove_stale: false,
                },
                |got| {
                    format!(
                        "the SHA-256 of {name} ({got}) does not match the release checksum ({expected}); nothing was kept"
                    )
                },
                verify_file,
            )?;
            prepared.push((name, dest, Some(staged), fetched));
        }
        Ok(())
    })();
    if let Err(err) = stage_res {
        // Every `.staged` copy goes, the one being fetched when the error came included.
        for c in &checked {
            let _ = std::fs::remove_file(dir.join(format!("{}.staged", c.links.name)));
        }
        return Err(err);
    }

    let swaps: Vec<(PathBuf, PathBuf)> = prepared
        .iter()
        .filter_map(|(_, dest, staged, _)| staged.clone().map(|s| (s, dest.clone())))
        .collect();
    place_all(&swaps)?;
    let mut placed = Vec::with_capacity(prepared.len());
    for (name, dest, _, fetched) in prepared {
        record_hash(&dest, &fetched.sha256)?;
        placed.push((name, dest, fetched));
    }
    let mut placed = placed.into_iter();
    let (_, _, main) = placed.next().context("a plugin has at least one file")?;
    let companions = placed
        .map(|(name, dest, f)| receipt_file(name, &dest, f.sha256))
        .collect::<Result<Vec<_>>>()?;
    let cached = main.cached && checked.len() == 1;
    let done = Installed {
        path: to.clone(),
        sha256: main.sha256,
        cached,
        signature_key_id: Some(main.checked.key_id),
        source: files.assets[0].file.clone(),
        manifest_verified,
        files: companions,
    };
    remove_strays(state, spec);
    record_install(state, spec, &done)?;
    Ok(done)
}

/// Refuse to swap a multi-file plugin that is already placed while a Footnote daemon or worker may hold its files: half of
/// them replaced under a running process is a broken install.
fn ensure_idle_for_swap(state: &Path, spec: &PluginSpec) -> Result<()> {
    let files = spec.files();
    if files.len() > 1
        && files.iter().any(|n| spec.file_path(state, n).exists())
        && crate::gpu::workers_running(state)
    {
        bail!(
            "a Footnote daemon or worker is running and may hold the files of {}; stop it and try again",
            spec.id
        );
    }
    Ok(())
}

/// Rename each staged file onto its destination, in order. The file each one replaces is kept aside until all are placed; when
/// one fails, every file already placed goes back and every staged copy is removed, so the plugin is never half swapped.
fn place_all(files: &[(PathBuf, PathBuf)]) -> Result<()> {
    // (destination, where the file it replaced was moved)
    let mut done: Vec<(&Path, Option<PathBuf>)> = Vec::with_capacity(files.len());
    let placed = (|| -> Result<()> {
        for (staged, dest) in files {
            footnote_core::no_links(dest)?;
            let mut backup = dest.as_os_str().to_owned();
            backup.push(".bak");
            let backup = PathBuf::from(backup);
            let had = std::fs::symlink_metadata(dest).is_ok();
            if had {
                let _ = std::fs::remove_file(&backup);
                std::fs::rename(dest, &backup).with_context(|| {
                    format!(
                        "could not replace {} (stop any process using it and try again)",
                        dest.display()
                    )
                })?;
            }
            done.push((dest, had.then_some(backup)));
            std::fs::rename(staged, dest).with_context(|| {
                format!(
                    "could not place {} (stop any process using it and try again)",
                    dest.display()
                )
            })?;
        }
        Ok(())
    })();
    match placed {
        Ok(()) => {
            for (_, backup) in done {
                if let Some(b) = backup {
                    let _ = std::fs::remove_file(b);
                }
            }
            Ok(())
        }
        Err(e) => {
            for (dest, backup) in done.into_iter().rev() {
                if let Some(b) = backup {
                    let _ = std::fs::remove_file(dest);
                    // lint-ignore: let-underscore-write - best-effort rollback on failed swap; original error is returned
                    let _ = std::fs::rename(b, dest);
                } else {
                    let _ = std::fs::remove_file(dest);
                }
            }
            for (staged, _) in files {
                let _ = std::fs::remove_file(staged);
            }
            Err(e)
        }
    }
}

fn receipt_file(name: &str, path: &Path, sha256: String) -> Result<ReceiptFile> {
    Ok(ReceiptFile {
        name: name.to_string(),
        sha256,
        size_bytes: std::fs::metadata(path)?.len(),
    })
}

fn is_shared_lib_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(std::env::consts::DLL_SUFFIX)
        || lower.ends_with(".so")
        || lower.contains(".so.")
}

/// Remove shared libraries a plugin's folder holds besides its own files (a CPU module chosen for another processor, #458): the
/// GGUF runtime refuses a folder with a library its receipt does not list. Only for plugins with their own folder.
fn remove_strays(state: &Path, spec: &PluginSpec) {
    if spec.install_kind != InstallKind::PluginDir {
        return;
    }
    let files = spec.files();
    let dir = plugin_dir(state, spec.id);
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_shared_lib_name(&name) && !files.contains(&name.as_str()) {
            let path = dir.join(&name);
            if std::fs::remove_file(&path).is_ok() {
                remove_hash(&path);
            }
        }
    }
}

// --- Install from a file (offline) ----------------------------------------------------------------------------------------

fn sibling_sig(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".sig");
    PathBuf::from(name)
}

/// The signature text at `path`; `None` when it is absent and was not asked for by name.
fn read_sig(path: &Path, named: bool) -> Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !named => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read signature {}", path.display())),
        Ok(_) => {
            let bytes = read_small_file(path, crate::signing::MAX_TEXT_METADATA_BYTES)?;
            String::from_utf8(bytes)
                .map(Some)
                .with_context(|| format!("signature {} is not text", path.display()))
        }
    }
}

/// Copy `from` into a new private file at `to`.
fn copy_private(from: &Path, to: &Path) -> Result<()> {
    let mut out = footnote_core::state::create_private_file_new(to)?;
    std::io::copy(&mut std::fs::File::open(from)?, &mut out)?;
    out.sync_all()?;
    Ok(())
}

/// One local file checked for an offline install: its source, SHA-256 and signing key.
struct LocalFile {
    name: &'static str,
    from: PathBuf,
    sha256: String,
    key_id: Option<String>,
}

/// Check local file `from` as release file `name` of `spec`: a regular file, the pin (main file), and a valid signature (`sig`
/// or `<file>.sig`). Only a main file whose SHA-256 is pinned in the engine may come without a signature.
fn check_local(
    spec: &PluginSpec,
    name: &'static str,
    from: &Path,
    sig: Option<&Path>,
    ctx: &Ctx,
) -> Result<LocalFile> {
    footnote_core::no_links(from)?;
    ensure!(
        std::fs::symlink_metadata(from)
            .with_context(|| format!("read {}", from.display()))?
            .is_file(),
        "{} is not a regular file",
        from.display()
    );
    let got = crate::models::sha256_file(from)?;
    let main = name == spec.asset_name;
    if main {
        check_pinned(spec, &got)?;
    }
    let sig_path = sig.map_or_else(|| sibling_sig(from), Path::to_path_buf);
    let key_id = match read_sig(&sig_path, sig.is_some())? {
        Some(text) => Some(
            ctx.verify_asset(&text, name, &spec.version, &got)
                .with_context(|| {
                    format!(
                        "the signature of {name} ({}) is not valid; nothing was installed",
                        sig_path.display()
                    )
                })?
                .key_id,
        ),
        None => {
            ensure!(
                main && spec.pinned_sha256.is_some(),
                "no signature for {}: put {name}.sig beside it or pass --sig; nothing was installed",
                from.display()
            );
            None
        }
    };
    Ok(LocalFile {
        name,
        from: from.to_path_buf(),
        sha256: got,
        key_id,
    })
}

/// Install `spec` from a local file without any network request. The file needs a valid signature (`sig`, or `<file>.sig`
/// beside it); a plugin whose SHA-256 is pinned in the engine may come without one. A signature that is there is always
/// checked. A plugin's other files are taken from the same folder, each with its `.sig` beside it.
pub(crate) fn install_file(
    state: &Path,
    spec: &PluginSpec,
    from: &Path,
    sig: Option<&Path>,
    ctx: &Ctx,
) -> Result<Installed> {
    spec.validate()?;
    ensure_allowed(spec, policy_rule(spec, ctx.policy_file.clone())?.as_ref())?;
    let _lock = change_lock(state, spec)?;
    ensure_idle_for_swap(state, spec)?;
    // Every file is checked before the first one is placed.
    let mut local = vec![check_local(spec, spec.asset_name, from, sig, ctx)?];
    let folder = from.parent().unwrap_or_else(|| Path::new("."));
    for name in spec.companions {
        local.push(check_local(spec, name, &folder.join(name), None, ctx)?);
    }

    let to = spec.binary_path(state);
    let dir = to.parent().context("plugin directory")?;
    crate::state::ensure_private_dir(dir)?;
    // Stage and verify every `.part` copy before renaming any file into the active directory.
    let mut staged = Vec::with_capacity(local.len());
    let stage_res = (|| -> Result<()> {
        for f in &local {
            let dest = spec.file_path(state, f.name);
            let part = dir.join(format!("{}.part", f.name));
            let _ = std::fs::remove_file(&part);
            copy_private(&f.from, &part)?;
            // The copy is what gets placed: check it is still the file whose hash and signature were checked.
            ensure!(
                crate::models::sha256_file(&part)? == f.sha256,
                "{} changed while it was being installed; nothing was kept",
                f.from.display()
            );
            staged.push((f, part, dest));
        }
        Ok(())
    })();
    if let Err(err) = stage_res {
        for f in &local {
            let _ = std::fs::remove_file(dir.join(format!("{}.part", f.name)));
        }
        return Err(err);
    }
    let swaps: Vec<(PathBuf, PathBuf)> = staged
        .iter()
        .map(|(_, part, dest)| (part.clone(), dest.clone()))
        .collect();
    place_all(&swaps)?;
    for (f, _, dest) in &staged {
        record_hash(dest, &f.sha256)?;
    }
    let mut local = local.into_iter();
    let main = local.next().context("a plugin has at least one file")?;
    let files = local
        .map(|f| receipt_file(f.name, &spec.file_path(state, f.name), f.sha256))
        .collect::<Result<Vec<_>>>()?;
    let done = Installed {
        path: to,
        sha256: main.sha256,
        cached: false,
        signature_key_id: main.key_id,
        source: format!("file:{}", std::path::absolute(from)?.display()),
        manifest_verified: false,
        files,
    };
    remove_strays(state, spec);
    record_install(state, spec, &done)?;
    Ok(done)
}

// --- Verify and load ------------------------------------------------------------------------------------------------------

/// Check `receipt` against this engine and the files on disk against `receipt`; each refusal names what differs.
fn check_install(state: &Path, spec: &PluginSpec, receipt: &Receipt) -> Result<PathBuf> {
    let id = spec.id;
    ensure!(
        receipt.id == id,
        "the install receipt of {id} names another plugin ({})",
        receipt.id
    );
    ensure!(
        receipt.abi_version == spec.abi_version,
        "plugin {id} ABI version mismatch: installed ABI {} but this engine needs ABI {}; run `footnote plugins upgrade --yes`",
        receipt.abi_version,
        spec.abi_version
    );
    ensure!(
        receipt.version == spec.version,
        "plugin {id} engine version mismatch: installed for {} but this engine is {}; run `footnote plugins upgrade --yes`",
        receipt.version,
        spec.version
    );
    ensure!(
        receipt.platform == spec.platform,
        "plugin {id} platform mismatch: installed for {} but this engine is {}",
        receipt.platform,
        spec.platform
    );
    let check_file = |path: &Path, sha256: &str| -> Result<String> {
        footnote_core::no_links(path)?;
        ensure!(
            std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()),
            "plugin {id} is missing its file {}",
            path.display()
        );
        let got = crate::models::sha256_file(path)?;
        ensure!(
            got == sha256,
            "plugin {id} SHA-256 mismatch: {} hashes to {got} but was installed as {sha256}; reinstall it",
            path.display()
        );
        Ok(got)
    };
    let bin = spec.binary_path(state);
    let got = check_file(&bin, &receipt.sha256)?;
    check_pinned(spec, &got)?;
    let mut recorded: Vec<&str> = receipt.files.iter().map(|f| f.name.as_str()).collect();
    recorded.sort_unstable();
    let mut wanted: Vec<&str> = spec.companions.to_vec();
    wanted.sort_unstable();
    ensure!(
        recorded == wanted,
        "plugin {id} was installed with the files {recorded:?}; this engine needs {wanted:?} on this machine; reinstall it"
    );
    for f in &receipt.files {
        check_file(&spec.file_path(state, &f.name), &f.sha256)?;
    }
    Ok(bin)
}

// Verify an installed plugin (policy, receipt, ABI, version, platform, SHA-256) without writing anything.
pub(crate) fn verify_readonly(
    state: &Path,
    spec: &PluginSpec,
    policy_file: Option<PathBuf>,
) -> Result<Receipt> {
    spec.validate()?;
    ensure_allowed(spec, policy_rule(spec, policy_file)?.as_ref())?;
    let receipt = read_receipt(state, spec.id)?.with_context(|| {
        format!(
            "plugin {0} is not installed (no install receipt); `footnote plugins install {0} --yes` installs it",
            spec.id
        )
    })?;
    check_install(state, spec, &receipt)?;
    Ok(receipt)
}

/// `verify_readonly`, then record the time of the check under the change lock. The receipt is read again under the lock
/// and must still be the one verified; recording the time is best effort, so a read-only state folder or a change in
/// progress does not fail a valid verification.
pub(crate) fn verify_spec(
    state: &Path,
    spec: &PluginSpec,
    policy_file: Option<PathBuf>,
) -> Result<Receipt> {
    let mut receipt = verify_readonly(state, spec, policy_file)?;
    let Ok(_lock) = change_lock(state, spec) else {
        return Ok(receipt);
    };
    let now = read_receipt(state, spec.id).ok().flatten();
    ensure!(
        now.as_ref()
            .is_some_and(|r| r.sha256 == receipt.sha256 && r.version == receipt.version),
        "plugin {} changed while it was being verified; run `footnote plugins verify {}` again",
        spec.id,
        spec.id
    );
    receipt.verified_at = footnote_core::now_secs();
    let _ = write_receipt(state, &receipt);
    Ok(receipt)
}

// --- Listing --------------------------------------------------------------------------------------------------------------

fn is_installed(state: &Path, spec: &PluginSpec) -> bool {
    std::fs::symlink_metadata(spec.binary_path(state)).is_ok_and(|m| m.is_file())
}

fn needs_upgrade(spec: &PluginSpec, receipt: Option<&Receipt>) -> bool {
    receipt.is_none_or(|r| r.version != spec.version || r.abi_version != spec.abi_version)
}

fn enabled(state: &Path, spec: &PluginSpec, installed: bool) -> bool {
    if spec.id == GPU_VULKAN {
        return installed
            && footnote_core::config::product_settings(state, "library")
                .is_ok_and(|s| s["embed_gpu"] == json!(true));
    }
    installed
}

/// One plugin as `footnote plugins list` shows it; `verified` hashes the file.
fn entry(state: &Path, spec: &PluginSpec, policy_file: Option<PathBuf>) -> Value {
    let installed = is_installed(state, spec);
    let receipt = read_receipt(state, spec.id).ok().flatten();
    let r = receipt.as_ref();
    let verified = installed && r.is_some_and(|r| check_install(state, spec, r).is_ok());
    json!({
        "id": spec.id, "name": spec.name, "purpose": spec.purpose, "trigger": spec.trigger,
        "platform": spec.platform, "version": spec.version,
        "installed_version": r.map(|r| &r.version),
        "abi_version": r.map(|r| r.abi_version), "required_abi_version": spec.abi_version,
        "estimated_bytes": spec.estimated_bytes, "size_bytes": r.map(|r| r.size_bytes),
        "source": r.map_or_else(|| spec.release_page(), |r| r.source.clone()),
        "installed": installed, "enabled": enabled(state, spec, installed), "verified": verified,
        "last_verified": r.map(|r| r.verified_at), "path": installed.then(|| spec.binary_path(state)),
        "policy": policy_json(&policy_rule(spec, policy_file)),
        "needs_upgrade": installed && needs_upgrade(spec, r),
        "abi_mismatch": r.is_some_and(|r| r.abi_version != spec.abi_version),
        "job_kind": spec.job_kind, "files": spec.files(),
    })
}

fn list_with(state: &Path, specs: &[PluginSpec], policy_file: Option<PathBuf>) -> Value {
    json!({
        "platform": current_platform(),
        "engine_version": env!("CARGO_PKG_VERSION"),
        "abi_version": ABI_VERSION,
        "plugins": specs.iter().map(|s| entry(state, s, policy_file.clone())).collect::<Vec<_>>(),
    })
}

/// `footnote plugins list`: every plugin of this engine, installed or not, with its size, source, policy and state.
pub fn list(state: &Path) -> Value {
    list_with(state, &catalog(), footnote_core::config::policy_path())
}

/// Installed plugins for `footnote status`. `verified` here is the cheap check (receipt matches this engine and the file's
/// size); `footnote plugins verify` hashes the file.
pub fn status_summary(state: &Path) -> Value {
    let rows: Vec<Value> = catalog()
        .iter()
        .filter(|s| is_installed(state, s))
        .map(|spec| {
            let r = read_receipt(state, spec.id).ok().flatten();
            let size = std::fs::metadata(spec.binary_path(state)).map(|m| m.len()).ok();
            let verified = r.as_ref().is_some_and(|r| {
                !needs_upgrade(spec, Some(r)) && Some(r.size_bytes) == size
            });
            json!({
                "id": spec.id, "name": spec.name,
                "version": r.as_ref().map(|r| &r.version), "abi_version": r.as_ref().map(|r| r.abi_version),
                "size_bytes": size, "verified": verified, "last_verified": r.as_ref().map(|r| r.verified_at),
                "source": r.as_ref().map(|r| &r.source), "needs_upgrade": needs_upgrade(spec, r.as_ref()),
            })
        })
        .collect();
    json!(rows)
}

/// What `footnote update` tells about installed plugins when it moves to `new_version`: `null` when there is nothing to do.
pub fn refresh_note(state: &Path, new_version: &str) -> Value {
    let new_version = new_version.trim().trim_start_matches('v');
    let current = env!("CARGO_PKG_VERSION");
    let installed: Vec<&str> = catalog()
        .iter()
        .filter(|s| is_installed(state, s))
        .map(|s| s.id)
        .collect();
    if installed.is_empty() || new_version.is_empty() || new_version == current {
        return Value::Null;
    }
    json!({
        "installed": installed,
        "note": format!("installed plugins match engine {current}; once engine {new_version} runs, `footnote plugins upgrade --yes` (or `footnote update --refresh-plugins`) fetches the matching plugins"),
    })
}

// --- Commands -------------------------------------------------------------------------------------------------------------

/// What is asked of the user before anything is fetched.
pub(crate) fn offer(spec: &PluginSpec) -> Value {
    json!({
        "needs_consent": true,
        "installed": false,
        "plugin": {
            "id": spec.id, "name": spec.name, "purpose": spec.purpose, "reason": spec.trigger,
            "trigger": spec.trigger, "platform": spec.platform, "version": spec.version,
            "abi_version": spec.abi_version, "size_bytes": spec.estimated_bytes,
            "source": spec.release_page(), "verification": spec.verification(),
            "command": format!("footnote plugins install {} --yes", spec.id),
            "job_kind": spec.job_kind, "files": spec.files(),
        }
    })
}

/// Place `spec` from the release at `release_api_url`, or from the file `from`.
fn install_spec(
    state: &Path,
    spec: &PluginSpec,
    from: Option<&Path>,
    sig: Option<&Path>,
    release_api_url: &str,
    ctx: &Ctx,
) -> Result<Value> {
    if spec.id == GPU_VULKAN {
        // The GPU add-on also checks the hardware and turns GPU embedding on.
        return match from {
            Some(file) => crate::gpu::enable_from_file_ctx(state, file, sig, ctx),
            None => crate::gpu::enable_with_ctx(
                state,
                release_api_url,
                &spec.version,
                crate::gpu::detect_readiness(),
                ctx,
            ),
        };
    }
    let done = match from {
        Some(file) => install_file(state, spec, file, sig, ctx)?,
        None => install_release(state, spec, release_api_url, ctx)?,
    };
    Ok(done.to_json(spec))
}

fn install_with(
    state: &Path,
    spec: &PluginSpec,
    yes: bool,
    from: Option<&Path>,
    sig: Option<&Path>,
    release_api_url: &str,
    ctx: &Ctx,
) -> Result<Value> {
    spec.validate()?;
    let rule = policy_rule(spec, ctx.policy_file.clone())?;
    ensure_allowed(spec, rule.as_ref())?;
    let pre_approved = rule.is_some_and(|r| r.action == PluginPolicyAction::PreApprove);
    if !yes && !pre_approved {
        return Ok(offer(spec));
    }
    let result = install_spec(state, spec, from, sig, release_api_url, ctx)?;
    Ok(json!({
        "needs_consent": false,
        "installed": true,
        "pre_approved": pre_approved,
        "result": result,
        "plugin": entry(state, spec, ctx.policy_file.clone()),
    }))
}

/// `footnote plugins install <id>`: without `--yes` (or an organisation pre-approval), only the offer, and no request.
pub fn install(
    state: &Path,
    id: &str,
    yes: bool,
    from: Option<&Path>,
    sig: Option<&Path>,
) -> Result<Value> {
    let spec = find(id)?;
    install_with(
        state,
        &spec,
        yes,
        from,
        sig,
        &spec.release_api_url(),
        &Ctx::runtime(),
    )
}

/// What a GGUF model needs before it is downloaded or used (#458): `None` when the GGUF runtime is installed and verified;
/// otherwise, without consent (`yes` or a company pre-approval), the runtime's offer, and nothing is fetched; with consent, the
/// runtime is downloaded, verified and placed first.
#[cfg(feature = "llama")]
pub(crate) fn gguf_runtime_for_model(state: &Path, yes: bool) -> Result<Option<Value>> {
    let spec = gguf_spec(env!("CARGO_PKG_VERSION"))
        .context("the GGUF runtime is not built for this platform")?;
    runtime_for_model_with(state, &spec, yes, &spec.release_api_url(), &Ctx::runtime())
}

/// `gguf_runtime_for_model` for `spec`, its release and trust (tests use their own).
#[cfg_attr(not(feature = "llama"), allow(dead_code))]
fn runtime_for_model_with(
    state: &Path,
    spec: &PluginSpec,
    yes: bool,
    release_api_url: &str,
    ctx: &Ctx,
) -> Result<Option<Value>> {
    if verify_readonly(state, spec, ctx.policy_file.clone()).is_ok() {
        return Ok(None);
    }
    let out = install_with(state, spec, yes, None, None, release_api_url, ctx)?;
    if out["needs_consent"] == json!(true) {
        return Ok(Some(out));
    }
    verify_readonly(state, spec, ctx.policy_file.clone())?;
    Ok(None)
}

/// Remove `spec`'s files, recorded hashes, half-written copies and receipt; nothing is removed while `blocked`. Returns whether
/// every file is gone (a library a running process holds stays until it exits, and so does the receipt). The caller holds the
/// change lock.
pub(crate) fn remove_files(state: &Path, spec: &PluginSpec, blocked: bool) -> bool {
    if blocked {
        return false;
    }
    let to = spec.binary_path(state);
    let dir = to.parent().map(Path::to_path_buf);
    remove_strays(state, spec);
    let mut removed = true;
    for name in spec.files() {
        let path = spec.file_path(state, name);
        if let Some(dir) = &dir {
            let _ = std::fs::remove_file(dir.join(format!("{name}.part")));
            let _ = std::fs::remove_file(dir.join(format!("{name}.staged")));
            let _ = std::fs::remove_file(dir.join(format!("{name}.bak")));
        }
        if !path.exists() || std::fs::remove_file(&path).is_ok() {
            remove_hash(&path);
        } else {
            removed = false;
        }
    }
    if removed {
        forget_receipt(state, spec.id);
        if let Some(dir) = dir {
            let _ = std::fs::remove_dir(dir);
        }
    }
    removed
}

fn remove_spec(state: &Path, spec: &PluginSpec) -> Result<Value> {
    spec.validate()?;
    if spec.id == GPU_VULKAN {
        // Also turns GPU embedding off and leaves a module a live worker holds for `gpu restart`.
        let mut out = crate::gpu::disable(state)?;
        out["id"] = json!(spec.id);
        return Ok(out);
    }
    let _lock = change_lock(state, spec)?;
    // A multi-file plugin is never half removed under a running process.
    let blocked = spec.files().len() > 1 && crate::gpu::workers_running(state);
    let removed = remove_files(state, spec, blocked);
    Ok(json!({
        "id": spec.id, "removed": removed, "restart_required": !removed, "live_worker_blocks_removal": blocked,
    }))
}

/// `footnote plugins remove <id>`.
pub fn remove(state: &Path, id: &str) -> Result<Value> {
    remove_spec(state, &find(id)?)
}

fn verify_json(state: &Path, spec: &PluginSpec, policy_file: Option<PathBuf>) -> Value {
    match verify_spec(state, spec, policy_file) {
        Ok(r) => {
            json!({"id": spec.id, "verified": true, "version": r.version, "abi_version": r.abi_version,
                        "sha256": r.sha256, "last_verified": r.verified_at})
        }
        Err(e) => json!({"id": spec.id, "verified": false, "error": format!("{e:#}")}),
    }
}

/// `footnote plugins verify [<id>]`: one plugin (an error when it fails), or every installed plugin.
pub fn verify(state: &Path, id: Option<&str>) -> Result<Value> {
    let policy_file = footnote_core::config::policy_path();
    if let Some(id) = id {
        let spec = find(id)?;
        let r = verify_spec(state, &spec, policy_file)?;
        return Ok(
            json!({"id": spec.id, "verified": true, "version": r.version, "abi_version": r.abi_version,
                         "sha256": r.sha256, "last_verified": r.verified_at}),
        );
    }
    let rows: Vec<Value> = catalog()
        .iter()
        .filter(|s| is_installed(state, s))
        .map(|s| verify_json(state, s, policy_file.clone()))
        .collect();
    Ok(json!({"verified": rows.iter().all(|r| r["verified"] == true), "plugins": rows}))
}

/// Bring installed plugins to this engine's version. Plugins that are not installed are never installed; a failed upgrade
/// keeps the installed file and receipt. Without `yes` (or a pre-approval), plugins to upgrade are only listed.
fn upgrade_installed_with(
    state: &Path,
    specs: &[PluginSpec],
    yes: bool,
    policy_file: Option<PathBuf>,
    mut install: impl FnMut(&PluginSpec) -> Result<Value>,
) -> Value {
    let (mut upgraded, mut pending, mut failed, mut up_to_date) = (vec![], vec![], vec![], vec![]);
    for spec in specs.iter().filter(|s| is_installed(state, s)) {
        let receipt = read_receipt(state, spec.id).ok().flatten();
        if !needs_upgrade(spec, receipt.as_ref()) {
            up_to_date.push(json!(spec.id));
            continue;
        }
        let rule = match policy_rule(spec, policy_file.clone()) {
            Ok(rule) => rule,
            Err(e) => {
                failed.push(json!({"id": spec.id, "error": format!("{e:#}")}));
                continue;
            }
        };
        if let Err(e) = ensure_allowed(spec, rule.as_ref()) {
            failed.push(json!({"id": spec.id, "error": format!("{e:#}")}));
            continue;
        }
        if !yes && !rule.is_some_and(|r| r.action == PluginPolicyAction::PreApprove) {
            pending.push(json!({
                "id": spec.id, "from": receipt.map(|r| r.version), "to": spec.version,
                "size_bytes": spec.estimated_bytes, "source": spec.release_page(),
                "command": "footnote plugins upgrade --yes",
            }));
            continue;
        }
        match install(spec) {
            Ok(result) => {
                upgraded.push(json!({"id": spec.id, "to": spec.version, "result": result}))
            }
            Err(e) => failed.push(json!({"id": spec.id, "error": format!("{e:#}")})),
        }
    }
    json!({"upgraded": upgraded, "pending": pending, "failed": failed, "up_to_date": up_to_date})
}

/// Replace an installed plugin's file, recorded hash and receipt with the release at `release_api_url`. Unlike an install,
/// it never turns anything on: the GPU add-on keeps `library.embed_gpu` as it was and no hardware is probed.
fn upgrade_spec_cached(
    state: &Path,
    spec: &PluginSpec,
    release_api_url: &str,
    ctx: &Ctx,
    cache: &mut ReleaseCache,
) -> Result<Value> {
    install_release_cached(state, spec, release_api_url, ctx, cache).map(|done| done.to_json(spec))
}

#[cfg(test)]
fn upgrade_spec(
    state: &Path,
    spec: &PluginSpec,
    release_api_url: &str,
    ctx: &Ctx,
) -> Result<Value> {
    let mut cache = ReleaseCache::default();
    upgrade_spec_cached(state, spec, release_api_url, ctx, &mut cache)
}

/// `footnote plugins upgrade`.
pub fn upgrade_installed(state: &Path, yes: bool) -> Value {
    let ctx = Ctx::runtime();
    let mut cache = ReleaseCache::default();
    upgrade_installed_with(state, &catalog(), yes, ctx.policy_file.clone(), |spec| {
        upgrade_spec_cached(state, spec, &spec.release_api_url(), &ctx, &mut cache)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signing::sign_detached;
    use crate::signing::testkit::{Server, id_of, keypair};

    #[test]
    fn place_all_rolls_back_earlier_files_when_a_later_one_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(d.join("a.dll"), "old a").unwrap();
        std::fs::write(d.join("b.dll"), "old b").unwrap();
        std::fs::write(d.join("a.dll.staged"), "new a").unwrap();
        std::fs::write(d.join("c.dll.staged"), "new c").unwrap();
        // `b.dll.staged` is missing, so the second rename fails.
        let swaps = vec![
            (d.join("a.dll.staged"), d.join("a.dll")),
            (d.join("b.dll.staged"), d.join("b.dll")),
            (d.join("c.dll.staged"), d.join("c.dll")),
        ];
        assert!(place_all(&swaps).is_err());
        assert_eq!(std::fs::read_to_string(d.join("a.dll")).unwrap(), "old a");
        assert_eq!(std::fs::read_to_string(d.join("b.dll")).unwrap(), "old b");
        assert!(!d.join("c.dll").exists());
        for gone in ["a.dll.staged", "c.dll.staged", "a.dll.bak", "b.dll.bak"] {
            assert!(!d.join(gone).exists(), "{gone} was left behind");
        }
    }

    #[test]
    fn place_all_replaces_every_file_and_drops_the_backups() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(d.join("a.dll"), "old").unwrap();
        std::fs::write(d.join("a.dll.staged"), "new a").unwrap();
        std::fs::write(d.join("b.dll.staged"), "new b").unwrap();
        let swaps = vec![
            (d.join("a.dll.staged"), d.join("a.dll")),
            (d.join("b.dll.staged"), d.join("b.dll")),
        ];
        place_all(&swaps).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("a.dll")).unwrap(), "new a");
        assert_eq!(std::fs::read_to_string(d.join("b.dll")).unwrap(), "new b");
        assert!(!d.join("a.dll.bak").exists());
    }

    #[test]
    fn policy_rule_reads_the_embed_gpu_lock_from_the_callers_policy_file() {
        let tmp = tempfile::tempdir().unwrap();
        let policy = tmp.path().join("policy.json");
        std::fs::write(
            &policy,
            r#"{"options": {"library.embed_gpu": {"value": false, "reason": "managed"}}}"#,
        )
        .unwrap();
        let spec = gpu_spec(env!("CARGO_PKG_VERSION"));
        let rule = policy_rule(&spec, Some(policy)).unwrap().unwrap();
        assert_eq!(rule.action, PluginPolicyAction::Forbid);
        assert_eq!(rule.reason.as_deref(), Some("managed"));
    }

    const ZEROS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    fn test_spec(version: &str) -> PluginSpec {
        PluginSpec {
            id: "test-plugin",
            name: "Test plugin",
            purpose: "Exercise the plugin manager",
            trigger: "Always, in tests",
            platform: current_platform(),
            asset_name: "test-plugin.bin",
            companions: &[],
            version: version.to_string(),
            abi_version: ABI_VERSION,
            estimated_bytes: 64,
            pinned_sha256: None,
            install_kind: InstallKind::PluginDir,
            release_base_url: "https://example.invalid/releases",
            job_kind: "plugin.download",
        }
    }

    fn signed(pkcs8: &[u8], bytes: &[u8], version: &str) -> String {
        sign_detached(
            pkcs8,
            "test-plugin.bin",
            version,
            &footnote_core::hash(bytes),
        )
        .unwrap()
    }

    /// A release serving `bytes`, a `.sha256` of `sha` (the bytes' own by default) and `sig`.
    fn release(bytes: &[u8], sha: Option<&str>, sig: String) -> Server {
        release_named("test-plugin.bin", bytes, sha, sig)
    }

    /// `release` for the release file `name`.
    fn release_named(name: &'static str, bytes: &[u8], sha: Option<&str>, sig: String) -> Server {
        let sum = sha.map_or_else(|| footnote_core::hash(bytes), str::to_string);
        let bytes = bytes.to_vec();
        Server::start(move |base: &str| {
            let rel = json!({"tag_name": "v0", "assets": {"links": [
                {"name": name, "direct_asset_url": format!("{base}/bin")},
                {"name": format!("{name}.sha256"), "direct_asset_url": format!("{base}/sha")},
                {"name": format!("{name}.sig"), "direct_asset_url": format!("{base}/sig")},
            ]}});
            vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                ("/sha".to_string(), format!("{sum}  {name}\n").into_bytes()),
                ("/sig".to_string(), sig.into_bytes()),
                ("/bin".to_string(), bytes),
            ]
        })
    }

    struct Fixture {
        dir: tempfile::TempDir,
        pkcs8: Vec<u8>,
        public: String,
    }

    impl Fixture {
        fn new() -> Self {
            let (pkcs8, public) = keypair();
            Self {
                dir: tempfile::tempdir().unwrap(),
                pkcs8,
                public,
            }
        }
        fn state(&self) -> PathBuf {
            self.dir.path().join("state")
        }
        fn policy(&self) -> PathBuf {
            self.dir.path().join("policy.json")
        }
        fn ctx(&self) -> Ctx {
            Ctx {
                policy_file: Some(self.policy()),
                pinned: vec![self.public.clone()],
                revoked: vec![],
            }
        }
        fn install(&self, spec: &PluginSpec, server: &Server, yes: bool) -> Result<Value> {
            install_with(
                &self.state(),
                spec,
                yes,
                None,
                None,
                &format!("{}/release", server.base),
                &self.ctx(),
            )
        }
    }

    fn nothing_placed(state: &Path, spec: &PluginSpec) -> bool {
        let bin = spec.binary_path(state);
        !bin.exists()
            && !bin.with_extension("bin.part").exists()
            && !footnote_search::device::gpu_module_hash_path(&bin).exists()
            && !receipt_path(state, spec.id).exists()
    }

    #[test]
    fn the_gpu_entry_describes_the_add_on_and_names_are_safe() {
        let spec = gpu_spec(env!("CARGO_PKG_VERSION"));
        assert_eq!(spec.asset_name, crate::gpu::asset_name());
        assert_eq!(spec.job_kind, "gpu.download");
        assert_eq!(spec.abi_version, 1);
        assert_eq!(spec.estimated_bytes, 44_000_000);
        assert!(spec.validate().is_ok());
        let t = tempfile::tempdir().unwrap();
        assert_eq!(
            spec.binary_path(t.path()),
            footnote_search::device::gpu_module_path(t.path())
        );
        assert_eq!(
            test_spec("1.0.0").binary_path(t.path()),
            t.path()
                .join("plugins")
                .join("test-plugin")
                .join("test-plugin.bin")
        );
        for bad in ["", "../x", "a/b", "a\\b", "A", ".hidden", "a..b", "a b"] {
            assert!(!safe_name(bad), "{bad:?}");
        }
        assert!(find("../gpu").is_err());
        assert!(find("nope").is_err());
        assert!(find(GPU_VULKAN).is_ok());
    }

    #[test]
    fn without_consent_only_the_offer_is_returned_and_nothing_is_fetched() {
        let f = Fixture::new();
        let spec = test_spec("0.17.0");
        let server = release(b"bytes", None, signed(&f.pkcs8, b"bytes", "0.17.0"));
        let out = f.install(&spec, &server, false).unwrap();
        assert_eq!(out["needs_consent"], true);
        assert_eq!(out["installed"], false);
        for key in [
            "id",
            "name",
            "purpose",
            "reason",
            "size_bytes",
            "source",
            "verification",
            "version",
            "abi_version",
        ] {
            assert!(!out["plugin"][key].is_null(), "offer lacks {key}: {out}");
        }
        assert_eq!(
            out["plugin"]["command"],
            "footnote plugins install test-plugin --yes"
        );
        assert!(server.hits().is_empty(), "{:?}", server.hits());
        assert!(nothing_placed(&f.state(), &spec));
    }

    #[test]
    fn policy_forbids_pre_approves_and_fails_closed() {
        let f = Fixture::new();
        let spec = test_spec("0.17.0");
        let server = release(b"bytes", None, signed(&f.pkcs8, b"bytes", "0.17.0"));
        let write = |text: &str| std::fs::write(f.policy(), text).unwrap();

        write(
            r#"{"plugins": {"*": {"action": "forbid", "reason": "managed machines prohibit side downloads"}}}"#,
        );
        let err = f.install(&spec, &server, true).unwrap_err();
        assert!(format!("{err:#}").contains("managed machines"), "{err:#}");
        assert!(server.hits().is_empty());

        // An exact rule wins over the wildcard: pre-approved installs without --yes.
        write(
            r#"{"plugins": {"*": {"action": "forbid"}, "test-plugin": {"action": "pre_approve", "reason": "approved"}}}"#,
        );
        let out = f.install(&spec, &server, false).unwrap();
        assert_eq!(out["installed"], true, "{out}");
        assert_eq!(out["pre_approved"], true);
        assert!(verify_readonly(&f.state(), &spec, Some(f.policy())).is_ok());

        // Forbidden afterwards: verify and load refuse.
        write(r#"{"plugins": {"test-plugin": {"action": "forbid", "reason": "revoked by IT"}}}"#);
        let err = verify_spec(&f.state(), &spec, Some(f.policy())).unwrap_err();
        assert!(format!("{err:#}").contains("revoked by IT"), "{err:#}");
        assert!(verify_readonly(&f.state(), &spec, Some(f.policy())).is_err());

        // A malformed policy refuses everything.
        for bad in [
            "{broken",
            r#"{"plugins": {"test-plugin": {"action": "maybe"}}}"#,
        ] {
            write(bad);
            assert!(f.install(&spec, &server, true).is_err(), "{bad}");
            assert!(
                verify_spec(&f.state(), &spec, Some(f.policy())).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_plugin_installs_verifies_loads_upgrades_and_uninstalls() {
        let f = Fixture::new();
        let state = f.state();
        let v17 = test_spec("0.17.0");
        let old = b"plugin bytes for 0.17.0";
        let server = release(old, None, signed(&f.pkcs8, old, "0.17.0"));
        let out = f.install(&v17, &server, true).unwrap();
        assert_eq!(out["result"]["signature_key_id"], id_of(&f.public));
        assert_eq!(out["plugin"]["verified"], true);
        let bin = v17.binary_path(&state);
        assert_eq!(std::fs::read(&bin).unwrap(), old);
        assert_eq!(
            footnote_search::device::recorded_gpu_module_hash(&bin).as_deref(),
            Some(footnote_core::hash(old).as_str())
        );
        assert!(!bin.with_extension("bin.part").exists());
        let receipt = read_receipt(&state, "test-plugin").unwrap().unwrap();
        assert_eq!(
            (receipt.version.as_str(), receipt.abi_version),
            ("0.17.0", ABI_VERSION)
        );
        assert_eq!(receipt.size_bytes, old.len() as u64);
        assert!(receipt.source.ends_with("/bin"), "{}", receipt.source);
        let jobs = footnote_core::jobs::list(&state).unwrap();
        assert!(
            jobs["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["kind"] == "plugin.download" && j["state"] == "done")
        );

        // Verify refreshes the time of the last check; load returns the path.
        let mut stale = receipt.clone();
        stale.verified_at = 0;
        write_receipt(&state, &stale).unwrap();
        assert!(
            verify_spec(&state, &v17, Some(f.policy()))
                .unwrap()
                .verified_at
                > 0
        );
        // The read-only check returns the receipt and writes nothing.
        let before = std::fs::read(receipt_path(&state, v17.id)).unwrap();
        assert_eq!(
            verify_readonly(&state, &v17, Some(f.policy()))
                .unwrap()
                .path,
            bin
        );
        assert_eq!(std::fs::read(receipt_path(&state, v17.id)).unwrap(), before);

        // The engine moves to 0.18.0: the installed plugin no longer loads, and upgrade brings it along.
        let v18 = test_spec("0.18.0");
        let err = verify_readonly(&state, &v18, Some(f.policy())).unwrap_err();
        assert!(format!("{err:#}").contains("engine version"), "{err:#}");
        let new = b"plugin bytes for 0.18.0";
        let server18 = release(new, None, signed(&f.pkcs8, new, "0.18.0"));
        let ctx = f.ctx();
        let url18 = format!("{}/release", server18.base);
        let pending = upgrade_installed_with(
            &state,
            std::slice::from_ref(&v18),
            false,
            Some(f.policy()),
            |_| unreachable!(),
        );
        assert_eq!(pending["pending"][0]["id"], "test-plugin", "{pending}");
        assert!(server18.hits().is_empty());
        let up = upgrade_installed_with(
            &state,
            std::slice::from_ref(&v18),
            true,
            Some(f.policy()),
            |s| install_spec(&state, s, None, None, &url18, &ctx),
        );
        assert_eq!(up["upgraded"][0]["id"], "test-plugin", "{up}");
        assert_eq!(std::fs::read(&bin).unwrap(), new);
        assert!(verify_readonly(&state, &v18, Some(f.policy())).is_ok());

        // A failed upgrade (bad signature) keeps the installed plugin working.
        let v19 = test_spec("0.19.0");
        let server19 = release(b"0.19 bytes", None, signed(&f.pkcs8, b"other", "0.19.0"));
        let url19 = format!("{}/release", server19.base);
        let failed = upgrade_installed_with(&state, &[v19], true, Some(f.policy()), |s| {
            install_spec(&state, s, None, None, &url19, &ctx)
        });
        assert!(
            failed["failed"][0]["error"]
                .as_str()
                .unwrap()
                .contains("signature"),
            "{failed}"
        );
        assert_eq!(std::fs::read(&bin).unwrap(), new);
        assert!(verify_readonly(&state, &v18, Some(f.policy())).is_ok());

        // A plugin that is not installed is never installed by an upgrade.
        let other = PluginSpec {
            id: "other-plugin",
            ..test_spec("0.18.0")
        };
        let none = upgrade_installed_with(
            &state,
            std::slice::from_ref(&other),
            true,
            Some(f.policy()),
            |_| unreachable!(),
        );
        assert_eq!(
            none,
            json!({"upgraded": [], "pending": [], "failed": [], "up_to_date": []})
        );

        let out = remove_spec(&state, &v18).unwrap();
        assert_eq!(out["removed"], true);
        assert!(nothing_placed(&state, &v18));
        assert!(!plugin_dir(&state, "test-plugin").exists());
    }

    #[test]
    fn offline_install_needs_a_valid_signature_and_makes_no_request() {
        let f = Fixture::new();
        let state = f.state();
        let spec = test_spec(env!("CARGO_PKG_VERSION"));
        let bytes = b"offline plugin bytes";
        let file = f.dir.path().join("download").join("test-plugin.bin");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, bytes).unwrap();
        let ctx = f.ctx();
        let offline = |sig: Option<&Path>| install_file(&state, &spec, &file, sig, &ctx);

        let err = offline(None).unwrap_err();
        assert!(format!("{err:#}").contains("no signature"), "{err:#}");
        let elsewhere = f.dir.path().join("elsewhere.sig");
        assert!(
            offline(Some(&elsewhere)).is_err(),
            "a named signature must exist"
        );
        let (other, _) = keypair();
        std::fs::write(&elsewhere, signed(&other, bytes, &spec.version)).unwrap();
        let err = offline(Some(&elsewhere)).unwrap_err();
        assert!(format!("{err:#}").contains("signature"), "{err:#}");
        assert!(nothing_placed(&state, &spec));

        std::fs::write(&elsewhere, signed(&f.pkcs8, bytes, &spec.version)).unwrap();
        let done = offline(Some(&elsewhere)).unwrap();
        assert_eq!(
            done.signature_key_id.as_deref(),
            Some(id_of(&f.public).as_str())
        );
        assert!(done.source.starts_with("file:"));
        assert!(verify_spec(&state, &spec, Some(f.policy())).is_ok());
        assert!(remove_files(&state, &spec, false));

        // The signature beside the file is found on its own.
        std::fs::write(sibling_sig(&file), signed(&f.pkcs8, bytes, &spec.version)).unwrap();
        assert!(offline(None).is_ok());
        assert!(verify_readonly(&state, &spec, Some(f.policy())).is_ok());
    }

    #[test]
    fn a_pinned_sha256_wins_over_the_release() {
        let f = Fixture::new();
        let bytes = b"pinned plugin bytes";
        let mut spec = test_spec("0.17.0");
        spec.pinned_sha256 = Some(ZEROS);
        // The release's checksum and signature agree with each other, but not with the engine.
        let server = release(bytes, None, signed(&f.pkcs8, bytes, "0.17.0"));
        let err = f.install(&spec, &server, true).unwrap_err();
        assert!(format!("{err:#}").contains("pinned"), "{err:#}");
        assert!(
            !server.hits().contains(&"/bin".to_string()),
            "the file was downloaded"
        );
        assert!(nothing_placed(&f.state(), &spec));

        // Offline, a wrong pinned hash is refused even with a valid signature, and a right one needs none.
        let file = f.dir.path().join("test-plugin.bin");
        std::fs::write(&file, bytes).unwrap();
        std::fs::write(sibling_sig(&file), signed(&f.pkcs8, bytes, "0.17.0")).unwrap();
        let err = install_file(&f.state(), &spec, &file, None, &f.ctx()).unwrap_err();
        assert!(format!("{err:#}").contains("pinned"), "{err:#}");
        std::fs::remove_file(sibling_sig(&file)).unwrap();
        let sum: &'static str = footnote_core::hash(bytes).leak();
        spec.pinned_sha256 = Some(sum);
        let done = install_file(&f.state(), &spec, &file, None, &f.ctx()).unwrap();
        assert_eq!(done.signature_key_id, None);
        assert!(verify_spec(&f.state(), &spec, Some(f.policy())).is_ok());
    }

    #[test]
    fn tampering_wrong_abi_and_a_held_lock_are_refused() {
        let f = Fixture::new();
        let state = f.state();
        let spec = test_spec("0.17.0");
        let bytes = b"genuine plugin bytes";
        // A wrong signature is refused before the file is fetched.
        let bad = release(bytes, None, signed(&f.pkcs8, b"something else", "0.17.0"));
        let err = f.install(&spec, &bad, true).unwrap_err();
        assert!(format!("{err:#}").contains("signature"), "{err:#}");
        assert!(!bad.hits().contains(&"/bin".to_string()));
        // A file that does not match the signed checksum is not kept.
        let swapped = release(
            b"swapped bytes",
            Some(&footnote_core::hash(bytes)),
            signed(&f.pkcs8, bytes, "0.17.0"),
        );
        let err = f.install(&spec, &swapped, true).unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");
        assert!(nothing_placed(&state, &spec));

        let good = release(bytes, None, signed(&f.pkcs8, bytes, "0.17.0"));
        f.install(&spec, &good, true).unwrap();
        let pol = || Some(f.policy());

        // Another ABI in the receipt.
        let mut receipt = read_receipt(&state, spec.id).unwrap().unwrap();
        receipt.abi_version = ABI_VERSION + 1;
        write_receipt(&state, &receipt).unwrap();
        for err in [
            verify_spec(&state, &spec, pol()).unwrap_err(),
            verify_readonly(&state, &spec, pol()).unwrap_err(),
        ] {
            assert!(format!("{err:#}").contains("ABI version"), "{err:#}");
        }
        let listed = list_with(&state, std::slice::from_ref(&spec), pol());
        assert_eq!(listed["plugins"][0]["abi_mismatch"], true);
        assert_eq!(listed["plugins"][0]["needs_upgrade"], true);
        assert_eq!(listed["plugins"][0]["verified"], false);
        receipt.abi_version = ABI_VERSION;
        write_receipt(&state, &receipt).unwrap();

        // A file changed on disk.
        std::fs::write(spec.binary_path(&state), b"corrupted").unwrap();
        let err = verify_readonly(&state, &spec, pol()).unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");

        // A change while another holds the lock.
        let held = change_lock(&state, &spec).unwrap();
        let err = f.install(&spec, &good, true).unwrap_err();
        assert!(format!("{err:#}").contains("in progress"), "{err:#}");
        drop(held);
        // The retry replaces the corrupted file.
        f.install(&spec, &good, true).unwrap();
        assert!(verify_readonly(&state, &spec, pol()).is_ok());
    }

    #[test]
    fn listing_shows_available_and_installed_plugins() {
        let f = Fixture::new();
        let spec = test_spec("0.17.0");
        let listed = list_with(&f.state(), std::slice::from_ref(&spec), Some(f.policy()));
        let row = &listed["plugins"][0];
        assert_eq!(row["installed"], false);
        assert_eq!(row["policy"]["action"], "allow");
        assert_eq!(row["source"], spec.release_page());
        assert_eq!(row["job_kind"], "plugin.download");
        assert_eq!(offer(&spec)["plugin"]["job_kind"], "plugin.download");
        assert_eq!(listed["abi_version"], ABI_VERSION);
        assert_eq!(status_summary(&f.state()), json!([]));
        assert!(refresh_note(&f.state(), "99.0.0").is_null());
    }

    /// `plugins-manifest.json` listing `bytes` as `test-plugin.bin` at `version`, after `edit`.
    fn manifest_json(bytes: &[u8], version: &str, edit: impl FnOnce(&mut Value)) -> String {
        let mut m = json!({"format": 1, "version": version, "plugins": [{
            "id": "test-plugin", "platform": current_platform(), "asset": "test-plugin.bin",
            "version": version, "abi_version": ABI_VERSION, "size": bytes.len(),
            "sha256": footnote_core::hash(bytes),
        }]});
        edit(&mut m);
        format!("{}\n", serde_json::to_string_pretty(&m).unwrap())
    }

    fn sign_manifest(pkcs8: &[u8], raw: &str, version: &str) -> String {
        sign_detached(
            pkcs8,
            MANIFEST_NAME,
            version,
            &footnote_core::hash(raw.as_bytes()),
        )
        .unwrap()
    }

    /// `release` that also publishes `manifest` and `manifest_sig` when given. `elsewhere` replaces the address of the
    /// named links.
    fn release_with_manifest(
        bytes: &[u8],
        sig: String,
        manifest: Option<String>,
        manifest_sig: Option<String>,
        elsewhere: &'static [(&'static str, &'static str)],
    ) -> Server {
        let sum = footnote_core::hash(bytes);
        let bytes = bytes.to_vec();
        Server::start(move |base: &str| {
            let link = |name: &str, route: &str| {
                let url = elsewhere
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map_or_else(|| format!("{base}{route}"), |(_, u)| (*u).to_string());
                json!({"name": name, "direct_asset_url": url})
            };
            let mut links = vec![
                link("test-plugin.bin", "/bin"),
                link("test-plugin.bin.sha256", "/sha"),
                link("test-plugin.bin.sig", "/sig"),
            ];
            if manifest.is_some() {
                links.push(link(MANIFEST_NAME, "/manifest"));
            }
            if manifest_sig.is_some() {
                links.push(link("plugins-manifest.json.sig", "/manifest.sig"));
            }
            let rel = json!({"tag_name": "v0", "assets": {"links": links}});
            vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                (
                    "/sha".to_string(),
                    format!("{sum}  test-plugin.bin\n").into_bytes(),
                ),
                ("/sig".to_string(), sig.into_bytes()),
                ("/bin".to_string(), bytes),
                (
                    "/manifest".to_string(),
                    manifest.unwrap_or_default().into_bytes(),
                ),
                (
                    "/manifest.sig".to_string(),
                    manifest_sig.unwrap_or_default().into_bytes(),
                ),
            ]
        })
    }

    #[test]
    fn a_signed_manifest_is_checked_and_recorded() {
        let f = Fixture::new();
        let spec = test_spec("0.17.0");
        let bytes = b"manifest plugin bytes";
        let raw = manifest_json(bytes, "0.17.0", |_| {});
        let server = release_with_manifest(
            bytes,
            signed(&f.pkcs8, bytes, "0.17.0"),
            Some(raw.clone()),
            Some(sign_manifest(&f.pkcs8, &raw, "0.17.0")),
            &[],
        );
        let out = f.install(&spec, &server, true).unwrap();
        assert_eq!(out["result"]["manifest_verified"], true, "{out}");
        let hits = server.hits();
        assert!(
            hits.contains(&"/manifest".to_string()) && hits.contains(&"/manifest.sig".to_string()),
            "{hits:?}"
        );
        let receipt = read_receipt(&f.state(), spec.id).unwrap().unwrap();
        assert!(receipt.manifest_verified);
        assert_eq!(std::fs::read(spec.binary_path(&f.state())).unwrap(), bytes);
        assert!(verify_readonly(&f.state(), &spec, Some(f.policy())).is_ok());

        // A repeated install of identical bytes keeps the file and still records the manifest check.
        let again = f.install(&spec, &server, true).unwrap();
        assert_eq!(again["result"]["cached"], true, "{again}");
        assert_eq!(again["result"]["manifest_verified"], true, "{again}");
    }

    #[test]
    fn a_release_without_a_manifest_still_installs_unverified_by_it() {
        let f = Fixture::new();
        let spec = test_spec("0.17.0");
        let bytes = b"older release bytes";
        let server = release(bytes, None, signed(&f.pkcs8, bytes, "0.17.0"));
        let out = f.install(&spec, &server, true).unwrap();
        assert_eq!(out["result"]["manifest_verified"], false, "{out}");
        assert!(
            !read_receipt(&f.state(), spec.id)
                .unwrap()
                .unwrap()
                .manifest_verified
        );
        // A receipt written before the field existed reads as not verified by a manifest.
        let mut old: Value =
            serde_json::from_slice(&std::fs::read(receipt_path(&f.state(), spec.id)).unwrap())
                .unwrap();
        old.as_object_mut().unwrap().remove("manifest_verified");
        std::fs::write(receipt_path(&f.state(), spec.id), old.to_string()).unwrap();
        let receipt = read_receipt(&f.state(), spec.id).unwrap().unwrap();
        assert!(!receipt.manifest_verified);
        assert!(verify_readonly(&f.state(), &spec, Some(f.policy())).is_ok());
    }

    #[test]
    fn a_manifest_or_its_signature_alone_is_refused_before_any_download() {
        let f = Fixture::new();
        let spec = test_spec("0.17.0");
        let bytes = b"half published bytes";
        let raw = manifest_json(bytes, "0.17.0", |_| {});
        let manifest_sig = sign_manifest(&f.pkcs8, &raw, "0.17.0");
        for (manifest, sig, says) in [
            (Some(raw.clone()), None, "without its signature"),
            (
                None,
                Some(manifest_sig.clone()),
                "without plugins-manifest.json",
            ),
        ] {
            let server =
                release_with_manifest(bytes, signed(&f.pkcs8, bytes, "0.17.0"), manifest, sig, &[]);
            let err = f.install(&spec, &server, true).unwrap_err();
            assert!(format!("{err:#}").contains(says), "{err:#}");
            assert_eq!(server.hits(), vec!["/release".to_string()]);
            assert!(nothing_placed(&f.state(), &spec));
        }
    }

    #[test]
    fn a_manifest_address_not_over_https_is_refused_before_any_request() {
        let f = Fixture::new();
        let spec = test_spec("0.17.0");
        let bytes = b"https only bytes";
        let raw = manifest_json(bytes, "0.17.0", |_| {});
        let manifest_sig = sign_manifest(&f.pkcs8, &raw, "0.17.0");
        const MANIFEST: &[(&str, &str)] = &[(MANIFEST_NAME, "http://example.com/m.json")];
        const SIG: &[(&str, &str)] = &[("plugins-manifest.json.sig", "file:///etc/passwd")];
        for elsewhere in [MANIFEST, SIG] {
            let server = release_with_manifest(
                bytes,
                signed(&f.pkcs8, bytes, "0.17.0"),
                Some(raw.clone()),
                Some(manifest_sig.clone()),
                elsewhere,
            );
            let err = f.install(&spec, &server, true).unwrap_err();
            assert!(format!("{err:#}").contains("HTTPS only"), "{err:#}");
            assert_eq!(server.hits(), vec!["/release".to_string()]);
            assert!(nothing_placed(&f.state(), &spec));
        }
    }

    #[test]
    fn a_manifest_that_is_tampered_or_disagrees_is_refused_before_the_download() {
        let f = Fixture::new();
        let spec = test_spec("0.17.0");
        let bytes = b"checked plugin bytes";
        let entry = |m: &mut Value| m["plugins"][0].clone();
        type Edit = Box<dyn Fn(&mut Value)>;
        let cases: Vec<(&str, Edit, &str)> = vec![
            ("format", Box::new(|m| m["format"] = json!(2)), "format 2"),
            (
                "version",
                Box::new(|m| m["version"] = json!("0.18.0")),
                "is for version 0.18.0",
            ),
            (
                "entry version",
                Box::new(|m| m["plugins"][0]["version"] = json!("0.16.0")),
                "at version 0.16.0",
            ),
            (
                "abi",
                Box::new(|m| m["plugins"][0]["abi_version"] = json!(ABI_VERSION + 1)),
                "this engine needs ABI",
            ),
            (
                "asset",
                Box::new(|m| m["plugins"][0]["asset"] = json!("other.bin")),
                "names other.bin",
            ),
            (
                "unsafe asset",
                Box::new(|m| m["plugins"][0]["asset"] = json!("../test-plugin.bin")),
                "unexpected plugin or file",
            ),
            (
                "missing id",
                Box::new(|m| m["plugins"][0]["id"] = json!("other-plugin")),
                "lists no test-plugin",
            ),
            (
                "missing platform",
                Box::new(|m| m["plugins"][0]["platform"] = json!("plan9-mips")),
                "lists no test-plugin",
            ),
            (
                "duplicate",
                Box::new(move |m| {
                    let e = entry(m);
                    m["plugins"].as_array_mut().unwrap().push(e);
                }),
                "more than once",
            ),
            (
                "sha256",
                Box::new(|m| m["plugins"][0]["sha256"] = json!(ZEROS)),
                "but the release checksum is",
            ),
            (
                "unreadable sha256",
                Box::new(|m| m["plugins"][0]["sha256"] = json!("ABC")),
                "unreadable SHA-256",
            ),
            (
                "size",
                Box::new(|m| m["plugins"][0]["size"] = json!(0)),
                "with no size",
            ),
            (
                "schema",
                Box::new(|m| {
                    m["plugins"][0].as_object_mut().unwrap().remove("size");
                }),
                "is not valid",
            ),
        ];
        for (what, edit, says) in cases {
            let raw = manifest_json(bytes, "0.17.0", |m| {
                edit(m);
            });
            let server = release_with_manifest(
                bytes,
                signed(&f.pkcs8, bytes, "0.17.0"),
                Some(raw.clone()),
                Some(sign_manifest(&f.pkcs8, &raw, "0.17.0")),
                &[],
            );
            let err = f.install(&spec, &server, true).unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains(says), "{what}: {text}");
            assert!(text.contains("nothing was downloaded"), "{what}: {text}");
            assert!(!server.hits().contains(&"/bin".to_string()), "{what}");
            assert!(nothing_placed(&f.state(), &spec), "{what}");
        }

        // A manifest changed after it was signed, or signed by another key, is refused before any field is read.
        let raw = manifest_json(bytes, "0.17.0", |_| {});
        let tampered = manifest_json(bytes, "0.17.0", |m| m["format"] = json!(2));
        let (other, _) = keypair();
        for (served, sig) in [
            (tampered, sign_manifest(&f.pkcs8, &raw, "0.17.0")),
            (raw.clone(), sign_manifest(&other, &raw, "0.17.0")),
            (raw.clone(), sign_manifest(&f.pkcs8, &raw, "0.16.0")),
        ] {
            let server = release_with_manifest(
                bytes,
                signed(&f.pkcs8, bytes, "0.17.0"),
                Some(served),
                Some(sig),
                &[],
            );
            let err = f.install(&spec, &server, true).unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.contains("the signature of plugins-manifest.json is not valid"),
                "{text}"
            );
            assert!(!text.contains("format 2"), "{text}");
            assert!(!server.hits().contains(&"/bin".to_string()));
            assert!(nothing_placed(&f.state(), &spec));
        }
    }

    #[test]
    fn a_download_of_another_size_than_the_manifest_is_not_kept() {
        let f = Fixture::new();
        let spec = test_spec("0.17.0");
        let bytes = b"sized plugin bytes";
        for size in [bytes.len() - 1, bytes.len() + 5] {
            let raw = manifest_json(bytes, "0.17.0", |m| m["plugins"][0]["size"] = json!(size));
            let server = release_with_manifest(
                bytes,
                signed(&f.pkcs8, bytes, "0.17.0"),
                Some(raw.clone()),
                Some(sign_manifest(&f.pkcs8, &raw, "0.17.0")),
                &[],
            );
            assert!(f.install(&spec, &server, true).is_err(), "size {size}");
            assert!(nothing_placed(&f.state(), &spec), "size {size}");
        }
        // The error names the size when the file is shorter than listed.
        let raw = manifest_json(bytes, "0.17.0", |m| {
            m["plugins"][0]["size"] = json!(bytes.len() + 5)
        });
        let server = release_with_manifest(
            bytes,
            signed(&f.pkcs8, bytes, "0.17.0"),
            Some(raw.clone()),
            Some(sign_manifest(&f.pkcs8, &raw, "0.17.0")),
            &[],
        );
        let err = f.install(&spec, &server, true).unwrap_err();
        assert!(
            format!("{err:#}").contains("bytes but plugins-manifest.json lists"),
            "{err:#}"
        );
    }

    #[test]
    fn a_release_not_served_over_https_is_refused_before_any_download() {
        let f = Fixture::new();
        let spec = test_spec("0.17.0");
        for url in [
            "http://example.com/api/v4/projects/x/releases/v0.17.0",
            "file:///C:/Windows/System32/drivers/etc/hosts",
            "file:///etc/passwd",
        ] {
            let err = install_release(&f.state(), &spec, url, &f.ctx()).unwrap_err();
            assert!(format!("{err:#}").contains("HTTPS only"), "{url}: {err:#}");
            assert!(nothing_placed(&f.state(), &spec), "{url}");
        }
    }

    #[test]
    fn a_receipt_for_another_platform_is_refused() {
        let f = Fixture::new();
        let state = f.state();
        let spec = test_spec("0.17.0");
        let bytes = b"platform plugin bytes";
        let server = release(bytes, None, signed(&f.pkcs8, bytes, "0.17.0"));
        f.install(&spec, &server, true).unwrap();
        let mut receipt = read_receipt(&state, spec.id).unwrap().unwrap();
        receipt.platform = "plan9-mips".into();
        write_receipt(&state, &receipt).unwrap();
        for err in [
            verify_readonly(&state, &spec, Some(f.policy())).unwrap_err(),
            verify_spec(&state, &spec, Some(f.policy())).unwrap_err(),
        ] {
            assert!(format!("{err:#}").contains("platform mismatch"), "{err:#}");
        }
    }

    #[test]
    fn upgrading_the_gpu_add_on_keeps_gpu_embedding_off() {
        let f = Fixture::new();
        let state = f.state();
        let ctx = f.ctx();
        let sign = |bytes: &[u8], version: &str| {
            sign_detached(&f.pkcs8, GPU_ASSET, version, &footnote_core::hash(bytes)).unwrap()
        };
        let old = b"gpu module for 0.17.0";
        let v17 = gpu_spec("0.17.0");
        let server17 = release_named(GPU_ASSET, old, None, sign(old, "0.17.0"));
        install_release(&state, &v17, &format!("{}/release", server17.base), &ctx).unwrap();
        // GPU embedding turned off by the user (or pending a restart) while the add-on stays installed.
        footnote_core::config::set_value(&state, "library", "embed_gpu", json!(false)).unwrap();

        let new = b"gpu module for 0.18.0";
        let v18 = gpu_spec("0.18.0");
        let server18 = release_named(GPU_ASSET, new, None, sign(new, "0.18.0"));
        let url18 = format!("{}/release", server18.base);
        let not_installed = test_spec("0.18.0");
        let up = upgrade_installed_with(
            &state,
            &[v18.clone(), not_installed.clone()],
            true,
            Some(f.policy()),
            |s| upgrade_spec(&state, s, &url18, &ctx),
        );
        assert_eq!(up["upgraded"][0]["id"], GPU_VULKAN, "{up}");
        assert_eq!(up["upgraded"].as_array().unwrap().len(), 1, "{up}");
        assert_eq!(up["failed"], json!([]), "{up}");
        let bin = v18.binary_path(&state);
        assert_eq!(std::fs::read(&bin).unwrap(), new);
        assert_eq!(
            footnote_search::device::recorded_gpu_module_hash(&bin).as_deref(),
            Some(footnote_core::hash(new).as_str())
        );
        let receipt = read_receipt(&state, GPU_VULKAN).unwrap().unwrap();
        assert_eq!(receipt.version, "0.18.0");
        assert!(verify_readonly(&state, &v18, Some(f.policy())).is_ok());
        let library = footnote_core::config::product_settings(&state, "library").unwrap();
        assert_eq!(library["embed_gpu"], json!(false), "{library}");
        assert!(nothing_placed(&state, &not_installed));
    }

    #[test]
    fn the_consent_names_the_release_keys_and_the_checks_before_each_load() {
        let text = test_spec("0.17.0").verification();
        assert!(text.contains("before the file is placed"), "{text}");
        assert!(text.contains("before each load"), "{text}");
        for key in crate::signing::runtime_pinned_keys() {
            let id = crate::signing::key_id(&crate::signing::unhex(&key).unwrap());
            assert!(text.contains(&id), "{text}");
        }
    }

    // --- Plugins with several files (#458) -----------------------------------------------------------------------------------

    /// A shared-library file name of this platform, for the folder checks.
    fn lib(stem: &str) -> &'static str {
        format!("{stem}{}", std::env::consts::DLL_SUFFIX).leak()
    }

    /// A plugin shaped like the GGUF runtime: a main library, a dependency and one CPU module.
    fn multi_spec(version: &str) -> PluginSpec {
        let companions: &'static [&'static str] = vec![lib("multi-dep"), lib("multi-cpu")].leak();
        PluginSpec {
            id: "multi-plugin",
            asset_name: lib("multi-main"),
            companions,
            job_kind: "multi.download",
            ..test_spec(version)
        }
    }

    /// The bytes of each file of `spec` at `version`.
    fn multi_files(spec: &PluginSpec) -> Vec<(&'static str, Vec<u8>)> {
        spec.files()
            .into_iter()
            .map(|n| (n, format!("{n} for {}", spec.version).into_bytes()))
            .collect()
    }

    fn manifest_for(files: &[(&'static str, Vec<u8>)], spec: &PluginSpec) -> String {
        let plugins: Vec<Value> = files
            .iter()
            .map(|(name, bytes)| {
                json!({"id": spec.id, "platform": current_platform(), "asset": name, "version": spec.version,
                    "abi_version": spec.abi_version, "size": bytes.len(), "sha256": footnote_core::hash(bytes)})
            })
            .collect();
        let m = json!({"format": 1, "version": spec.version, "plugins": plugins});
        format!("{}\n", serde_json::to_string_pretty(&m).unwrap())
    }

    /// A release of `files`, each served with `served` bytes (the signed ones by default), its checksum and `sig`, and the
    /// manifest when given.
    fn multi_release(
        files: &[(&'static str, Vec<u8>)],
        served: &[(&'static str, Vec<u8>)],
        sigs: Vec<String>,
        manifest: Option<(String, String)>,
    ) -> Server {
        let files = files.to_vec();
        let served = served.to_vec();
        Server::start(move |base: &str| {
            let mut links = Vec::new();
            let mut routes = Vec::new();
            for (i, (name, bytes)) in files.iter().enumerate() {
                links.push(json!({"name": name, "direct_asset_url": format!("{base}/f/{name}")}));
                links.push(json!({"name": format!("{name}.sha256"), "direct_asset_url": format!("{base}/s/{name}")}));
                links.push(json!({"name": format!("{name}.sig"), "direct_asset_url": format!("{base}/g/{name}")}));
                let body = served
                    .iter()
                    .find(|(n, _)| n == name)
                    .map_or_else(|| bytes.clone(), |(_, b)| b.clone());
                routes.push((format!("/f/{name}"), body));
                routes.push((
                    format!("/s/{name}"),
                    format!("{}  {name}\n", footnote_core::hash(bytes)).into_bytes(),
                ));
                routes.push((format!("/g/{name}"), sigs[i].clone().into_bytes()));
            }
            if let Some((raw, sig)) = &manifest {
                links.push(
                    json!({"name": MANIFEST_NAME, "direct_asset_url": format!("{base}/manifest")}),
                );
                links.push(json!({"name": "plugins-manifest.json.sig", "direct_asset_url": format!("{base}/manifest.sig")}));
                routes.push(("/manifest".to_string(), raw.clone().into_bytes()));
                routes.push(("/manifest.sig".to_string(), sig.clone().into_bytes()));
            }
            let rel = json!({"tag_name": "v0", "assets": {"links": links}});
            routes.push(("/release".to_string(), rel.to_string().into_bytes()));
            routes
        })
    }

    fn sign_all(f: &Fixture, files: &[(&'static str, Vec<u8>)], version: &str) -> Vec<String> {
        files
            .iter()
            .map(|(name, bytes)| {
                sign_detached(&f.pkcs8, name, version, &footnote_core::hash(bytes)).unwrap()
            })
            .collect()
    }

    fn downloads(server: &Server) -> Vec<String> {
        server
            .hits()
            .into_iter()
            .filter(|h| h.starts_with("/f/"))
            .collect()
    }

    #[test]
    fn a_plugin_with_several_files_checks_records_and_removes_each_one() {
        let f = Fixture::new();
        let state = f.state();
        let spec = multi_spec("0.17.0");
        assert!(spec.validate().is_ok());
        let files = multi_files(&spec);
        let raw = manifest_for(&files, &spec);
        let server = multi_release(
            &files,
            &[],
            sign_all(&f, &files, "0.17.0"),
            Some((raw.clone(), sign_manifest(&f.pkcs8, &raw, "0.17.0"))),
        );

        // The offer names every file and fetches nothing.
        let offer = f.install(&spec, &server, false).unwrap();
        assert_eq!(offer["needs_consent"], true);
        assert_eq!(
            offer["plugin"]["files"].as_array().unwrap().len(),
            3,
            "{offer}"
        );
        assert!(server.hits().is_empty());

        let out = f.install(&spec, &server, true).unwrap();
        assert_eq!(out["result"]["manifest_verified"], true, "{out}");
        for (name, bytes) in &files {
            assert_eq!(&std::fs::read(spec.file_path(&state, name)).unwrap(), bytes);
        }
        let receipt = read_receipt(&state, spec.id).unwrap().unwrap();
        let mut names: Vec<&str> = receipt.files.iter().map(|f| f.name.as_str()).collect();
        names.sort_unstable();
        let mut want = spec.companions.to_vec();
        want.sort_unstable();
        assert_eq!(names, want);
        assert!(verify_readonly(&state, &spec, Some(f.policy())).is_ok());
        assert_eq!(
            list_with(&state, std::slice::from_ref(&spec), Some(f.policy()))["plugins"][0]["verified"],
            true
        );

        // A companion changed on disk is refused before use, by name.
        let cpu = spec.file_path(&state, spec.companions[1]);
        std::fs::write(&cpu, b"tampered").unwrap();
        let err = verify_readonly(&state, &spec, Some(f.policy())).unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");

        // A receipt that lists other companions than this machine needs (another CPU module) is refused.
        let mut other = read_receipt(&state, spec.id).unwrap().unwrap();
        other.files[1].name = lib("multi-other-cpu").to_string();
        write_receipt(&state, &other).unwrap();
        let err = verify_readonly(&state, &spec, Some(f.policy())).unwrap_err();
        assert!(format!("{err:#}").contains("reinstall it"), "{err:#}");

        // Reinstalling restores the file, and a library left from another machine's install is removed.
        let stray = spec.file_path(&state, lib("multi-old-cpu"));
        std::fs::write(&stray, b"old module").unwrap();
        f.install(&spec, &server, true).unwrap();
        assert!(!stray.exists());
        assert!(verify_readonly(&state, &spec, Some(f.policy())).is_ok());

        let out = remove_spec(&state, &spec).unwrap();
        assert_eq!(out["removed"], true, "{out}");
        for name in spec.files() {
            assert!(!spec.file_path(&state, name).exists(), "{name}");
        }
        assert!(!plugin_dir(&state, spec.id).exists());
    }

    #[test]
    fn a_bad_companion_is_refused_before_anything_is_downloaded() {
        let f = Fixture::new();
        let spec = multi_spec("0.17.0");
        let files = multi_files(&spec);

        // Signed by another key.
        let (other, _) = keypair();
        let mut sigs = sign_all(&f, &files, "0.17.0");
        sigs[2] = sign_detached(
            &other,
            files[2].0,
            "0.17.0",
            &footnote_core::hash(&files[2].1),
        )
        .unwrap();
        let server = multi_release(&files, &[], sigs, None);
        let err = f.install(&spec, &server, true).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains(&format!("the signature of {} is not valid", files[2].0)),
            "{text}"
        );
        assert!(text.contains("nothing was downloaded"), "{text}");
        assert!(downloads(&server).is_empty(), "{:?}", server.hits());

        // Signed for another version (a mismatched runtime).
        let mut sigs = sign_all(&f, &files, "0.17.0");
        sigs[1] = sign_detached(
            &f.pkcs8,
            files[1].0,
            "0.16.0",
            &footnote_core::hash(&files[1].1),
        )
        .unwrap();
        let server = multi_release(&files, &[], sigs, None);
        assert!(f.install(&spec, &server, true).is_err());
        assert!(downloads(&server).is_empty());

        // The signed manifest leaves a companion out, or lists it for another ABI.
        for edit in [0, 1] {
            let raw = manifest_for(&files, &spec);
            let mut m: Value = serde_json::from_str(&raw).unwrap();
            if edit == 0 {
                m["plugins"].as_array_mut().unwrap().pop();
            } else {
                m["plugins"][1]["abi_version"] = json!(ABI_VERSION + 1);
            }
            let raw = serde_json::to_string(&m).unwrap();
            let server = multi_release(
                &files,
                &[],
                sign_all(&f, &files, "0.17.0"),
                Some((raw.clone(), sign_manifest(&f.pkcs8, &raw, "0.17.0"))),
            );
            let err = f.install(&spec, &server, true).unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains("nothing was downloaded"), "{text}");
            assert!(
                text.contains(if edit == 0 {
                    "lists no"
                } else {
                    "this engine needs ABI"
                }),
                "{text}"
            );
            assert!(downloads(&server).is_empty());
        }

        // A companion whose download differs from its signed checksum is not kept, and no receipt is written.
        let server = multi_release(
            &files,
            &[(files[2].0, b"swapped".to_vec())],
            sign_all(&f, &files, "0.17.0"),
            None,
        );
        let err = f.install(&spec, &server, true).unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");
        assert!(!spec.file_path(&f.state(), files[2].0).exists());
        assert!(!receipt_path(&f.state(), spec.id).exists());
        assert!(verify_readonly(&f.state(), &spec, Some(f.policy())).is_err());
    }

    #[test]
    fn a_plugin_with_several_files_installs_offline_from_one_folder() {
        let f = Fixture::new();
        let state = f.state();
        let spec = multi_spec(env!("CARGO_PKG_VERSION"));
        let files = multi_files(&spec);
        let folder = f.dir.path().join("download");
        std::fs::create_dir_all(&folder).unwrap();
        for (name, bytes) in &files {
            std::fs::write(folder.join(name), bytes).unwrap();
        }
        let main = folder.join(spec.asset_name);
        let ctx = f.ctx();
        std::fs::write(
            sibling_sig(&main),
            sign_detached(
                &f.pkcs8,
                files[0].0,
                &spec.version,
                &footnote_core::hash(&files[0].1),
            )
            .unwrap(),
        )
        .unwrap();
        // The companions' signatures are missing: refused, and nothing is placed, not even the checked main file.
        let err = install_file(&state, &spec, &main, None, &ctx).unwrap_err();
        assert!(format!("{err:#}").contains("no signature"), "{err:#}");
        assert!(!spec.binary_path(&state).exists());
        for (name, bytes) in &files[1..] {
            std::fs::write(
                sibling_sig(&folder.join(name)),
                sign_detached(&f.pkcs8, name, &spec.version, &footnote_core::hash(bytes)).unwrap(),
            )
            .unwrap();
        }
        let done = install_file(&state, &spec, &main, None, &ctx).unwrap();
        assert_eq!(done.files.len(), 2);
        assert!(verify_readonly(&state, &spec, Some(f.policy())).is_ok());
    }

    #[test]
    fn a_runtime_for_a_model_is_offered_then_installed_only_with_consent() {
        let f = Fixture::new();
        let state = f.state();
        let spec = multi_spec("0.17.0");
        let files = multi_files(&spec);
        let server = multi_release(&files, &[], sign_all(&f, &files, "0.17.0"), None);
        let url = format!("{}/release", server.base);
        let ctx = f.ctx();

        // Declined (no consent): the offer, with version and size, and no request at all.
        let offer = runtime_for_model_with(&state, &spec, false, &url, &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(offer["needs_consent"], true);
        assert_eq!(offer["plugin"]["version"], "0.17.0");
        assert_eq!(offer["plugin"]["size_bytes"], spec.estimated_bytes);
        assert!(server.hits().is_empty(), "{:?}", server.hits());
        assert!(!receipt_path(&state, spec.id).exists());

        // Forbidden by the company: refused, nothing fetched.
        std::fs::write(
            f.policy(),
            r#"{"plugins": {"multi-plugin": {"action": "forbid", "reason": "no side downloads"}}}"#,
        )
        .unwrap();
        let err = runtime_for_model_with(&state, &spec, true, &url, &ctx).unwrap_err();
        assert!(format!("{err:#}").contains("no side downloads"), "{err:#}");
        assert!(server.hits().is_empty());
        std::fs::remove_file(f.policy()).unwrap();

        // Accepted: installed and verified; asked again, nothing more is fetched.
        assert!(
            runtime_for_model_with(&state, &spec, true, &url, &ctx)
                .unwrap()
                .is_none()
        );
        assert!(verify_readonly(&state, &spec, Some(f.policy())).is_ok());
        let hits = server.hits().len();
        assert!(
            runtime_for_model_with(&state, &spec, false, &url, &ctx)
                .unwrap()
                .is_none()
        );
        assert_eq!(server.hits().len(), hits);

        // Removed: offered again.
        remove_spec(&state, &spec).unwrap();
        assert!(
            runtime_for_model_with(&state, &spec, false, &url, &ctx)
                .unwrap()
                .is_some()
        );
    }

    #[cfg(feature = "llama")]
    #[test]
    fn the_gguf_runtime_entry_names_its_files_for_this_processor() {
        let Some(spec) = gguf_spec("0.17.0") else {
            return; // not built for this platform
        };
        assert!(spec.validate().is_ok());
        assert_eq!(spec.id, GGUF_RUNTIME);
        assert_eq!(spec.install_kind, InstallKind::PluginDir);
        assert_eq!(
            spec.asset_name,
            footnote_search::llama::runtime_library_file()
        );
        let cpu: Vec<&&str> = spec
            .companions
            .iter()
            .filter(|n| n.contains("ggml-cpu-"))
            .collect();
        assert_eq!(
            cpu.len(),
            1,
            "exactly one CPU module: {:?}",
            spec.companions
        );
        let variant = footnote_search::llama::host_cpu_variant().unwrap();
        assert_eq!(*cpu[0], footnote_search::llama::cpu_module_file(variant));
        for dep in footnote_search::llama::runtime_dependency_files() {
            assert!(spec.companions.contains(&dep.as_str()), "{dep}");
        }
        assert!(!spec.companions.iter().any(|n| n.contains("llama-common")));
        let t = tempfile::tempdir().unwrap();
        assert_eq!(
            receipt_path(t.path(), spec.id),
            footnote_search::llama::runtime_receipt_path(t.path())
        );
        assert!(catalog().iter().any(|s| s.id == GGUF_RUNTIME));
    }

    #[test]
    fn the_pdfium_entry_describes_the_plugin_and_installs_verifies_and_removes() {
        let spec = pdfium_spec(env!("CARGO_PKG_VERSION"));
        assert_eq!(spec.id, PDFIUM);
        assert_eq!(spec.install_kind, InstallKind::PluginDir);
        assert_eq!(spec.abi_version, PDFIUM_ABI_VERSION);
        assert_eq!(spec.job_kind, "pdfium.download");
        assert!(spec.companions.is_empty());
        assert!(spec.validate().is_ok());
        #[cfg(windows)]
        assert_eq!(spec.asset_name, "pdfium.dll");
        #[cfg(target_os = "macos")]
        assert_eq!(spec.asset_name, "libpdfium.dylib");
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(spec.asset_name, "libpdfium.so");
        assert!(find(PDFIUM).is_ok());
        assert!(catalog().iter().any(|s| s.id == PDFIUM));

        let f = Fixture::new();
        let state = f.state();
        let expected_bin = state.join("plugins").join("pdfium").join(spec.asset_name);
        assert_eq!(spec.binary_path(&state), expected_bin);

        // Prepare a signed local file for offline install.
        let src_dir = tempfile::tempdir().unwrap();
        let payload = b"fake-pdfium-shared-library";
        let local_file = src_dir.path().join(spec.asset_name);
        std::fs::write(&local_file, payload).unwrap();
        let sig_text = crate::signing::sign_detached(
            &f.pkcs8,
            spec.asset_name,
            &spec.version,
            &footnote_core::hash(payload),
        )
        .unwrap();
        let sig_file = src_dir.path().join(format!("{}.sig", spec.asset_name));
        std::fs::write(&sig_file, &sig_text).unwrap();

        // Offer-first consent: without --yes nothing is installed.
        let offer_out =
            install_with(&state, &spec, false, Some(&local_file), None, "", &f.ctx()).unwrap();
        assert_eq!(offer_out["needs_consent"], true);
        assert!(!expected_bin.exists());

        // Bad signature must be refused and nothing placed.
        let bad_sig = src_dir.path().join("bad.sig");
        let wrong_sig = crate::signing::sign_detached(
            &f.pkcs8,
            spec.asset_name,
            &spec.version,
            &"f".repeat(64),
        )
        .unwrap();
        std::fs::write(&bad_sig, wrong_sig).unwrap();
        assert!(
            install_with(
                &state,
                &spec,
                true,
                Some(&local_file),
                Some(&bad_sig),
                "",
                &f.ctx(),
            )
            .is_err()
        );
        assert!(!expected_bin.exists());

        // Consented local install places binary + receipt and verifies cleanly.
        let done =
            install_with(&state, &spec, true, Some(&local_file), None, "", &f.ctx()).unwrap();
        assert_eq!(done["installed"], true, "{done}");
        assert!(expected_bin.is_file());
        assert!(verify_spec(&state, &spec, Some(f.policy())).is_ok());

        let listed = list_with(&state, std::slice::from_ref(&spec), Some(f.policy()));
        let row = &listed["plugins"][0];
        assert_eq!(row["id"], PDFIUM);
        assert_eq!(row["installed"], true);
        assert_eq!(row["verified"], true);

        // Tampering with the installed binary must fail verification.
        std::fs::write(&expected_bin, b"tampered").unwrap();
        assert!(verify_readonly(&state, &spec, Some(f.policy())).is_err());

        // Remove cleans up the binary and receipt.
        let removed = remove_spec(&state, &spec).unwrap();
        assert_eq!(removed["removed"], true);
        assert!(!expected_bin.exists());
        assert!(!receipt_path(&state, PDFIUM).exists());
    }

    #[test]
    fn the_onnxruntime_entry_describes_the_plugin_and_installs_verifies_and_removes() {
        let spec = onnxruntime_spec(env!("CARGO_PKG_VERSION"));
        assert_eq!(spec.id, ONNXRUNTIME);
        assert_eq!(spec.install_kind, InstallKind::PluginDir);
        assert_eq!(spec.abi_version, ONNXRUNTIME_ABI_VERSION);
        assert_eq!(spec.job_kind, "onnxruntime.download");
        assert!(spec.companions.is_empty());
        assert!(spec.validate().is_ok());
        #[cfg(windows)]
        assert_eq!(spec.asset_name, "onnxruntime.dll");
        #[cfg(target_os = "macos")]
        assert_eq!(spec.asset_name, "libonnxruntime.dylib");
        #[cfg(all(unix, not(target_os = "macos")))]
        assert_eq!(spec.asset_name, "libonnxruntime.so");
        assert!(find(ONNXRUNTIME).is_ok());
        assert!(catalog().iter().any(|s| s.id == ONNXRUNTIME));

        let f = Fixture::new();
        let state = f.state();
        let expected_bin = state
            .join("plugins")
            .join(ONNXRUNTIME)
            .join(spec.asset_name);
        assert_eq!(spec.binary_path(&state), expected_bin);

        let src_dir = tempfile::tempdir().unwrap();
        let payload = b"fake-onnxruntime-shared-library";
        let local_file = src_dir.path().join(spec.asset_name);
        std::fs::write(&local_file, payload).unwrap();
        let sig_text = crate::signing::sign_detached(
            &f.pkcs8,
            spec.asset_name,
            &spec.version,
            &footnote_core::hash(payload),
        )
        .unwrap();
        let sig_file = src_dir.path().join(format!("{}.sig", spec.asset_name));
        std::fs::write(&sig_file, &sig_text).unwrap();

        // Offer-first consent: without --yes nothing is installed.
        let offer_out =
            install_with(&state, &spec, false, Some(&local_file), None, "", &f.ctx()).unwrap();
        assert_eq!(offer_out["needs_consent"], true);
        assert!(!expected_bin.exists());

        // Consented local install places binary + receipt and verifies cleanly.
        let done =
            install_with(&state, &spec, true, Some(&local_file), None, "", &f.ctx()).unwrap();
        assert_eq!(done["installed"], true, "{done}");
        assert!(expected_bin.is_file());
        assert!(verify_spec(&state, &spec, Some(f.policy())).is_ok());

        let listed = list_with(&state, std::slice::from_ref(&spec), Some(f.policy()));
        let row = &listed["plugins"][0];
        assert_eq!(row["id"], ONNXRUNTIME);
        assert_eq!(row["installed"], true);
        assert_eq!(row["verified"], true);

        // Tampering with the installed binary must fail verification.
        std::fs::write(&expected_bin, b"tampered").unwrap();
        assert!(verify_readonly(&state, &spec, Some(f.policy())).is_err());

        // Remove cleans up the binary and receipt.
        let removed = remove_spec(&state, &spec).unwrap();
        assert_eq!(removed["removed"], true);
        assert!(!expected_bin.exists());
        assert!(!receipt_path(&state, ONNXRUNTIME).exists());
    }

    #[test]
    fn the_lang_cpp_entry_describes_the_plugin_and_installs_verifies_and_removes() {
        let spec = lang_cpp_spec(env!("CARGO_PKG_VERSION"));
        assert_eq!(spec.id, LANG_CPP);
        assert_eq!(spec.asset_name, LANG_CPP_ASSET);
        #[cfg(feature = "code")]
        assert_eq!(spec.asset_name, footnote_code::LANG_CPP_ASSET);
        assert_eq!(spec.install_kind, InstallKind::PluginDir);
        assert_eq!(spec.abi_version, LANG_CPP_ABI_VERSION);
        assert_eq!(spec.job_kind, "lang-cpp.download");
        assert!(spec.companions.is_empty());
        assert!(spec.validate().is_ok());
        #[cfg(all(windows, target_arch = "aarch64"))]
        assert_eq!(
            spec.asset_name,
            "footnote-lang-cpp-aarch64-pc-windows-msvc.dll"
        );
        #[cfg(all(windows, not(target_arch = "aarch64")))]
        assert_eq!(
            spec.asset_name,
            "footnote-lang-cpp-x86_64-pc-windows-msvc.dll"
        );
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        assert_eq!(
            spec.asset_name,
            "footnote-lang-cpp-aarch64-apple-darwin.dylib"
        );
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        assert_eq!(
            spec.asset_name,
            "footnote-lang-cpp-x86_64-apple-darwin.dylib"
        );
        #[cfg(all(unix, not(target_os = "macos"), target_arch = "aarch64"))]
        assert_eq!(
            spec.asset_name,
            "footnote-lang-cpp-aarch64-unknown-linux-gnu.so"
        );
        #[cfg(all(unix, not(target_os = "macos"), not(target_arch = "aarch64")))]
        assert_eq!(
            spec.asset_name,
            "footnote-lang-cpp-x86_64-unknown-linux-gnu.so"
        );
        assert!(find(LANG_CPP).is_ok());
        assert!(catalog().iter().any(|s| s.id == LANG_CPP));

        let f = Fixture::new();
        let state = f.state();
        let expected_bin = state.join("plugins").join(LANG_CPP).join(spec.asset_name);
        assert_eq!(spec.binary_path(&state), expected_bin);

        let src_dir = tempfile::tempdir().unwrap();
        let payload = b"fake-lang-cpp-shared-library";
        let local_file = src_dir.path().join(spec.asset_name);
        std::fs::write(&local_file, payload).unwrap();
        let sig_text = crate::signing::sign_detached(
            &f.pkcs8,
            spec.asset_name,
            &spec.version,
            &footnote_core::hash(payload),
        )
        .unwrap();
        let sig_file = src_dir.path().join(format!("{}.sig", spec.asset_name));
        std::fs::write(&sig_file, &sig_text).unwrap();

        // Offer-first consent: without --yes nothing is installed.
        let offer_out =
            install_with(&state, &spec, false, Some(&local_file), None, "", &f.ctx()).unwrap();
        assert_eq!(offer_out["needs_consent"], true);
        assert!(!expected_bin.exists());

        // Consented local install places binary + receipt and verifies cleanly.
        let done =
            install_with(&state, &spec, true, Some(&local_file), None, "", &f.ctx()).unwrap();
        assert_eq!(done["installed"], true, "{done}");
        assert!(expected_bin.is_file());
        assert!(verify_spec(&state, &spec, Some(f.policy())).is_ok());

        let listed = list_with(&state, std::slice::from_ref(&spec), Some(f.policy()));
        let row = &listed["plugins"][0];
        assert_eq!(row["id"], LANG_CPP);
        assert_eq!(row["installed"], true);
        assert_eq!(row["verified"], true);

        // Tampering with the installed binary must fail verification.
        std::fs::write(&expected_bin, b"tampered").unwrap();
        assert!(verify_readonly(&state, &spec, Some(f.policy())).is_err());

        // Remove cleans up the binary and receipt.
        let removed = remove_spec(&state, &spec).unwrap();
        assert_eq!(removed["removed"], true);
        assert!(!expected_bin.exists());
        assert!(!receipt_path(&state, LANG_CPP).exists());
    }

    #[test]
    fn signed_manifest_larger_than_4kib_is_accepted() {
        let f = Fixture::new();
        let spec = test_spec("0.28.4");
        let bytes = b"payload-over-4kib-manifest";
        let files = [(spec.asset_name, bytes.to_vec())];
        let mut plugins = vec![json!({
            "id": spec.id,
            "platform": current_platform(),
            "asset": spec.asset_name,
            "version": spec.version,
            "abi_version": spec.abi_version,
            "size": bytes.len(),
            "sha256": footnote_core::hash(bytes),
        })];
        for i in 0..30 {
            plugins.push(json!({
                "id": format!("extra-plugin-{i}"),
                "platform": "linux-x64",
                "asset": format!("libextra-{i}.so"),
                "version": spec.version,
                "abi_version": 1,
                "size": 1234,
                "sha256": "0".repeat(64),
            }));
        }
        let manifest_raw = format!(
            "{}\n",
            serde_json::to_string_pretty(&json!({
                "format": 1,
                "version": spec.version,
                "plugins": plugins,
            }))
            .unwrap()
        );
        assert!(
            manifest_raw.len() > crate::signing::MAX_TEXT_METADATA_BYTES as usize,
            "expected > 4 KiB manifest, got {} bytes",
            manifest_raw.len()
        );
        let manifest_sig = sign_manifest(&f.pkcs8, &manifest_raw, &spec.version);
        let server = multi_release(
            &files,
            &[],
            sign_all(&f, &files, &spec.version),
            Some((manifest_raw, manifest_sig)),
        );
        let out = f.install(&spec, &server, true).unwrap();
        assert_eq!(out["installed"], true);
        assert_eq!(out["result"]["manifest_verified"], true);
    }

    #[test]
    fn upgrade_installed_reuses_release_and_manifest_across_plugins() {
        let f = Fixture::new();
        let state = f.state();
        let p1_old = test_spec("0.28.3");
        let p2_old = PluginSpec {
            id: "second-plugin",
            asset_name: "second-plugin.bin",
            ..test_spec("0.28.3")
        };
        let p1_new = test_spec("0.28.4");
        let p2_new = PluginSpec {
            id: "second-plugin",
            asset_name: "second-plugin.bin",
            ..test_spec("0.28.4")
        };

        // Pre-install old versions cleanly via multi_release.
        for spec in [&p1_old, &p2_old] {
            let files = [(spec.asset_name, format!("old-{}", spec.id).into_bytes())];
            let server = multi_release(&files, &[], sign_all(&f, &files, &spec.version), None);
            f.install(spec, &server, true).unwrap();
        }

        let new_files = [
            (p1_new.asset_name, b"new-one".to_vec()),
            (p2_new.asset_name, b"new-two".to_vec()),
        ];
        let manifest_raw = format!(
            "{}\n",
            serde_json::to_string_pretty(&json!({
                "format": 1,
                "version": "0.28.4",
                "plugins": [
                    {
                        "id": p1_new.id,
                        "platform": current_platform(),
                        "asset": p1_new.asset_name,
                        "version": "0.28.4",
                        "abi_version": p1_new.abi_version,
                        "size": new_files[0].1.len(),
                        "sha256": footnote_core::hash(&new_files[0].1),
                    },
                    {
                        "id": p2_new.id,
                        "platform": current_platform(),
                        "asset": p2_new.asset_name,
                        "version": "0.28.4",
                        "abi_version": p2_new.abi_version,
                        "size": new_files[1].1.len(),
                        "sha256": footnote_core::hash(&new_files[1].1),
                    },
                ],
            }))
            .unwrap()
        );
        let manifest_sig = sign_manifest(&f.pkcs8, &manifest_raw, "0.28.4");
        let server = multi_release(
            &new_files,
            &[],
            sign_all(&f, &new_files, "0.28.4"),
            Some((manifest_raw, manifest_sig)),
        );

        let ctx = f.ctx();
        let release_url = format!("{}/release", server.base);
        let mut cache = ReleaseCache::default();
        let out = upgrade_installed_with(
            &state,
            &[p1_new.clone(), p2_new.clone()],
            true,
            ctx.policy_file.clone(),
            |spec| upgrade_spec_cached(&state, spec, &release_url, &ctx, &mut cache),
        );
        assert_eq!(out["upgraded"].as_array().unwrap().len(), 2, "{out}");
        assert_eq!(out["failed"].as_array().unwrap().len(), 0, "{out}");
        let hits = server.hits();
        assert_eq!(
            hits.iter().filter(|h| *h == "/release").count(),
            1,
            "expected 1 /release fetch: {hits:?}"
        );
        assert_eq!(
            hits.iter().filter(|h| *h == "/manifest").count(),
            1,
            "expected 1 /manifest fetch: {hits:?}"
        );
        assert_eq!(
            hits.iter().filter(|h| *h == "/manifest.sig").count(),
            1,
            "expected 1 /manifest.sig fetch: {hits:?}"
        );
    }

    #[test]
    fn remove_strays_cleans_up_so_versioned_and_uppercase_dll() {
        let f = Fixture::new();
        let state = f.dir.path().join("state");
        let spec = PluginSpec {
            companions: &["companion.dll"],
            ..test_spec("1.0.0")
        };
        let dir = plugin_dir(&state, spec.id);
        std::fs::create_dir_all(&dir).unwrap();
        for valid in [spec.asset_name, "companion.dll"] {
            std::fs::write(dir.join(valid), b"keep").unwrap();
        }
        let strays = [
            "ggml-cpu-evil.DLL",
            "libggml-cpu-evil.so",
            "libggml-cpu-evil.so.0",
        ];
        for stray in strays {
            let p = dir.join(stray);
            std::fs::write(&p, b"stray").unwrap();
            std::fs::write(
                footnote_search::device::gpu_module_hash_path(&p),
                "deadbeef\n",
            )
            .unwrap();
        }
        remove_strays(&state, &spec);
        assert!(dir.join(spec.asset_name).is_file());
        assert!(dir.join("companion.dll").is_file());
        for stray in strays {
            let p = dir.join(stray);
            assert!(!p.exists(), "{stray} should be removed by remove_strays");
            assert!(
                !footnote_search::device::gpu_module_hash_path(&p).exists(),
                "{stray}.sha256 should be removed"
            );
        }
    }

    #[test]
    fn multi_file_install_verifies_all_files_before_swapping_active_dir() {
        let f = Fixture::new();
        let state = f.dir.path().join("state");
        let spec = PluginSpec {
            companions: &["companion.bin"],
            ..test_spec("1.0.0")
        };

        // Install v1 cleanly via offline install_file.
        let v1_dir = f.dir.path().join("v1");
        std::fs::create_dir_all(&v1_dir).unwrap();
        let v1_main = v1_dir.join(spec.asset_name);
        let v1_comp = v1_dir.join("companion.bin");
        std::fs::write(&v1_main, b"v1-main").unwrap();
        std::fs::write(&v1_comp, b"v1-comp").unwrap();
        std::fs::write(
            sibling_sig(&v1_main),
            sign_detached(
                &f.pkcs8,
                spec.asset_name,
                "1.0.0",
                &footnote_core::hash(b"v1-main"),
            )
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            sibling_sig(&v1_comp),
            sign_detached(
                &f.pkcs8,
                "companion.bin",
                "1.0.0",
                &footnote_core::hash(b"v1-comp"),
            )
            .unwrap(),
        )
        .unwrap();
        install_file(&state, &spec, &v1_main, None, &f.ctx()).unwrap();

        // Now test release install where main succeeds & verifies, but companion fails SHA-256 on download.
        let v2_spec = PluginSpec {
            companions: &["companion.bin"],
            ..test_spec("2.0.0")
        };
        let v2_main_bytes = b"v2-main".to_vec();
        let v2_comp_claimed = b"v2-comp-expected".to_vec();
        let v2_comp_actual = b"v2-comp-tampered".to_vec();
        let main_sum = footnote_core::hash(&v2_main_bytes);
        let comp_sum = footnote_core::hash(&v2_comp_claimed);
        let main_sig = sign_detached(&f.pkcs8, v2_spec.asset_name, "2.0.0", &main_sum).unwrap();
        let comp_sig = sign_detached(&f.pkcs8, "companion.bin", "2.0.0", &comp_sum).unwrap();
        let server = Server::start(move |base: &str| {
            let rel = json!({"tag_name": "v2.0.0", "assets": {"links": [
                {"name": "test-plugin.bin", "direct_asset_url": format!("{base}/main")},
                {"name": "test-plugin.bin.sha256", "direct_asset_url": format!("{base}/main.sha")},
                {"name": "test-plugin.bin.sig", "direct_asset_url": format!("{base}/main.sig")},
                {"name": "companion.bin", "direct_asset_url": format!("{base}/comp")},
                {"name": "companion.bin.sha256", "direct_asset_url": format!("{base}/comp.sha")},
                {"name": "companion.bin.sig", "direct_asset_url": format!("{base}/comp.sig")},
            ]}});
            vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                ("/main".to_string(), v2_main_bytes.clone()),
                (
                    "/main.sha".to_string(),
                    format!("{main_sum}  test-plugin.bin\n").into_bytes(),
                ),
                ("/main.sig".to_string(), main_sig.clone().into_bytes()),
                ("/comp".to_string(), v2_comp_actual.clone()),
                (
                    "/comp.sha".to_string(),
                    format!("{comp_sum}  companion.bin\n").into_bytes(),
                ),
                ("/comp.sig".to_string(), comp_sig.clone().into_bytes()),
            ]
        });
        let err = install_release(
            &state,
            &v2_spec,
            &format!("{}/release", server.base),
            &f.ctx(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");
        // Active directory MUST still hold intact v1 main file (not overwritten by v2 main).
        assert_eq!(
            std::fs::read(v2_spec.file_path(&state, v2_spec.asset_name)).unwrap(),
            b"v1-main"
        );
        assert_eq!(
            std::fs::read(v2_spec.file_path(&state, "companion.bin")).unwrap(),
            b"v1-comp"
        );
    }
}
