// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Shared plugin policy, install receipt, SHA-256 verification, and restricted DLL search helpers (#685).
//!
//! Used by every native plugin loader (`onnxruntime`, `gguf-runtime`, `gpu-vulkan`, `pdfium`,
//! `lang-cpp`) so policy checks, symlink rejection, receipt validation, SHA-256 verification,
//! and safe Windows DLL search order stay consistent across crates.

use anyhow::{Context, Result, bail, ensure};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Largest `installed.json` receipt read before loading a plugin.
pub const MAX_RECEIPT_BYTES: u64 = 64 * 1024;

/// Largest `.sha256` sidecar file read beside a plugin library.
pub const MAX_HASH_SIDECAR_BYTES: u64 = 256;

/// This build's platform identifier, as release assets and plugin receipts name it.
#[must_use]
pub const fn current_platform() -> &'static str {
    if cfg!(all(windows, target_arch = "x86_64")) {
        "windows-x64"
    } else if cfg!(all(windows, target_arch = "aarch64")) {
        "windows-arm64"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "linux-x64"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "linux-arm64"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "macos-arm64"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "macos-x64"
    } else {
        "other"
    }
}

/// Path to a plugin's install receipt: `<plugins dir>/<plugin_id>/installed.json` (honoring
/// `FOOTNOTE_PLUGINS_DIR` / `FOOTNOTE_RUNTIME_DIR` overrides). Does not check `plugin_id`: use it
/// only with fixed ids, and [`checked_receipt_path`] for anything else.
#[must_use]
pub fn receipt_path(state: &Path, plugin_id: &str) -> PathBuf {
    crate::state::plugins_dir(state)
        .join(plugin_id)
        .join("installed.json")
}

/// [`receipt_path`] for a `plugin_id` that must be one plain path segment: no separators, `.`/`..`, drive prefix or NUL.
pub fn checked_receipt_path(state: &Path, plugin_id: &str) -> Result<PathBuf> {
    let plain = !plugin_id.is_empty()
        && plugin_id != "."
        && plugin_id != ".."
        && !plugin_id.contains(['/', '\\', ':', '\0'])
        && Path::new(plugin_id).components().count() == 1;
    ensure!(plain, "invalid plugin id {plugin_id:?}");
    Ok(receipt_path(state, plugin_id))
}

/// Returns `true` when `hex` is a valid 64-character ASCII hex SHA-256 digest.
#[must_use]
pub fn is_valid_sha256(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Path to the SHA-256 sidecar recorded beside a plugin library: `path` with `.sha256` appended.
#[must_use]
pub fn hash_sidecar_path(path: &Path) -> PathBuf {
    crate::with_suffix(path, ".sha256")
}

/// Read the SHA-256 sidecar beside `path` when it has no symlink segments, is a regular file,
/// and its first whitespace-delimited token (within [`MAX_HASH_SIDECAR_BYTES`]) is 64 ASCII hex digits.
#[must_use]
pub fn read_hash_sidecar(path: &Path) -> Option<String> {
    let sidecar = hash_sidecar_path(path);
    if !crate::no_links_leaf_meta(&sidecar).ok()?.ok()?.is_file() {
        return None;
    }
    let file = crate::state::open_regular_read(&sidecar).ok()?;
    let mut bytes = Vec::new();
    let whole = crate::read_capped(file, MAX_HASH_SIDECAR_BYTES, &mut bytes).ok()?;
    if !whole {
        return None;
    }
    let raw = std::str::from_utf8(&bytes).ok()?;
    let hex = raw.split_whitespace().next()?.to_ascii_lowercase();
    is_valid_sha256(&hex).then_some(hex)
}

/// Atomically write `sha256` (with a trailing newline) to `hash_sidecar_path(path)` through a unique private sibling temp file.
pub fn write_hash_sidecar(path: &Path, sha256: &str) -> Result<()> {
    ensure!(
        is_valid_sha256(sha256),
        "SHA-256 sidecar value for {} is not 64 hex digits",
        path.display()
    );
    let sidecar = hash_sidecar_path(path);
    crate::no_links(&sidecar)?;
    crate::state::write_atomic_private(&sidecar, format!("{sha256}\n").as_bytes())
        .with_context(|| format!("could not record {}", sidecar.display()))
}

/// Remove `path`'s `.sha256` sidecar and any half-written `.part` copy of it (best effort).
pub fn remove_hash_sidecar(path: &Path) {
    let sidecar = hash_sidecar_path(path);
    let _ = std::fs::remove_file(crate::with_suffix(&sidecar, ".part"));
    let _ = std::fs::remove_file(sidecar);
}

fn is_versioned_so_name(lower: &str) -> bool {
    let Some((_, rest)) = lower.rsplit_once(".so.") else {
        return false;
    };
    !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && rest.bytes().any(|b| b.is_ascii_digit())
}

/// Returns `true` when `name` matches a shared library name for a target with `dll_suffix`
/// (case-insensitively), and also matches `.so` / versioned `.so.<digits[.digits...]>` SONAMEs
/// when `is_unix` is `true`.
#[must_use]
pub fn is_shared_lib_name(name: &str, dll_suffix: &str, is_unix: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(dll_suffix)
        || (is_unix && (lower.ends_with(".so") || is_versioned_so_name(&lower)))
}

/// [`is_shared_lib_name`] for the host target's `DLL_SUFFIX` and Unix status.
#[must_use]
pub fn is_host_shared_lib_name(name: &str) -> bool {
    is_shared_lib_name(name, std::env::consts::DLL_SUFFIX, cfg!(unix))
}

/// Why company policy refused a plugin. Both variants must fail closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyRefusal {
    /// The policy file could not be read or parsed (fail closed).
    Unreadable(String),
    /// A policy rule explicitly forbids this plugin.
    Forbidden { plugin_id: String, reason: String },
}

