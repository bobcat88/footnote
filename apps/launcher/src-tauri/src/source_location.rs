// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Safe source-location validation and editor launch for the launcher (#659).
//!
//! All paths are validated as relative paths inside a known project root:
//! external absolute paths, `..` traversal, out-of-root symlinks/junctions,
//! and flag-like paths starting with `-` are refused. Editor commands are parsed
//! into separate argv tokens with zero shell interpolation.

use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(windows)]
use crate::updater::CREATE_NO_WINDOW;

/// Parsed editor command ready to spawn with separate argv tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// Outcome status of an open-source-location request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenStatus {
    Opened,
    MissingFile,
    NoEditor,
    SpawnError,
}

impl OpenStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::MissingFile => "missing_file",
            Self::NoEditor => "no_editor",
            Self::SpawnError => "spawn_error",
        }
    }
}

/// Structured result returned to the launcher UI so missing files or unconfigured
/// editors fall back cleanly to copying the `file:line` reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenOutcome {
    pub status: OpenStatus,
    pub opened: bool,
    pub fallback_copy: bool,
    pub reference: String,
    pub message: String,
    pub resolved_path: Option<PathBuf>,
}

impl OpenOutcome {
    pub fn to_json(&self) -> Value {
        json!({
            "status": self.status.as_str(),
            "opened": self.opened,
            "fallback_copy": self.fallback_copy,
            "reference": self.reference,
            "message": self.message,
        })
    }
}

fn format_reference(rel_path: &str, line: Option<u32>) -> String {
    match line {
        Some(l) if l > 0 => format!("{rel_path}:{l}"),
        _ => rel_path.to_string(),
    }
}

fn has_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Validate `rel_path` as a safe relative path inside `root`, returning:
/// - `Ok(Some(canon_file))` when the file exists inside `root`,
/// - `Ok(None)` when the path is valid and stays inside `root` but the file is missing/deleted,
/// - `Err(reason)` when the path is malformed, absolute, traverses `..`, starts with `-`,
///   or escapes `root` via a symlink or junction.
pub fn resolve_source_path(root: &Path, rel_path: &str) -> Result<Option<PathBuf>, String> {
    if rel_path.is_empty() {
        return Err("source path is empty".to_string());
    }
    if rel_path.chars().any(char::is_control) {
        return Err("source path contains control characters".to_string());
    }
    // On Windows `name:stream` addresses an NTFS alternate data stream, not a file name.
    if cfg!(windows) && rel_path.contains(':') {
        return Err("refusing ':' in a Windows source path".to_string());
    }
    let trimmed = rel_path.trim_start();
    if trimmed.starts_with('-') {
        return Err("refusing flag-like source path starting with '-'".to_string());
    }
    if rel_path.starts_with('/') || rel_path.starts_with('\\') || has_windows_drive_prefix(rel_path)
    {
        return Err("refusing external or absolute source path".to_string());
    }

    let canon_root = root
        .canonicalize()
        .map_err(|e| format!("invalid project root: {e}"))?;

    let normalized = rel_path.replace('\\', "/");
    let mut clean_rel = PathBuf::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err("refusing '..' path traversal".to_string());
        }
        clean_rel.push(part);
    }

    if clean_rel.as_os_str().is_empty() {
        return Err("source path resolves to project root".to_string());
    }

    for comp in clean_rel.components() {
        match comp {
            Component::Normal(_) => {}
            Component::ParentDir => return Err("refusing '..' path traversal".to_string()),
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {
                return Err("refusing non-relative source path".to_string());
            }
        }
    }

    // Check every existing prefix along the path so an intermediate symlink/junction
    // pointing outside `canon_root` is caught even when the leaf file is missing.
    let mut cursor = canon_root.clone();
    for comp in clean_rel.components() {
        cursor.push(comp);
        match std::fs::symlink_metadata(&cursor) {
            Ok(_) => {
                let canon_step = cursor
                    .canonicalize()
                    .map_err(|e| format!("cannot resolve path inside project root: {e}"))?;
                if !canon_step.starts_with(&canon_root) {
                    return Err("refusing symlink or junction outside project root".to_string());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot inspect source path: {e}")),
        }
    }

    let canon_file = cursor
        .canonicalize()
        .map_err(|e| format!("cannot resolve source file: {e}"))?;
    if !canon_file.starts_with(&canon_root) {
        return Err("refusing symlink or junction outside project root".to_string());
    }
    if !canon_file.is_file() {
        return Err("source target is not a file".to_string());
    }
    Ok(Some(canon_file))
}

const DISALLOWED_SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ash",
    "ksh",
    "csh",
    "tcsh",
    "cmd",
    "powershell",
    "pwsh",
    "wsl",
];

