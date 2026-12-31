//! Selectable GGUF runtime providers (#1256): signed `footnote_gguf_*` runtimes kept side by side with the open-source
//! llama.cpp `gguf-runtime`, which stays the default.
//!
//! The engine loads only from `<state>/plugins/gguf-runtime/`, so selecting a provider swaps its verified files into that
//! folder in one transaction (`commit_install`); the receipt's `provider` field is the selection state. Added packages live
//! in `<state>/plugins/gguf-providers/<id>/`; the folder named `gguf-runtime` there is the copy of the default that `reset`
//! restores.
//!
//! A package is a folder with a signed `plugins-manifest.json` (with a `provider` block), the runtime's files and a `.sig`
//! beside each one. A standalone package lists the runtime library alone, with no llama.cpp companions; selecting it leaves
//! only that library in the runtime folder. A package is signed by a pinned release key, or by the publisher key the user
//! names when adding it.

use anyhow::{Context, Result, bail, ensure};
use footnote_core::config::PluginPolicyAction;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use super::install::{
    LocalFile, Manifest, ProviderMeta, check_local, commit_install, copy_private,
    ensure_idle_for_swap_with, manifest_entry, receipt_file, sibling_sig,
};
use super::receipt::{
    Installed, Receipt, read_receipt, read_small_file, record_hash, record_provider_install,
};
use super::spec::{
    MANIFEST_FORMAT, MANIFEST_NAME, MAX_MANIFEST_BYTES, MAX_RECEIPT_BYTES, PluginSpec, catalog,
    safe_name,
};
use super::verify::check_install;
use super::{Ctx, change_lock, ensure_allowed, policy_rule, remove_files};

#[path = "../../crates/gguf-runtime/src/abi.rs"]
mod abi;

const STORE_DIR: &str = "gguf-providers";
const RECORD: &str = "provider.json";
const STASH_RECEIPT: &str = "installed.json";
const MAX_NOTICE_BYTES: u64 = 256 * 1024;

/// One file to place: its name, where it is read from and its SHA-256.
type Source = (&'static str, PathBuf, String);

/// Load a runtime's libraries (given in load order) and check its ABI for engine `version`.
pub(super) type Probe<'a> = &'a dyn Fn(&[PathBuf], &str) -> Result<()>;

/// What the user decided when adding a package.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    /// The publisher key (64 hex) trusted for this package instead of the release keys.
    publisher_key: Option<String>,
}

struct Package {
    meta: ProviderMeta,
    files: Vec<LocalFile>,
    /// The slot with the files this package fills: without companions when it is standalone.
    slot: PluginSpec,
}

fn is_standalone(manifest: &Manifest, spec: &PluginSpec) -> bool {
    manifest.lists_only(spec.id, spec.platform, spec.asset_name)
}

fn store_root(state: &Path) -> PathBuf {
    footnote_core::state::plugins_dir(state).join(STORE_DIR)
}

/// The keys a package is checked against; revocation applies either way.
fn trust(ctx: &Ctx, publisher_key: Option<&str>) -> Ctx {
    Ctx {
        policy_file: ctx.policy_file.clone(),
        pinned: publisher_key.map_or_else(|| ctx.pinned.clone(), |k| vec![k.to_string()]),
        revoked: ctx.revoked.clone(),
    }
}

/// The default runtime's policy rule covers every provider; a rule under the provider's own id can forbid just that one.
fn ensure_provider_allowed(spec: &PluginSpec, id: &str, ctx: &Ctx) -> Result<()> {
    ensure_allowed(spec, policy_rule(spec, ctx.policy_file.clone())?.as_ref())?;
    if let Some(rule) = footnote_core::config::plugin_policy_at(ctx.policy_file.clone(), id)?
        && rule.action == PluginPolicyAction::Forbid
    {
        bail!(
            "GGUF provider {id} is forbidden by your company policy: {}",
            rule.reason.as_deref().unwrap_or("no reason given")
        );
    }
    Ok(())
}

fn safe_provider_id(spec: &PluginSpec, id: &str) -> Result<()> {
    ensure!(safe_name(id), "unexpected provider id {id:?}");
    ensure!(
        id != spec.id && id != STORE_DIR && !catalog().iter().any(|s| s.id == id),
        "provider id {id} is reserved"
    );
    Ok(())
}

