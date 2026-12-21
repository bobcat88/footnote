//! Plugin catalog, platform asset names, and manifest specifications.

use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

use super::receipt::plugin_dir;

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
pub(super) const PDFIUM_ABI_VERSION: u32 = footnote_library::pdf::PDFIUM_ABI_VERSION;
#[cfg(not(feature = "library"))]
pub(super) const PDFIUM_ABI_VERSION: u32 = 1;
pub(super) const ONNXRUNTIME_ABI_VERSION: u32 = footnote_search::encoder::ORT_ABI_VERSION;
#[cfg(feature = "code")]
pub(super) const LANG_CPP_ABI_VERSION: u32 = footnote_code::LANG_CPP_ABI_VERSION;
#[cfg(not(feature = "code"))]
pub(super) const LANG_CPP_ABI_VERSION: u32 = 1;
/// This build's platform, as release files name it.
pub use footnote_search::device::current_platform;

pub(super) const RELEASE_API_BASE: &str =
    "https://gitlab.com/api/v4/projects/johanproust%2Ffootnote/releases";
pub(super) const RELEASE_PAGE_BASE: &str = "https://gitlab.com/johanproust/footnote/-/releases";
pub(super) const USER_AGENT: &str = "footnote-plugins";
pub(super) const MAX_RECEIPT_BYTES: u64 = 16 * 1024;
/// The signed list of the plugin files a release ships (`scripts/plugins_manifest.py`).
pub(super) const MANIFEST_NAME: &str = "plugins-manifest.json";
pub(super) const MANIFEST_FORMAT: u32 = 1;
pub(super) const MAX_MANIFEST_BYTES: u64 = 256 * 1024;

#[cfg(windows)]
pub(super) const GPU_ASSET: &str = "ggml-vulkan.dll";
#[cfg(target_os = "macos")]
pub(super) const GPU_ASSET: &str = "libggml-vulkan.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
pub(super) const GPU_ASSET: &str = "libggml-vulkan.so";

#[cfg(windows)]
const PDFIUM_ASSET: &str = "pdfium.dll";
#[cfg(target_os = "macos")]
const PDFIUM_ASSET: &str = "libpdfium.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const PDFIUM_ASSET: &str = "libpdfium.so";

#[cfg(feature = "code")]
pub(super) const LANG_CPP_ASSET: &str = footnote_code::LANG_CPP_ASSET;
#[cfg(all(not(feature = "code"), windows, target_arch = "aarch64"))]
pub(super) const LANG_CPP_ASSET: &str = "footnote-lang-cpp-aarch64-pc-windows-msvc.dll";
#[cfg(all(not(feature = "code"), windows, not(target_arch = "aarch64")))]
pub(super) const LANG_CPP_ASSET: &str = "footnote-lang-cpp-x86_64-pc-windows-msvc.dll";
#[cfg(all(not(feature = "code"), target_os = "macos", target_arch = "aarch64"))]
pub(super) const LANG_CPP_ASSET: &str = "footnote-lang-cpp-aarch64-apple-darwin.dylib";
#[cfg(all(not(feature = "code"), target_os = "macos", target_arch = "x86_64"))]
pub(super) const LANG_CPP_ASSET: &str = "footnote-lang-cpp-x86_64-apple-darwin.dylib";
#[cfg(all(
    not(feature = "code"),
    unix,
    not(target_os = "macos"),
    target_arch = "aarch64"
))]
pub(super) const LANG_CPP_ASSET: &str = "footnote-lang-cpp-aarch64-unknown-linux-gnu.so";
#[cfg(all(
    not(feature = "code"),
    unix,
    not(target_os = "macos"),
    not(target_arch = "aarch64")
))]
pub(super) const LANG_CPP_ASSET: &str = "footnote-lang-cpp-x86_64-unknown-linux-gnu.so";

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
    pub(super) fn file_path(&self, state: &Path, name: &str) -> PathBuf {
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
    pub(super) fn release_page(&self) -> String {
        format!("{RELEASE_PAGE_BASE}/v{}", self.version)
    }

    pub(super) fn verification(&self) -> String {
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
    pub(super) fn validate(&self) -> Result<()> {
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
pub(super) fn safe_name(s: &str) -> bool {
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

pub(super) fn find(id: &str) -> Result<PluginSpec> {
    ensure!(safe_name(id), "unexpected plugin id {id:?}");
    catalog().into_iter().find(|s| s.id == id).with_context(|| {
        format!("unknown plugin {id}; `footnote plugins list` names the plugins of this engine")
    })
}
