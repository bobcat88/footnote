use assert_cmd::Command;
use serde_json::Value;
use std::fs;

fn bin() -> std::path::PathBuf {
    assert_cmd::cargo::cargo_bin!("footnote").to_path_buf()
}

#[test]
fn grep_respects_footnoteignore_on_walks_direct_files_and_globs() {
    use std::path::Path;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    fs::create_dir_all(root.join("private")).unwrap();
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join(".footnoteignore"), "/private/\n").unwrap();
    fs::write(root.join(".gitignore"), "legacy.txt\n").unwrap();
    fs::write(root.join("nested/.footnoteignore"), "hidden.txt\n").unwrap();
    fs::create_dir(root.join("private/.git")).unwrap();
    for file in [
        "public.txt",
        "legacy.txt",
        "private/file.txt",
        "nested/hidden.txt",
    ] {
        fs::write(root.join(file), "synthetic_marker\n").unwrap();
    }

    let search = |path: &Path, glob: Option<&str>| {
        let mut cmd = Command::new(bin());
        cmd.env("FOOTNOTE_STATE_DIR", dir.path().join("state"))
            .args(["grep", "synthetic_marker"])
            .arg(path)
            .arg("--json");
        if let Some(glob) = glob {
            cmd.args(["--glob", glob]);
        }
        let out = cmd.assert().success();
        serde_json::from_slice::<Value>(&out.get_output().stdout).unwrap()
    };

    let plain = search(&root, None);
    assert_eq!(plain["total_matches"], 1, "{plain}");
    assert_eq!(plain["matches"][0]["file"], "public.txt");
    assert_eq!(search(&root.join("private"), None)["total_matches"], 0);
    assert_eq!(
        search(&root.join("private/file.txt"), None)["total_matches"],
        0
    );
    #[cfg(windows)]
    assert_eq!(
        search(&root.join("PRIVATE/file.txt"), None)["total_matches"],
        0
    );
    assert_eq!(
        search(&root.join("nested/hidden.txt"), None)["total_matches"],
        0
    );
    let by_glob = search(&root, Some("*.txt"));
    assert_eq!(by_glob["total_matches"], 2, "{by_glob}");
    assert_eq!(by_glob["matches"][0]["file"], "legacy.txt");

    let alias = root.join("alias");
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("private"), &alias).unwrap();
    #[cfg(windows)]
    Command::new(footnote_core::windows_system_executable("cmd.exe").unwrap())
        .args(["/C", "mklink", "/J"])
        .arg(&alias)
        .arg(root.join("private"))
        .assert()
        .success();
    assert_eq!(search(&alias.join("file.txt"), None)["total_matches"], 0);
    assert_eq!(search(&alias, None)["total_matches"], 0);
}

#[test]
fn grep_honors_gitignore_annotates_symbols_and_spills_overflow_to_handle() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("ignored_dir")).unwrap();
    fs::create_dir_all(&state).unwrap();

    fs::write(repo.join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn compute_score(x: i32) -> i32 {\n    let magic_marker = x * 2;\n    magic_marker + 1\n}\n\npub fn other_fn() -> i32 {\n    let magic_marker = 7;\n    magic_marker\n}\n",
    )
    .unwrap();
    fs::write(repo.join("ignored_dir/skip.rs"), "let magic_marker = 99;\n").unwrap();
    fs::write(repo.join("debug.log"), "magic_marker in ignored log\n").unwrap();
    // Binary file containing NUL byte must be skipped
    fs::write(repo.join("src/blob.bin"), b"\x00magic_marker\x00").unwrap();

    // Index with Footnote Code so `footnote grep` annotates matches with enclosing symbols
    Command::new(bin())
        .env("FOOTNOTE_STATE_DIR", &state)
        .args(["code-index"])
        .arg(&repo)
        .assert()
        .success();

    // 1. JSON mode with symbol annotations & .gitignore pruning
    let out = Command::new(bin())
        .env("FOOTNOTE_STATE_DIR", &state)
        .args(["grep", "magic_marker"])
        .arg(&repo)
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["total_matches"], 4);
    assert_eq!(v["total_files"], 1);
    assert_eq!(v["annotated_symbols"], 4);
    assert_eq!(v["truncated"], false);
    let first = &v["matches"][0];
    assert_eq!(first["file"], "src/lib.rs");
    assert_eq!(first["line"], 2);
    assert!(
        first["symbol"]
            .as_str()
            .is_some_and(|s| s.contains("compute_score")),
        "expected enclosing symbol compute_score, got {first}"
    );

    // 2. Compact text mode with --limit 2 spills full output to `footnote output <id>`
    let out2 = Command::new(bin())
        .env("FOOTNOTE_STATE_DIR", &state)
        .args(["grep", "magic_marker"])
        .arg(&repo)
        .args(["--limit", "2"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(out2).unwrap();
    assert!(
        !text.trim_end().ends_with("null"),
        "unexpected trailing null: {text}"
    );
    assert!(text.contains("src/lib.rs (2)"), "{text}");
    assert!(text.contains("[fn compute_score"), "{text}");
    assert!(text.contains("truncated (2/4 matches"), "{text}");
    // Extract handle id and verify `footnote output <id> --grep other_fn` retrieves line 7!
    let handle = text
        .split('`')
        .find(|s| s.starts_with("h-"))
        .expect("handle id in truncated notice");
    let retrieved = Command::new(bin())
        .env("FOOTNOTE_STATE_DIR", &state)
        .args(["output", handle, "--grep", "other_fn"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let rtext = String::from_utf8(retrieved).unwrap();
    assert!(rtext.contains("other_fn"), "{rtext}");

    // 3. Fail-closed secret guard: matches containing credential-like tokens are never persisted to handle
    fs::write(
        repo.join("src/secret.txt"),
        "a=1\nb=2\ntoken=ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD\n",
    )
    .unwrap();
    let out3 = Command::new(bin())
        .env("FOOTNOTE_STATE_DIR", &state)
        .args(["grep", "="])
        .arg(&repo)
        .args(["--limit", "1", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v3: Value = serde_json::from_slice(&out3).unwrap();
    assert_eq!(v3["truncated"], true);
    assert_eq!(v3["secret_redacted"], true);
    assert!(v3["handle"].is_null());
}
