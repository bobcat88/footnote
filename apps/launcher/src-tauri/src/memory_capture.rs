// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use crate::allowlist::plain;
use crate::engine::{decode_engine_output, engine, map_spawn_error};
#[cfg(windows)]
use crate::updater::CREATE_NO_WINDOW;
use crate::updater::is_link;
use crate::windows::{MAIN_OR_PALETTE, require_window};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// Format a UNIX timestamp (seconds) as a UTC `YYYY-MM-DD` date without external crates.
pub(crate) fn utc_date_from_secs(secs: u64) -> String {
    // Howard Hinnant's civil-from-days algorithm (public domain).
    let z = (secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
}

pub(crate) fn today_utc_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    utc_date_from_secs(secs)
}

/// Validate a quick-captured memory and serialize the JSON array sent on stdin to `footnote remember`.
pub(crate) fn build_remember_payload(
    text: &str,
    scope: &str,
    kind: &str,
    tags: &[String],
    observed_at: &str,
) -> Result<(String, Option<String>), String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("memory text cannot be empty".into());
    }
    if text.chars().count() > 2000 {
        return Err("memory text must be at most 2000 characters".into());
    }
    if !matches!(kind, "fact" | "preference" | "fix" | "session") {
        return Err(format!("unsupported memory kind: {kind}"));
    }
    let scope = scope.trim();
    let scope = if scope.is_empty() || scope.eq_ignore_ascii_case("user") {
        "global"
    } else {
        scope
    };
    if scope != "global" && !plain(scope) {
        return Err("invalid project scope".into());
    }
    if tags.len() > 10 {
        return Err("at most 10 tags are allowed".into());
    }
    let mut clean_tags = Vec::with_capacity(tags.len());
    for t in tags {
        let trimmed = t.trim();
        if trimmed.is_empty() || trimmed.len() > 40 || trimmed.chars().any(char::is_control) {
            return Err(format!("invalid tag: {trimmed}"));
        }
        if !clean_tags.iter().any(|x| x == trimmed) {
            clean_tags.push(trimmed.to_string());
        }
    }
    let payload = serde_json::json!([{
        "text": text,
        "kind": kind,
        "scope": scope,
        "observed_at": observed_at,
        "tags": clean_tags,
    }]);
    let json = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    let project_arg = (scope != "global").then(|| scope.to_string());
    Ok((json, project_arg))
}

pub(crate) fn launcher_state_dir() -> Result<PathBuf, String> {
    crate::daemon::state_dir()
        .ok_or_else(|| "cannot determine per-user state directory".to_string())
}

#[cfg(windows)]
pub(crate) fn windows_program_data() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // FOLDERID_ProgramData = {62AB5D82-FDC1-4DC3-A9DD-070D1D495D97}
    const FOLDERID_PROGRAM_DATA: Guid = Guid {
        data1: 0x62AB_5D82,
        data2: 0xFDC1,
        data3: 0x4DC3,
        data4: [0xA9, 0xDD, 0x07, 0x0D, 0x1D, 0x49, 0x5D, 0x97],
    };

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            flags: u32,
            token: *mut core::ffi::c_void,
            out_path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut core::ffi::c_void);
    }

    let mut raw: *mut u16 = std::ptr::null_mut();
    // SAFETY: `FOLDERID_PROGRAM_DATA` is a valid GUID and `raw` is a stack out-pointer;
    // any buffer allocated by `SHGetKnownFolderPath` is freed via `CoTaskMemFree`.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_PROGRAM_DATA,
            0,
            std::ptr::null_mut(),
            &raw mut raw,
        )
    };
    let path = if hr >= 0 && !raw.is_null() {
        let mut len = 0usize;
        // SAFETY: `SHGetKnownFolderPath` succeeded with a NUL-terminated UTF-16 buffer.
        while unsafe { *raw.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `raw` points to `len` valid `u16` elements.
        let slice = unsafe { std::slice::from_raw_parts(raw, len) };
        let os = OsString::from_wide(slice);
        (!os.is_empty()).then(|| PathBuf::from(os))
    } else {
        None
    };
    if !raw.is_null() {
        // SAFETY: `raw` was returned by `SHGetKnownFolderPath`.
        unsafe { CoTaskMemFree(raw.cast()) };
    }
    path
}

pub(crate) fn launcher_policy_path() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(p) = std::env::var_os("FOOTNOTE_POLICY_FILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    #[cfg(windows)]
    {
        windows_program_data().map(|d| d.join("footnote").join("policy.json"))
    }
    #[cfg(target_os = "macos")]
    {
        Some(PathBuf::from("/private/etc/footnote/policy.json"))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        Some(PathBuf::from("/etc/footnote/policy.json"))
    }
}

