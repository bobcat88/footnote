//! #353: inside WSL, `status`, `install --lean` and `gain --missed` say when an agent on the shell `PATH` is the Windows program.
//! The Windows program is stood in for by a file that starts with `MZ`; WSL by `WSL_DISTRO_NAME`.
use assert_cmd::Command;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::{fs, path::PathBuf};
use tempfile::TempDir;

struct Env {
    home: TempDir,
    state: TempDir,
    bin: PathBuf,
}

fn exec(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A home with no agent folders and a `PATH` of one folder: a Windows `claude`, a Linux `codex`, no `agy`.
fn env() -> Env {
    let home = TempDir::new().unwrap();
    let bin = home.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    exec(&bin.join("claude"), b"MZ\x90\0");
    exec(&bin.join("codex"), b"\x7fELF\x02\x01\x01\0");
    Env {
        home,
        state: TempDir::new().unwrap(),
        bin,
    }
}

fn run(e: &Env, wsl: bool, args: &[&str]) -> Value {
    let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    c.env("HOME", e.home.path())
        .env("USERPROFILE", e.home.path())
        .env("CLAUDE_CONFIG_DIR", e.home.path().join(".claude"))
        .env("CODEX_HOME", e.home.path().join(".codex"))
        .env("GEMINI_HOME", e.home.path().join(".gemini"))
        .env("FOOTNOTE_STATE_DIR", e.state.path())
        .env(
            "FOOTNOTE_POLICY_FILE",
            e.state.path().join("no-policy.json"),
        )
        .env("PATH", &e.bin)
        .args(args);
    if wsl {
        c.env("WSL_DISTRO_NAME", "Test");
    }
    serde_json::from_slice(&c.assert().success().get_output().stdout).unwrap()
}

fn expected(tool: &str, name: &str, path: &Path) -> String {
    format!(
        "`{tool}` here starts the Windows {name} ({}). Its sessions run on Windows: memory works through wsl.exe, but Lean and footnote gain are off for it. To run it natively in WSL, see WSL.md, Agents inside WSL.",
        fs::canonicalize(path).unwrap().display()
    )
}

#[test]
fn status_lists_the_agents_in_wsl() {
    let e = env();
    let v = run(&e, true, &["status"]);
    let claude = e.bin.join("claude");
    assert_eq!(v["wsl"]["agents"]["claude"]["runs"], "windows", "{v}");
    assert_eq!(
        v["wsl"]["agents"]["claude"]["path"],
        fs::canonicalize(&claude).unwrap().display().to_string()
    );
    assert_eq!(v["wsl"]["agents"]["codex"]["runs"], "linux", "{v}");
    assert_eq!(v["wsl"]["agents"]["agy"]["runs"], "missing", "{v}");
    assert_eq!(v["wsl"]["agents"]["agy"]["path"], Value::Null);
    assert_eq!(
        v["wsl"]["warnings"],
        serde_json::json!([expected("claude", "Claude Code", &claude)])
    );
}

#[test]
fn lean_install_warns_in_wsl_and_changes_nothing_in_a_dry_run() {
    let e = env();
    let v = run(&e, true, &["install", "--lean", "--dry-run"]);
    let want = expected("claude", "Claude Code", &e.bin.join("claude"));
    let warnings = v["warnings"].as_array().unwrap();
    assert_eq!(
        warnings.iter().filter(|w| **w == want.as_str()).count(),
        1,
        "{v}"
    );
    assert!(
        !warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("`codex`")),
        "{v}"
    );
    assert!(!e.home.path().join(".claude").exists());
}

#[test]
fn gain_missed_names_the_windows_agent_when_no_session_was_found() {
    let e = env();
    let v = run(&e, true, &["gain", "--missed"]);
    assert_eq!(v["missed"]["files_scanned"], 0, "{v}");
    let note = v["missed"]["wsl_note"].as_str().expect("wsl_note");
    assert!(
        note.contains(&expected("claude", "Claude Code", &e.bin.join("claude"))),
        "{note}"
    );
}

#[test]
fn nothing_is_said_without_a_windows_agent() {
    let e = env();
    fs::remove_file(e.bin.join("claude")).unwrap();
    let st = run(&e, true, &["status"]);
    assert_eq!(st["wsl"]["warnings"], serde_json::json!([]), "{st}");
    assert_eq!(st["wsl"]["agents"]["claude"]["runs"], "missing", "{st}");
    let gain = run(&e, true, &["gain", "--missed"]);
    assert!(gain["missed"].get("wsl_note").is_none(), "{gain}");
    let lean = run(&e, true, &["install", "--lean", "--dry-run"]);
    assert!(!lean["warnings"].to_string().contains("Windows"), "{lean}");
}