impl fmt::Display for PolicyRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(msg) => write!(f, "the company policy is unreadable ({msg})"),
            Self::Forbidden { plugin_id, reason } => {
                write!(
                    f,
                    "plugin {plugin_id} is forbidden by your company policy: {reason}"
                )
            }
        }
    }
}

impl std::error::Error for PolicyRefusal {}

/// Check the active company policy for `plugin_id`. Fails closed on `Forbid` or unreadable policy.
pub fn check_plugin_policy(plugin_id: &str) -> std::result::Result<(), PolicyRefusal> {
    check_plugin_policy_at(crate::config::policy_path(), plugin_id)
}

/// Check company policy at `policy_file` for `plugin_id`. Fails closed on `Forbid` or unreadable policy.
pub fn check_plugin_policy_at(
    policy_file: Option<PathBuf>,
    plugin_id: &str,
) -> std::result::Result<(), PolicyRefusal> {
    match crate::config::plugin_policy_at(policy_file, plugin_id) {
        Err(e) => Err(PolicyRefusal::Unreadable(format!("{e:#}"))),
        Ok(Some(rule)) if rule.action == crate::config::PluginPolicyAction::Forbid => {
            Err(PolicyRefusal::Forbidden {
                plugin_id: plugin_id.to_string(),
                reason: rule.reason.unwrap_or_else(|| "no reason given".to_string()),
            })
        }
        Ok(_) => Ok(()),
    }
}

/// Parsed fields of a plugin's `installed.json` receipt plus its file stamp and raw JSON.
#[derive(Debug, Clone)]
pub struct PluginReceipt {
    pub id: String,
    pub version: String,
    pub abi_version: u64,
    pub platform: String,
    pub sha256: String,
    pub raw: serde_json::Value,
    pub stamp: (u64, Option<SystemTime>),
}