fn program_stem(program: &str) -> String {
    let file_name = Path::new(program)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.to_string());
    let lower = file_name.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .or_else(|| lower.strip_suffix(".com"))
        .unwrap_or(&lower)
        .to_string()
}

/// Split an explicit editor command into separate argv tokens without invoking a shell.
pub fn parse_editor_tokens(raw: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => {
                quote = None;
                in_token = true;
            }
            Some('"') if c == '\\' => {
                if let Some(&next) = chars.peek()
                    && (next == '"' || next == '\\')
                {
                    current.push(next);
                    chars.next();
                } else {
                    current.push(c);
                }
            }
            Some(_) => current.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_token = true;
            }
            None if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            None => {
                current.push(c);
                in_token = true;
            }
        }
    }

    if quote.is_some() {
        return Err("unclosed quote in editor command".to_string());
    }
    if in_token {
        tokens.push(current);
    }
    if tokens.is_empty() {
        return Err("editor command is empty".to_string());
    }

    let stem = program_stem(&tokens[0]);
    if DISALLOWED_SHELLS.contains(&stem.as_str()) {
        return Err(format!(
            "refusing shell interpreter '{stem}' as editor command"
        ));
    }

    Ok(tokens)
}

/// The path as an editor wants it: the verbatim `\\?\` prefix `canonicalize` adds on Windows is dropped (`\\?\UNC\h\s`
/// becomes `\\h\s`), since many editors cannot open it.
pub fn editor_path(file: &Path) -> String {
    let s = file.to_string_lossy();
    if let Some(rest) = s
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| s.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.into_owned()
    }
}

