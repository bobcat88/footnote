// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use crate::memory_capture::ensure_no_symlinks;
use crate::windows::{MAIN_ONLY, require_window};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// File extensions the in-app picker may surface (#556, #135).
pub(crate) fn allowed_browse_file(
    path: &std::path::Path,
    gguf: Option<bool>,
    extensions: Option<&[String]>,
) -> bool {
    let Some(ext) = path.extension().and_then(|x| x.to_str()) else {
        return false;
    };
    if let Some(exts) = extensions {
        exts.iter()
            .map(|e| e.trim_start_matches('.'))
            .filter(|e| {
                ["gguf", "db", "fnbundle", "dll", "so", "dylib", "sig"]
                    .iter()
                    .any(|k| e.eq_ignore_ascii_case(k))
            })
            .any(|e| ext.eq_ignore_ascii_case(e))
    } else {
        gguf == Some(true) && ext.eq_ignore_ascii_case("gguf")
    }
}

/// One level of the app's folder browser (22 Nov 2026): the drives, or a folder's subfolders by name with whether each is
/// a git repository, plus matching `.gguf`, `.db` or `.fnbundle` files when requested (#556, #135). Names and sizes only,
/// nothing is read inside them; hidden and system entries are left out.
#[tauri::command]
pub(crate) async fn browse_folders(
    window: tauri::WebviewWindow,
    path: Option<String>,
    gguf: Option<bool>,
    extensions: Option<Vec<String>>,
) -> Result<Value, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || browse_folders_at(path, gguf, extensions))
        .await
        .map_err(|e| e.to_string())?
}

pub(crate) fn logical_drives() -> Vec<String> {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetLogicalDrives() -> u32;
        }
        // SAFETY: GetLogicalDrives takes no pointers and returns a 26-bit mask of present drives.
        let mask = unsafe { GetLogicalDrives() };
        (0..26u8)
            .filter(|i| mask & (1u32 << i) != 0)
            .map(|i| format!("{}:/", (b'A' + i) as char))
            .collect()
    }
    #[cfg(not(windows))]
    {
        vec!["/".into()]
    }
}

pub(crate) fn browse_folders_at(
    path: Option<String>,
    gguf: Option<bool>,
    extensions: Option<Vec<String>>,
) -> Result<Value, String> {
    let drives = logical_drives();
    let Some(path) = path.filter(|p| !p.trim().is_empty()) else {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .ok();
        return Ok(
            serde_json::json!({"path": null, "parent": null, "drives": drives, "home": home, "folders": []}),
        );
    };
    if crate::allowlist::is_windows_special_path(&path) {
        return Err("network, device and drive-relative paths are not supported".into());
    }
    let dir = PathBuf::from(&path);
    ensure_no_symlinks(&dir)?;
    let canonical = dir
        .canonicalize()
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let canon = canonical.to_string_lossy();
    if canon.starts_with(r"\\?\UNC\")
        || canon.starts_with(r"\\.\")
        || canon.starts_with(r"\??\UNC\")
    {
        return Err("network and device paths are not supported".into());
    }
    let has_git = |p: &Path| std::fs::symlink_metadata(p.join(".git")).is_ok();
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            !name.starts_with('.')
                && !name.starts_with('$')
                && e.file_type().is_ok_and(|t| !t.is_symlink())
                && !hidden(e)
        })
        .collect();
    entries.sort_by_cached_key(|e| e.file_name().to_string_lossy().to_lowercase());
    let show_files = gguf == Some(true) || extensions.as_ref().is_some_and(|e| !e.is_empty());
    let mut files = Vec::new();
    let mut folders = Vec::new();
    for e in &entries {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if folders.len() < 2000 {
                let p = e.path();
                folders.push(serde_json::json!({
                    "name": e.file_name().to_string_lossy(),
                    "path": p.to_string_lossy().replace('\\', "/"),
                    "git": has_git(&p),
                }));
            }
        } else if show_files && ft.is_file() && files.len() < 2000 {
            let p = e.path();
            if allowed_browse_file(&p, gguf, extensions.as_deref()) {
                files.push(serde_json::json!({
                    "name": e.file_name().to_string_lossy(),
                    "path": p.to_string_lossy().replace('\\', "/"),
                    "bytes": e.metadata().map_or(0, |m| m.len()),
                }));
            }
        }
    }
    Ok(serde_json::json!({
        "path": dir.to_string_lossy().replace('\\', "/"),
        "parent": dir.parent().map(|p| p.to_string_lossy().replace('\\', "/")),
        "git": has_git(&dir),
        "drives": drives,
        "folders": folders,
        "files": files,
    }))
}

#[cfg(windows)]
pub(crate) fn hidden(e: &std::fs::DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    e.metadata()
        .is_ok_and(|m| m.file_attributes() & (HIDDEN | SYSTEM) != 0)
}

#[cfg(not(windows))]
pub(crate) fn hidden(_: &std::fs::DirEntry) -> bool {
    false
}
