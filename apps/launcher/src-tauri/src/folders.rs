// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use crate::memory_capture::ensure_no_symlinks;
use crate::windows::{MAIN_ONLY, require_window};
use serde_json::Value;
use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};

const BROWSE_LIMIT: usize = 2000;

struct RankedEntry<T> {
    lower: String,
    seq: usize,
    value: T,
}

impl<T> PartialEq for RankedEntry<T> {
    fn eq(&self, other: &Self) -> bool {
        self.seq == other.seq && self.lower == other.lower
    }
}

impl<T> Eq for RankedEntry<T> {}

impl<T> PartialOrd for RankedEntry<T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for RankedEntry<T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.lower
            .cmp(&other.lower)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

struct BoundedEntries<T> {
    heap: BinaryHeap<RankedEntry<T>>,
    limit: usize,
}

impl<T> BoundedEntries<T> {
    fn new(limit: usize) -> Self {
        Self {
            heap: BinaryHeap::new(),
            limit,
        }
    }

    /// True if an entry with `lower` and a strictly newer `seq` can still enter the top `limit`.
    fn accepts(&self, lower: &str) -> bool {
        self.heap.len() < self.limit
            || self
                .heap
                .peek()
                .is_some_and(|worst| lower < worst.lower.as_str())
    }

    fn push(&mut self, lower: String, seq: usize, value: T) {
        if self.heap.len() < self.limit {
            self.heap.push(RankedEntry { lower, seq, value });
        } else if let Some(mut worst) = self.heap.peek_mut()
            && lower.as_str() < worst.lower.as_str()
        {
            *worst = RankedEntry { lower, seq, value };
        }
    }

    fn into_sorted_entries(self) -> Vec<T> {
        self.heap
            .into_sorted_vec()
            .into_iter()
            .map(|item| item.value)
            .collect()
    }
}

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

