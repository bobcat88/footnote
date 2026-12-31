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
use anyhow::{Context, Result, bail};
use footnote_core::config::{PluginPolicyAction, PluginPolicyRule};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

mod install;
mod providers;
mod receipt;
mod spec;
mod verify;

#[cfg(test)]
mod tests;

use install::{
    ReleaseCache, StagedInstall, install_release_cached, install_staged, remove_strays,
    stage_release,
};
pub(crate) use install::{install_file, install_release};
pub use receipt::Receipt;
use receipt::remove_hash;
pub(crate) use receipt::{Installed, forget_receipt, read_receipt};
use spec::find;
#[cfg(feature = "llama")]
pub(crate) use spec::gguf_spec;
pub(crate) use spec::gpu_spec;
pub use spec::{ABI_VERSION, GPU_VULKAN, InstallKind, PluginSpec, catalog, current_platform};
use verify::check_install;
pub(crate) use verify::{verify_readonly, verify_spec};

#[cfg(test)]
use install::{ReleaseSource, install_release_with_sources, place_all, sibling_sig};
#[cfg(test)]
use receipt::{plugin_dir, receipt_path, write_receipt};
#[cfg(feature = "llama")]
#[cfg(test)]
use spec::GGUF_RUNTIME;
#[cfg(test)]
use spec::{
    GPU_ASSET, LANG_CPP, LANG_CPP_ABI_VERSION, LANG_CPP_ASSET, MANIFEST_NAME, ONNXRUNTIME,
    ONNXRUNTIME_ABI_VERSION, PDFIUM, PDFIUM_ABI_VERSION, lang_cpp_spec, onnxruntime_spec,
    pdfium_spec, safe_name,
};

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

pub(crate) use footnote_core::state::FileUnlockGuard as FileLock;

/// Take the lock at `path` without waiting; `busy` is the error when someone else holds it.
pub(crate) fn lock_file(path: &Path, busy: &'static str) -> Result<FileLock> {
    if let Some(dir) = path.parent() {
        crate::state::ensure_private_dir(dir)?;
    }
    let lock = footnote_core::state::open_lock_file(path)?;
    lock.try_lock().context(busy)?;
    Ok(FileLock(lock))
}

/// The locks one plugin change holds: the GPU add-on's own lock for the GPU module (shared with `gpu restart`), then the
/// plugin lock.
pub(crate) struct ChangeLocks {
    _gpu: Option<FileLock>,
    _plugins: FileLock,
}

fn ensure_plugins_writable() -> Result<()> {
    ensure_plugins_writable_with(|k| std::env::var_os(k))
}

fn ensure_plugins_writable_with<F>(get_env: F) -> Result<()>
where
    F: FnMut(&str) -> Option<std::ffi::OsString>,
{
    let active = footnote_core::state::active_plugins_override_vars_with(get_env);
    if !active.is_empty() {
        bail!(
            "plugin changes are disabled while {} is set (read-only override); unset {} to modify plugins",
            active.join(" / "),
            active.join(" and ")
        );
    }
    Ok(())
}