/// The package's manifest, its signature checked before any field is read.
fn read_manifest(dir: &Path, spec: &PluginSpec, ctx: &Ctx) -> Result<Manifest> {
    let path = dir.join(MANIFEST_NAME);
    let raw = read_small_file(&path, MAX_MANIFEST_BYTES)?;
    let sig = read_small_file(&sibling_sig(&path), crate::signing::MAX_TEXT_METADATA_BYTES)?;
    let sig = String::from_utf8(sig).context("the manifest signature is not text")?;
    let raw = String::from_utf8(raw).with_context(|| format!("{MANIFEST_NAME} is not text"))?;
    ctx.verify_asset(
        &sig,
        MANIFEST_NAME,
        &spec.version,
        &footnote_core::hash(raw.as_bytes()),
    )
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
    Ok(manifest)
}

/// Every check that needs no code to run: manifest, each file's signature, size, SHA-256 and ABI, and the license notice.
fn check_package(dir: &Path, spec: &PluginSpec, ctx: &Ctx) -> Result<Package> {
    let manifest = read_manifest(dir, spec, ctx)?;
    let meta = manifest
        .provider
        .clone()
        .with_context(|| format!("{MANIFEST_NAME} has no `provider` block"))?;
    safe_provider_id(spec, &meta.id)?;
    let mut slot = spec.clone();
    if is_standalone(&manifest, spec) {
        slot.companions = &[];
    }
    let mut files = Vec::new();
    for name in slot.files() {
        let file = check_local(&slot, name, &dir.join(name), None, ctx)?;
        let entry = manifest_entry(&manifest, &slot, name, &file.sha256)?;
        ensure!(
            std::fs::metadata(&file.from)?.len() == entry.size,
            "{name} is not the size {MANIFEST_NAME} lists"
        );
        files.push(file);
    }
    if let Some(notice) = &meta.license_notice {
        ensure!(
            safe_name(&notice.file)
                && !spec.files().contains(&notice.file.as_str())
                && ![RECORD, MANIFEST_NAME, STASH_RECEIPT].contains(&notice.file.as_str())
                && !notice.file.ends_with(".sig"),
            "unexpected license notice file name {:?}",
            notice.file
        );
        let text = read_small_file(&dir.join(&notice.file), MAX_NOTICE_BYTES)?;
        ensure!(
            footnote_core::hash(&text) == notice.sha256,
            "the license notice {} does not match its SHA-256 in {MANIFEST_NAME}",
            notice.file
        );
    }
    Ok(Package { meta, files, slot })
}

fn read_record(dir: &Path) -> Result<Record> {
    let bytes = read_small_file(&dir.join(RECORD), MAX_RECEIPT_BYTES)?;
    serde_json::from_slice(&bytes).context("the provider record is not valid")
}

/// Remove a folder of the store, never through a link.
fn remove_dir(dir: &Path) -> Result<()> {
    footnote_core::no_links(dir)?;
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// `footnote plugins add-provider <folder>`: check a package and keep a copy. Nothing is loaded or activated.
pub(super) fn add(
    state: &Path,
    spec: &PluginSpec,
    from: &Path,
    publisher_key: Option<&str>,
    yes: bool,
    ctx: &Ctx,
) -> Result<Value> {
    spec.validate()?;
    if let Some(key) = publisher_key {
        ensure!(
            key.len() == 64 && crate::signing::unhex(key).is_some(),
            "a publisher key is 64 hexadecimal characters"
        );
    }
    let ctx = trust(ctx, publisher_key);
    footnote_core::no_links(from)?;
    let Package { meta, slot, .. } = check_package(from, spec, &ctx)?;
    let id = meta.id.as_str();
    ensure_provider_allowed(spec, id, &ctx)?;
    if !yes {
        return Ok(json!({
            "needs_consent": true, "added": false,
            "provider": {"id": id, "name": meta.name, "trust": trust_name(publisher_key)},
            "warning": "a runtime provider is native code that runs with your rights once selected",
        }));
    }
    let _lock = change_lock(state, spec)?;
    let root = store_root(state);
    crate::state::ensure_private_dir(&root)?;
    // A leading dot is not a provider id, so these names cannot collide with one.
    let staging = root.join(format!(".staging-{id}"));
    let old = root.join(format!(".old-{id}"));
    remove_dir(&staging)?;
    remove_dir(&old)?;
    let dest = root.join(id);
    let placed = (|| -> Result<()> {
        crate::state::ensure_private_dir(&staging)?;
        let mut names = vec![MANIFEST_NAME.to_string(), format!("{MANIFEST_NAME}.sig")];
        for name in slot.files() {
            names.extend([name.to_string(), format!("{name}.sig")]);
        }
        names.extend(meta.license_notice.iter().map(|n| n.file.clone()));
        for name in names {
            footnote_core::no_links(&from.join(&name))?;
            copy_private(&from.join(&name), &staging.join(&name))?;
        }
        let record = Record {
            publisher_key: publisher_key.map(str::to_string),
        };
        footnote_core::state::write_atomic_private(
            &staging.join(RECORD),
            &serde_json::to_vec_pretty(&record)?,
        )?;
        // The copy is what gets used: check it, not only the source.
        ensure!(
            check_package(&staging, spec, &ctx)?.meta.id == id,
            "the package changed while it was being added"
        );
        footnote_core::no_links(&dest)?;
        let had = dest.exists();
        if had {
            std::fs::rename(&dest, &old)?;
        }
        if let Err(err) = std::fs::rename(&staging, &dest) {
            if had {
                std::fs::rename(&old, &dest)?;
            }
            return Err(err).context("could not place the provider package");
        }
        Ok(())
    })();
    let _ = remove_dir(&staging);
    placed?;
    let _ = remove_dir(&old);
    Ok(json!({
        "needs_consent": false, "added": true,
        "provider": {"id": id, "name": meta.name, "trust": trust_name(publisher_key)},
        "command": format!("footnote plugins select {id}"),
    }))
}

fn trust_name(publisher_key: Option<&str>) -> &'static str {
    if publisher_key.is_some() {
        "publisher"
    } else {
        "release"
    }
}