fn is_disallowed_canonical_path(canon: &str) -> bool {
    let lower = canon.to_ascii_lowercase();
    lower.starts_with(r"\\?\unc\") || lower.starts_with(r"\\.\") || lower.starts_with(r"\??\unc\")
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
    if is_disallowed_canonical_path(&canon) {
        return Err("network and device paths are not supported".into());
    }
    let display_path = PathBuf::from(crate::source_location::editor_path(&canonical));
    let has_git = |p: &Path| std::fs::symlink_metadata(p.join(".git")).is_ok();
    let show_files = gguf == Some(true) || extensions.as_ref().is_some_and(|e| !e.is_empty());
    let mut folders_heap = BoundedEntries::new(BROWSE_LIMIT);
    let mut files_heap = BoundedEntries::new(BROWSE_LIMIT);
    for (seq, e) in std::fs::read_dir(&canonical)
        .map_err(|e| format!("{}: {e}", display_path.display()))?
        .flatten()
        .enumerate()
    {
        let os_name = e.file_name();
        let name = os_name.to_string_lossy();
        if name.starts_with('.') || name.starts_with('$') {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let is_dir = ft.is_dir();
        if !is_dir
            && (!show_files
                || !ft.is_file()
                || !allowed_browse_file(Path::new(&os_name), gguf, extensions.as_deref()))
        {
            continue;
        }
        let lower = name.to_lowercase();
        let target = if is_dir {
            &mut folders_heap
        } else {
            &mut files_heap
        };
        if !target.accepts(&lower) || hidden(&e) {
            continue;
        }
        target.push(lower, seq, e);
    }
    let folders: Vec<Value> = folders_heap
        .into_sorted_entries()
        .into_iter()
        .map(|e| {
            let p = e.path();
            serde_json::json!({
                "name": e.file_name().to_string_lossy(),
                "path": crate::source_location::editor_path(&p).replace('\\', "/"),
                "git": has_git(&p),
            })
        })
        .collect();
    let files: Vec<Value> = files_heap
        .into_sorted_entries()
        .into_iter()
        .map(|e| {
            let p = e.path();
            serde_json::json!({
                "name": e.file_name().to_string_lossy(),
                "path": crate::source_location::editor_path(&p).replace('\\', "/"),
                "bytes": e.metadata().map_or(0, |m| m.len()),
            })
        })
        .collect();
    Ok(serde_json::json!({
        "path": display_path.to_string_lossy().replace('\\', "/"),
        "parent": display_path.parent().map(|p| p.to_string_lossy().replace('\\', "/")),
        "git": has_git(&canonical),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "footnote-folders-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn names(value: &Value, key: &str) -> Vec<String> {
        value[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn browse_folders_skips_files_when_show_files_is_false() {
        let root = TestDir::new("skip-files");
        std::fs::create_dir(root.0.join("beta")).unwrap();
        std::fs::create_dir(root.0.join("Alpha")).unwrap();
        std::fs::create_dir(root.0.join(".hidden-dir")).unwrap();
        std::fs::create_dir(root.0.join("$system-dir")).unwrap();
        std::fs::write(root.0.join("model.gguf"), b"123").unwrap();
        std::fs::write(root.0.join("store.db"), b"1234").unwrap();
        std::fs::write(root.0.join("notes.txt"), b"hello").unwrap();

        let dir_arg = root.0.to_string_lossy().into_owned();
        let res_none = browse_folders_at(Some(dir_arg.clone()), None, None).unwrap();
        assert_eq!(names(&res_none, "folders"), vec!["Alpha", "beta"]);
        assert!(names(&res_none, "files").is_empty());

        let res_empty = browse_folders_at(Some(dir_arg), Some(false), Some(vec![])).unwrap();
        assert_eq!(names(&res_empty, "folders"), vec!["Alpha", "beta"]);
        assert!(names(&res_empty, "files").is_empty());
    }

    #[test]
    fn browse_folders_filters_allowed_files_when_show_files_is_true() {
        let root = TestDir::new("filter-files");
        std::fs::create_dir(root.0.join("subdir")).unwrap();
        std::fs::write(root.0.join("zeta.gguf"), b"12345").unwrap();
        std::fs::write(root.0.join("Alpha.GGUF"), b"12").unwrap();
        std::fs::write(root.0.join(".secret.gguf"), b"1").unwrap();
        std::fs::write(root.0.join("$sys.gguf"), b"1").unwrap();
        std::fs::write(root.0.join("notes.txt"), b"nope").unwrap();
        std::fs::write(root.0.join("noext"), b"nope").unwrap();
        std::fs::write(root.0.join("store.db"), b"123456").unwrap();
        std::fs::write(root.0.join("Pack.FnBundle"), b"1234567").unwrap();

        let dir_arg = root.0.to_string_lossy().into_owned();
        let gguf_res = browse_folders_at(Some(dir_arg.clone()), Some(true), None).unwrap();
        assert_eq!(names(&gguf_res, "folders"), vec!["subdir"]);
        assert_eq!(names(&gguf_res, "files"), vec!["Alpha.GGUF", "zeta.gguf"]);
        assert_eq!(gguf_res["files"][0]["bytes"], 2);
        assert_eq!(gguf_res["files"][1]["bytes"], 5);

        let exts = Some(vec![".db".into(), "fnbundle".into(), "txt".into()]);
        let ext_res = browse_folders_at(Some(dir_arg), Some(false), exts).unwrap();
        assert_eq!(names(&ext_res, "files"), vec!["Pack.FnBundle", "store.db"]);
        assert_eq!(ext_res["files"][0]["bytes"], 7);
        assert_eq!(ext_res["files"][1]["bytes"], 6);
    }

    #[test]
    fn browse_folders_bounds_and_sorts_over_limit() {
        let root = TestDir::new("over-limit");
        let total = BROWSE_LIMIT + 25;
        let mut expected_folders = Vec::with_capacity(total);
        let mut expected_files = Vec::with_capacity(total);
        for i in (0..total).rev() {
            let folder_name = if i % 2 == 0 {
                format!("Dir-{i:04}")
            } else {
                format!("dir-{i:04}")
            };
            std::fs::create_dir(root.0.join(&folder_name)).unwrap();
            expected_folders.push(folder_name);

            let file_name = if i % 2 == 0 {
                format!("Model-{i:04}.GGUF")
            } else {
                format!("model-{i:04}.gguf")
            };
            std::fs::write(root.0.join(&file_name), b"x").unwrap();
            expected_files.push(file_name);
        }
        // Disallowed files that sort ahead of every .gguf must not displace allowed entries.
        for i in 0..10 {
            std::fs::write(root.0.join(format!("0000-skip-{i}.txt")), b"skip").unwrap();
        }
        expected_folders.sort_by_key(|n| n.to_lowercase());
        expected_folders.truncate(BROWSE_LIMIT);
        expected_files.sort_by_key(|n| n.to_lowercase());
        expected_files.truncate(BROWSE_LIMIT);

        let res = browse_folders_at(
            Some(root.0.to_string_lossy().into_owned()),
            Some(true),
            None,
        )
        .unwrap();
        let got_folders = names(&res, "folders");
        let got_files = names(&res, "files");
        assert_eq!(got_folders.len(), BROWSE_LIMIT);
        assert_eq!(got_files.len(), BROWSE_LIMIT);
        assert_eq!(got_folders, expected_folders);
        assert_eq!(got_files, expected_files);
    }

    #[test]
    fn browse_folders_bounded_entries_keeps_earlier_tie_on_eviction() {
        let mut bounded = BoundedEntries::new(2);
        let inputs = [
            ("Alpha", 0),
            ("alpha", 1),
            ("beta", 2),
            ("ALPHA", 3),
            ("aaa", 4),
        ];
        for (name, seq) in inputs {
            let lower = name.to_lowercase();
            if bounded.accepts(&lower) {
                bounded.push(lower, seq, name);
            }
        }
        assert_eq!(bounded.into_sorted_entries(), vec!["aaa", "Alpha"]);
    }

    #[test]
    fn canonical_unc_check_is_case_insensitive() {
        for bad in [
            r"\\?\UNC\server\share",
            r"\\?\unc\server\share",
            r"\\?\Unc\server\share",
            r"\??\UNC\server\share",
            r"\??\unc\server\share",
            r"\\.\pipe\foo",
        ] {
            assert!(is_disallowed_canonical_path(bad), "{bad}");
        }
        assert!(!is_disallowed_canonical_path(r"\\?\C:\Users\me"));
    }

    #[test]
    fn browse_folders_normalizes_path_and_parent_from_canonical() {
        let root = TestDir::new("canon-parent");
        let child = root.0.join("sub");
        std::fs::create_dir(&child).unwrap();
        let expected_path =
            crate::source_location::editor_path(&child.canonicalize().unwrap()).replace('\\', "/");
        let expected_parent =
            crate::source_location::editor_path(&root.0.canonicalize().unwrap()).replace('\\', "/");
        let unnormalized = child.join(".");
        let res = browse_folders_at(
            Some(unnormalized.to_string_lossy().into_owned()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(res["path"], expected_path);
        assert_eq!(res["parent"], expected_parent);
    }
}