/// Replace `{file}` and `{line}` in one left-to-right pass, so a placeholder that appears inside the substituted file
/// name is never expanded again.
fn expand_template(token: &str, file: &str, line: &str) -> String {
    let mut out = String::with_capacity(token.len() + file.len());
    let mut rest = token;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some(t) = tail.strip_prefix("{file}") {
            out.push_str(file);
            rest = t;
        } else if let Some(t) = tail.strip_prefix("{line}") {
            out.push_str(line);
            rest = t;
        } else {
            out.push('{');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Build an `EditorCommand` with separate argv tokens for opening `file` at `line`.
pub fn build_editor_command(
    editor_raw: &str,
    file: &Path,
    line: Option<u32>,
) -> Result<EditorCommand, String> {
    let mut tokens = parse_editor_tokens(editor_raw)?;
    let program = tokens.remove(0);
    let file_str = editor_path(file);
    let line_num = line.filter(|&l| l > 0);
    let line_str = line_num.unwrap_or(1).to_string();

    let has_placeholders = tokens
        .iter()
        .any(|t| t.contains("{file}") || t.contains("{line}"));

    if has_placeholders {
        let args = tokens
            .into_iter()
            .map(|t| expand_template(&t, &file_str, &line_str))
            .collect();
        return Ok(EditorCommand { program, args });
    }

    let mut args = tokens;
    let stem = program_stem(&program);
    match stem.as_str() {
        "code" | "code-insiders" | "codium" | "cursor" | "windsurf" => {
            if let Some(l) = line_num {
                args.push("--goto".to_string());
                args.push(format!("{file_str}:{l}"));
            } else {
                args.push(file_str);
            }
        }
        "subl" | "sublime_text" | "zed" | "zeditor" => {
            if let Some(l) = line_num {
                args.push(format!("{file_str}:{l}"));
            } else {
                args.push(file_str);
            }
        }
        "hx" | "helix" | "nvim" | "vim" | "vi" | "nano" | "emacs" | "kate" => {
            if let Some(l) = line_num {
                args.push(format!("+{l}"));
            }
            args.push(file_str);
        }
        "idea" | "idea64" | "rustrover" | "rustrover64" | "clion" | "clion64" | "pycharm"
        | "pycharm64" | "webstorm" | "goland" => {
            if let Some(l) = line_num {
                args.push("--line".to_string());
                args.push(l.to_string());
            }
            args.push(file_str);
        }
        "notepad++" => {
            if let Some(l) = line_num {
                args.push(format!("-n{l}"));
            }
            args.push(file_str);
        }
        _ => {
            args.push(file_str);
        }
    }

    Ok(EditorCommand { program, args })
}

/// Terminal editors need an interactive console. The launcher has none, so on Windows they are not spawned: a
/// hidden, stdin-less process would be reported as opened while the user sees nothing.
fn is_terminal_editor(program: &str) -> bool {
    matches!(
        program_stem(program).as_str(),
        "hx" | "helix" | "nvim" | "vim" | "vi" | "nano" | "emacs"
    )
}

#[cfg(any(windows, test))]
pub(crate) fn is_cmd_shim(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// Resolve a bare program name through `pathext` on the absolute entries of `path_var`.
/// Relative entries (including the current directory) are skipped so a planted file in the cwd never wins.
/// Names that already contain a path separator are left to the OS.
#[cfg(any(windows, test))]
pub fn resolve_program_in(
    program: &str,
    path_var: &std::ffi::OsStr,
    pathext: &str,
) -> Option<PathBuf> {
    if program.contains(['/', '\\']) || program.is_empty() {
        return None;
    }
    let mut exts: Vec<String> = pathext
        .split(';')
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), ".exe" | ".cmd" | ".bat" | ".com"))
        .collect();
    if exts.is_empty() {
        exts = [".com", ".exe", ".bat", ".cmd"].map(String::from).to_vec();
    }
    let has_known_ext = exts
        .iter()
        .any(|e| program.to_ascii_lowercase().ends_with(e));
    for dir in std::env::split_paths(path_var) {
        if !dir.is_absolute() {
            continue;
        }
        if has_known_ext {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        for ext in &exts {
            let candidate = dir.join(format!("{program}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Build the `cmd.exe /d /s /c` tail for a `.cmd`/`.bat` shim. Every token is double-quoted, which makes
/// `& | ^ ( ) !` and spaces literal. `"`, `%` and line breaks cannot be quoted safely for cmd, so they are refused.
#[cfg(any(windows, test))]
pub fn cmd_shim_command_line(shim: &Path, args: &[String]) -> Result<String, String> {
    let mut line = String::from("\"");
    for (i, tok) in std::iter::once(editor_path(shim))
        .chain(args.iter().cloned())
        .enumerate()
    {
        if tok
            .chars()
            .any(|c| matches!(c, '"' | '%' | '\r' | '\n' | '\0'))
        {
            return Err(format!(
                "refusing editor argument with a quote, '%' or line break for a .cmd shim: {tok}"
            ));
        }
        if i > 0 {
            line.push(' ');
        }
        line.push('"');
        line.push_str(&tok);
        line.push('"');
    }
    line.push('"');
    Ok(line)
}

/// Resolve the configured editor command from an explicit override or environment variables.
pub fn configured_editor() -> Option<String> {
    for key in ["FOOTNOTE_EDITOR", "VISUAL", "EDITOR"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Validate `rel_path` under `root`, build the editor command, and spawn it via `spawn_fn`.
pub fn open_source_location_with<F>(
    root: &Path,
    rel_path: &str,
    line: Option<u32>,
    editor: Option<&str>,
    spawn_fn: F,
) -> Result<OpenOutcome, String>
where
    F: FnOnce(&EditorCommand) -> std::io::Result<()>,
{
    let resolved = resolve_source_path(root, rel_path)?;
    let reference = format_reference(rel_path, line);

    let Some(canon_file) = resolved else {
        return Ok(OpenOutcome {
            status: OpenStatus::MissingFile,
            opened: false,
            fallback_copy: true,
            reference: reference.clone(),
            message: format!("Source file not found: {reference}"),
            resolved_path: None,
        });
    };

    let Some(editor_cmd_str) = editor.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(OpenOutcome {
            status: OpenStatus::NoEditor,
            opened: false,
            fallback_copy: true,
            reference,
            message: "No editor configured (set FOOTNOTE_EDITOR, VISUAL, or EDITOR)".to_string(),
            resolved_path: Some(canon_file),
        });
    };

    let cmd = build_editor_command(editor_cmd_str, &canon_file, line)?;
    if cfg!(windows) && is_terminal_editor(&cmd.program) {
        return Ok(OpenOutcome {
            status: OpenStatus::NoEditor,
            opened: false,
            fallback_copy: true,
            reference,
            message: format!(
                "'{}' is a terminal editor and cannot be opened from the launcher; set FOOTNOTE_EDITOR to a graphical editor or copy the reference",
                cmd.program
            ),
            resolved_path: Some(canon_file),
        });
    }
    match spawn_fn(&cmd) {
        Ok(()) => Ok(OpenOutcome {
            status: OpenStatus::Opened,
            opened: true,
            fallback_copy: false,
            reference: reference.clone(),
            message: format!("Opened {reference}"),
            resolved_path: Some(canon_file),
        }),
        Err(e) => Ok(OpenOutcome {
            status: OpenStatus::SpawnError,
            opened: false,
            fallback_copy: true,
            reference,
            message: format!("Could not launch editor '{}': {e}", cmd.program),
            resolved_path: Some(canon_file),
        }),
    }
}

#[cfg(any(windows, test))]
fn resolve_editor_program(
    program: &str,
    path_var: Option<&std::ffi::OsStr>,
    pathext: &str,
) -> std::io::Result<PathBuf> {
    if program.ends_with(['.', ' ']) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing editor path with trailing '.' or space: '{program}'"),
        ));
    }
    if program.contains(['/', '\\']) {
        return Ok(PathBuf::from(program));
    }
    path_var
        .and_then(|p| resolve_program_in(program, p, pathext))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("editor '{program}' not found on PATH"),
            )
        })
}

/// The process to run: on Windows a bare name is resolved through `PATHEXT` and `.cmd`/`.bat` shims run via
/// `cmd.exe /d /s /c` with quoted arguments; elsewhere the program is run directly.
fn editor_process(cmd: &EditorCommand) -> std::io::Result<Command> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let pathext = std::env::var("PATHEXT").unwrap_or_default();
        let resolved =
            resolve_editor_program(&cmd.program, std::env::var_os("PATH").as_deref(), &pathext)?;
        if is_cmd_shim(&resolved) {
            let tail = cmd_shim_command_line(&resolved, &cmd.args)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
            let comspec = crate::external::WindowsSystemTool::Cmd
                .resolve()
                .map_err(std::io::Error::other)?;
            let mut c = Command::new(comspec);
            c.args(["/d", "/s", "/c"]).raw_arg(tail);
            return Ok(c);
        }
        let mut c = Command::new(resolved);
        c.args(&cmd.args);
        Ok(c)
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new(&cmd.program);
        c.args(&cmd.args);
        Ok(c)
    }
}