pub(crate) fn ensure_no_symlinks(path: &Path) -> Result<(), String> {
    // A relative path is resolved against the working directory first, so its ancestors are the real ones.
    let abs = std::path::absolute(path).map_err(|e| format!("{}: {e}", path.display()))?;
    for ancestor in abs.ancestors() {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        match std::fs::symlink_metadata(ancestor) {
            // `is_link` also treats NTFS junctions and any reparse point as links.
            Ok(_) if is_link(ancestor) => {
                return Err(format!(
                    "{} must not traverse a symlink or junction",
                    path.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", ancestor.display())),
        }
    }
    Ok(())
}

pub(crate) const MAX_SETTINGS_BYTES: usize = 4 * 1024 * 1024;

/// Reads at most `max + 1` bytes, so a caller can tell "over the limit" from
/// "fits" without ever holding more than one byte past the limit in memory.
pub(crate) fn read_limited<R: std::io::Read>(reader: R, max: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    reader.take(max as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn read_json_object_bounded(
    path: &Path,
) -> Result<Option<serde_json::Map<String, Value>>, String> {
    ensure_no_symlinks(path)?;
    // Open once and judge the open handle, so the file cannot change between an `exists()` and the read (TOCTOU).
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    if meta.len() > MAX_SETTINGS_BYTES as u64 {
        return Err(format!("{} exceeds size limit", path.display()));
    }
    let bytes =
        read_limited(file, MAX_SETTINGS_BYTES).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(format!("{} exceeds size limit", path.display()));
    }
    let v: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let obj = v
        .as_object()
        .cloned()
        .ok_or_else(|| format!("{} must hold a JSON object", path.display()))?;
    Ok(Some(obj))
}

pub(crate) fn resolve_memory_settings_from(
    state: &Path,
    policy_path: Option<&Path>,
) -> Result<(bool, PathBuf), String> {
    let policy_path =
        policy_path.ok_or_else(|| "cannot determine system company policy path".to_string())?;
    let mut settings = read_json_object_bounded(&state.join("memory.json"))?.unwrap_or_default();
    if let Some(policy) = read_json_object_bounded(policy_path)? {
        let empty = policy.is_empty() || (policy.len() == 1 && policy.contains_key("plugins"));
        let options = if empty {
            None
        } else {
            Some(
                policy
                    .get("options")
                    .and_then(Value::as_object)
                    .ok_or("company policy: expected an options object")?,
            )
        };
        for (key, forced) in options.into_iter().flatten() {
            if forced.get("value").is_none_or(Value::is_null) {
                return Err(format!(
                    "company policy: option {key} must have a non-null value"
                ));
            }
            if let Some(name) = key.strip_prefix("memory.") {
                settings.insert(name.to_string(), forced["value"].clone());
            }
        }
    }
    let enabled = settings
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let db = settings
        .get("db")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.join("memory.db"));
    Ok((enabled, db))
}

pub(crate) fn remember_memory_with(
    payload: &str,
    project_arg: Option<&str>,
    engine_bin: Option<&Path>,
    state: &Path,
    policy_path: Option<&Path>,
) -> Result<Value, String> {
    let (enabled, db) = resolve_memory_settings_from(state, policy_path)?;
    if !enabled {
        return Err("Footnote Memory is switched off. Turn it on from Overview.".into());
    }

    let mut cmd = Command::new(engine_bin.ok_or("ENGINE_MISSING")?);
    cmd.arg("--db").arg(&db).arg("remember");
    if let Some(project) = project_arg {
        cmd.args(["--project", project]);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(map_spawn_error)?;
    let write_result = if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin.write_all(payload.as_bytes())
    } else {
        Ok(())
    };
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    write_result.map_err(|e| format!("failed to send memory to engine: {e}"))?;
    decode_engine_output(&out)
}

/// Save one memory captured from the Quick Palette (#87, #220). Resolves `memory.enabled` and the database path locally
/// without spawning `footnote status`, then pipes the validated JSON payload directly to `footnote --db <db> remember`.
#[tauri::command]
pub(crate) async fn remember_memory(
    window: tauri::WebviewWindow,
    text: String,
    scope: Option<String>,
    kind: Option<String>,
    tags: Option<Vec<String>>,
) -> Result<Value, String> {
    require_window(&window, MAIN_OR_PALETTE)?;
    tauri::async_runtime::spawn_blocking(move || {
        let scope = scope.unwrap_or_else(|| "global".into());
        let kind = kind.unwrap_or_else(|| "fact".into());
        let tags = tags.unwrap_or_default();
        let (payload, project_arg) =
            build_remember_payload(&text, &scope, &kind, &tags, &today_utc_date())?;
        let state = launcher_state_dir()?;
        let policy_path = launcher_policy_path();
        remember_memory_with(
            &payload,
            project_arg.as_deref(),
            engine().as_deref(),
            &state,
            policy_path.as_deref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}
