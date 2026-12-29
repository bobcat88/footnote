// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use crate::engine::run_footnote;
use crate::source_location;
use crate::windows::{MAIN_ONLY, require_window};
use serde_json::Value;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
#[cfg(windows)]
use std::sync::OnceLock;

#[cfg(any(windows, test))]
pub(crate) fn is_url_target(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    let bytes = scheme.as_bytes();
    bytes.len() > 1
        && bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Normalize a Windows target for `explorer.exe`: local filesystem paths convert `/` to `\`
/// and strip any `\\?\` verbatim prefix from canonicalization, while URLs stay unchanged (#203).
#[cfg(any(windows, test))]
pub(crate) fn normalize_windows_outside_target(target: &std::ffi::OsStr) -> std::ffi::OsString {
    let Some(s) = target.to_str() else {
        return target.to_os_string();
    };
    if is_url_target(s) {
        return target.to_os_string();
    }
    let normalized = s.replace('/', "\\");
    let stripped = if let Some(rest) = normalized
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| normalized.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = normalized.strip_prefix(r"\\?\")
        && rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && rest.as_bytes().get(1..3) == Some(b":\\")
    {
        rest.to_string()
    } else {
        normalized
    };
    std::ffi::OsString::from(stripped)
}

#[cfg(windows)]
pub(crate) fn resolve_windows_folder_target(folder: &std::path::Path) -> std::ffi::OsString {
    let resolved = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    normalize_windows_outside_target(resolved.as_os_str())
}

#[cfg(windows)]
pub(crate) enum WindowsSystemTool {
    Explorer,
    Cmd,
    PowerShell,
}

#[cfg(windows)]
impl WindowsSystemTool {
    pub(crate) fn resolve(self) -> Result<PathBuf, String> {
        static EXPLORER: OnceLock<PathBuf> = OnceLock::new();
        static CMD: OnceLock<PathBuf> = OnceLock::new();
        static POWERSHELL: OnceLock<PathBuf> = OnceLock::new();

        let slot = match self {
            Self::Explorer => &EXPLORER,
            Self::Cmd => &CMD,
            Self::PowerShell => &POWERSHELL,
        };
        if let Some(cached) = slot.get() {
            return Ok(cached.clone());
        }

        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetSystemWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
        }

        let mut buffer = [0; 260];
        // SAFETY: the buffer is writable for the given number of UTF-16 units.
        let len = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
        if len == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        if len as usize >= buffer.len() {
            return Err("Windows directory exceeds the buffer".into());
        }
        let root = PathBuf::from(OsString::from_wide(&buffer[..len as usize]));
        let path = root.join(match self {
            Self::Explorer => "explorer.exe",
            Self::Cmd => r"System32\cmd.exe",
            Self::PowerShell => r"System32\WindowsPowerShell\v1.0\powershell.exe",
        });
        if !path.is_absolute() || !path.is_file() {
            return Err(format!(
                "missing Windows system executable: {}",
                path.display()
            ));
        }
        Ok(slot.get_or_init(|| path).clone())
    }
}

/// Open a web address or a folder in the system browser, mail app or file manager, outside the window.
pub(crate) fn open_outside(target: &std::ffi::OsStr) -> Result<(), String> {
    #[cfg(windows)]
    let normalized = normalize_windows_outside_target(target);
    #[cfg(windows)]
    let target = normalized.as_os_str();
    #[cfg(windows)]
    let mut cmd = Command::new(WindowsSystemTool::Explorer.resolve()?);
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    // explorer.exe returns 1 even when it opened the target, so only a failed start counts.
    cmd.arg(target).spawn().map(drop).map_err(|e| e.to_string())
}

pub(crate) fn open_folder(folder: &std::path::Path) -> Result<(), String> {
    if !folder.is_dir() {
        return Err(format!("{} is not a folder", folder.display()));
    }
    #[cfg(windows)]
    return open_outside(&resolve_windows_folder_target(folder));
    #[cfg(not(windows))]
    return open_outside(folder.as_os_str());
}

/// The `start` line prefix that opens Codex: a quoted window title first, then the resolved program.
#[cfg(any(windows, test))]
pub(crate) const CODEX_START: &str = r#"start "Codex""#;
#[cfg(any(windows, test))]
pub(crate) const CODEX_CREATION_FLAGS: u32 = crate::updater::CREATE_NO_WINDOW;
#[cfg(any(windows, test))]
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

#[cfg(any(windows, test))]
fn quote_cmd_path(path: &Path) -> Result<String, String> {
    let s = source_location::editor_path(path);
    if s.chars()
        .any(|c| matches!(c, '"' | '%' | '\r' | '\n' | '\0'))
    {
        return Err(format!(
            "refusing Codex path with a quote, '%' or line break: {s}"
        ));
    }
    Ok(format!("\"{s}\""))
}

#[cfg(any(windows, test))]
fn codex_start_command(codex: &Path) -> Result<String, String> {
    Ok(format!("{CODEX_START} {}", quote_cmd_path(codex)?))
}

#[cfg(any(windows, test))]
fn codex_command(codex: &Path, comspec: &Path) -> Result<(Vec<&'static str>, String, u32), String> {
    let _ = comspec;
    if source_location::is_cmd_shim(codex) {
        // `start` re-parses batch paths and splits on `&` even inside quotes, so launch the shim
        // directly in a new console with `cmd.exe /d /s /c` and `cmd_shim_command_line`.
        let tail = source_location::cmd_shim_command_line(codex, &[])?;
        Ok((vec!["/d", "/s", "/c"], tail, CREATE_NEW_CONSOLE))
    } else {
        Ok((
            vec!["/d", "/c"],
            codex_start_command(codex)?,
            CODEX_CREATION_FLAGS,
        ))
    }
}

/// Open Codex in its own terminal window (#573): at start it lists the hooks that need review, so the user can trust
/// Footnote's. Fixed program and folder; the page passes nothing.
#[tauri::command]
pub(crate) async fn open_codex(window: tauri::WebviewWindow) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(|| {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .ok_or("no home folder")?;
        #[cfg(windows)]
        let mut cmd = {
            // Resolve Codex through absolute `PATH` entries only so a binary in `home` never wins.
            // Pass `/d` to `cmd.exe` so `AutoRun` does not execute, and quote the `start` title
            // verbatim so `start` does not treat it as the program (#631).
            use std::os::windows::process::CommandExt;
            let pathext = std::env::var("PATHEXT").unwrap_or_default();
            let path_var = std::env::var_os("PATH").ok_or("could not find Codex on PATH")?;
            let resolved = source_location::resolve_program_in("codex", &path_var, &pathext)
                .ok_or("could not find Codex on PATH")?;
            let comspec = WindowsSystemTool::Cmd.resolve()?;
            let (args, raw, flags) = codex_command(&resolved, &comspec)?;
            let mut c = Command::new(comspec);
            c.args(args).raw_arg(raw).creation_flags(flags);
            c
        };
        #[cfg(target_os = "macos")]
        let mut cmd = {
            let mut c = Command::new("/usr/bin/osascript");
            c.args([
                "-e",
                r#"tell application "Terminal" to do script "codex""#,
                "-e",
                r#"tell application "Terminal" to activate"#,
            ]);
            c
        };
        #[cfg(all(unix, not(target_os = "macos")))]
        let mut cmd = {
            let path_var = std::env::var_os("PATH").unwrap_or_default();
            let (term, args) = pick_linux_terminal(&path_var)
                .ok_or("could not find a terminal emulator on PATH")?;
            let mut c = Command::new(term);
            c.args(args);
            c
        };
        cmd.current_dir(home)
            .spawn()
            .map(drop)
            .map_err(|e| format!("could not start Codex: {e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The support links: only these fixed addresses can be opened (decided 17 Nov; the install page added for #472).
#[tauri::command]
pub(crate) async fn open_support(window: tauri::WebviewWindow, to: String) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    let url = match to.as_str() {
        "issues" => "https://gitlab.com/johanproust/footnote/-/issues/new",
        "install" => "https://gitlab.com/johanproust/footnote/-/releases/permalink/latest",
        "email" => "mailto:johan.velocity.lab@pm.me?subject=Footnote",
        "litellm" => "https://models.litellm.ai",
        // The licence texts the Models screen explains (22 Nov 2026).
        "license:mit" => "https://opensource.org/license/mit",
        "license:apache-2.0" => "https://www.apache.org/licenses/LICENSE-2.0",
        "license:cc-by-nc-4.0" => "https://creativecommons.org/licenses/by-nc/4.0/",
        _ => return Err("unknown support address".into()),
    };
    tauri::async_runtime::spawn_blocking(move || open_outside(url.as_ref()))
        .await
        .map_err(|e| e.to_string())?
}

/// A measurement report the catalogue cites (`BENCHMARKS.md` or `BENCHMARKS.md#<anchor>`), as its page on the
/// project's site. Anything else (another file, `..`, a query or a scheme) gives `None`.
pub(crate) fn receipt_url(path: &str) -> Option<String> {
    let ok = match path.strip_prefix("BENCHMARKS.md") {
        Some("") => true,
        Some(rest) => rest.strip_prefix('#').is_some_and(|anchor| {
            (1..=80).contains(&anchor.len())
                && anchor
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        }),
        None => false,
    };
    ok.then(|| format!("https://gitlab.com/johanproust/footnote/-/blob/main/{path}"))
}

/// Open the measurement behind an option's cost (#472), on the project's site.
#[tauri::command]
pub(crate) async fn open_receipt(window: tauri::WebviewWindow, path: String) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    let url = receipt_url(&path).ok_or("not a measurement report")?;
    tauri::async_runtime::spawn_blocking(move || open_outside(url.as_ref()))
        .await
        .map_err(|e| e.to_string())?
}