/// Validate `rel_path` under `root` and launch the configured editor directly via `Command`.
pub fn open_source_location(
    root: &Path,
    rel_path: &str,
    line: Option<u32>,
) -> Result<OpenOutcome, String> {
    let editor = configured_editor();
    open_source_location_with(root, rel_path, line, editor.as_deref(), |cmd| {
        let mut proc_cmd = editor_process(cmd)?;
        proc_cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            proc_cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = proc_cmd.spawn()?;
        // Reap the editor when it exits so it never lingers as a zombie; nothing waits on it here.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Result<Self, String> {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "footnote-src-loc-{label}-{}-{seq}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).map_err(|e| format!("create temp dir: {e}"))?;
            Ok(Self { path: dir })
        }

        fn write_file(&self, rel: &str, content: &str) -> Result<PathBuf, String> {
            let target = self.path.join(rel);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("create parent: {e}"))?;
            }
            std::fs::write(&target, content).map_err(|e| format!("write file: {e}"))?;
            Ok(target)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn opens_homonym_paths_distinctly_with_separate_argv() -> Result<(), String> {
        let tmp = TempDir::new("homonym")?;
        let file_a = tmp.write_file("crates/alpha/src/lib.rs", "pub fn run() {}\n")?;
        let file_b = tmp.write_file("crates/beta/src/lib.rs", "pub fn run() {}\n")?;
        let canon_a = file_a.canonicalize().map_err(|e| e.to_string())?;
        let canon_b = file_b.canonicalize().map_err(|e| e.to_string())?;

        let spawned: RefCell<Vec<EditorCommand>> = RefCell::new(Vec::new());
        let out_a = open_source_location_with(
            &tmp.path,
            "crates/alpha/src/lib.rs",
            Some(12),
            Some("code --reuse-window"),
            |cmd| {
                spawned.borrow_mut().push(cmd.clone());
                Ok(())
            },
        )?;
        let out_b = open_source_location_with(
            &tmp.path,
            "crates/beta/src/lib.rs",
            Some(44),
            Some("code --reuse-window"),
            |cmd| {
                spawned.borrow_mut().push(cmd.clone());
                Ok(())
            },
        )?;

        assert_eq!(out_a.status, OpenStatus::Opened);
        assert_eq!(out_b.status, OpenStatus::Opened);
        assert_eq!(out_a.reference, "crates/alpha/src/lib.rs:12");
        assert_eq!(out_b.reference, "crates/beta/src/lib.rs:44");
        assert_ne!(out_a.resolved_path, out_b.resolved_path);

        let cmds = spawned.borrow();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].program, "code");
        assert_eq!(
            cmds[0].args,
            vec![
                "--reuse-window".to_string(),
                "--goto".to_string(),
                format!("{}:12", editor_path(&canon_a))
            ]
        );
        assert_eq!(
            cmds[1].args,
            vec![
                "--reuse-window".to_string(),
                "--goto".to_string(),
                format!("{}:44", editor_path(&canon_b))
            ]
        );
        Ok(())
    }

    #[test]
    fn preserves_spaces_in_paths_and_editor_executable() -> Result<(), String> {
        let tmp = TempDir::new("spaces")?;
        let file = tmp.write_file("src/my module/hello world.rs", "fn main() {}\n")?;
        let canon = file.canonicalize().map_err(|e| e.to_string())?;

        let spawned: RefCell<Option<EditorCommand>> = RefCell::new(None);
        let outcome = open_source_location_with(
            &tmp.path,
            "src/my module/hello world.rs",
            Some(7),
            Some("\"C:/Program Files/Editor/zed.exe\" --wait"),
            |cmd| {
                *spawned.borrow_mut() = Some(cmd.clone());
                Ok(())
            },
        )?;

        assert!(outcome.opened);
        let cmd = spawned
            .into_inner()
            .ok_or_else(|| "expected editor command".to_string())?;
        assert_eq!(cmd.program, "C:/Program Files/Editor/zed.exe");
        assert_eq!(
            cmd.args,
            vec!["--wait".to_string(), format!("{}:7", editor_path(&canon))]
        );
        Ok(())
    }

    #[test]
    fn missing_or_deleted_file_returns_structured_fallback_without_spawning() -> Result<(), String>
    {
        let tmp = TempDir::new("missing")?;
        let spawned = RefCell::new(false);

        let outcome = open_source_location_with(
            &tmp.path,
            "src/deleted_file.rs",
            Some(99),
            Some("code"),
            |_| {
                *spawned.borrow_mut() = true;
                Ok(())
            },
        )?;

        assert!(!*spawned.borrow());
        assert_eq!(outcome.status, OpenStatus::MissingFile);
        assert!(!outcome.opened);
        assert!(outcome.fallback_copy);
        assert_eq!(outcome.reference, "src/deleted_file.rs:99");
        let json = outcome.to_json();
        assert_eq!(json["status"], "missing_file");
        assert_eq!(json["fallback_copy"], true);
        Ok(())
    }

    #[test]
    fn no_editor_configured_returns_fallback_without_spawning() -> Result<(), String> {
        let tmp = TempDir::new("no-editor")?;
        tmp.write_file("src/lib.rs", "pub fn x() {}\n")?;
        let spawned = RefCell::new(false);

        let outcome = open_source_location_with(&tmp.path, "src/lib.rs", Some(5), None, |_| {
            *spawned.borrow_mut() = true;
            Ok(())
        })?;

        assert!(!*spawned.borrow());
        assert_eq!(outcome.status, OpenStatus::NoEditor);
        assert!(!outcome.opened);
        assert!(outcome.fallback_copy);
        assert_eq!(outcome.reference, "src/lib.rs:5");
        Ok(())
    }

    #[test]
    fn editor_path_drops_the_verbatim_prefix() {
        assert_eq!(editor_path(Path::new(r"\\?\C:\p\a.rs")), r"C:\p\a.rs");
        assert_eq!(editor_path(Path::new(r"\\?\UNC\h\s\a.rs")), r"\\h\s\a.rs");
        assert_eq!(editor_path(Path::new("/p/a.rs")), "/p/a.rs");
    }

    #[test]
    fn editor_path_drops_lowercase_unc_verbatim_prefix() {
        assert_eq!(editor_path(Path::new(r"\\?\unc\h\s\a.rs")), r"\\h\s\a.rs");
    }

    #[test]
    fn placeholders_expand_in_one_pass() -> Result<(), String> {
        // A file name that itself spells `{line}` must stay literal.
        let cmd = build_editor_command("ed {file} {line}", Path::new("/p/{line}.rs"), Some(3))?;
        assert_eq!(cmd.args, vec!["/p/{line}.rs".to_string(), "3".to_string()]);
        assert_eq!(expand_template("a{x}{file", "F", "1"), "a{x}{file");
        Ok(())
    }

    #[test]
    fn refuses_del_c1_controls_and_windows_streams() -> Result<(), String> {
        let tmp = TempDir::new("ctl")?;
        tmp.write_file("src/lib.rs", "x\n")?;
        for bad in ["src/li\u{7f}b.rs", "src/li\u{85}b.rs", "src/li\u{9f}b.rs"] {
            assert!(resolve_source_path(&tmp.path, bad).is_err(), "{bad:?}");
        }
        if cfg!(windows) {
            assert!(resolve_source_path(&tmp.path, "src/lib.rs:stream").is_err());
        }
        Ok(())
    }

    #[test]
    fn refuses_parent_traversal_and_external_absolute_paths() -> Result<(), String> {
        let tmp = TempDir::new("traversal")?;
        tmp.write_file("src/lib.rs", "pub fn ok() {}\n")?;

        for bad in [
            "../secret.txt",
            "src/../../etc/passwd",
            "src\\..\\..\\secret.txt",
            "/etc/passwd",
            "\\Windows\\System32\\cmd.exe",
            "C:\\Windows\\System32\\cmd.exe",
            "D:/outside/file.rs",
            "\\\\server\\share\\file.rs",
        ] {
            let res = resolve_source_path(&tmp.path, bad);
            assert!(res.is_err(), "expected refusal for {bad}");
        }
        Ok(())
    }

    #[test]
    fn refuses_injected_flag_paths_and_shell_interpreters() -> Result<(), String> {
        let tmp = TempDir::new("flags")?;
        tmp.write_file("src/lib.rs", "pub fn ok() {}\n")?;

        for bad in ["-e", "--goto=foo", "  --version", "-"] {
            let res = resolve_source_path(&tmp.path, bad);
            assert!(res.is_err(), "expected flag refusal for {bad}");
        }

        for shell in [
            "sh -c",
            "bash",
            "cmd /C",
            "cmd.com /C",
            "cmd.exe. /C",
            "cmd.exe ",
            "cmd. ",
            "powershell.exe",
            "powershell.com",
            "pwsh",
            "pwsh.exe..",
        ] {
            let res = parse_editor_tokens(shell);
            assert!(res.is_err(), "expected shell refusal for {shell}");
        }
        Ok(())
    }

    #[test]
    fn refuses_out_of_root_symlink() -> Result<(), String> {
        let root = TempDir::new("sym-root")?;
        let outside = TempDir::new("sym-outside")?;
        let secret = outside.write_file("secret.rs", "const SECRET: &str = \"x\";\n")?;
        let link_path = root.path.join("src").join("escape.rs");
        if let Some(parent) = link_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }

        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(&secret, &link_path);
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_file(&secret, &link_path);

        if let Err(e) = link_res {
            // On Windows without Developer Mode, symlink_file may return ERROR_PRIVILEGE_NOT_HELD (os error 1314).
            if cfg!(windows) && e.raw_os_error() == Some(1314) {
                return Ok(());
            }
            return Err(format!("create symlink: {e}"));
        }

        let res = resolve_source_path(&root.path, "src/escape.rs");
        assert!(res.is_err(), "expected out-of-root symlink to be refused");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn terminal_editor_never_reports_opened_on_windows() -> Result<(), String> {
        let tmp = TempDir::new("terminal")?;
        tmp.write_file("src/lib.rs", "pub fn x() {}\n")?;
        for editor in ["nvim", "vim", "vi", "hx", "nano", "emacs"] {
            let spawned = RefCell::new(0u32);
            let out =
                open_source_location_with(&tmp.path, "src/lib.rs", Some(3), Some(editor), |_| {
                    *spawned.borrow_mut() += 1;
                    Ok(())
                })?;
            assert_ne!(
                out.status,
                OpenStatus::Opened,
                "{editor} must not report Opened"
            );
            assert_eq!(out.status, OpenStatus::NoEditor, "{editor}");
            assert!(!out.opened && out.fallback_copy, "{editor}");
            assert_eq!(*spawned.borrow(), 0, "{editor} must not be spawned hidden");
        }
        Ok(())
    }

    #[test]
    fn code_resolves_to_code_cmd_via_pathext() -> Result<(), String> {
        let tmp = TempDir::new("pathext")?;
        let shim = tmp.write_file("bin/code.cmd", "@echo off\r\n")?;
        let path = std::env::join_paths([tmp.path.join("bin")]).map_err(|e| e.to_string())?;
        let got = resolve_program_in("code", &path, ".COM;.EXE;.BAT;.CMD");
        assert_eq!(got, Some(shim));
        assert!(is_cmd_shim(&got.unwrap_or_default()));
        Ok(())
    }

    #[test]
    fn resolve_skips_relative_path_entries() -> Result<(), String> {
        let tmp = TempDir::new("relpath")?;
        tmp.write_file("code.cmd", "@echo off\r\n")?;
        let path = std::env::join_paths([PathBuf::from("."), PathBuf::new()])
            .map_err(|e| e.to_string())?;
        assert_eq!(resolve_program_in("code", &path, ".EXE;.CMD"), None);
        Ok(())
    }

    #[test]
    fn resolve_editor_program_rejects_bare_relative_path_and_keeps_explicit_path()
    -> Result<(), String> {
        let tmp = TempDir::new("editor-resolve")?;
        let shim = tmp.write_file("bin/code.cmd", "@echo off\r\n")?;
        let rel_path = std::env::join_paths([PathBuf::from("."), PathBuf::new()])
            .map_err(|e| e.to_string())?;
        let err = resolve_editor_program("code", Some(&rel_path), ".EXE;.CMD")
            .expect_err("bare name on relative-only PATH must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        let err_none = resolve_editor_program("code", None, ".EXE;.CMD")
            .expect_err("bare name with missing PATH must fail");
        assert_eq!(err_none.kind(), std::io::ErrorKind::NotFound);

        let abs_path = std::env::join_paths([tmp.path.join("bin")]).map_err(|e| e.to_string())?;
        assert_eq!(
            resolve_editor_program("code", Some(&abs_path), ".EXE;.CMD")
                .map_err(|e| e.to_string())?,
            shim
        );

        let explicit = shim.to_string_lossy().into_owned();
        assert_eq!(
            resolve_editor_program(&explicit, Some(&rel_path), ".EXE;.CMD")
                .map_err(|e| e.to_string())?,
            shim
        );
        for bad in [
            format!("{explicit}."),
            format!("{explicit} "),
            "code.".to_string(),
            "code ".to_string(),
        ] {
            let err = resolve_editor_program(&bad, Some(&abs_path), ".EXE;.CMD")
                .expect_err("trailing dot or space must be refused");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
        }
        Ok(())
    }

    #[test]
    fn cmd_shim_quotes_spaces_and_ampersand() -> Result<(), String> {
        let shim = PathBuf::from(r"C:\Program Files\Tools\code.cmd");
        let args = vec![
            "--goto".to_string(),
            r"C:\a b\x & calc ^ (1)!.rs:3".to_string(),
        ];
        let line = cmd_shim_command_line(&shim, &args)?;
        assert_eq!(
            line,
            r##"+"C:\Program Files\Tools\code.cmd" "--goto" "C:\a b\x & calc ^ (1)!.rs:3"+"##
                .replace('+', "\"")
        );
        assert!(cmd_shim_command_line(&shim, &["a\"b".to_string()]).is_err());
        assert!(cmd_shim_command_line(&shim, &["%PATH%".to_string()]).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn cmd_shim_passes_ampersand_path_without_running_a_second_command() -> Result<(), String> {
        let tmp = TempDir::new("shimrun")?;
        let shim = tmp.write_file(
            "bin dir/ed.cmd",
            "@echo off\r\n>\"%~dp0out.txt\" echo \"%~1\"\r\n",
        )?;
        let arg = tmp.path.join("a b & echo pwned > pwned.txt.rs");
        let cmd = EditorCommand {
            program: shim.to_string_lossy().into_owned(),
            args: vec![arg.to_string_lossy().into_owned()],
        };
        let status = editor_process(&cmd)
            .map_err(|e| e.to_string())?
            .status()
            .map_err(|e| e.to_string())?;
        assert!(status.success());
        let out =
            std::fs::read_to_string(tmp.path.join("bin dir/out.txt")).map_err(|e| e.to_string())?;
        assert_eq!(out.trim_end().trim_matches('"'), arg.to_string_lossy());
        assert!(
            !tmp.path.join("pwned.txt.rs").exists()
                && !tmp.path.join("bin dir/pwned.txt.rs").exists()
        );
        Ok(())
    }
}
