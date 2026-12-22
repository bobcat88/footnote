use crate::common;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;
use std::time::Duration;

const SCRUB_GIT_ENV: [&str; 4] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
];

fn run_readiness(state: &Path, cwd: &Path, args: &[&str]) -> std::process::Output {
    let mut cmd = common::cli_cmd(state);
    cmd.current_dir(cwd)
        .arg("readiness")
        .args(args)
        .timeout(Duration::from_secs(120))
        .output()
        .unwrap()
}

fn write_file(root: &Path, rel: &str, body: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, body).unwrap();
}

fn git_init_commit(dir: &Path, msg: &str) {
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &["commit", "-q", "-m", msg],
    ] {
        let mut cmd = StdCommand::new("git");
        for key in SCRUB_GIT_ENV {
            cmd.env_remove(key);
        }
        let status = cmd
            .current_dir(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed with {status}");
    }
}

fn cargo_fixture(dir: &Path) {
    write_file(
        dir,
        "Cargo.toml",
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2024\"\nrust-version = \"1.80\"\n",
    );
    write_file(dir, ".gitignore", "target/\n");
    write_file(
        dir,
        "README.md",
        "# Sample\n\nA small Rust library used in readiness integration tests to verify repeatable JSON output.\n\n## Usage\n\nRun `cargo test`.\n",
    );
    write_file(
        dir,
        "src/lib.rs",
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
    );
    write_file(
        dir,
        "tests/basic.rs",
        "#[test]\nfn works() { assert_eq!(2, 1 + 1); }\n",
    );
    git_init_commit(dir, "feat(init): add sample crate");
}

fn node_python_fixture(dir: &Path) {
    write_file(
        dir,
        "package.json",
        "{\n  \"name\": \"polyglot\",\n  \"version\": \"1.0.0\",\n  \"scripts\": {\n    \"test\": \"pytest\"\n  }\n}\n",
    );
    write_file(dir, "requirements.txt", "flask==3.0.0\nstructlog==24.1.0\n");
    write_file(dir, "src/app.py", "def ok():\n    return True\n");
    write_file(
        dir,
        "tests/test_app.py",
        "def test_ok():\n    assert True\n",
    );
}

#[test]
fn json_shape_text_mode_and_file_target_error() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    cargo_fixture(&repo);

    let json_out = run_readiness(&state, dir.path(), &[repo.to_str().unwrap(), "--json"]);
    assert!(
        json_out.status.success(),
        "{}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let v: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    for key in [
        "version", "root", "level", "levels", "areas", "criteria", "summary",
    ] {
        assert!(v.get(key).is_some(), "missing {key} in {v}");
    }
    assert_eq!(v["version"], 1);
    assert_eq!(v["levels"].as_array().unwrap().len(), 5);
    assert_eq!(v["areas"].as_array().unwrap().len(), 8);
    assert_eq!(v["criteria"].as_array().unwrap().len(), 40);
    for crit in v["criteria"].as_array().unwrap() {
        if crit["passed"] == false {
            assert!(
                crit["fix"].as_str().is_some_and(|s| !s.is_empty()),
                "failed criterion without fix: {crit}"
            );
        }
    }

    let text_out = run_readiness(&state, dir.path(), &[repo.to_str().unwrap()]);
    assert!(text_out.status.success());
    let text = String::from_utf8(text_out.stdout).unwrap();
    assert!(
        text.starts_with("Agent readiness: level "),
        "unexpected text output:\n{text}"
    );
    assert!(serde_json::from_str::<Value>(&text).is_err());

    let file_target = repo.join("README.md");
    let err_out = run_readiness(
        &state,
        dir.path(),
        &[file_target.to_str().unwrap(), "--json"],
    );
    assert!(!err_out.status.success());
    let err_v: Value = serde_json::from_slice(&err_out.stdout).unwrap();
    assert!(err_v["error"].as_str().is_some(), "{err_v}");

    // Determinism check across repeated runs on the Cargo fixture and a non-git polyglot fixture.
    let json_out2 = run_readiness(&state, dir.path(), &[repo.to_str().unwrap(), "--json"]);
    assert!(json_out2.status.success());
    assert_eq!(
        json_out.stdout, json_out2.stdout,
        "readiness --json must be byte-identical across runs"
    );
    let poly_dir = dir.path().join("poly-repo");
    node_python_fixture(&poly_dir);
    let p1 = run_readiness(&state, &poly_dir, &[".", "--json"]);
    assert!(p1.status.success());
    let pv: Value = serde_json::from_slice(&p1.stdout).unwrap();
    assert_eq!(pv["summary"]["git"], "absent");

    assert!(
        !state.exists(),
        "non-graph readiness runs must not create state dir"
    );
}