/// Read `<state>/plugins/<plugin_id>/installed.json` safely (`no_links`, regular file, bounded size).
pub fn read_receipt(state: &Path, plugin_id: &str) -> Result<PluginReceipt> {
    let path = checked_receipt_path(state, plugin_id)?;
    crate::no_links(&path).context("install receipt failed symlink check")?;
    let file = crate::state::open_regular_read(&path)
        .with_context(|| format!("no usable install receipt at {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("could not inspect {}", path.display()))?;
    ensure!(meta.is_file(), "{} is not a regular file", path.display());

    let mut bytes = Vec::new();
    let whole = crate::read_capped(file, MAX_RECEIPT_BYTES, &mut bytes)
        .with_context(|| format!("could not read {}", path.display()))?;
    ensure!(
        whole,
        "{} is larger than {MAX_RECEIPT_BYTES} bytes",
        path.display()
    );

    let raw: serde_json::Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("install receipt {} is not valid", path.display()))?;
    let text = |key: &str| {
        raw.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .with_context(|| format!("install receipt {} has no {key}", path.display()))
    };
    let id = text("id")?;
    let version = text("version")?;
    let abi_version = raw
        .get("abi_version")
        .and_then(serde_json::Value::as_u64)
        .with_context(|| format!("install receipt {} has no abi_version", path.display()))?;
    let platform = text("platform")?;
    let sha256 = text("sha256")?.to_ascii_lowercase();
    let stamp = (meta.len(), meta.modified().ok());

    Ok(PluginReceipt {
        id,
        version,
        abi_version,
        platform,
        sha256,
        raw,
        stamp,
    })
}

/// Validate receipt metadata (`id`, `abi_version`, `version`, `platform`, and SHA-256 syntax).
pub fn validate_receipt_fields(
    receipt: &PluginReceipt,
    expected_id: &str,
    expected_abi: u32,
    expected_engine: &str,
    expected_platform: &str,
) -> Result<()> {
    ensure!(
        receipt.id == expected_id,
        "the install receipt names another plugin ({})",
        receipt.id
    );
    ensure!(
        receipt.abi_version == u64::from(expected_abi),
        "ABI version mismatch: installed ABI {} but this engine needs ABI {expected_abi}",
        receipt.abi_version
    );
    ensure!(
        receipt.version == expected_engine,
        "engine version mismatch: installed for {} but this engine is {expected_engine}",
        receipt.version
    );
    ensure!(
        receipt.platform == expected_platform,
        "platform mismatch: installed for {} but this engine is {expected_platform}",
        receipt.platform
    );
    ensure!(
        is_valid_sha256(&receipt.sha256),
        "install receipt for {expected_id} has an unreadable SHA-256"
    );
    Ok(())
}

/// Verify that `path` has no symlink segments, is a regular file, and hashes to `expected_sha256`.
pub fn verify_file_sha256(path: &Path, expected_sha256: &str) -> Result<()> {
    let expected = expected_sha256.to_ascii_lowercase();
    ensure!(
        is_valid_sha256(&expected),
        "expected SHA-256 for {} is not 64 hex digits",
        path.display()
    );
    crate::no_links(path).with_context(|| format!("{} failed symlink check", path.display()))?;
    let file = crate::state::open_regular_read(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    let actual =
        crate::hash_reader(file).with_context(|| format!("could not hash {}", path.display()))?;
    if actual != expected {
        bail!(
            "SHA-256 mismatch: {} hashes to {actual} but receipt records {expected}",
            path.display()
        );
    }
    Ok(())
}

/// Outcome error of [`verify_single_file_plugin_at`], separating policy refusals from install/integrity errors.
#[derive(Debug)]
pub enum VerifyPluginError {
    Policy(PolicyRefusal),
    Other(anyhow::Error),
}

impl VerifyPluginError {
    #[must_use]
    pub fn is_policy_refusal(&self) -> bool {
        matches!(self, Self::Policy(_))
    }
}

impl fmt::Display for VerifyPluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Policy(p) => write!(f, "{p}"),
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for VerifyPluginError {}

/// Verify a single-library plugin against company policy, `no_links`, regular-file metadata,
/// its `installed.json` receipt (`id`, `abi_version`, `version`, `platform`), and SHA-256.
pub fn verify_single_file_plugin_at(
    state: &Path,
    plugin_id: &str,
    expected_abi: u32,
    expected_engine: &str,
    lib_path: &Path,
    policy_file: Option<PathBuf>,
) -> std::result::Result<PluginReceipt, VerifyPluginError> {
    check_plugin_policy_at(policy_file, plugin_id).map_err(VerifyPluginError::Policy)?;
    let meta = crate::no_links_leaf_meta(lib_path)
        .with_context(|| format!("plugin {plugin_id} path failed symlink check"))
        .map_err(VerifyPluginError::Other)?
        .with_context(|| format!("{} is missing", lib_path.display()))
        .map_err(VerifyPluginError::Other)?;
    if !meta.is_file() {
        return Err(VerifyPluginError::Other(anyhow::anyhow!(
            "{} is not a regular file",
            lib_path.display()
        )));
    }
    let receipt = read_receipt(state, plugin_id).map_err(VerifyPluginError::Other)?;
    validate_receipt_fields(
        &receipt,
        plugin_id,
        expected_abi,
        expected_engine,
        current_platform(),
    )
    .map_err(VerifyPluginError::Other)?;
    verify_file_sha256(lib_path, &receipt.sha256).map_err(VerifyPluginError::Other)?;
    Ok(receipt)
}

/// Process-default Windows DLL search flags: application directory and System32 only (never CWD or `PATH`).
#[cfg(windows)]
pub const WINDOWS_DLL_SEARCH_DIRS: u32 = {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
};

/// Restricted `LoadLibraryExW` flags for loading a verified plugin DLL and its same-folder dependencies.
#[cfg(windows)]
pub const WINDOWS_DLL_LOAD_FLAGS: u32 = {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
        | LOAD_LIBRARY_SEARCH_APPLICATION_DIR
        | LOAD_LIBRARY_SEARCH_SYSTEM32
};

/// Restrict the process-default Windows DLL search order to the application directory and System32,
/// preventing `LoadLibrary` / `Library::new` from searching the current working directory or `PATH`.
pub fn restrict_dll_search() -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories;
        // SAFETY: `WINDOWS_DLL_SEARCH_DIRS` is a documented bitmask for `SetDefaultDllDirectories`.
        if unsafe { SetDefaultDllDirectories(WINDOWS_DLL_SEARCH_DIRS) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// RAII handle for a DLL preloaded with restricted `LOAD_LIBRARY_SEARCH_*` flags on Windows.
/// Dropping it decrements the module reference count via `FreeLibrary`.
#[cfg(windows)]
pub struct PreloadedLibrary(*mut std::ffi::c_void);

#[cfg(windows)]
impl Drop for PreloadedLibrary {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::FreeLibrary;
        if !self.0.is_null() {
            // SAFETY: `self.0` is a live module handle returned by `LoadLibraryExW`.
            unsafe {
                FreeLibrary(self.0);
            }
        }
    }
}

/// Restrict default DLL directories and preload `path` using `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR |
/// LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`.
///
/// Useful before delegating to third-party loaders (`ort::init_from`, `pdfium-render`) that call
/// `Library::new` with `flags = 0`: once preloaded, Windows resolves the already-loaded module
/// without searching CWD or `PATH`, and dropping the guard releases our extra reference count.
#[cfg(windows)]
pub fn preload_library_restricted(path: &Path) -> Result<PreloadedLibrary> {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        GetThreadErrorMode, SEM_FAILCRITICALERRORS, SetThreadErrorMode,
    };
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryExW;

    restrict_dll_search().context("restrict Windows DLL search directories")?;
    crate::no_links(path).with_context(|| format!("{} failed symlink check", path.display()))?;
    ensure!(
        path.is_absolute(),
        "refused to load non-absolute library path: {}",
        path.display()
    );
    let wide = crate::state::to_wide_os(path.as_os_str())
        .with_context(|| format!("library path {}", path.display()))?;

    // SAFETY: `wide` is a NUL-terminated absolute UTF-16 path; flags are documented
    // `LOAD_LIBRARY_SEARCH_*` constants; thread error mode is restored after the call.
    let module = unsafe {
        let mode = GetThreadErrorMode();
        let quiet = SetThreadErrorMode(mode | SEM_FAILCRITICALERRORS, std::ptr::null_mut()) != 0;
        let module = LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), WINDOWS_DLL_LOAD_FLAGS);
        if quiet {
            SetThreadErrorMode(mode, std::ptr::null_mut());
        }
        module
    };
    if module.is_null() {
        bail!(
            "failed to load {} with restricted DLL search flags: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(PreloadedLibrary(module))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn verify_single_file_plugin_checks_policy_receipt_hash_and_links() {
        let tmp = tempdir().unwrap();
        let state = tmp.path().join("state");
        let plugin_dir = state.join("plugins").join("demo");
        fs::create_dir_all(&plugin_dir).unwrap();
        let lib_path = plugin_dir.join("demo.bin");
        let payload = b"demo-plugin-bytes";
        fs::write(&lib_path, payload).unwrap();
        let sha = crate::hash(payload);

        let missing_policy = Some(tmp.path().join("no-policy.json"));
        let engine = "1.2.3";

        // Missing receipt fails.
        let err = verify_single_file_plugin_at(
            &state,
            "demo",
            1,
            engine,
            &lib_path,
            missing_policy.clone(),
        )
        .unwrap_err();
        assert!(!err.is_policy_refusal());

        // Valid receipt passes.
        let write_receipt = |id: &str, version: &str, abi: u32, platform: &str, hash: &str| {
            let receipt = serde_json::json!({
                "id": id,
                "version": version,
                "abi_version": abi,
                "platform": platform,
                "sha256": hash,
            });
            fs::write(
                plugin_dir.join("installed.json"),
                serde_json::to_vec(&receipt).unwrap(),
            )
            .unwrap();
        };
        write_receipt("demo", engine, 1, current_platform(), &sha);
        assert!(
            verify_single_file_plugin_at(
                &state,
                "demo",
                1,
                engine,
                &lib_path,
                missing_policy.clone()
            )
            .is_ok()
        );

        // Policy forbid returns PolicyRefusal.
        let policy = tmp.path().join("policy.json");
        fs::write(
            &policy,
            r#"{"plugins": {"demo": {"action": "forbid", "reason": "blocked"}}}"#,
        )
        .unwrap();
        let err = verify_single_file_plugin_at(
            &state,
            "demo",
            1,
            engine,
            &lib_path,
            Some(policy.clone()),
        )
        .unwrap_err();
        assert!(err.is_policy_refusal());
        assert!(err.to_string().contains("blocked"));

        // Unreadable policy also returns PolicyRefusal (fail closed).
        fs::write(&policy, b"{not json").unwrap();
        let err = verify_single_file_plugin_at(&state, "demo", 1, engine, &lib_path, Some(policy))
            .unwrap_err();
        assert!(err.is_policy_refusal());

        // Invalid SHA-256 in receipt fails.
        write_receipt("demo", engine, 1, current_platform(), "not-a-sha");
        assert!(
            verify_single_file_plugin_at(&state, "demo", 1, engine, &lib_path, missing_policy)
                .is_err()
        );
    }

    #[test]
    fn read_receipt_rejects_plugin_ids_that_leave_the_plugins_folder() {
        let tmp = tempdir().unwrap();
        let state = tmp.path().join("state");
        let outside = state.join("outside");
        fs::create_dir_all(state.join("plugins")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let receipt = serde_json::json!({
            "id": "../outside", "version": "1", "abi_version": 1,
            "platform": current_platform(), "sha256": "0".repeat(64),
        });
        fs::write(
            outside.join("installed.json"),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        for id in [
            "../outside",
            "..\\outside",
            "..",
            ".",
            "",
            "a/b",
            "a\\b",
            "C:evil",
            "x\0y",
        ] {
            assert!(
                read_receipt(&state, id).is_err(),
                "plugin id {id:?} must be rejected"
            );
        }
    }

    #[test]
    fn receipt_and_hash_reads_are_handle_checked() {
        let tmp = tempdir().unwrap();
        let state = tmp.path().join("state");
        let dir = state.join("plugins").join("demo");
        fs::create_dir_all(&dir).unwrap();
        // A directory where the receipt should be is not a regular file.
        fs::create_dir(dir.join("installed.json")).unwrap();
        assert!(read_receipt(&state, "demo").is_err());
        // The hash target must be a regular file as well.
        let sub = dir.join("lib.bin");
        fs::create_dir(&sub).unwrap();
        assert!(verify_file_sha256(&sub, &"0".repeat(64)).is_err());
        // A real file still verifies, through the opened handle.
        let lib = dir.join("real.bin");
        fs::write(&lib, b"bytes").unwrap();
        verify_file_sha256(&lib, &crate::hash(b"bytes")).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn preload_library_restricted_refuses_links() {
        let tmp = tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("lib.dll"), b"not a dll").unwrap();
        let link = tmp.path().join("link");
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(ok, "could not create a junction");
        let err = preload_library_restricted(&link.join("lib.dll"))
            .err()
            .expect("a library behind a junction must be refused");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );
    }

    #[test]
    fn hash_sidecar_roundtrip_validation_and_removal() {
        let tmp = tempdir().unwrap();
        let lib = tmp.path().join("demo.dll");
        fs::write(&lib, b"bytes").unwrap();
        let sha = crate::hash(b"bytes");
        assert_eq!(hash_sidecar_path(&lib), tmp.path().join("demo.dll.sha256"));
        assert_eq!(read_hash_sidecar(&lib), None);

        assert!(write_hash_sidecar(&lib, "not-a-sha").is_err());
        write_hash_sidecar(&lib, &sha.to_ascii_uppercase()).unwrap();
        assert_eq!(read_hash_sidecar(&lib).as_deref(), Some(sha.as_str()));

        let sidecar = hash_sidecar_path(&lib);
        let part = tmp.path().join("demo.dll.sha256.part");
        fs::write(&part, b"partial").unwrap();
        remove_hash_sidecar(&lib);
        assert!(!sidecar.exists());
        assert!(!part.exists());

        // Oversized sidecar whose valid hex sits past the 256-byte cap is rejected.
        let padded = format!("{} {sha}", " ".repeat(260));
        fs::write(&sidecar, padded).unwrap();
        assert_eq!(read_hash_sidecar(&lib), None);

        // Oversized sidecar with valid leading hex followed by trailing bytes past the cap is rejected.
        let trailing = format!("{sha} {}", "x".repeat(MAX_HASH_SIDECAR_BYTES as usize));
        fs::write(&sidecar, trailing).unwrap();
        assert_eq!(read_hash_sidecar(&lib), None);

        // Sidecar of exactly MAX_HASH_SIDECAR_BYTES is still accepted.
        let exact = format!(
            "{sha}{}",
            " ".repeat(MAX_HASH_SIDECAR_BYTES as usize - sha.len())
        );
        fs::write(&sidecar, exact).unwrap();
        assert_eq!(read_hash_sidecar(&lib).as_deref(), Some(sha.as_str()));

        // Directory sidecar is rejected.
        fs::remove_file(&sidecar).unwrap();
        fs::create_dir(&sidecar).unwrap();
        assert_eq!(read_hash_sidecar(&lib), None);
    }

    #[test]
    fn write_hash_sidecar_concurrent_writers_do_not_collide() {
        let tmp = tempdir().unwrap();
        let lib = tmp.path().join("demo.dll");
        fs::write(&lib, b"bytes").unwrap();
        let digests: Vec<String> = (0..8)
            .map(|i| crate::hash(format!("payload-{i}").as_bytes()))
            .collect();

        std::thread::scope(|s| {
            let handles: Vec<_> = digests
                .iter()
                .map(|digest| {
                    let lib = &lib;
                    s.spawn(move || {
                        for _ in 0..25 {
                            write_hash_sidecar(lib, digest).unwrap();
                        }
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        });

        let final_sha =
            read_hash_sidecar(&lib).expect("sidecar must be readable after concurrent writes");
        assert!(
            digests.contains(&final_sha),
            "unexpected digest {final_sha}"
        );

        let mut names: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["demo.dll", "demo.dll.sha256"]);
    }

    #[test]
    fn shared_lib_name_matches_expected_suffixes_per_platform() {
        assert!(is_shared_lib_name("libggml-cpu-evil.so", ".dylib", true));
        assert!(is_shared_lib_name("libggml-cpu-evil.so.0", ".dylib", true));
        assert!(is_shared_lib_name("libggml-cpu-evil.dylib", ".dylib", true));
        assert!(is_shared_lib_name("ggml-cpu-evil.DLL", ".dll", false));
        assert!(!is_shared_lib_name("libggml-cpu-evil.so", ".dll", false));
        assert!(!is_shared_lib_name("libggml-cpu-evil.so.0", ".dll", false));
        assert!(is_shared_lib_name("libggml-cpu-evil.so", ".dll", true));
        assert!(is_shared_lib_name("libggml-cpu-evil.so.0", ".dll", true));
        assert!(!is_shared_lib_name("installed.json", ".dylib", true));
        assert!(is_host_shared_lib_name(&format!(
            "DEMO{}",
            std::env::consts::DLL_SUFFIX.to_ascii_uppercase()
        )));
    }

    #[test]
    fn shared_lib_name_matches_versioned_sonames_and_rejects_sidecars() {
        // Versioned SONAMEs match on Unix.
        for name in ["libfoo.so", "libfoo.so.1", "libfoo.so.1.2.3", "LIBFOO.SO.0"] {
            assert!(
                is_shared_lib_name(name, ".so", true),
                "expected {name} to match on Unix"
            );
            assert!(
                is_shared_lib_name(name, ".dylib", true),
                "expected {name} to match on Unix with .dylib suffix"
            );
        }
        // Versioned SONAMEs do not match when is_unix is false.
        assert!(!is_shared_lib_name("libfoo.so.1", ".dll", false));
        assert!(!is_shared_lib_name("libfoo.so.1.2.3", ".so", false));

        // Sidecars, temp files, and malformed suffixes must not match.
        for name in [
            "libfoo.so.sha256",
            "libfoo.so.part",
            "libfoo.so.staged",
            "libfoo.so.bak",
            "libfoo.so.tmp",
            "libfoo.so.1.sha256",
            "libfoo.so.1.part",
            "libfoo.so.",
            "libfoo.so..",
            "libfoo.so.1.so.sha256",
        ] {
            assert!(
                !is_shared_lib_name(name, ".so", true),
                "expected {name} to be rejected on Unix"
            );
            assert!(
                !is_shared_lib_name(name, ".dylib", true),
                "expected {name} to be rejected on Unix with .dylib suffix"
            );
        }
    }

    #[test]
    fn verify_single_file_plugin_honors_override_and_refuses_links_and_tampering() {
        const CHILD: &str = "FOOTNOTE_PLUGIN_VERIFY_OVERRIDE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let tmp = tempdir().unwrap();
            let empty_state = tmp.path().join("empty-state");
            fs::create_dir_all(&empty_state).unwrap();
            let plugins_root = PathBuf::from(std::env::var_os("FOOTNOTE_PLUGINS_DIR").unwrap());
            let lib_path = plugins_root.join("demo").join("demo.bin");
            let missing_policy = Some(tmp.path().join("no-policy.json"));

            let mode = std::env::var(CHILD).unwrap();
            match mode.as_str() {
                "valid" => {
                    assert_eq!(
                        receipt_path(&empty_state, "demo"),
                        plugins_root.join("demo").join("installed.json")
                    );
                    verify_single_file_plugin_at(
                        &empty_state,
                        "demo",
                        1,
                        "1.2.3",
                        &lib_path,
                        missing_policy,
                    )
                    .expect("valid plugin in FOOTNOTE_PLUGINS_DIR must verify");
                }
                "tampered" | "linked" => {
                    let err = verify_single_file_plugin_at(
                        &empty_state,
                        "demo",
                        1,
                        "1.2.3",
                        &lib_path,
                        missing_policy,
                    )
                    .expect_err("tampered or linked plugin override must fail");
                    if mode == "linked" {
                        assert!(
                            err.to_string().contains("symlink")
                                || err.to_string().contains("reparse"),
                            "expected link refusal, got: {err}"
                        );
                    } else {
                        assert!(
                            err.to_string().contains("SHA-256 mismatch"),
                            "expected SHA-256 mismatch, got: {err}"
                        );
                    }
                }
                other => panic!("unexpected child mode: {other}"),
            }
            return;
        }

        let tmp = tempdir().unwrap();
        let real_plugins = tmp.path().join("shared-plugins");
        let demo_dir = real_plugins.join("demo");
        fs::create_dir_all(&demo_dir).unwrap();
        let lib_path = demo_dir.join("demo.bin");
        let payload = b"signed-demo-bytes";
        fs::write(&lib_path, payload).unwrap();
        let receipt = serde_json::json!({
            "id": "demo",
            "version": "1.2.3",
            "abi_version": 1,
            "platform": current_platform(),
            "sha256": crate::hash(payload),
        });
        fs::write(
            demo_dir.join("installed.json"),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();

        let run_child = |mode: &str, plugins_dir: &Path| {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "plugin_verify::tests::verify_single_file_plugin_honors_override_and_refuses_links_and_tampering",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env("FOOTNOTE_PLUGINS_DIR", plugins_dir)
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

        run_child("valid", &real_plugins);

        // Symlink / NTFS junction override must be refused.
        let link_plugins = tmp.path().join("link-plugins");
        #[cfg(windows)]
        {
            let ok = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_plugins)
                .arg(&real_plugins)
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_plugins, &link_plugins).unwrap();
        }
        run_child("linked", &link_plugins);

        // Tampered binary in override dir must fail SHA-256 verification.
        fs::write(&lib_path, b"tampered-bytes").unwrap();
        run_child("tampered", &real_plugins);
    }
}