pub(crate) fn change_lock(state: &Path, spec: &PluginSpec) -> Result<ChangeLocks> {
    ensure_plugins_writable()?;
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

// --- Listing --------------------------------------------------------------------------------------------------------------

fn is_installed(state: &Path, spec: &PluginSpec) -> bool {
    let path = spec.binary_path(state);
    footnote_core::no_links_leaf_meta(&path)
        .ok()
        .and_then(Result::ok)
        .is_some_and(|m| m.is_file())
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
    let ctx = Ctx {
        policy_file,
        ..Ctx::runtime()
    };
    list_in(state, specs, &ctx)
}

fn list_in(state: &Path, specs: &[PluginSpec], ctx: &Ctx) -> Value {
    let policy_file = ctx.policy_file.clone();
    let mut out = json!({
        "platform": current_platform(),
        "engine_version": env!("CARGO_PKG_VERSION"),
        "abi_version": ABI_VERSION,
        "plugins": specs.iter().map(|s| entry(state, s, policy_file.clone())).collect::<Vec<_>>(),
    });
    if let Some(spec) = specs.iter().find(|s| s.id == GGUF_SLOT) {
        out["gguf_providers"] = providers::list(state, spec, ctx);
    }
    out
}

/// `footnote plugins list`: every plugin of this engine, installed or not, with its size, source, policy and state.
pub fn list(state: &Path) -> Value {
    list_with(state, &catalog(), footnote_core::config::policy_path())
}

// --- GGUF runtime providers (#1256) -------------------------------------------------------------------------------------

/// The plugin whose folder the selected provider fills; its id is the default provider's.
const GGUF_SLOT: &str = "gguf-runtime";

fn gguf_slot() -> Result<PluginSpec> {
    catalog()
        .into_iter()
        .find(|s| s.id == GGUF_SLOT)
        .context("this build has no GGUF runtime support (feature `llama`)")
}

/// `footnote plugins add-provider <folder>`.
pub fn add_provider(
    state: &Path,
    from: &Path,
    publisher_key: Option<&str>,
    yes: bool,
) -> Result<Value> {
    providers::add(
        state,
        &gguf_slot()?,
        from,
        publisher_key,
        yes,
        &Ctx::runtime(),
    )
}

/// `footnote plugins select <id>`.
pub fn select_provider(state: &Path, id: &str) -> Result<Value> {
    providers::select(
        state,
        &gguf_slot()?,
        id,
        &Ctx::runtime(),
        &providers::probe_runtime,
        crate::gpu::workers_running,
    )
}

/// `footnote plugins reset`.
pub fn reset_provider(state: &Path) -> Result<Value> {
    providers::reset(
        state,
        &gguf_slot()?,
        &providers::probe_runtime,
        crate::gpu::workers_running,
    )
}

/// Installed plugins for `footnote status`. `verified` here is the cheap check (receipt matches this engine and the file's
/// size); `footnote plugins verify` hashes the file.
pub fn status_summary(state: &Path) -> Value {
    let rows: Vec<Value> = catalog()
        .iter()
        .filter_map(|spec| {
            footnote_core::no_links_leaf_meta(&spec.binary_path(state))
                .ok()
                .and_then(Result::ok)
                .filter(|m| m.is_file())
                .map(|m| (spec, m.len()))
        })
        .map(|(spec, size)| {
            let r = read_receipt(state, spec.id).ok().flatten();
            let verified = r
                .as_ref()
                .is_some_and(|r| !needs_upgrade(spec, Some(r)) && r.size_bytes == size);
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
    ensure_plugins_writable()?;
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
    if dir
        .as_deref()
        .is_some_and(|d| footnote_core::no_links(d).is_err())
    {
        return false;
    }
    remove_strays(state, spec);
    let mut removed = true;
    for name in spec.files() {
        let path = spec.file_path(state, name);
        if let Some(dir) = &dir {
            let _ = std::fs::remove_file(dir.join(format!("{name}.part")));
            let _ = std::fs::remove_file(dir.join(format!("{name}.staged")));
            let _ = std::fs::remove_file(dir.join(format!("{name}.bak")));
        }
        // Not `exists()`: it follows links, so a dangling one would count as gone while it is still there.
        let gone = match std::fs::symlink_metadata(&path) {
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            Ok(_) => std::fs::remove_file(&path).is_ok(),
        };
        if gone {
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
    ensure_plugins_writable()?;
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
    if providers::is_added(state, id) {
        return providers::remove(state, &gguf_slot()?, id);
    }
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

fn read_only_upgrade_refusal(state: &Path, specs: &[PluginSpec], err: &anyhow::Error) -> Value {
    let message = format!("{err:#}");
    let (mut failed, mut up_to_date) = (vec![], vec![]);
    for spec in specs.iter().filter(|s| is_installed(state, s)) {
        let receipt = read_receipt(state, spec.id).ok().flatten();
        if needs_upgrade(spec, receipt.as_ref()) {
            failed.push(json!({"id": spec.id, "error": message}));
        } else {
            up_to_date.push(json!(spec.id));
        }
    }
    json!({
        "upgraded": [],
        "pending": [],
        "failed": failed,
        "up_to_date": up_to_date,
        "read_only": true,
        "error": message,
    })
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
    if let Err(err) = ensure_plugins_writable() {
        return read_only_upgrade_refusal(state, specs, &err);
    }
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
#[cfg(test)]
fn upgrade_spec_cached(
    state: &Path,
    spec: &PluginSpec,
    release_api_url: &str,
    ctx: &Ctx,
    cache: &mut ReleaseCache,
) -> Result<Value> {
    ensure_plugins_writable()?;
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
    refresh_in(state, yes)
}

fn should_trigger_memory_backfill(upgraded: &[Value]) -> bool {
    upgraded
        .iter()
        .any(|u| matches!(u["id"].as_str(), Some("gguf-runtime" | "onnxruntime")))
}

/// One step of a plugin refresh: fetch and check the files, or place them.
#[derive(Clone, Copy)]
enum Step {
    Stage,
    Install,
}

/// What a refresh keeps between its steps.
#[derive(Default)]
struct Refresh {
    cache: ReleaseCache,
    staged: std::collections::HashMap<&'static str, StagedInstall>,
}

impl Refresh {
    fn step(
        &mut self,
        state: &Path,
        spec: &PluginSpec,
        release_api_url: &str,
        ctx: &Ctx,
        step: Step,
    ) -> Result<Value> {
        ensure_plugins_writable()?;
        let done = match step {
            Step::Stage => {
                let staged = stage_release(state, spec, release_api_url, ctx, &mut self.cache)?;
                self.staged.insert(spec.id, staged);
                return Ok(Value::Null);
            }
            Step::Install => match self.staged.remove(spec.id) {
                Some(staged) => install_staged(state, spec, staged, ctx),
                None => install_release_cached(state, spec, release_api_url, ctx, &mut self.cache),
            },
        };
        done.map(|done| done.to_json(spec))
    }
}

/// [`refresh_staged_with`] for an installer that has nothing to stage.
#[cfg(test)]
fn refresh_after_update_with(
    state: &Path,
    specs: &[PluginSpec],
    policy_file: Option<PathBuf>,
    workers_running: impl FnOnce(&Path) -> bool,
    restart_workers: impl FnMut(&Path) -> Result<Value>,
    mut install: impl FnMut(&PluginSpec) -> Result<Value>,
    backfill: impl FnOnce(&Path) -> bool,
) -> Value {
    refresh_staged_with(
        state,
        specs,
        true,
        policy_file,
        workers_running,
        restart_workers,
        |spec, step| match step {
            Step::Stage => Ok(Value::Null),
            Step::Install => install(spec),
        },
        backfill,
    )
}

/// Upgrade the due plugins. When workers have to stop, every file is fetched and checked first, and workers keep running if
/// nothing that needs them stopped could be staged.
#[allow(clippy::too_many_arguments)]
fn refresh_staged_with(
    state: &Path,
    specs: &[PluginSpec],
    yes: bool,
    policy_file: Option<PathBuf>,
    workers_running: impl FnOnce(&Path) -> bool,
    mut restart_workers: impl FnMut(&Path) -> Result<Value>,
    mut run: impl FnMut(&PluginSpec, Step) -> Result<Value>,
    backfill: impl FnOnce(&Path) -> bool,
) -> Value {
    if let Err(err) = ensure_plugins_writable() {
        return read_only_upgrade_refusal(state, specs, &err);
    }
    let due_specs: Vec<&PluginSpec> = specs
        .iter()
        .filter(|s| {
            is_installed(state, s)
                && needs_upgrade(s, read_receipt(state, s.id).ok().flatten().as_ref())
        })
        .collect();
    if due_specs.is_empty() {
        return upgrade_installed_with(state, specs, yes, policy_file, |s| run(s, Step::Install));
    }
    let allowed: Vec<&PluginSpec> = due_specs
        .into_iter()
        .filter(|s| {
            let Ok(rule) = policy_rule(s, policy_file.clone()) else {
                return false;
            };
            if ensure_allowed(s, rule.as_ref()).is_err() {
                return false;
            }
            yes || rule.is_some_and(|r| r.action == PluginPolicyAction::PreApprove)
        })
        .collect();
    let mut unstaged = std::collections::HashMap::new();
    let mut restarted = None;
    if allowed.iter().any(|s| s.files().len() > 1) && workers_running(state) {
        let mut ready = false;
        for spec in allowed {
            match run(spec, Step::Stage) {
                Ok(_) => ready |= spec.files().len() > 1,
                Err(e) => {
                    unstaged.insert(spec.id, format!("{e:#}"));
                }
            }
        }
        if ready {
            restarted =
                Some(restart_workers(state).unwrap_or_else(|e| json!({"error": format!("{e:#}")})));
        }
    }
    let mut out = upgrade_installed_with(state, specs, yes, policy_file, |spec| {
        match unstaged.remove(spec.id) {
            Some(error) => Err(anyhow::anyhow!(error)),
            None => run(spec, Step::Install),
        }
    });
    if let Some(info) = restarted {
        out["workers_restarted"] = info;
    }
    if out["upgraded"]
        .as_array()
        .is_some_and(|arr| should_trigger_memory_backfill(arr))
    {
        out["memory_backfill_started"] = json!(backfill(state));
    }
    out
}

/// Refresh every already-installed plugin to this engine's version after an upgrade.
/// Never installs plugins that were not already installed; still enforces company policy,
/// pinned Ed25519 signatures, SHA-256 checksums, and signed manifests.
pub fn refresh_after_update(state: &Path) -> Value {
    refresh_in(state, true)
}

fn refresh_in(state: &Path, yes: bool) -> Value {
    let ctx = Ctx::runtime();
    let mut refresh = Refresh::default();
    refresh_staged_with(
        state,
        &catalog(),
        yes,
        ctx.policy_file.clone(),
        crate::gpu::workers_running,
        crate::gpu::restart_workers,
        |spec, step| refresh.step(state, spec, &spec.release_api_url(), &ctx, step),
        |st| {
            #[cfg(feature = "memory")]
            {
                crate::hook::spawn_memory_backfill_if_needed(st)
            }
            #[cfg(not(feature = "memory"))]
            {
                let _ = st;
                false
            }
        },
    )
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use crate::signing::testkit::{Server, keypair};

    fn spec(version: &str) -> PluginSpec {
        PluginSpec {
            id: "test-multi",
            name: "Test multi-file plugin",
            purpose: "test",
            trigger: "test",
            platform: current_platform(),
            version: version.to_string(),
            abi_version: ABI_VERSION,
            asset_name: "test-plugin.bin",
            companions: &["companion.bin"],
            estimated_bytes: 16,
            install_kind: InstallKind::PluginDir,
            release_base_url: "https://example.invalid",
            job_kind: "test.download",
            pinned_sha256: None,
        }
    }

    #[test]
    fn downloads_are_fetched_before_live_workers_are_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let (pkcs8, public) = keypair();
        let ctx = Ctx {
            policy_file: Some(dir.path().join("policy.json")),
            pinned: vec![public],
            revoked: Vec::new(),
        };
        let spec = spec("2.0.0");
        std::fs::create_dir_all(receipt::plugin_dir(&state, spec.id)).unwrap();
        std::fs::write(spec.binary_path(&state), b"old-main").unwrap();
        let sign = |name: &str, bytes: &[u8]| {
            crate::signing::sign_detached(&pkcs8, name, "2.0.0", &footnote_core::hash(bytes))
                .unwrap()
        };
        let main_sig = sign("test-plugin.bin", b"new-main");
        let comp_sig = sign("companion.bin", b"new-comp");
        let server = Server::start(move |base: &str| {
            let mut assets = Vec::new();
            let mut routes = Vec::new();
            for (name, bytes, sig) in [
                ("test-plugin.bin", &b"new-main"[..], &main_sig),
                ("companion.bin", &b"new-comp"[..], &comp_sig),
            ] {
                let sum = format!("{}  {name}\n", footnote_core::hash(bytes));
                for (file, body) in [
                    (name.to_string(), bytes.to_vec()),
                    (format!("{name}.sha256"), sum.into_bytes()),
                    (format!("{name}.sig"), sig.clone().into_bytes()),
                ] {
                    assets
                        .push(json!({"name": file, "direct_asset_url": format!("{base}/{file}")}));
                    routes.push((format!("/{file}"), body));
                }
            }
            let rel = json!({"tag_name": "v2.0.0", "assets": {"links": assets}});
            routes.push(("/release".to_string(), rel.to_string().into_bytes()));
            routes
        });
        let url = format!("{}/release", server.base);
        let mut refresh = Refresh::default();
        let at_restart = std::cell::RefCell::new(Vec::new());
        let out = refresh_staged_with(
            &state,
            std::slice::from_ref(&spec),
            true,
            ctx.policy_file.clone(),
            |_| true,
            |_| {
                *at_restart.borrow_mut() = server.hits();
                Ok(json!({"stopped": 1}))
            },
            |s, step| refresh.step(&state, s, &url, &ctx, step),
            |_| false,
        );
        let hits = at_restart.into_inner();
        for file in ["/test-plugin.bin", "/companion.bin"] {
            assert!(hits.contains(&file.to_string()), "{file}: {hits:?} {out}");
        }
        assert_eq!(out["upgraded"][0]["id"], spec.id, "{out}");
        assert_eq!(
            std::fs::read(spec.binary_path(&state)).unwrap(),
            b"new-main"
        );
    }

    #[test]
    fn workers_keep_running_when_the_download_fails() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let ctx = Ctx {
            policy_file: Some(dir.path().join("policy.json")),
            pinned: Vec::new(),
            revoked: Vec::new(),
        };
        let spec = spec("2.0.0");
        std::fs::create_dir_all(receipt::plugin_dir(&state, spec.id)).unwrap();
        std::fs::write(spec.binary_path(&state), b"old-main").unwrap();
        let server = Server::start(|_| Vec::new());
        let url = format!("{}/release", server.base);
        let mut refresh = Refresh::default();
        let out = refresh_staged_with(
            &state,
            std::slice::from_ref(&spec),
            true,
            ctx.policy_file.clone(),
            |_| true,
            |_| panic!("workers must not stop before the files are here"),
            |s, step| refresh.step(&state, s, &url, &ctx, step),
            |_| false,
        );
        assert_eq!(out["failed"][0]["id"], spec.id, "{out}");
        assert_eq!(
            std::fs::read(spec.binary_path(&state)).unwrap(),
            b"old-main"
        );
    }

    #[test]
    fn a_dangling_link_is_not_reported_as_removed() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let spec = spec("1.0.0");
        std::fs::create_dir_all(receipt::plugin_dir(&state, spec.id)).unwrap();
        let link = spec.binary_path(&state);
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
        #[cfg(windows)]
        {
            // A junction needs no privilege; removing its target leaves it dangling.
            let target = dir.path().join("gone");
            std::fs::create_dir(&target).unwrap();
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
            std::fs::remove_dir(&target).unwrap();
        }
        let removed = remove_files(&state, &spec, false);
        let left = std::fs::symlink_metadata(&link).is_ok();
        assert!(
            !(removed && left),
            "a link still there was reported removed"
        );
    }

    #[test]
    fn linked_plugin_dir_is_not_traversed_on_removal() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let spec = spec("1.0.0");
        let bin = outside.join(spec.asset_name);
        let stray = outside.join("libstray.so");
        let receipt = outside.join("installed.json");
        std::fs::write(&bin, b"keep-bin").unwrap();
        std::fs::write(&stray, b"keep-stray").unwrap();
        std::fs::write(&receipt, b"{}").unwrap();

        let plugins = footnote_core::state::plugins_dir(&state);
        std::fs::create_dir_all(&plugins).unwrap();
        let link = plugins.join(spec.id);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }

        assert!(!remove_files(&state, &spec, false));
        remove_strays(&state, &spec);
        forget_receipt(&state, spec.id);
        assert!(bin.is_file(), "binary inside linked dir was deleted");
        assert!(stray.is_file(), "stray inside linked dir was deleted");
        assert!(receipt.is_file(), "receipt inside linked dir was deleted");
    }

    #[test]
    fn pre_approved_upgrade_without_yes_stages_restarts_and_backfills() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let policy = dir.path().join("policy.json");
        std::fs::write(
            &policy,
            json!({
                "plugins": {
                    "gguf-runtime": { "action": "pre_approve" }
                }
            })
            .to_string(),
        )
        .unwrap();
        let spec = PluginSpec {
            id: "gguf-runtime",
            ..spec("2.0.0")
        };
        std::fs::create_dir_all(receipt::plugin_dir(&state, spec.id)).unwrap();
        std::fs::write(spec.binary_path(&state), b"old-main").unwrap();

        let events = std::cell::RefCell::new(Vec::<&'static str>::new());
        let out = refresh_staged_with(
            &state,
            std::slice::from_ref(&spec),
            false,
            Some(policy),
            |_| true,
            |_| {
                events.borrow_mut().push("restart");
                Ok(json!({"stopped": 1}))
            },
            |_, step| {
                events.borrow_mut().push(match step {
                    Step::Stage => "stage",
                    Step::Install => "install",
                });
                Ok(json!({"ok": true}))
            },
            |_| {
                events.borrow_mut().push("backfill");
                true
            },
        );
        assert_eq!(
            *events.borrow(),
            vec!["stage", "restart", "install", "backfill"],
            "{out}"
        );
        assert_eq!(out["upgraded"][0]["id"], "gguf-runtime", "{out}");
        assert_eq!(out["workers_restarted"]["stopped"], 1, "{out}");
        assert_eq!(out["memory_backfill_started"], true, "{out}");
    }

    #[cfg(windows)]
    #[test]
    fn a_companion_in_another_letter_case_is_not_a_stray() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let spec = PluginSpec {
            companions: &["companion.dll"],
            ..spec("1.0.0")
        };
        let folder = receipt::plugin_dir(&state, spec.id);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Companion.DLL"), b"keep").unwrap();
        remove_strays(&state, &spec);
        assert!(folder.join("Companion.DLL").is_file());
    }
}
