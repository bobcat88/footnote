//! Plugin install receipts, atomic writes, and SHA-256 sidecar wrappers.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use super::spec::{GPU_VULKAN, MAX_RECEIPT_BYTES, PluginSpec};

pub(super) fn plugin_dir(state: &Path, id: &str) -> PathBuf {
    footnote_core::state::plugins_dir(state).join(id)
}

pub(super) fn receipt_path(state: &Path, id: &str) -> PathBuf {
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
    /// The selected GGUF runtime provider (#1256); none for a plugin from the project's own release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// One companion file of an installed plugin.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReceiptFile {
    pub name: String,
    pub sha256: String,
    pub size_bytes: u64,
}

/// Write `bytes` to `path` through a unique private sibling temp file renamed over it, so a reader sees the old file or the new one.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    footnote_core::no_links(path)?;
    footnote_core::state::write_atomic_private(path, bytes)
        .with_context(|| format!("could not record {}", path.display()))
}

/// A file's verified SHA-256 is recorded beside it (`<file>.sha256`, #482); the engine refuses a GPU module without it.
pub(super) use footnote_core::plugin_verify::{
    remove_hash_sidecar as remove_hash, write_hash_sidecar as record_hash,
};

pub(super) fn write_receipt(state: &Path, receipt: &Receipt) -> Result<()> {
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
    if path
        .parent()
        .is_some_and(|d| footnote_core::no_links(d).is_ok())
    {
        let _ = std::fs::remove_file(path.with_extension("json.part"));
        let _ = std::fs::remove_file(&path);
    }
    let dir = plugin_dir(state, id);
    if footnote_core::no_links(&dir).is_ok() {
        let _ = std::fs::remove_dir(&dir);
    }
    let root = state.join("plugins");
    if footnote_core::no_links(&root).is_ok() {
        let _ = std::fs::remove_dir(root);
    }
}

/// A regular file of at most `max` bytes, not reached through a link.
pub(super) fn read_small_file(path: &Path, max: u64) -> Result<Vec<u8>> {
    use std::io::Read as _;
    footnote_core::no_links(path)?;
    let meta =
        std::fs::symlink_metadata(path).with_context(|| format!("read {}", path.display()))?;
    ensure!(meta.is_file(), "{} is not a regular file", path.display());
    let mut bytes = Vec::new();
    footnote_core::state::open_regular_read(path)?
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
    pub(super) fn to_json(&self, spec: &PluginSpec) -> Value {
        json!({
            "id": spec.id, "path": self.path, "version": spec.version, "sha256": self.sha256,
            "cached": self.cached, "signature_key_id": self.signature_key_id, "source": self.source,
            "manifest_verified": self.manifest_verified, "files": self.files,
        })
    }
}

/// Record `installed` as the receipt of `spec`.
pub(super) fn record_install(state: &Path, spec: &PluginSpec, installed: &Installed) -> Result<()> {
    record_provider_install(state, spec, installed, None)
}

/// [`record_install`] for the files of the GGUF runtime provider `provider`.
pub(super) fn record_provider_install(
    state: &Path,
    spec: &PluginSpec,
    installed: &Installed,
    provider: Option<&str>,
) -> Result<()> {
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
            provider: provider.map(str::to_string),
        },
    )
}

pub(super) fn check_pinned(spec: &PluginSpec, got: &str) -> Result<()> {
    if let Some(pinned) = spec.pinned_sha256 {
        ensure!(
            got == pinned,
            "the SHA-256 of {} ({got}) is not the one pinned in this engine ({pinned}); nothing was kept",
            spec.asset_name
        );
    }
    Ok(())
}