/// Open the folder holding an agent's pending skill change, so the user can read its files before approving (#472). The
/// window names the skill only: the folder comes from the engine's `skills diff`, never from the page.
#[tauri::command]
pub(crate) async fn open_skill_folder(
    window: tauri::WebviewWindow,
    name: String,
    project: Option<String>,
) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut args = vec!["skills".to_string(), "diff".into(), name];
        if let Some(p) = project {
            args.extend(["--project".into(), p]);
        }
        let diff = run_footnote(args)?;
        let folder = PathBuf::from(
            diff["folder"]
                .as_str()
                .ok_or("the engine named no folder")?,
        );
        open_folder(&folder)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(all(unix, not(target_os = "macos")))]
fn pick_linux_terminal(path_var: &std::ffi::OsStr) -> Option<(PathBuf, &'static [&'static str])> {
    use std::os::unix::fs::PermissionsExt;
    const TERMINALS: &[(&str, &[&str])] = &[
        ("x-terminal-emulator", &["-e", "codex"]),
        ("gnome-terminal", &["--", "codex"]),
        ("konsole", &["-e", "codex"]),
        ("xfce4-terminal", &["-e", "codex"]),
        ("kitty", &["codex"]),
        ("alacritty", &["-e", "codex"]),
        ("wezterm", &["start", "--", "codex"]),
        ("xterm", &["-e", "codex"]),
    ];
    for &(name, args) in TERMINALS {
        for dir in std::env::split_paths(path_var) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(name);
            if candidate
                .metadata()
                .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
            {
                return Some((candidate, args));
            }
        }
    }
    None
}