/// The libraries to load, each one's imports first; ggml loads the CPU module itself.
fn load_order(spec: &PluginSpec, dir: &Path) -> Vec<PathBuf> {
    spec.companions
        .iter()
        .filter(|n| !n.contains("ggml-cpu-"))
        .chain(std::iter::once(&spec.asset_name))
        .map(|n| dir.join(n))
        .collect()
}

/// Copy `files` (name, source, SHA-256) into the runtime folder and record the receipt, all or nothing.
fn swap_in(
    state: &Path,
    spec: &PluginSpec,
    files: &[Source],
    provider: Option<&str>,
    source: String,
    signature_key_id: Option<String>,
    manifest_verified: bool,
) -> Result<()> {
    let to = spec.binary_path(state);
    let dir = to.parent().context("plugin directory")?;
    crate::state::ensure_private_dir(dir)?;
    let part = |name: &str| dir.join(format!("{name}.part"));
    let done = (|| -> Result<()> {
        let mut swaps = Vec::new();
        let mut hashes = Vec::new();
        for (name, from, sha256) in files {
            let _ = std::fs::remove_file(part(name));
            copy_private(from, &part(name))?;
            ensure!(
                &crate::models::sha256_file(&part(name))? == sha256,
                "{name} changed while it was being activated; nothing was changed"
            );
            swaps.push((part(name), spec.file_path(state, name)));
            hashes.push((spec.file_path(state, name), sha256.clone()));
        }
        commit_install(
            state,
            spec,
            &swaps,
            &hashes,
            || {
                let companions = files[1..]
                    .iter()
                    .map(|(name, _, sha)| {
                        receipt_file(name, &spec.file_path(state, name), sha.clone())
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(Installed {
                    path: to.clone(),
                    sha256: files[0].2.clone(),
                    cached: false,
                    signature_key_id,
                    source,
                    manifest_verified,
                    files: companions,
                })
            },
            record_hash,
            |state, spec, done| record_provider_install(state, spec, done, provider),
        )?;
        Ok(())
    })();
    if done.is_err() {
        for (name, _, _) in files {
            let _ = std::fs::remove_file(part(name));
        }
    }
    done
}

/// Keep a copy of the installed default so that `reset` can restore it without a download.
fn stash_default(state: &Path, spec: &PluginSpec) -> Result<()> {
    let stash = store_root(state).join(spec.id);
    let receipt = match read_receipt(state, spec.id) {
        // A provider is active: the copy taken before it stays.
        Ok(Some(r)) if r.provider.is_some() => return Ok(()),
        Ok(r) => r,
        // Which runtime the folder holds is unknown: leave the kept copy, `reset` checks it before use.
        Err(_) => return Ok(()),
    };
    // A removed or broken default must not come back from an older copy.
    remove_dir(&stash)?;
    let Some(receipt) = receipt.filter(|r| check_install(state, spec, r).is_ok()) else {
        return Ok(());
    };
    crate::state::ensure_private_dir(&stash)?;
    for name in spec.files() {
        copy_private(&spec.file_path(state, name), &stash.join(name))?;
    }
    footnote_core::state::write_atomic_private(
        &stash.join(STASH_RECEIPT),
        &serde_json::to_vec_pretty(&receipt)?,
    )?;
    Ok(())
}

/// The stashed default, when it still matches this engine, its recorded hashes and the ABI.
fn stashed_default(
    state: &Path,
    spec: &PluginSpec,
    probe: Probe<'_>,
) -> Result<(Receipt, Vec<Source>)> {
    let dir = std::path::absolute(store_root(state).join(spec.id))?;
    let bytes = read_small_file(&dir.join(STASH_RECEIPT), MAX_RECEIPT_BYTES)?;
    let receipt: Receipt = serde_json::from_slice(&bytes)?;
    ensure!(
        receipt.id == spec.id
            && receipt.provider.is_none()
            && receipt.version == spec.version
            && receipt.abi_version == spec.abi_version
            && receipt.platform == spec.platform,
        "the kept default is for another engine"
    );
    let mut files = Vec::new();
    for name in spec.files() {
        let sha256 = if name == spec.asset_name {
            receipt.sha256.clone()
        } else {
            receipt
                .files
                .iter()
                .find(|f| f.name == name)
                .with_context(|| format!("the kept default has no {name}"))?
                .sha256
                .clone()
        };
        let path = dir.join(name);
        footnote_core::no_links(&path)?;
        ensure!(
            crate::models::sha256_file(&path)? == sha256,
            "the kept default's {name} changed"
        );
        files.push((name, path, sha256));
    }
    probe(&load_order(spec, &dir), &spec.version)?;
    Ok((receipt, files))
}

/// `footnote plugins reset`: back to the default. Its kept copy is restored; without a usable one the provider's files are
/// removed, and the default is offered again at the next use.
pub(super) fn reset(
    state: &Path,
    spec: &PluginSpec,
    probe: Probe<'_>,
    mut workers_running: impl FnMut(&Path) -> bool,
) -> Result<Value> {
    spec.validate()?;
    let _lock = change_lock(state, spec)?;
    let current = read_receipt(state, spec.id);
    if let Ok(receipt) = &current
        && receipt.as_ref().is_none_or(|r| r.provider.is_none())
    {
        return Ok(json!({
            "active": spec.id, "changed": false, "default_installed": receipt.is_some(),
        }));
    }
    ensure_idle_for_swap_with(state, spec, &mut workers_running)?;
    match stashed_default(state, spec, probe) {
        Ok((receipt, files)) => {
            swap_in(
                state,
                spec,
                &files,
                None,
                receipt.source,
                receipt.signature_key_id,
                receipt.manifest_verified,
            )?;
            Ok(json!({"active": spec.id, "changed": true, "default_installed": true}))
        }
        Err(why) => {
            ensure!(
                remove_files(state, spec, false),
                "could not remove the provider's files; stop Footnote processes and try again"
            );
            Ok(json!({
                "active": spec.id, "changed": true, "default_installed": false,
                "note": format!("no usable copy of the default was kept ({why:#})"),
                "command": format!("footnote plugins install {} --yes", spec.id),
            }))
        }
    }
}

/// `footnote plugins select <id>`: verify the added package again, load it to check its ABI, then swap it in.
pub(super) fn select(
    state: &Path,
    spec: &PluginSpec,
    id: &str,
    ctx: &Ctx,
    probe: Probe<'_>,
    mut workers_running: impl FnMut(&Path) -> bool,
) -> Result<Value> {
    if id == spec.id {
        return reset(state, spec, probe, workers_running);
    }
    spec.validate()?;
    safe_provider_id(spec, id)?;
    ensure_provider_allowed(spec, id, ctx)?;
    let _lock = change_lock(state, spec)?;
    ensure_idle_for_swap_with(state, spec, &mut workers_running)?;
    let dir = std::path::absolute(store_root(state).join(id))?;
    footnote_core::no_links(&dir)?;
    ensure!(
        dir.is_dir(),
        "unknown GGUF provider {id}; add it with `footnote plugins add-provider <folder>`"
    );
    let record = read_record(&dir)?;
    let package = check_package(&dir, spec, &trust(ctx, record.publisher_key.as_deref()))?;
    ensure!(
        package.meta.id == id,
        "the package in {} names another provider",
        dir.display()
    );
    let slot = package.slot;
    probe(&load_order(&slot, &dir), &spec.version)
        .with_context(|| format!("GGUF provider {id} was not activated"))?;
    stash_default(state, spec)?;
    let key_id = package.files.first().and_then(|f| f.key_id.clone());
    let files: Vec<_> = package
        .files
        .into_iter()
        .map(|f| (f.name, f.from, f.sha256))
        .collect();
    // The swap removes libraries outside `slot` only once it has succeeded, after the default was kept above.
    swap_in(
        state,
        &slot,
        &files,
        Some(id),
        format!("provider:{id}"),
        key_id,
        true,
    )?;
    Ok(json!({"active": id, "changed": true}))
}

/// Forget an added provider; the active one is refused.
pub(super) fn remove(state: &Path, spec: &PluginSpec, id: &str) -> Result<Value> {
    safe_provider_id(spec, id)?;
    let _lock = change_lock(state, spec)?;
    let active = read_receipt(state, spec.id)
        .ok()
        .flatten()
        .and_then(|r| r.provider);
    ensure!(
        active.as_deref() != Some(id),
        "GGUF provider {id} is active; run `footnote plugins reset` first"
    );
    remove_dir(&store_root(state).join(id))?;
    Ok(json!({"id": id, "removed": true}))
}

pub(super) fn is_added(state: &Path, id: &str) -> bool {
    safe_name(id) && store_root(state).join(id).join(RECORD).is_file()
}

/// The `gguf_providers` part of `footnote plugins list`. Metadata is shown only from a manifest whose signature passes;
/// the benchmark block is data for display.
pub(super) fn list(state: &Path, spec: &PluginSpec, ctx: &Ctx) -> Value {
    let receipt = read_receipt(state, spec.id).ok().flatten();
    let active = receipt
        .as_ref()
        .map(|r| r.provider.clone().unwrap_or_else(|| spec.id.to_string()));
    let default_installed = active.as_deref() == Some(spec.id)
        || store_root(state)
            .join(spec.id)
            .join(STASH_RECEIPT)
            .is_file();
    let mut rows = vec![json!({
        "id": spec.id, "name": spec.name, "default": true, "active": active.as_deref() == Some(spec.id),
        "installed": default_installed, "standalone": false, "license_notice": null, "benchmark": null,
    })];
    let mut ids: Vec<String> = std::fs::read_dir(store_root(state))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|id| safe_provider_id(spec, id).is_ok())
        .collect();
    ids.sort();
    for id in ids {
        let dir = store_root(state).join(&id);
        let is_active = active.as_deref() == Some(id.as_str());
        let read = read_record(&dir).and_then(|record| {
            let ctx = trust(ctx, record.publisher_key.as_deref());
            let manifest = read_manifest(&dir, spec, &ctx)?;
            let standalone = is_standalone(&manifest, spec);
            let meta = manifest.provider.context("no `provider` block")?;
            ensure!(meta.id == id, "the package names another provider");
            Ok((record, meta, standalone))
        });
        rows.push(match read {
            Ok((record, meta, standalone)) => json!({
                "id": id, "name": meta.name, "default": false, "active": is_active, "installed": true,
                "standalone": standalone,
                "trust": trust_name(record.publisher_key.as_deref()),
                "publisher_key": record.publisher_key,
                "license_notice": meta.license_notice.map(|n| dir.join(n.file)),
                "benchmark": meta.benchmark,
            }),
            Err(e) => json!({
                "id": id, "default": false, "active": is_active, "installed": true, "error": format!("{e:#}"),
            }),
        });
    }
    json!({"active": active, "providers": rows})
}

// --- ABI probe ------------------------------------------------------------------------------------------------------------

#[cfg(test)]
pub(super) const RUNTIME_ABI: u32 = abi::ABI_VERSION;

/// The symbols the engine needs (`register_rocm` is optional).
const REQUIRED: [&[u8]; 8] = [
    abi::SYM_STRING_FREE,
    abi::SYM_INIT,
    abi::SYM_DEVICES,
    abi::SYM_INSPECT,
    abi::SYM_LOAD,
    abi::SYM_EMBED,
    abi::SYM_RANK,
    abi::SYM_FREE,
];

/// Load the libraries, check every required symbol, the ABI version and the engine version, then unload them. `init` and
/// no model function is called.
pub(super) fn probe_runtime(libraries: &[PathBuf], engine: &str) -> Result<()> {
    let mut loaded = Vec::with_capacity(libraries.len());
    let checked = (|| -> Result<()> {
        for path in libraries {
            ensure!(path.is_absolute(), "not an absolute path");
            footnote_core::no_links(path)?;
            loaded
                .push(sys::load(path).with_context(|| format!("{} did not load", path.display()))?);
        }
        let lib = loaded.last().context("the runtime has no library")?;
        for name in REQUIRED {
            sys::symbol(lib, name)?;
        }
        let version = sys::symbol(lib, abi::SYM_ABI_VERSION)?;
        let built_for = sys::symbol(lib, abi::SYM_ENGINE_VERSION)?;
        // SAFETY: each symbol has the signature abi.rs gives its name, and the library stays loaded for both calls.
        unsafe {
            let got = std::mem::transmute::<*const std::ffi::c_void, abi::AbiVersionFn>(version)();
            ensure!(
                got == abi::ABI_VERSION,
                "the runtime has ABI {got}; this engine needs ABI {}",
                abi::ABI_VERSION
            );
            let raw =
                std::mem::transmute::<*const std::ffi::c_void, abi::EngineVersionFn>(built_for)();
            ensure!(!raw.is_null(), "the runtime returned a null engine version");
            let built_for = std::ffi::CStr::from_ptr(raw).to_string_lossy();
            ensure!(
                built_for == engine,
                "the runtime was built for engine {built_for}, not {engine}"
            );
        }
        Ok(())
    })();
    for lib in loaded.into_iter().rev() {
        sys::unload(lib);
    }
    checked
}

#[cfg(unix)]
mod sys {
    use anyhow::{Result, bail};
    use std::ffi::{CStr, CString, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub struct Lib(*mut c_void);

    pub fn load(path: &Path) -> Result<Lib> {
        let c = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: a NUL-terminated absolute path of a verified library.
        let lib = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            // SAFETY: dlerror returns null or a NUL-terminated message.
            let why = unsafe { libc::dlerror() };
            if why.is_null() {
                bail!("unknown loader error");
            }
            // SAFETY: non-null, NUL-terminated.
            bail!("{}", unsafe { CStr::from_ptr(why) }.to_string_lossy());
        }
        Ok(Lib(lib))
    }

    pub fn symbol(lib: &Lib, name: &[u8]) -> Result<*const c_void> {
        // SAFETY: a live handle and a NUL-terminated name.
        let f = unsafe { libc::dlsym(lib.0, name.as_ptr().cast()) };
        if f.is_null() {
            bail!(
                "the runtime does not export {}",
                String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name))
            );
        }
        Ok(f.cast_const())
    }

    pub fn unload(lib: Lib) {
        // SAFETY: a live handle returned by `dlopen`, closed once.
        unsafe {
            libc::dlclose(lib.0);
        }
    }
}

#[cfg(windows)]
mod sys {
    use anyhow::{Context, Result, ensure};
    use footnote_core::plugin_verify::{PreloadedLibrary, preload_library_restricted};
    use std::ffi::c_void;
    use std::path::Path;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    pub struct Lib {
        guard: PreloadedLibrary,
        wide: Vec<u16>,
    }

    pub fn load(path: &Path) -> Result<Lib> {
        let guard = preload_library_restricted(path)?;
        let wide = footnote_core::state::to_wide_os(path.as_os_str())?;
        Ok(Lib { guard, wide })
    }

    pub fn symbol(lib: &Lib, name: &[u8]) -> Result<*const c_void> {
        // SAFETY: a NUL-terminated path of a module `lib.guard` keeps loaded.
        let module = unsafe { GetModuleHandleW(lib.wide.as_ptr()) };
        ensure!(!module.is_null(), "the runtime module is not loaded");
        // SAFETY: a live module handle and a NUL-terminated export name.
        let f = unsafe { GetProcAddress(module, name.as_ptr()) }.with_context(|| {
            format!(
                "the runtime does not export {}",
                String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name))
            )
        })?;
        Ok(f as *const c_void)
    }

    pub fn unload(lib: Lib) {
        drop(lib.guard);
    }
}