#[cfg(feature = "code")]
#[test]
fn readiness_uses_existing_code_graph_for_function_size_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let proj = dir.path().join("py-proj");
    write_file(&proj, "requirements.txt", "flask==3.0.0\n");
    write_file(
        &proj,
        "app.py",
        "def short_fn():\n    x = 1\n    return x\n",
    );

    let index_short = common::cli_cmd(&state)
        .args(["code-index"])
        .arg(&proj)
        .timeout(Duration::from_secs(120))
        .output()
        .unwrap();
    assert!(
        index_short.status.success(),
        "{}",
        String::from_utf8_lossy(&index_short.stderr)
    );

    let pass_out = run_readiness(&state, dir.path(), &[proj.to_str().unwrap(), "--json"]);
    assert!(pass_out.status.success());
    let pass_v: Value = serde_json::from_slice(&pass_out.stdout).unwrap();
    assert_eq!(pass_v["summary"]["code_graph"], "used");
    let pass_crit = pass_v["criteria"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "function_size_bounded")
        .unwrap();
    assert_eq!(pass_crit["passed"], true, "{pass_crit}");
    assert_eq!(pass_crit["evidence"], "app.py:1");

    // Now write a 151-line function and re-index.
    let mut long_src = String::from("def long_fn():\n");
    for i in 0..150 {
        long_src.push_str(&format!("    x_{i} = {i}\n"));
    }
    write_file(&proj, "app.py", &long_src);

    let index_long = common::cli_cmd(&state)
        .args(["code-index"])
        .arg(&proj)
        .timeout(Duration::from_secs(120))
        .output()
        .unwrap();
    assert!(index_long.status.success());

    let fail_out = run_readiness(&state, dir.path(), &[proj.to_str().unwrap(), "--json"]);
    assert!(fail_out.status.success());
    let fail_v: Value = serde_json::from_slice(&fail_out.stdout).unwrap();
    let fail_crit = fail_v["criteria"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "function_size_bounded")
        .unwrap();
    assert_eq!(fail_crit["passed"], false, "{fail_crit}");
    assert_eq!(fail_crit["evidence"], "app.py:1");
    assert!(fail_crit["fix"].as_str().is_some_and(|s| !s.is_empty()));
}

#[cfg(not(feature = "code"))]
#[test]
fn readiness_reports_not_built_without_code_feature() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let proj = dir.path().join("proj");
    cargo_fixture(&proj);

    let out = run_readiness(&state, dir.path(), &[proj.to_str().unwrap(), "--json"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["summary"]["code_graph"], "not_built");
    let crit = v["criteria"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "function_size_bounded")
        .unwrap();
    assert_eq!(crit["passed"], false);
    assert!(crit["fix"].as_str().is_some_and(|s| !s.is_empty()));
}

#[test]
fn readiness_handles_git_worktree_outside_symlink_and_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let main_repo = dir.path().join("main-repo");
    cargo_fixture(&main_repo);

    // Create a linked git worktree (its `.git` is a file pointing back to main_repo).
    let worktree = dir.path().join("wt-check");
    let mut wt_cmd = StdCommand::new("git");
    for key in SCRUB_GIT_ENV {
        wt_cmd.env_remove(key);
    }
    let wt_status = wt_cmd
        .current_dir(&main_repo)
        .args(["worktree", "add", "-b", "wt-branch"])
        .arg(&worktree)
        .status()
        .unwrap();
    assert!(wt_status.success(), "git worktree add failed");
    assert!(
        worktree.join(".git").is_file(),
        "worktree must use .git file"
    );

    // Write a script larger than MAX_FILE_BYTES (256 KiB) with a formatter token after the cap.
    let mut big_script = "x\n".repeat(128 * 1024 + 16);
    big_script.push_str("\ncargo fmt\n");
    write_file(&worktree, "scripts/check.sh", &big_script);

    // Place an outside-root target file and link it inside the worktree.
    let outside = dir.path().join("outside-secret.txt");
    fs::write(&outside, "outside secret").unwrap();
    let link_path = worktree.join("outside-link.txt");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link_path).unwrap();
    #[cfg(windows)]
    {
        if let Err(err) = std::os::windows::fs::symlink_file(&outside, &link_path) {
            assert_eq!(err.raw_os_error(), Some(1314), "{err}");
            eprintln!(
                "skipped: Windows denied file symlink creation (error 1314); testing directory junction instead"
            );
            let outside_dir = dir.path().join("outside-workflows");
            write_file(
                &outside_dir,
                "outside-secret.yml",
                "name: ci\n# outside secret\nrun: cargo fmt\n",
            );
            let junction = worktree.join(".github").join("workflows");
            fs::create_dir_all(junction.parent().unwrap()).unwrap();
            let win = |p: &Path| p.to_string_lossy().replace('/', "\\");
            let jout = StdCommand::new("cmd")
                .args(["/C", "mklink", "/J", &win(&junction), &win(&outside_dir)])
                .output()
                .unwrap();
            assert!(
                jout.status.success(),
                "mklink /J failed: stdout={} stderr={}",
                String::from_utf8_lossy(&jout.stdout),
                String::from_utf8_lossy(&jout.stderr)
            );
        }
    }

    let out = run_readiness(&state, dir.path(), &[worktree.to_str().unwrap(), "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["criteria"].is_array(), "{v}");
    assert!(v["summary"].is_object(), "{v}");
    assert_eq!(v["summary"]["truncated"], false, "{v}");
    // Evidence strings must never leak the outside symlink/junction target content.
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("outside secret"),
        "{v}"
    );
    // Token placed past the 256 KiB per-file read cap (and inside any outside junction) must not be seen.
    let fmt_crit = v["criteria"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "format_check")
        .unwrap();
    assert_eq!(fmt_crit["passed"], false, "{fmt_crit}");
}