pub(crate) fn resolve_known_project_path(projects: &Value, candidate: &Path) -> Option<PathBuf> {
    if !candidate.to_str().is_some_and(crate::allowlist::local_path) {
        return None;
    }
    let candidate = candidate.canonicalize().ok()?;
    projects["projects"].as_array()?.iter().find_map(|p| {
        let known = p["path"].as_str()?;
        if !crate::allowlist::local_path(known) {
            return None;
        }
        let known_canon = Path::new(known).canonicalize().ok()?;
        (known_canon == candidate).then_some(known_canon)
    })
}

#[cfg(test)]
pub(crate) fn is_known_project_path(projects: &Value, candidate: &Path) -> bool {
    resolve_known_project_path(projects, candidate).is_some()
}

/// Open a project's folder in the file manager (the Projects screen, 22 Nov 2026). Only a folder the engine's own project
/// list names opens, so the page cannot open an arbitrary path.
#[tauri::command]
pub(crate) async fn open_project_folder(
    window: tauri::WebviewWindow,
    path: String,
) -> Result<(), String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        if !crate::allowlist::local_path(&path) {
            return Err("not a Footnote project".into());
        }
        // Names and folders only: the full list reads git in every project, which the click does not need.
        let projects = run_footnote(vec!["projects".into(), "--quick".into()])?;
        let Some(known_path) = resolve_known_project_path(&projects, Path::new(&path)) else {
            return Err("not a Footnote project".into());
        };
        open_folder(&known_path)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Open a project source file at a specific line in the user's configured editor (#659).
/// Validates the path stays inside a known Footnote project root and returns a structured
/// fallback indicator when the file is missing or no editor is configured.
#[tauri::command]
pub(crate) async fn open_source_location(
    window: tauri::WebviewWindow,
    root: String,
    path: String,
    line: Option<u32>,
) -> Result<Value, String> {
    require_window(&window, MAIN_ONLY)?;
    tauri::async_runtime::spawn_blocking(move || {
        if !crate::allowlist::local_path(&root) {
            return Err("not a Footnote project".into());
        }
        let projects = run_footnote(vec!["projects".into(), "--quick".into()])?;
        let Some(known_root) = resolve_known_project_path(&projects, Path::new(&root)) else {
            return Err("not a Footnote project".into());
        };
        source_location::open_source_location(&known_root, &path, line).map(|o| o.to_json())
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(crate) fn paths_match(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_launch_hides_wrapper_console() {
        assert_eq!(CODEX_CREATION_FLAGS, crate::updater::CREATE_NO_WINDOW);
    }

    #[test]
    fn codex_command_passes_d_and_quotes_resolved_path() {
        let comspec = Path::new(r"C:\Windows\System32\cmd.exe");
        let (args, raw, flags) =
            codex_command(Path::new(r"\\?\C:\Program Files\Codex\codex.exe"), comspec).unwrap();
        assert_eq!(args, vec!["/d", "/c"]);
        assert_eq!(raw, r#"start "Codex" "C:\Program Files\Codex\codex.exe""#);
        assert_eq!(flags, CODEX_CREATION_FLAGS);

        let (shim_args, shim_raw, shim_flags) = codex_command(
            Path::new(r"\\?\C:\Users\me\AppData\Roaming\npm\codex.cmd"),
            comspec,
        )
        .unwrap();
        assert_eq!(shim_args, vec!["/d", "/s", "/c"]);
        assert_eq!(
            shim_raw,
            format!("\"\"{}\"\"", r"C:\Users\me\AppData\Roaming\npm\codex.cmd")
        );
        assert_eq!(shim_flags, CREATE_NEW_CONSOLE);

        assert!(codex_command(Path::new(r"C:\bad%path%\codex.exe"), comspec).is_err());
        assert!(codex_command(Path::new(r#"C:\bad"path\codex.exe"#), comspec).is_err());
    }

    #[test]
    fn resolve_known_project_path_returns_canonical_match() {
        let dir = std::env::temp_dir().join(format!("footnote-ext-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let expected = repo.canonicalize().unwrap();
        let projects = serde_json::json!({
            "projects": [{ "path": repo.to_string_lossy() }]
        });
        assert_eq!(
            resolve_known_project_path(&projects, &repo.join(".")),
            Some(expected)
        );
        assert_eq!(resolve_known_project_path(&projects, &dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_known_project_path_rejects_unc_and_device_paths() {
        for special in [
            r"\\server\share\repo",
            "//server/share/repo",
            r"\\.\pipe\footnote",
            r"\\?\C:\repo",
            r"\??\C:\repo",
            "C:repo",
            "-flag",
        ] {
            let projects = serde_json::json!({
                "projects": [{ "path": special }]
            });
            assert_eq!(
                resolve_known_project_path(&projects, Path::new(special)),
                None,
                "must reject {special}"
            );
        }
    }
}
