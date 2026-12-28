#[cfg(all(feature = "memory", feature = "code"))]
#[test]
fn read_only_test_and_lint_runs_skip_code_sync_but_fixers_do_not() {
    for ok in [
        "python -m unittest discover tests",
        "pytest -q",
        "ruff check src",
        "mypy src",
        "flake8 .",
        "cargo test",
        "cargo clippy --all-targets",
        "cargo check --workspace",
        "python tools/lint_check.py",
    ] {
        assert!(is_read_only_shell_command(ok), "{ok}");
    }
    for bad in [
        "cargo fmt",
        "ruff format .",
        "ruff check --fix .",
        "cargo clippy --fix --allow-dirty",
        "pytest > log.txt",
        "python tools/lint_check.py --fix",
        "python -m pip install x",
        "cargo test; cargo fmt",
    ] {
        assert!(!is_read_only_shell_command(bad), "{bad}");
    }
}

#[cfg(feature = "code")]
#[test]
fn small_whole_file_read_skips_outline_without_reading_it() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("tiny.rs");
    std::fs::write(&f, "fn a() {}\n").unwrap();
    let event = json!({"tool_name": "Read", "tool_input": {"file_path": f}});
    assert!(outline_instead(&event, "claude-code").is_none());
}

use super::*;

/// #540: the estimate and the final footer come from one formatter, so a stored footer with the placeholder
/// handle is as long as the real one (handles are `h-` plus 12 hex digits).
#[test]
fn build_footer_variants_and_placeholder_parity() {
    let fam = CommandFamily::CargoTest;
    let stored = build_footer(fam, 1000, 100, Some("h-abcdef012345"), false, false);
    assert_eq!(
        stored,
        "\n[footnote: cargo-test 1000B -> 100B (-90%) | full: footnote output h-abcdef012345 [--grep|--search pat]]\n"
    );
    let provisional = build_footer(fam, 1000, 100, Some(PLACEHOLDER_HANDLE), false, false);
    assert_eq!(provisional.len(), stored.len());

    assert_eq!(
        build_footer(fam, 1000, 100, None, false, true),
        "\n[footnote: cargo-test 1000B -> 100B (-90%) | full output not stored: potential credentials detected]\n"
    );
    assert_eq!(
        build_footer(fam, 1000, 100, None, false, false),
        "\n[footnote: cargo-test 1000B -> 100B (-90%)]\n"
    );
    assert_eq!(
        build_footer(fam, 1000, 100, Some("h-abcdef012345"), true, false),
        "\n"
    );
    assert_eq!(
        build_footer(fam, 0, 0, None, false, false),
        "
[footnote: cargo-test 0B -> 0B (-0%)]
"
    );
}

#[test]
fn decide_keeps_raw_unless_footer_saves_bytes() {
    let fam = CommandFamily::CargoTest;
    let body = "x".repeat(300);
    let padded = format!(
        "{body}

"
    );
    assert_eq!(
        decide(fam, 1000, &padded, true, false, false),
        Outcome::Filtered(body.clone())
    );
    // The smallest raw size that saves bytes: one byte less passes through raw.
    let first = (301..2000)
        .find(|&raw| decide(fam, raw, &body, true, false, false) != Outcome::Raw)
        .expect("a raw size that saves bytes");
    let footer = build_footer(fam, first, 300, Some(PLACEHOLDER_HANDLE), false, false);
    assert_eq!(300 + footer.len() + 1, first);
    assert_eq!(
        decide(fam, first - 1, &body, true, false, false),
        Outcome::Raw
    );
    // No footer: only the newline counts.
    assert_eq!(decide(fam, 301, &body, true, true, false), Outcome::Raw);
    assert_eq!(
        decide(fam, 302, &body, true, true, false),
        Outcome::Filtered(body)
    );
}

/// #345: a quote in an argument without whitespace (`grep -n '"discover' f`) reached MSYS programs such as Git's
/// grep unquoted, so they swallowed the next arguments into the pattern, then scanned `.` or waited on stdin.
/// Batch programs keep Rust's own argument escaping, the only one safe for `cmd.exe`.
#[cfg(windows)]
#[test]
fn batch_programs_keep_rust_escaping() {
    assert!(is_batch(std::ffi::OsStr::new(r"C:\node\npm.CMD")));
    assert!(is_batch(std::ffi::OsStr::new("build.bat")));
    assert!(!is_batch(std::ffi::OsStr::new(r"C:\Git\usr\bin\grep.exe")));
    assert!(!is_batch(std::ffi::OsStr::new("grep")));
}

#[cfg(windows)]
#[test]
fn quote_in_a_bare_argument_does_not_swallow_the_next_argument() {
    let program = resolve_program("grep");
    if !Path::new(&program).is_file() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("y.txt"),
        "\"zzqq
plain
",
    )
    .unwrap();
    // `-r` with a directory: a swallowed directory would make grep scan the current folder instead of hanging on stdin.
    let cmd = vec![
        "grep".to_string(),
        "-rn".to_string(),
        "\"zzqq".to_string(),
        dir.path().to_string_lossy().into_owned(),
    ];
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(spawn_and_capture(&cmd, false, false));
    });
    let (out, code, _) = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("grep hung: the quote swallowed the file argument")
        .unwrap();
    assert_eq!(code, 0);
    assert!(out.unwrap().contains("y.txt:1:\"zzqq"));
}

/// #350: `echo a | footnote run --stdin --family listing` has no command, and used to panic on `command[1..]`.
#[test]
fn listing_family_without_a_command_does_not_panic() {
    assert!(!listing_shows_time(CommandFamily::Listing, &[]));
    let ls_t: Vec<String> = ["ls", "-lt"].map(String::from).into();
    assert!(listing_shows_time(CommandFamily::Listing, &ls_t));
}

#[test]
fn git_log_compaction_keeps_utf8_commit_tokens_whole() {
    let output = super::filter_git_log("commit ééé€\n\n    Example subject\n");
    assert!(output.starts_with("ééé "), "{output}");
    assert!(output.contains("Example subject"), "{output}");
}

/// #679: a node test file that fails on load keeps the error that says why, not only `'test failed'`.
#[test]
fn node_test_keeps_the_error_header_of_a_file_that_failed_to_load() {
    let raw = "node:internal/modules/package_json_reader:343\n  throw new ERR_MODULE_NOT_FOUND(packageName);\n\n\
            Error [ERR_MODULE_NOT_FOUND]: Cannot find package '@tauri-apps/api' imported from src/data.js\n    \
            at Object.getPackageJSONURL (node:internal/modules/package_json_reader:343:9)\n\
            ✖ src\\grid.test.js (41.6ms)\n✔ groups by language (4.8ms)\nℹ tests 2\nℹ pass 1\nℹ fail 1\n";
    let out = filter_test_runner(raw);
    assert!(
        out.contains("Error [ERR_MODULE_NOT_FOUND]: Cannot find package '@tauri-apps/api'"),
        "{out}"
    );
    assert!(!out.contains("getPackageJSONURL"), "{out}");
    let py =
        filter_test_runner("ModuleNotFoundError: No module named 'yaml'\nError handling is fine\n");
    assert!(
        py.contains("ModuleNotFoundError: No module named 'yaml'"),
        "{py}"
    );
}

/// #543: a `go test` package that does not compile keeps its compiler errors, not only `FAIL<TAB>pkg [build failed]`.
#[test]
fn go_test_build_failure_keeps_the_compiler_errors() {
    let raw = "ok  \texample.com/a\t0.012s\nok  \texample.com/b\t0.015s\nok  \texample.com/c\t0.011s\n\
            # example.com/d [example.com/d.test]\n\
            ./d_test.go:5:2: undefined: foo\n\
            ./d_test.go:9:14: cannot use x (variable of type int) as string value\n\
            FAIL\texample.com/d [build failed]\nFAIL\n";
    assert!(raw.len() > TEST_RUNNER_PASSTHROUGH_BYTES);
    let out = filter_test_runner(raw);
    for want in [
        "# example.com/d [example.com/d.test]",
        "./d_test.go:5:2: undefined: foo",
        "./d_test.go:9:14: cannot use x",
        "FAIL\texample.com/d [build failed]",
    ] {
        assert!(out.contains(want), "{want} missing from {out}");
    }
    assert!(!out.contains("example.com/a"), "{out}");
    // A timeout prints `panic:` with no `--- FAIL:` block before it.
    let timeout = format!(
        "{}panic: test timed out after 10m0s\n\trunning tests:\nFAIL\texample.com/e\t600.003s\n",
        "ok  \texample.com/a\t0.012s\n".repeat(8)
    );
    let out = filter_test_runner(&timeout);
    assert!(out.contains("panic: test timed out after 10m0s"), "{out}");
    // Passing tests with their own log lines stay out, and the all-passing shortcut is unchanged.
    let passing = "=== RUN   TestA\n    a_test.go:12: logged\n--- PASS: TestA (0.00s)\nPASS\nok  \texample.com/a\t0.012s\n"
            .repeat(3);
    assert_eq!(filter_test_runner(&passing), "tests: ok");
}

/// #303: a heredoc is never rewritten, and a rewrite never brings a command close to the length at which Claude
/// Code on Windows fails it.
#[test]
fn heredocs_and_long_commands_pass_through_unchanged() {
    for cmd in [
        "cat <<'EOF'\nhello $x 'q' \"r\"\nEOF",
        "cd x && cat > notes.md <<'EOF'\nit's `here`\nEOF\ngit status",
        "git commit -qm \"$(cat <<'EOF'\nfix: x\n\nbody\nEOF\n)\" && git push",
        "python - <<\"PY\"\nprint('a')\nPY",
    ] {
        assert_eq!(rewrite_command(cmd), None, "{cmd}");
    }
    let near_limit = format!("echo '{}' && git status", "x".repeat(6_960));
    assert!(quoted_len(&near_limit) <= REWRITE_MAX_LEN);
    assert_eq!(
        rewrite_command(&near_limit),
        None,
        "the rewrite would cross {REWRITE_MAX_LEN}"
    );
    let short = format!("echo '{}' && git status", "x".repeat(100));
    assert!(rewrite_command(&short).is_some());
}

/// #303: a Bash command too long for Claude Code on Windows is refused with a reason that names the cause, since
/// bash would only report an unmatched quote. Other agents and platforms run it as sent.
#[test]
fn claude_windows_bash_refuses_a_command_over_the_length_limit() {
    let long = format!("cat > f.txt <<'EOF'\n{}\nEOF", "line\n".repeat(1_700));
    let event = |extra: Value| {
        let mut e = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
                "tool_input": {"command": long}, "session_id": "s"});
        e.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        e
    };
    let claude = pre_tool_use_hook(&event(json!({})));
    if cfg!(windows) {
        let out = claude.expect("refused");
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
        let reason = out["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        assert!(
            reason.contains("7,800") && reason.contains("Write tool"),
            "{reason}"
        );
    } else {
        assert!(claude.is_none());
    }
    assert!(pre_tool_use_hook(&event(json!({"turn_id": "t"}))).is_none());
    let short = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
            "tool_input": {"command": "cat > f.txt <<'EOF'\nx\nEOF"}, "session_id": "s"});
    assert!(pre_tool_use_hook(&short).is_none());
}

#[cfg(unix)]
fn shell_event(tool: &str, command: &str, cwd: &str) -> Value {
    json!({"hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": {"command": command},
            "cwd": cwd, "session_id": "s"})
}

/// #349: a Windows agent that reaches the Linux build through `wsl.exe` sends its Windows cwd. Its command never
/// runs in WSL, so the rewrite is skipped and logged as `windows-agent`; a Linux cwd still rewrites.
#[cfg(unix)]
#[test]
fn windows_agent_cwd_is_never_rewritten_on_unix() {
    for (tool, cwd) in [
        ("PowerShell", r"\\wsl.localhost\Ubuntu\home\u\repo"),
        ("PowerShell", "//wsl.localhost/Ubuntu/home/u/repo"),
        ("Bash", r"C:\work\repo"),
        ("Bash", "D:/work/repo"),
    ] {
        let event = shell_event(tool, "git status", cwd);
        let (agent, tool) = hook_agent_tool(&event);
        let (decision, _) = hook_decision_in(None, &event, agent, tool);
        assert!(
            matches!(decision, HookDecision::Pass("windows-agent")),
            "{tool} {cwd}"
        );
        assert!(pre_tool_use_hook(&event).is_none(), "{tool} {cwd}");
    }
    let dir = tempfile::tempdir().unwrap();
    log_hook_decision(
        dir.path(),
        "claude-code",
        "PowerShell",
        Some("git"),
        &HookDecision::Pass("windows-agent"),
    );
    let row: Value = serde_json::from_str(
        fs::read_to_string(dir.path().join("usage").join(LEAN_HOOK_LOG))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(
        (row["decision"].as_str(), row["reason"].as_str()),
        (Some("pass"), Some("windows-agent"))
    );
    let linux = shell_event("Bash", "git status", "/home/u/repo");
    assert!(pre_tool_use_hook(&linux).is_some());
}

/// #349: a tool named PowerShell runs PowerShell on every OS, so `ls` (an alias of Get-ChildItem) is not rewritten.
#[test]
fn powershell_tool_means_powershell_everywhere() {
    assert!(matches!(
        shell_for_agent("claude-code", "PowerShell"),
        Shell::PowerShell
    ));
    assert!(!would_rewrite("ls", "claude-code", "PowerShell"));
}

#[test]
fn windows_cwd_forms() {
    for cwd in [
        r"C:\x",
        "c:/x",
        "C:",
        r"\\wsl.localhost\Ubuntu",
        r"\\server\share",
        "//wsl.localhost/Ubuntu/x",
        "//wsl$/Ubuntu",
    ] {
        assert!(is_windows_cwd(cwd), "{cwd}");
    }
    for cwd in ["/home/u", "relative/C:", "", "C", "//etc"] {
        assert!(!is_windows_cwd(cwd), "{cwd}");
    }
}

#[test]
fn log_hook_decision_attributes_all_agy_edit_tools_not_other() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        ("edit_file", "edit_file"),
        ("write_file", "write_file"),
        ("write_to_file", "write_to_file"),
        ("Write_To_File", "write_to_file"),
        ("sed_file", "sed_file"),
        ("multi_edit", "multi_edit"),
        ("replace_file_content", "replace_file_content"),
        ("multi_replace_file_content", "multi_replace_file_content"),
        ("Edit", "edit"),
        ("edit", "edit"),
        ("MultiEdit", "multiedit"),
        ("Write", "write"),
        ("apply_patch", "apply_patch"),
        ("Apply_Patch", "apply_patch"),
    ];
    for (input_tool, expected_tool) in cases {
        log_hook_decision(
            dir.path(),
            "antigravity",
            input_tool,
            None,
            &HookDecision::Pass("edit-allow"),
        );
        let log = fs::read_to_string(dir.path().join("usage").join(LEAN_HOOK_LOG)).unwrap();
        let last: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(last["tool"].as_str(), Some(expected_tool), "{input_tool}");
        assert_ne!(last["tool"].as_str(), Some("other"), "{input_tool}");
    }
}

/// Git Bash on Windows (not WSL's `bash.exe` in System32), `bash` elsewhere; `None` when there is none.
fn test_bash() -> Option<PathBuf> {
    let bash = if cfg!(windows) {
        PathBuf::from("C:/Program Files/Git/bin/bash.exe")
    } else {
        PathBuf::from("bash")
    };
    Command::new(&bash)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| bash)
}

/// #303: a rewritten Claude Code Bash command still parses, and runs like the original. `fnrun` stands in for
/// `footnote run`, running what follows `--` unchanged, so only the shell syntax around it is under test.
#[test]
fn rewritten_bash_commands_parse_and_run_like_the_original() {
    let Some(bash) = test_bash() else {
        eprintln!("skipped: no bash");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "a\n").unwrap();
    fs::write(dir.path().join("b.txt"), "b\n").unwrap();
    let run = |script: &str, check_only: bool| {
        let script = format!(
            "fnrun() {{ while [ \"$1\" != -- ]; do shift; done; shift; \"$@\"; }}\n{script}"
        );
        let mut cmd = Command::new(&bash);
        if check_only {
            cmd.arg("-n");
        }
        let out = cmd
            .args(["-c", &script])
            .current_dir(dir.path())
            .env("LC_ALL", "C")
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let cases = [
        "ls",
        "ls -1 | head -1",
        "ls -1 2>/dev/null | tail -1",
        "ls # what's here? `x` $(y)",
        "# list it's files\nls -1",
        "ls \\\n  -1",
        "ls -1\nfind . -name 'a*'",
        "echo $'it\\'s' && ls -1",
        "X='a b' ls -1 && echo \"say \\\"hi\\\" $X\"",
        "for f in a b; do ls $f.txt; done",
        "if ls a.txt; then echo yes; else echo no; fi",
        "time ls -1 2>&1 | head -2",
        "ls -1 nope 2>&1 || echo \"missing: it's fine\"",
        "ls -1 &&\n  find . -name \"*.txt\" -newer nope 2>/dev/null; echo done",
        "cat <<'EOF'\nhello $HOME 'q' `x`\nEOF",
        "cat <<'EOF' && ls -1\nbody\nEOF",
        "git commit -m \"$(cat <<'EOF'\nfix: x\nEOF\n)\" 2>/dev/null; echo after",
    ];
    let mut rewritten = 0;
    for cmd in cases {
        let Some(new) = rewrite_command_in(cmd, "fnrun", Shell::Posix) else {
            continue;
        };
        rewritten += 1;
        let (code, _, err) = run(&new, true);
        assert_eq!(code, Some(0), "{new:?} does not parse: {err}");
        let (want_code, want_out, _) = run(cmd, false);
        let (got_code, got_out, err) = run(&new, false);
        assert_eq!(
            (got_code, &got_out),
            (want_code, &want_out),
            "{cmd:?} became {new:?}: {err}"
        );
    }
    assert!(rewritten >= 12, "only {rewritten} cases were rewritten");
}

/// #546 / #576: a rewrite must not answer `allow`, or the host skips the prompt it would show for consequential
/// or policy-gated commands. Claude Code gets `updatedInput` with no decision; Codex (verified on 0.174.0) requires
/// `permissionDecision: "allow"` for `updatedInput`, so it is left alone on destructive and normal commands alike.
#[test]
fn rewrite_never_grants_permission() {
    let make_event = |cmd: &str, extra: Value| {
        let mut e = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
                "tool_input": {"command": cmd}, "session_id": "s"});
        e.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        e
    };
    for cmd in [
        "git push --force origin main",
        "gh pr merge 12 --squash",
        "make deploy",
        "git status",
        "git diff",
        "rg TODO src",
        "cargo test",
    ] {
        let claude = pre_tool_use_hook(&make_event(cmd, json!({})))
            .unwrap_or_else(|| panic!("{cmd:?} should be rewritten for Claude Code"));
        let out = &claude["hookSpecificOutput"];
        assert!(
            out["updatedInput"]["command"]
                .as_str()
                .unwrap()
                .contains("run -- "),
            "{cmd:?}: {claude}"
        );
        assert!(out.get("permissionDecision").is_none(), "{cmd:?}: {claude}");
        assert!(
            pre_tool_use_hook(&make_event(cmd, json!({"turn_id": "t"}))).is_none(),
            "{cmd:?}: Codex cannot rewrite without allow"
        );
    }
    // Non-rewritten destructive commands must also never receive `allow` on either host.
    for cmd in ["rm -rf target", "rm -rf /tmp/example"] {
        for extra in [json!({}), json!({"turn_id": "t"})] {
            let out = pre_tool_use_hook(&make_event(cmd, extra));
            assert!(
                out.is_none(),
                "{cmd:?}: destructive command must not be rewritten or allowed: {out:?}"
            );
        }
    }
}

/// #573: Codex's shell may not have `footnote` on PATH. #546: Codex now gets no rewrite at all (it needs `allow`).
#[test]
fn codex_is_left_alone() {
    let event = |extra: Value| {
        let mut e = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
                "tool_input": {"command": "git log -3"}, "session_id": "s"});
        e.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        e
    };
    assert!(pre_tool_use_hook(&event(json!({"turn_id": "t"}))).is_none());
    let claude = pre_tool_use_hook(&event(json!({}))).unwrap();
    assert!(
        claude["hookSpecificOutput"]["updatedInput"]["command"]
            .as_str()
            .unwrap()
            .ends_with("run -- git log -3")
    );
    assert_eq!(
        format_exe_for_shell(
            Path::new("C:/Program Files/footnote/footnote.exe"),
            Shell::PowerShell
        ),
        "& \"C:/Program Files/footnote/footnote.exe\""
    );
}

#[test]
fn classifies_all_five_core_families() {
    let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
    assert_eq!(
        classify_command(&v("cargo test --workspace")),
        CommandFamily::CargoTest
    );
    assert_eq!(
        classify_command(&v("cargo clippy --all-targets")),
        CommandFamily::CargoBuild
    );
    assert_eq!(classify_command(&v("pytest -q")), CommandFamily::TestRunner);
    assert_eq!(
        classify_command(&v("node --test a.test.js")),
        CommandFamily::TestRunner
    );
    assert_eq!(classify_command(&v("git status")), CommandFamily::Git);
    assert_eq!(classify_command(&v("git diff")), CommandFamily::Git);
    assert_eq!(classify_command(&v("rg TODO src")), CommandFamily::Search);
    assert_eq!(classify_command(&v("git grep foo")), CommandFamily::Search);
    assert_eq!(classify_command(&v("ruff check .")), CommandFamily::Linter);
    assert_eq!(classify_command(&v("tsc --noEmit")), CommandFamily::Linter);
}

#[test]
fn rewrite_command_skips_pipes_redirects_chains_and_footnote() {
    assert_eq!(
        rewrite_command("cargo test --workspace").as_deref(),
        Some("footnote run -- cargo test --workspace")
    );
    assert_eq!(
        rewrite_command("git status").as_deref(),
        Some("footnote run -- git status")
    );
    assert_eq!(rewrite_command("rg foo src | sort"), None);
    assert_eq!(rewrite_command("cargo test > out.txt"), None);
    assert_eq!(rewrite_command("footnote run -- cargo test"), None);
    assert_eq!(rewrite_command("rtk cargo test"), None);
    assert_eq!(rewrite_command("echo $(whoami)"), None);
    assert_eq!(rewrite_command("env"), None);
}

/// #565: agents send compound lines; each filtered part is wrapped and every other byte is kept.
#[test]
fn rewrite_command_wraps_each_filtered_part_of_a_compound_line() {
    let cases: &[(&str, Option<&str>)] = &[
        // Bash, as Claude Code writes it.
        (
            "cd D:/x && cargo test --test mcp 2>&1 | head -40",
            Some("cd D:/x && footnote run -- cargo test --test mcp 2>&1 | head -40"),
        ),
        (
            "git status && git diff",
            Some("footnote run -- git status && footnote run -- git diff"),
        ),
        (
            "cargo fmt --check && cargo test --test lean_d2 && git status -s",
            Some(
                "footnote run -- cargo fmt --check && footnote run -- cargo test --test lean_d2 && footnote run -- git status -s",
            ),
        ),
        (
            "rg -n \"fn tag\" crates | head -20",
            Some("footnote run -- rg -n \"fn tag\" crates | head -20"),
        ),
        (
            "RUST_LOG=debug cargo test",
            Some("RUST_LOG=debug footnote run -- cargo test"),
        ),
        (
            "cargo test 2>&1 || echo failed",
            Some("footnote run -- cargo test 2>&1 || echo failed"),
        ),
        // PowerShell, as Antigravity and Codex write it.
        (
            "Set-Location D:\\x; rg -n foo src",
            Some("Set-Location D:\\x; footnote run -- rg -n foo src"),
        ),
        (
            "$env:RUSTC_WRAPPER = ''\ncargo fmt --all &&\ncargo test --test mcp",
            Some(
                "$env:RUSTC_WRAPPER = ''\nfootnote run -- cargo fmt --all &&\nfootnote run -- cargo test --test mcp",
            ),
        ),
        (
            "git diff --stat | Select-Object -First 20",
            Some("footnote run -- git diff --stat | Select-Object -First 20"),
        ),
        (
            "Write-Host \"=== a; b ===\"; git log --oneline -3",
            Some("Write-Host \"=== a; b ===\"; footnote run -- git log --oneline -3"),
        ),
        // Separators inside quotes and comments are not separators.
        ("echo \"a && cargo test\"", None),
        (
            "git commit -m \"a && cargo test\"",
            Some("footnote run -- git commit -m \"a && cargo test\""),
        ),
        ("echo 'x; cargo test'", None),
        ("# cargo test; git status\necho hi", None),
        // Output that goes somewhere a filter would change is left alone.
        ("cargo test | grep FAILED", None),
        (
            "git diff > patch.txt && git status",
            Some("git diff > patch.txt && footnote run -- git status"),
        ),
        ("cargo test >&2", None),
        ("cargo test &> log.txt", None),
        ("git log | wc -l", None),
        // `footnote run` ends with a note line, which `tail` and `-Last` would return instead of the program's.
        (
            "cargo test 2>&1 | tail -5",
            Some("footnote run --no-footer -- cargo test 2>&1 | tail -5"),
        ),
        (
            "git log --oneline | Select-Object -Last 3",
            Some("footnote run --no-footer -- git log --oneline | Select-Object -Last 3"),
        ),
        ("cargo test 2>&1 | tail -n +5", None),
        ("cargo test 2>&1 | tail -f", None),
        // Global options before the subcommand.
        (
            "git -C D:/x status --short",
            Some("footnote run -- git -C D:/x status --short"),
        ),
        (
            "cargo +nightly test -p core",
            Some("footnote run -- cargo +nightly test -p core"),
        ),
        (
            "git -C D:/x fetch -q origin",
            Some("footnote run -- git -C D:/x fetch -q origin"),
        ),
        // Stderr sent elsewhere stays out of the filtered output and goes where the agent sent it.
        (
            "git diff --nope 2>/dev/null && echo ok",
            Some("footnote run --raw-stderr -- git diff --nope 2>/dev/null && echo ok"),
        ),
        (
            "git status 2>$null",
            Some("footnote run --raw-stderr -- git status 2>$null"),
        ),
        (
            "ls docs 2>/dev/null | tail -3",
            Some("footnote run --no-footer --raw-stderr -- ls docs 2>/dev/null | tail -3"),
        ),
        // A part with a group is left alone; the parts around it are still rewritten.
        (
            "cd x && cargo build; echo \"$?\" && (cd y && cargo test); git status",
            Some(
                "cd x && footnote run -- cargo build; echo \"$?\" && (cd y && cargo test); footnote run -- git status",
            ),
        ),
        (
            "if ($LASTEXITCODE -eq 0) { cargo test }\ngit push -q origin main",
            Some(
                "if ($LASTEXITCODE -eq 0) { cargo test }\nfootnote run -- git push -q origin main",
            ),
        ),
        (
            "for f in a b; do git show $f; done",
            Some("for f in a b; do footnote run -- git show $f; done"),
        ),
        (
            "if cargo test; then git push; fi",
            Some("if footnote run -- cargo test; then footnote run -- git push; fi"),
        ),
        (
            "wc -l < x.txt && git status",
            Some("wc -l < x.txt && footnote run -- git status"),
        ),
        // A loop whose output is piped or redirected carries its body's output there.
        ("for f in a b; do git show $f; done | grep x", None),
        ("for f in a b; do git show $f; done > all.txt", None),
        // Commands that wait on the user or keep running.
        ("git commit", None),
        ("git rebase -i HEAD~3", None),
        ("git add -p", None),
        (
            "git commit -qam \"x\" && git push",
            Some("footnote run -- git commit -qam \"x\" && footnote run -- git push"),
        ),
        ("npx vite --port 5391", None),
        ("npm run dev", None),
        ("docker logs -f api", None),
        (
            "npx -y wrangler@4 deploy --dry-run 2>&1",
            Some("footnote run -- npx -y wrangler@4 deploy --dry-run 2>&1"),
        ),
        (
            "npm ci && npx tauri build",
            Some("footnote run -- npm ci && footnote run -- npx tauri build"),
        ),
        ("gh api repos/o/r -q .name", None),
        ("gh pr checks 12", Some("footnote run -- gh pr checks 12")),
        // Constructs whose separators cannot be found safely leave the whole line alone.
        ("cat <<'EOF' | cargo test\nx\nEOF", None),
        ("for f in a b; do (cd $f && cargo test); done", None),
        ("if (Test-Path x) { cargo test }", None),
        ("case $x in a) cargo test;; esac", None),
        ("cargo test & git status", None),
        ("echo \"$(git status)\" && cargo test", None),
        ("git status `\n && cargo test", None),
        ("$out = @'\ncargo test\n'@", None),
        ("echo \"unclosed && cargo test", None),
        ("cd x && ls -la", Some("cd x && footnote run -- ls -la")),
        // Nothing filtered at all.
        ("cd x && pwd", None),
        ("& \"C:\\tools\\x.exe\" --help; Write-Output done", None),
    ];
    for (cmd, want) in cases {
        assert_eq!(rewrite_command(cmd).as_deref(), *want, "{cmd:?}");
        // Only insertions: removing every `footnote run -- ` gives back the original line.
        if let Some(w) = want {
            let back = w
                .replace("footnote run --no-footer --raw-stderr -- ", "")
                .replace("footnote run --no-footer -- ", "")
                .replace("footnote run --raw-stderr -- ", "")
                .replace("footnote run -- ", "");
            assert_eq!(back, cmd.trim(), "{cmd:?}");
        }
    }
    // In PowerShell `ls` is `Get-ChildItem`, and bash keywords are not keywords.
    assert_eq!(
        rewrite_command_in("cd x; ls", "footnote", Shell::PowerShell),
        None
    );
    assert_eq!(
        rewrite_command_in("Set-Location x; git status", "footnote", Shell::PowerShell).as_deref(),
        Some("Set-Location x; footnote run -- git status")
    );
}

#[test]
fn rewrite_command_appends_dot_only_to_pathless_rg() {
    let cases: &[(&str, Option<&str>)] = &[
        ("rg TODO", Some("footnote run -- rg TODO .")),
        (
            "rg -in --no-ignore count_by_kind",
            Some("footnote run -- rg -in --no-ignore count_by_kind ."),
        ),
        (
            "rg -e foo -e bar",
            Some("footnote run -- rg -e foo -e bar ."),
        ),
        (
            "rg -t py -C 2 -g '*.py' count_by_kind",
            Some("footnote run -- rg -t py -C 2 -g '*.py' count_by_kind ."),
        ),
        (
            "rg -- \"-flag-pat\"",
            Some("footnote run -- rg -- \"-flag-pat\" ."),
        ),
        (
            "rg -n \"count_by_kind\" | head -20",
            Some("footnote run -- rg -n \"count_by_kind\" . | head -20"),
        ),
        (
            "rg -n count_by_kind 2>/dev/null",
            Some("footnote run --raw-stderr -- rg -n count_by_kind . 2>/dev/null"),
        ),
        (
            "rg -n count_by_kind 2> err.txt",
            Some("footnote run --raw-stderr -- rg -n count_by_kind . 2> err.txt"),
        ),
        (
            "rg -n count_by_kind 2>> err.txt",
            Some("footnote run --raw-stderr -- rg -n count_by_kind . 2>> err.txt"),
        ),
        (
            "rg -n count_by_kind 2>&1",
            Some("footnote run -- rg -n count_by_kind . 2>&1"),
        ),
        (
            "rg -n 2> err.txt",
            Some("footnote run --raw-stderr -- rg -n 2> err.txt"),
        ),
        (
            "rg -n 2> err.txt count_by_kind",
            Some("footnote run --raw-stderr -- rg -n 2> err.txt count_by_kind ."),
        ),
        ("rg \"2>\" src", Some("footnote run -- rg \"2>\" src")),
        ("rg \"2>\"", Some("footnote run -- rg \"2>\" .")),
        (
            "rg -n count_by_kind && git status",
            Some("footnote run -- rg -n count_by_kind . && footnote run -- git status"),
        ),
        ("rg \"<\"", Some("footnote run -- rg \"<\" .")),
        // Explicit paths, stdin indicators, info modes, unknown flags, and redirected/piped stdin stay untouched.
        ("rg TODO src", Some("footnote run -- rg TODO src")),
        ("rg TODO .", Some("footnote run -- rg TODO .")),
        ("rg TODO -", Some("footnote run -- rg TODO -")),
        (
            "rg -e foo src/lib.rs",
            Some("footnote run -- rg -e foo src/lib.rs"),
        ),
        ("rg --files", Some("footnote run -- rg --files")),
        ("rg --type-list", Some("footnote run -- rg --type-list")),
        ("rg --version", Some("footnote run -- rg --version")),
        (
            "rg --in paths.txt foo",
            Some("footnote run -- rg --in paths.txt foo"),
        ),
        (
            "rg --unknown-future-flag foo",
            Some("footnote run -- rg --unknown-future-flag foo"),
        ),
        ("cat a.txt | rg foo", None),
        ("rg foo < a.txt", None),
        ("rg -e foo <a.txt", None),
        ("rg", Some("footnote run -- rg")),
    ];
    for (cmd, want) in cases {
        assert_eq!(rewrite_command(cmd).as_deref(), *want, "{cmd:?}");
    }
}

#[test]
fn listing_keeps_names_sizes_and_kinds_and_drops_the_other_columns() {
    let raw = "total 48\n\
drwxr-xr-x 1 johan 197609     0 Nov 23 10:31 ./\n\
drwxr-xr-x 1 johan 197609     0 Nov 22 09:00 ../\n\
-rw-r--r-- 1 johan 197609  2150 Nov 23 10:31 Cargo.toml\n\
drwxr-xr-x 1 johan 197609     0 Nov 23 10:31 src\n\
-rwxr-xr-x 1 johan 197609 91234 Nov  2  2025 build tool.sh\n\
lrwxrwxrwx 1 johan 197609     7 Nov 23 10:31 latest -> v0.5.0\n";
    assert_eq!(
        filter_listing(raw, false),
        "Cargo.toml  2.1K\nsrc/\nbuild tool.sh*  89.1K\nlatest -> v0.5.0\n"
    );
    let iso = "-rw-r--r-- 1 j 1 512 2026-11-23 10:31:07.123456789 +0100 a.txt\n";
    assert_eq!(
        filter_listing(iso, true),
        "2026-11-23 10:31:07.123456789 +0100  a.txt  512\n"
    );
    // Plain `ls` and `ls -R` headers pass through.
    assert_eq!(
        filter_listing("a\nb\n\nsrc:\nc\n", false),
        "a\nb\n\nsrc:\nc\n"
    );
}

#[test]
fn git_drops_transfer_noise_and_collapses_line_ending_warnings() {
    let push = "Enumerating objects: 9, done.\nCounting objects: 100% (9/9), done.\n\
Writing objects: 100% (5/5), 1.2 KiB | 1.2 MiB/s, done.\nTotal 5 (delta 4), reused 0 (delta 0)\n\
remote: Resolving deltas: 100% (4/4)\nremote:\nremote: Create a pull request for 'x' on GitHub by visiting:\n\
remote:      https://github.com/o/r/pull/new/x\nremote:\nTo github.com:o/r.git\n * [new branch]      x -> x\n\
hint: use --set-upstream\nremote: error: GH006: Protected branch update failed\n";
    assert_eq!(
        filter_git(Some("push"), push),
        "To github.com:o/r.git\n * [new branch]      x -> x\nremote: error: GH006: Protected branch update failed\n"
    );
    let add = "warning: in the working copy of 'a.rs', LF will be replaced by CRLF the next time Git touches it\n\
warning: in the working copy of 'b.rs', LF will be replaced by CRLF the next time Git touches it\n\
warning: in the working copy of 'c.rs', LF will be replaced by CRLF the next time Git touches it\n";
    assert_eq!(
        filter_git(Some("add"), add).trim_end(),
        "warning: Git will change line endings in 3 files the next time it touches them: a.rs, b.rs, c.rs"
    );
}

#[test]
fn secret_detector_catches_common_credentials_and_ignores_benign_logs() {
    assert!(contains_secrets("AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE"));
    assert!(contains_secrets(
        "token ghp_1234567890abcdef1234567890abcdef"
    ));
    assert!(contains_secrets(
        "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abcdef12345.sig12345678"
    ));
    assert!(contains_secrets("-----BEGIN OPENSSH PRIVATE KEY-----\nabc"));
    assert!(contains_secrets(
        "postgres://admin:supersecret99@db.example.com/app"
    ));
    assert!(contains_secrets(
        "api_key = \"sk-ant-api03-abcdefghijklmnopqrstuvwx\""
    ));
    assert!(!contains_secrets(
        "test result: ok. 42 passed; 0 failed; 0 ignored;"
    ));
    assert!(!contains_secrets(
        "error[E0308]: mismatched types\n --> src/main.rs:10:5"
    ));
}

#[test]
fn secret_set_covers_every_pattern_family() {
    // One sample per pattern of the single-pass set: a pattern that stopped compiling would fail here.
    for secret in [
        "-----BEGIN RSA PRIVATE KEY-----",
        "AKIAIOSFODNN7EXAMPLE",
        "ghp_abcdefghijklmnopqrstuvwx",
        "github_pat_abcdefghijklmnopqrstuvwx",
        "sk-abcdefghijklmnopqrstuvwx",
        "Authorization: Basic dXNlcjpwYXNzd29yZA==",
        "https://user:hunter22pw@example.com/x",
        "password = abcdefgh1234",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghij1234",
        "glpat-abcdefghijklmnopqrstuvwx",
        "xoxb-1234567890-abcdef",
        "AIzaSyA-abcdefghijklmnopqrstuvwxyz012345",
        "npm_abcdefghijklmnopqrstuvwxyz0123456789",
        "sk_live_abcdefghijklmnop",
    ] {
        assert!(contains_secrets(secret), "missed: {secret}");
    }
}

#[test]
fn terminal_normalization_keeps_frames_and_borrows_clean_text() {
    assert!(matches!(
        strip_ansi_cow("plain text"),
        std::borrow::Cow::Borrowed(_)
    ));
    assert_eq!(strip_ansi_cow("\x1b[31mred\x1b[0m"), "red");
    assert_eq!(strip_ansi_cow("\x1b[?25lhidden\x1b[?25h"), "hidden");
    assert_eq!(strip_ansi_cow("\x1b[4:3mwavy\x1b[0m"), "wavy");
    assert_eq!(strip_ansi_cow("\x1b[38:2::255:0:0mrgb\x1b[0m"), "rgb");
    assert_eq!(
        strip_ansi_cow("\x1b]8;;https://example.com\x07link-bel\x1b]8;;\x07"),
        "link-bel"
    );
    assert_eq!(
        strip_ansi_cow("\x1b]8;;https://example.com\x1b\\link-st\x1b]8;;\x1b\\"),
        "link-st"
    );
    let raw = "a\r\nspin 1\rspin 2\x1b[0m\r\n\x1b[2K\x1b[32mdone\x1b[0m\n\x1b[2K\n";
    assert_eq!(normalize_terminal_output(raw), "a\nspin 2\ndone\n");
    assert_eq!(normalize_terminal_output("x\n\ny"), "x\n\ny");
}

#[test]
fn cargo_build_preserves_unrecognized_json_and_help_output() {
    let json = r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types"}}
{"reason":"build-finished","success":false}
"#;
    assert_eq!(
        filter_output_for_exit(CommandFamily::CargoBuild, Some("check"), json, 101),
        json
    );
    assert_eq!(
        filter_output_for_exit(CommandFamily::CargoBuild, Some("check"), json, 0),
        json
    );
    let help =
        "Compile a local package and all of its dependencies\n\nUsage: cargo build [OPTIONS]\n";
    assert_eq!(
        filter_output_for_exit(CommandFamily::CargoBuild, Some("build"), help, 0),
        help
    );
}

#[test]
fn secret_detector_catches_env_style_names_and_vendor_tokens() {
    for secret in [
        "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        "GITLAB_TOKEN=glpat-xxxxxxxxxxxxxxxxxxxx",
        "NPM_TOKEN=npm_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        "TOKEN=abcdefgh12345678",
        "MYSQL_PASSWORD=Sup3rS3cretValue",
        "DB_CREDENTIALS: user-pass-12345",
        "{\"password\": \"Sup3rS3cretValue\"}",
        "found glpat-abcdefghij0123456789 in the log",
        "slack xoxb-123456789012-abcdefghijkl",
        "key AIzaSyA1234567890abcdefghijklmnopqrstuv",
        "stripe sk_live_abcdefghijklmnop1234",
        "stripe rk_test_abcdefghijklmnop1234",
        "stripe pk_live_abcdefghijklmnop1234",
    ] {
        assert!(contains_secrets(secret), "missed: {secret}");
    }
    for benign in [
        "tokens: 1200",
        "secret_count = 3",
        "max_tokens: 4096",
        "the password policy was updated",
        "token_count=12 elapsed=3s",
        "xoxo hugs and kisses",
    ] {
        assert!(!contains_secrets(benign), "false positive: {benign}");
    }
}

#[test]
fn secret_detector_catches_assignments_cli_flags_and_query_secrets() {
    for secret in [
        // := and => separators
        "password := \"mysecretvalue\"",
        "secret := abcdefgh1234",
        "api_key => 'myapikey1234'",
        "TOKEN=>abcdefgh12345",
        "credential := user_pass_99",
        "private_key => abcdef123456",
        "passwd := hunter22pw",
        // -u / --user user:pass
        "curl -u user:pass https://example.com/api",
        "curl -uuser:pass https://example.com/api",
        "curl --user user:pass https://example.com/api",
        "curl --user=user:pass https://example.com/api",
        "curl -u \"alice:s3cr3t!\" https://example.com/api",
        "curl --user='alice:s3cr3t!' https://example.com/api",
        // CLI password flags
        "mysql -u root -pMySecret123 mydb",
        "mysql -pmysecret123",
        "mysql -h db.local --password=secret123 mydb",
        "mysql --password='secret123' mydb",
        "sshpass -p mysecret ssh user@host",
        "sshpass -pmysecret ssh user@host",
        "redis-cli -h localhost -a mysecret PING",
        "redis-cli --pass mysecret PING",
        "redis-cli --pass=mysecret PING",
        "docker login -u admin -p mysecret ghcr.io",
        "docker login -pmypassword",
        "docker login --password mysecret",
        "docker login --password=mysecret",
        // Query string secrets
        "https://api.example.com/v1/data?key=AIzaSy12345678",
        "https://api.example.com/v1/data?foo=1&key=abcdefgh1234",
        "https://api.example.com/v1/data?api_key=sk_1234567890",
        "https://api.example.com/v1/data?api-key=abcdef123456",
        "https://api.example.com/v1/data?token=tok_12345678",
        "https://api.example.com/v1/data?a=1&access_token=act_12345678",
        "https://api.example.com/v1/data?secret=sec_12345678",
    ] {
        assert!(contains_secrets(secret), "missed: {secret}");
    }
    for benign in [
        "mysql -u root -p",
        "mysql -u root -p mydb",
        "mysql -h db.local -P3306 -u root",
        "mysql -P 3306 mydb",
        "docker run -p 8080:80 nginx",
        "docker run -d -p 127.0.0.1:5432:5432 postgres",
        "docker login -u admin --password-stdin ghcr.io",
        "sshpass -f passfile ssh user@host",
        "redis-cli -h localhost PING",
        "curl -url=https://example.com",
        "curl -u https://example.com",
        "curl -u admin",
        "curl -u admin:",
        "https://example.com/search?q=rust+regex",
        "https://example.com/item?key=id",
        "secret_count := 3",
    ] {
        assert!(!contains_secrets(benign), "false positive: {benign}");
    }
}

#[test]
fn cargo_test_preserves_failure_blocks_and_shrinks_passing_noise() {
    let mut raw = String::new();
    for i in 0..40 {
        raw.push_str(&format!("   Compiling crate-{i} v0.1.0\n"));
    }
    raw.push_str("    Finished `test` profile in 2.1s\n     Running unittests src/lib.rs\n\nrunning 30 tests\n");
    for i in 0..29 {
        raw.push_str(&format!("test suite::case_{i} ... ok\n"));
    }
    raw.push_str("test suite::broken_case ... FAILED\n\nfailures:\n\n---- suite::broken_case stdout ----\nthread 'suite::broken_case' panicked at src/lib.rs:42:9:\nassertion `left == right` failed\n  left: 1\n right: 2\n\nfailures:\n    suite::broken_case\n\ntest result: FAILED. 29 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n");

    let out = filter_output(CommandFamily::CargoTest, Some("test"), &raw);
    assert!(
        out.len() < raw.len() / 2,
        "expected >50% shrink: {} vs {}",
        out.len(),
        raw.len()
    );
    assert!(out.contains("suite::broken_case ... FAILED"));
    assert!(out.contains("panicked at src/lib.rs:42:9"));
    assert!(out.contains("left: 1"));
    assert!(out.contains("right: 2"));
    assert!(out.contains("29 passed; 1 failed"));
}

#[test]
fn git_status_keeps_untracked_files_and_drops_the_closing_hint() {
    let raw = "On branch main
Changes not staged for commit:
  (use \"git add <file>...\" to update what will be committed)
	modified:   src/run.rs

Untracked files:
  (use \"git add <file>...\" to include in what will be committed)
	notes.md

no changes added to commit (use \"git add\" and/or \"git commit -a\")
";
    let out = filter_output(CommandFamily::Git, Some("status"), raw);
    assert_eq!(
        out,
        "On branch main
 M src/run.rs
?? notes.md",
        "{out}"
    );
}

#[test]
fn git_status_short_and_porcelain_pass_through_with_the_column() {
    let argv = |s: &str| -> Vec<String> { s.split(' ').map(String::from).collect() };
    for flags in [
        "-s",
        "--short",
        "-sb",
        "--porcelain",
        "--porcelain=v1",
        "-z",
    ] {
        let cmd = argv(&format!("git status {flags}"));
        assert!(git_status_is_machine_format(&cmd), "{flags}");
        let raw = "## main
 M a.rs
M  b.rs
?? c.rs
";
        let sub = subcommand_of(&cmd);
        assert_eq!(sub, Some("status"));
        assert_eq!(
            filter_output(CommandFamily::Git, Some("status-machine"), raw),
            raw
        );
    }
    assert!(git_status_is_machine_format(&argv(
        "git -C D:/x status --short"
    )));
    assert!(!git_status_is_machine_format(&argv("git status")));
    assert!(!git_status_is_machine_format(&argv("git status -uno")));
    assert!(!git_status_is_machine_format(&argv("git status -- -s")));
    assert!(!git_status_is_machine_format(&argv("git diff -s")));
}

#[test]
fn search_groups_by_file_preserving_every_line_and_match() {
    let raw = "crates/search/src/semantic.rs:10:fn alpha() {}\ncrates/search/src/semantic.rs:20:fn beta() {}\ncrates/search/src/semantic.rs:30:fn gamma() {}\ncrates/search/src/store.rs:5:fn open() {}\n";
    let out = filter_output(CommandFamily::Search, None, raw);
    assert!(out.len() < raw.len());
    assert!(out.contains(
        "crates/search/src/semantic.rs\n10:fn alpha() {}\n20:fn beta() {}\n30:fn gamma() {}"
    ));
    assert!(out.contains("crates/search/src/store.rs\n5:fn open() {}"));
    assert!(!out.contains("crates/search/src/semantic.rs:\n  10:"));

    let win_raw = (0..16)
        .map(|i| {
            format!(
                r"D:\Projets\footnote\src\mod_{}.rs:{}:pub fn helper_{i}() {{}}",
                i / 4,
                10 + i
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let win_out = filter_output(CommandFamily::Search, None, &win_raw);
    assert!(win_out.len() < win_raw.len(), "{win_out}");
    assert!(win_out.contains("D:\\Projets\\footnote\\src\\mod_0.rs\n10:pub fn helper_0()"));
}

#[test]
fn git_diff_preserves_hunks_edits_and_adjacent_anchors() {
    let raw = "diff --git a/src/a.rs b/src/a.rs\nindex 1111111..2222222 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,9 +1,9 @@\n ctx1\n ctx2\n ctx3\n anchor_before\n-old_line\n+new_line\n anchor_after\n ctx4\n ctx5\n";
    let out = filter_output(CommandFamily::Git, Some("diff"), raw);
    assert!(out.len() < raw.len());
    assert!(out.contains("@@ -1,9 +1,9 @@"));
    assert!(out.contains(" anchor_before"));
    assert!(out.contains("-old_line"));
    assert!(out.contains("+new_line"));
    assert!(out.contains(" anchor_after"));
    assert!(!out.contains("index 1111111..2222222"));
    assert!(!out.contains("ctx1"));
}

#[test]
fn git_stdin_patch_preserves_all_edits() {
    use std::fmt::Write as _;

    let mut raw = String::from(
        "diff --git a/src/lib.rs b/src/lib.rs\nindex abc..def 100644\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,100 +1,101 @@\n",
    );
    let padding = "x".repeat(120);
    for i in 1..=100 {
        writeln!(raw, " unchanged context {i} {padding}").unwrap();
        if i == 50 {
            raw.push_str("+        let added_in_the_middle = 1;\n");
        }
    }
    let out = filter_output(CommandFamily::Git, None, &raw);
    assert_eq!(
        out,
        format!(
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,100 +1,101 @@\n unchanged context 50 {padding}\n+        let added_in_the_middle = 1;\n unchanged context 51 {padding}"
        )
    );
    let preamble = "commit 0123456789abcdef\nAuthor: Dev <dev@example.com>\n\n    Add a binding\n";
    assert_eq!(
        filter_output(CommandFamily::Git, None, &format!("{preamble}\n{raw}")),
        format!("commit 0123456789abcdef\nAuthor: Dev <dev@example.com>\n    Add a binding\n{out}")
    );
}

#[test]
fn search_context_compacts_prefixes_and_keeps_match_lines() {
    let raw = concat!(
        "C:\\work tree\\a.rs-10- before\r\n",
        "C:\\work tree\\a.rs:11: match\r\n",
        "C:\\work tree\\a.rs-12- after:20: still context\r\n",
        "--\r\n",
        "src/b.rs:15: next match\r\n",
        "src/b.rs-16- more context\r\n",
    );
    assert_eq!(
        filter_output(CommandFamily::Search, None, raw),
        concat!(
            "10- before\n",
            "C:\\work tree\\a.rs:11: match\n",
            "12- after:20: still context\n",
            "--\n",
            "src/b.rs:15: next match\n",
            "16- more context"
        )
    );
    let ambiguous = "src/a.rs-1-before\nsrc/a.rs:2:match\nwarning: output truncated\n";
    assert_eq!(
        filter_output(CommandFamily::Search, None, ambiguous),
        ambiguous
    );
}

#[test]
fn handle_id_validation_rejects_traversal() {
    assert!(validate_handle_id("h-0123456789ab").is_ok());
    assert!(validate_handle_id("../memory").is_err());
    assert!(validate_handle_id("h-../../etc/passwd").is_err());
    assert!(validate_handle_id("memory.db").is_err());
}

/// The `Caused by:` chain is where cargo puts the real error (#542); both filters keep every line of it.
#[test]
fn cargo_filters_keep_the_caused_by_chain() {
    let manifest = "\
   Compiling serde v1.0.229
error: failed to load manifest for workspace member `C:\\repo\\crates\\core`

Caused by:
  failed to read `C:\\repo\\crates\\core\\Cargo.toml`

Caused by:
  The system cannot find the path specified. (os error 3)
";
    let out = filter_output(CommandFamily::CargoBuild, Some("build"), manifest);
    for want in [
        "error: failed to load manifest",
        "  failed to read `C:\\repo\\crates\\core\\Cargo.toml`",
        "  The system cannot find the path specified. (os error 3)",
    ] {
        assert!(out.contains(want), "{want}: {out}");
    }
    assert_eq!(out.matches("Caused by:").count(), 2, "{out}");

    let crashed = "\
   Compiling footnote v0.1.0
    Finished `test` profile [unoptimized] target(s) in 3.1s
     Running unittests src/lib.rs (target\\debug\\deps\\footnote-1a2b.exe)

running 1 test
error: test failed, to rerun pass `-p footnote --lib`

Caused by:
  process didn't exit successfully: `target\\debug\\deps\\footnote-1a2b.exe` (exit code: 0xc0000005, STATUS_ACCESS_VIOLATION)
     Running unittests src/main.rs (target\\debug\\deps\\footnote-3c4d.exe)
";
    let out = filter_output(CommandFamily::CargoTest, Some("test"), crashed);
    assert!(out.contains("error: test failed, to rerun pass"), "{out}");
    assert!(out.contains("Caused by:"), "{out}");
    assert!(out.contains("(exit code: 0xc0000005"), "{out}");
    assert!(!out.contains("Running unittests"), "{out}");
}

/// Cargo goes on draining its parallel jobs after the first blocked build script; the agent needs that first one only.
#[test]
fn cargo_output_keeps_the_first_application_control_block_only() {
    let raw = "\
   Compiling proc-macro2 v1.0.107
   Compiling quote v1.0.47
   Compiling serde v1.0.229
error: failed to run custom build command for `proc-macro2 v1.0.107`

Caused by:
  could not execute process `C:\\repo\\target\\debug\\build\\proc-macro2\\build-script-build.exe` (never executed)

Caused by:
  An Application Control policy has blocked this file. (os error 4551)
warning: build failed, waiting for other jobs to finish...
error: failed to run custom build command for `quote v1.0.47`

Caused by:
  could not execute process `C:\\repo\\target\\debug\\build\\quote\\build-script-build.exe` (never executed)

Caused by:
  An Application Control policy has blocked this file. (os error 4551)
error: failed to run custom build command for `serde v1.0.229`

Caused by:
  Une stratégie de contrôle d’application a bloqué ce fichier. (os error 4551)
";
    for family in [CommandFamily::CargoBuild, CommandFamily::CargoTest] {
        let out = filter_output(family, Some("build"), raw);
        assert!(out.starts_with("cargo: 3 crates compiled/checked"), "{out}");
        assert!(
            out.contains("failed to run custom build command for `proc-macro2 v1.0.107`")
                && out.contains("proc-macro2\\build-script-build.exe"),
            "{out}"
        );
        assert!(
            !out.contains("quote v1.0.47")
                && !out.contains("serde v1.0.229")
                && !out.contains("waiting for other jobs"),
            "{out}"
        );
        assert!(
            out.contains("2 more blocked build script(s) left out"),
            "{out}"
        );
    }
    // Output without a block is filtered as before.
    let plain = "   Compiling a v1.0.0\nerror: could not compile `a`\n";
    assert!(
        !filter_output(CommandFamily::CargoBuild, Some("build"), plain)
            .contains("Application Control")
    );
}

#[test]
fn output_spooler_keeps_head_tail_errors_and_persists_handle() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = String::new();
    for i in 1..=100 {
        if i == 50 {
            raw.push_str("error: middle failure on line 50\n");
        } else {
            raw.push_str(&format!("normal output line {i}\n"));
        }
    }

    let mut sp = OutputSpooler::new(true, Some(dir.path()));
    for chunk in raw.as_bytes().chunks(64) {
        sp.push_chunk(chunk);
    }
    let (summary, total_bytes, handle_id) = sp.finish(CommandFamily::Generic, false);
    let id = handle_id.expect("handle should be persisted");
    assert!(id.starts_with("h-"), "{id}");
    assert_eq!(total_bytes, raw.len());

    let stored = fs::read_to_string(dir.path().join(format!("{id}.txt"))).unwrap();
    assert_eq!(stored, raw);

    assert!(summary.contains("normal output line 1\n"), "{summary}");
    assert!(summary.contains("normal output line 20\n"), "{summary}");
    assert!(!summary.contains("normal output line 40\n"), "{summary}");
    assert!(
        summary.contains("L50: error: middle failure on line 50"),
        "{summary}"
    );
    assert!(summary.contains("normal output line 100\n"), "{summary}");
    assert!(summary.contains("100 total lines"), "{summary}");
    assert!(summary.contains(&format!("{total_bytes}B")), "{summary}");
    assert!(
        summary.contains(&format!("footnote output {id}")),
        "{summary}"
    );
}

#[test]
fn output_spooler_never_persists_secrets_and_cleans_up_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let mut sp = OutputSpooler::new(true, Some(dir.path()));
    sp.push_chunk(b"line 1: ok\n");
    // Split a GitHub token across two chunks to verify boundary detection.
    sp.push_chunk(b"token: ghp_1234567890");
    sp.push_chunk(b"abcdefghij1234567890\nline 3: end\n");

    let (summary, _, handle_id) = sp.finish(CommandFamily::Generic, false);
    assert!(handle_id.is_none());
    assert!(
        summary.contains("potential credentials detected"),
        "{summary}"
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn output_spooler_detects_secrets_spanning_beyond_overlap_window() {
    let ws_100 = " ".repeat(100);
    let ws_512 = " ".repeat(512);
    let ws_64k = " ".repeat(64 * 1024);
    let mixed_ws = " \t\r\n".repeat(128);
    let nbsp_ws = "\u{00a0}".repeat(300);
    let nbsp_bytes = nbsp_ws.as_bytes();
    let nbsp_mid = (nbsp_bytes.len() / 2) | 1; // split inside a 2-byte UTF-8 NBSP
    let long_args = format!("--host={}", "a".repeat(600));

    let cases: Vec<(&str, Vec<&[u8]>)> = vec![
        (
            "password = across 512 spaces",
            vec![b"password", ws_512.as_bytes(), b"= supersecret12345\n"],
        ),
        (
            "password = across 64 KiB spaces",
            vec![
                b"password",
                ws_64k.as_bytes(),
                b"=",
                ws_64k.as_bytes(),
                b"supersecret12345\n",
            ],
        ),
        (
            "password := quoted across mixed ws",
            vec![
                b"password",
                mixed_ws.as_bytes(),
                b":=",
                mixed_ws.as_bytes(),
                b"\"supersecret12345\"\n",
            ],
        ),
        (
            "api_key => across spaces",
            vec![b"api_key", ws_512.as_bytes(), b"=> 'myapikey1234'\n"],
        ),
        (
            "Authorization Bearer across 512 spaces",
            vec![
                b"Authorization:",
                ws_512.as_bytes(),
                b"Bearer supersecret12345\n",
            ],
        ),
        (
            "Authorization Basic split across 4 chunks",
            vec![
                b"Authorization",
                ws_512.as_bytes(),
                b":",
                mixed_ws.as_bytes(),
                b"Basic",
                ws_512.as_bytes(),
                b"dXNlcjpwYXNzd29yZA==\n",
            ],
        ),
        (
            "curl -u across 512 spaces",
            vec![b"curl -u", ws_512.as_bytes(), b"alice:s3cr3t\n"],
        ),
        (
            "curl --user across 512 spaces",
            vec![b"curl --user", ws_512.as_bytes(), b"alice:s3cr3t\n"],
        ),
        (
            "mysql --password across 512 spaces",
            vec![
                b"mysql -h db.local",
                ws_512.as_bytes(),
                b"--password",
                ws_512.as_bytes(),
                b"secret123\n",
            ],
        ),
        (
            "mysql -p after >512 bytes of args",
            vec![
                b"mysql ",
                long_args.as_bytes(),
                b" -pSecret123; echo done\n",
            ],
        ),
        (
            "mysqldump -p across 512 spaces",
            vec![b"mysqldump db", ws_512.as_bytes(), b"-pSecret123\n"],
        ),
        (
            "mariadb --password across 512 spaces",
            vec![b"mariadb", ws_512.as_bytes(), b"--password=secret123\n"],
        ),
        (
            "sshpass -p across 512 spaces",
            vec![
                b"sshpass",
                ws_512.as_bytes(),
                b"-p",
                ws_512.as_bytes(),
                b"mysecret ssh u@h\n",
            ],
        ),
        (
            "redis-cli -a across 512 spaces",
            vec![
                b"redis-cli",
                ws_512.as_bytes(),
                b"-a",
                ws_512.as_bytes(),
                b"mysecret PING\n",
            ],
        ),
        (
            "docker login -p across 512 spaces",
            vec![
                b"docker",
                ws_512.as_bytes(),
                b"login",
                ws_512.as_bytes(),
                b"-p",
                ws_512.as_bytes(),
                b"mysecret ghcr.io\n",
            ],
        ),
        (
            "passwd split with UTF-8 NBSP boundary",
            vec![
                b"passwd",
                &nbsp_bytes[..nbsp_mid],
                &nbsp_bytes[nbsp_mid..],
                b"= supersecret12345\n",
            ],
        ),
        (
            "trailing spaces at start of value chunk",
            vec![
                b"token",
                ws_100.as_bytes(),
                ws_512.as_bytes(),
                b": supersecret12345\n",
            ],
        ),
    ];

    for (label, chunks) in cases {
        let dir = tempfile::tempdir().unwrap();
        let mut sp = OutputSpooler::new(true, Some(dir.path()));
        sp.push_chunk(b"line 1: benign start\n");
        for chunk in chunks {
            sp.push_chunk(chunk);
        }
        sp.push_chunk(b"line end: benign\n");
        let (summary, _, handle_id) = sp.finish(CommandFamily::Generic, false);
        assert!(
            handle_id.is_none(),
            "{label}: expected handle_id to be None, got {handle_id:?}"
        );
        assert!(
            summary.contains("potential credentials detected"),
            "{label}: {summary}"
        );
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "{label}: expected no .txt or .tmp files, found {leftovers:?}"
        );
    }
}

#[test]
fn output_spooler_spools_clean_large_whitespace_log_with_benign_words() {
    let dir = tempfile::tempdir().unwrap();
    let ws_512 = " ".repeat(512);
    let ws_2k = " \t".repeat(1024);
    let mut sp = OutputSpooler::new(true, Some(dir.path()));
    let mut expected_len = 0usize;
    let mut push = |bytes: &[u8]| {
        expected_len += bytes.len();
        sp.push_chunk(bytes);
    };
    push(b"startup ok\n");
    push(b"password");
    push(ws_512.as_bytes());
    push(b"policy was updated and no assignment occurred here\n");
    push(b"Authorization");
    push(ws_2k.as_bytes());
    push(b"header validation passed for public endpoint\n");
    // CLI keyword followed by a newline and a flag-like token must not false-positive.
    push(b"mysql -h db.local");
    push(ws_512.as_bytes());
    push(b"\n");
    push(b"-pSecret123\n");
    // Long mysql segment followed by `;` and benign docker run port mapping.
    let long_args = format!("--host={}", "b".repeat(600));
    push(b"mysql ");
    push(long_args.as_bytes());
    push(b"; docker run -p 8080:80 nginx\n");
    push(b"done\n");

    let (summary, total_bytes, handle_id) = sp.finish(CommandFamily::Generic, false);
    let id = handle_id.expect("clean log with lots of whitespace should still spool");
    assert_eq!(total_bytes, expected_len);
    assert!(
        !summary.contains("potential credentials detected"),
        "{summary}"
    );
    assert!(dir.path().join(format!("{id}.txt")).is_file());
}

#[test]
fn output_spooler_bounds_single_gigantic_line() {
    let dir = tempfile::tempdir().unwrap();
    let raw = "x".repeat(50_000);
    let mut sp = OutputSpooler::new(true, Some(dir.path()));
    sp.push_chunk(raw.as_bytes());
    let (summary, total_bytes, handle_id) = sp.finish(CommandFamily::Generic, false);
    let id = handle_id.expect("handle should be persisted");
    assert_eq!(total_bytes, 50_000);
    assert!(summary.len() < 4096, "summary len {}", summary.len());
    assert!(summary.contains("[line truncated]"), "{summary}");
    assert_eq!(
        fs::read_to_string(dir.path().join(format!("{id}.txt")))
            .unwrap()
            .len(),
        50_000
    );
}

#[test]
fn spawn_and_capture_with_spools_above_cap_and_preserves_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let cmd: Vec<String> = vec![
        "cmd".into(),
        "/C".into(),
        "(for /L %i in (1,1,120) do @echo line %i) & exit /b 7".into(),
    ];
    #[cfg(not(windows))]
    let cmd: Vec<String> = vec![
        "sh".into(),
        "-c".into(),
        "i=1; while [ $i -le 120 ]; do echo \"line $i\"; i=$((i+1)); done; exit 7".into(),
    ];

    let cfg = CaptureConfig {
        raw: false,
        no_store: false,
        no_footer: false,
        raw_stderr: false,
        stop_on_wac: false,
        family: CommandFamily::Generic,
        max_store_bytes: 512,
        outputs_dir: Some(dir.path()),
    };
    let mut out_buf = Vec::new();
    let (captured, exit_code, blocked) = spawn_and_capture_with(&cmd, &cfg, &mut out_buf).unwrap();
    assert!(captured.is_none());
    assert_eq!(exit_code, 7);
    assert!(!blocked);

    let summary = String::from_utf8(out_buf).unwrap();
    assert!(summary.contains("line 1"), "{summary}");
    assert!(summary.contains("line 120"), "{summary}");
    assert!(!summary.contains("line 50"), "{summary}");
    assert!(summary.contains("footnote output h-"), "{summary}");

    let handle_id = summary
        .split("footnote output ")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .unwrap();
    let stored = fs::read_to_string(dir.path().join(format!("{handle_id}.txt"))).unwrap();
    assert!(stored.contains("line 50"), "{stored}");
    assert!(stored.len() > 512);
}

/// A command that writes to stdout and stderr, starts a grandchild that outlives it by about 119 s and exits with code 7.
/// The grandchild is a copy of `ping.exe` under a name no other process has, so `kill` finds exactly that one.
#[cfg(windows)]
struct LeakyCommand {
    dir: tempfile::TempDir,
    grandchild: String,
}

#[cfg(windows)]
impl LeakyCommand {
    /// `redirect` closes one of the grandchild's streams (`>nul`), so that it keeps only the other one open.
    fn new(name: &str, redirect: &str, lines: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let grandchild = format!("fn-leak-{}-{name}.exe", std::process::id());
        let ping = footnote_core::windows_system_executable("ping.exe").unwrap();
        fs::copy(ping, dir.path().join(&grandchild)).unwrap();
        let script = [
            format!("@for /L %%i in (1,1,{lines}) do @echo out line %%i"),
            "@echo err line 1>&2".to_string(),
            format!("@start \"\" /b \"%~dp0{grandchild}\" -n 120 127.0.0.1 {redirect}"),
            "@exit /b 7".to_string(),
        ]
        .join("\r\n");
        fs::write(dir.path().join("leak.cmd"), script).unwrap();
        Self { dir, grandchild }
    }

    fn cmd(&self) -> Vec<String> {
        let script = self.dir.path().join("leak.cmd");
        vec![script.to_string_lossy().into_owned()]
    }

    /// Ends the grandchild and waits until its program file can be deleted. False if it was no longer running.
    fn kill(self) -> bool {
        let taskkill = footnote_core::windows_system_executable("taskkill.exe").unwrap();
        let killed = Command::new(taskkill)
            .args(["/F", "/IM", &self.grandchild])
            .output()
            .unwrap()
            .status
            .success();
        let program = self.dir.path().join(&self.grandchild);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while let Err(err) = fs::remove_file(&program) {
            assert!(
                std::time::Instant::now() < deadline,
                "grandchild still runs: {err}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        killed
    }
}

/// #1002: a grandchild that inherited stdout or stderr kept the pipe open, and the run waited for it to exit.
#[cfg(windows)]
#[test]
fn leaked_pipe_handle_does_not_outlive_the_command() {
    for (name, redirect) in [("both", ""), ("err", ">nul"), ("out", "2>nul")] {
        let leaky = LeakyCommand::new(name, redirect, 1);
        let result = spawn_and_capture(&leaky.cmd(), false, false);
        let killed = leaky.kill();
        assert!(killed, "{name}: the grandchild was gone already");

        let (out, code, blocked) = result.unwrap();
        let out = out.unwrap();
        assert_eq!(code, 7, "{name}: {out}");
        assert!(!blocked);
        assert!(out.contains("out line 1"), "{name}: {out}");
        assert!(out.contains("err line"), "{name}: {out}");
    }
}

/// #1002: output the command wrote before it exited is kept even when the reader gets to it after the grace window.
#[cfg(windows)]
#[test]
fn leaked_pipe_handle_does_not_cut_output_from_a_slow_reader() {
    struct SlowStart(Vec<u8>);
    impl Write for SlowStart {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                std::thread::sleep(Duration::from_millis(600));
            }
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let leaky = LeakyCommand::new("slow", "", 1000);
    let cfg = CaptureConfig {
        raw: true,
        no_store: true,
        no_footer: true,
        raw_stderr: false,
        stop_on_wac: false,
        family: CommandFamily::Generic,
        max_store_bytes: 0,
        outputs_dir: None,
    };
    let mut sink = SlowStart(Vec::new());
    let result = spawn_and_capture_with(&leaky.cmd(), &cfg, &mut sink);
    assert!(leaky.kill(), "the grandchild was gone already");

    assert_eq!(result.unwrap().1, 7);
    let out = String::from_utf8_lossy(&sink.0);
    let kept = out.matches("out line ").count();
    assert_eq!(kept, 1000, "lost output: {out}");
    assert!(out.contains("err line"), "{out}");
}

/// #1214: on Unix, a background process that inherited stdout or stderr must not keep the run waiting past the grace window.
#[cfg(unix)]
#[test]
fn unix_leaked_pipe_handle_does_not_outlive_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("bg.pid");
    let cmd: Vec<String> = vec![
        "sh".into(),
        "-c".into(),
        "sleep 30 & echo $! > \"$1\"; echo hi".into(),
        "_".into(),
        pid_file.to_string_lossy().into_owned(),
    ];
    let started = std::time::Instant::now();
    let (out, code, blocked) = spawn_and_capture(&cmd, false, false).unwrap();
    let elapsed = started.elapsed();

    if let Ok(pid) = fs::read_to_string(&pid_file) {
        let pid = pid.trim();
        if !pid.is_empty() {
            let _ = Command::new("kill").arg(pid).status();
        }
    }

    assert!(
        elapsed < Duration::from_secs(2),
        "waited too long for background process: {elapsed:?}"
    );
    assert_eq!(code, 0);
    assert!(!blocked);
    assert_eq!(out.unwrap().trim(), "hi");
}

/// #1214: on Unix, a background process that keeps refilling stdout after the command exits must not keep the run
/// draining forever past the grace window.
#[cfg(unix)]
#[test]
fn unix_refilling_pipe_does_not_hang_after_exit() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("yes.pid");
    let mut child = Command::new("sh")
        .args([
            "-c",
            "yes & echo $! > \"$1\"; echo hi",
            "_",
            pid_file.to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (mut out, _) =
        footnote_core::pipe_drain::bound_to_exit(&child, stdout, None, Duration::from_millis(150));

    let started = std::time::Instant::now();
    let mut buf = Vec::new();
    let read_res = out.read_to_end(&mut buf);
    let elapsed = started.elapsed();
    let status = child.wait().unwrap();
    drop(out);

    if let Ok(pid) = fs::read_to_string(&pid_file) {
        let pid = pid.trim();
        if !pid.is_empty() {
            let _ = Command::new("kill").arg("-9").arg(pid).status();
        }
    }

    let bytes = read_res.unwrap();
    assert!(bytes > 0, "expected bytes from child stdout");
    assert!(
        elapsed < Duration::from_secs(2),
        "waited too long for refilling background process: {elapsed:?} ({bytes} bytes)"
    );
    assert!(status.success(), "child exited with {status}");
    let text = String::from_utf8_lossy(&buf);
    assert!(
        text.contains("hi"),
        "expected stdout to contain 'hi' (got {} bytes)",
        buf.len()
    );
}

/// #1214: closing stdout during streaming (or buffered) `--raw` output must end cleanly without a BrokenPipe error.
#[test]
fn raw_output_treats_broken_pipe_as_clean_end() {
    struct BrokenPipeWriter;
    impl Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
    }

    #[cfg(windows)]
    let cmd: Vec<String> = vec!["cmd".into(), "/C".into(), "echo hi".into()];
    #[cfg(not(windows))]
    let cmd: Vec<String> = vec!["sh".into(), "-c".into(), "echo hi".into()];

    for (name, max_store_bytes) in [("streaming", 0), ("buffered", MAX_STORE_BYTES)] {
        let cfg = CaptureConfig {
            raw: true,
            no_store: true,
            no_footer: true,
            raw_stderr: false,
            stop_on_wac: false,
            family: CommandFamily::Generic,
            max_store_bytes,
            outputs_dir: None,
        };
        let mut sink = BrokenPipeWriter;
        let (captured, exit_code, blocked) =
            spawn_and_capture_with(&cmd, &cfg, &mut sink).expect(name);
        assert!(captured.is_none(), "{name}");
        assert_eq!(exit_code, 0, "{name}");
        assert!(!blocked, "{name}");
    }
}

#[test]
fn classifies_cbuild_ctest_and_cargo_bench() {
    let v = |s: &str| s.split_whitespace().map(str::to_string).collect::<Vec<_>>();
    assert_eq!(
        classify_command(&v("cmake -B build")),
        CommandFamily::CBuild
    );
    assert_eq!(
        classify_command(&v("ninja -C build")),
        CommandFamily::CBuild
    );
    assert_eq!(
        classify_command(&v("gcc -O2 main.c")),
        CommandFamily::CBuild
    );
    assert_eq!(
        classify_command(&v("g++ -std=c++20 main.cpp")),
        CommandFamily::CBuild
    );
    assert_eq!(
        classify_command(&v("clang++ main.cpp")),
        CommandFamily::CBuild
    );
    assert_eq!(
        classify_command(&v("cl /EHsc main.cpp")),
        CommandFamily::CBuild
    );
    assert_eq!(
        classify_command(&v("msbuild app.sln")),
        CommandFamily::CBuild
    );
    assert_eq!(
        classify_command(&v("ctest --test-dir build")),
        CommandFamily::CTest
    );
    assert_eq!(
        classify_command(&v("cargo bench")),
        CommandFamily::CargoTest
    );
}

#[test]
fn cargo_bench_preserves_bench_lines() {
    let raw = "\
   Compiling app v0.1.0
    Finished `bench` profile [optimized] target(s) in 1.20s
     Running benches/my_bench.rs
running 2 tests
test bench_fast ... bench:          12 ns/iter (+/- 1)
test bench_slow ... bench:       1,234 ns/iter (+/- 50)
test result: ok. 0 passed; 0 failed; 0 ignored; 2 measured; 0 filtered out; finished in 1.00s
";
    let out = filter_output(CommandFamily::CargoTest, Some("bench"), raw);
    assert!(out.contains("test bench_fast ... bench:"), "{out}");
    assert!(out.contains("test bench_slow ... bench:"), "{out}");
    assert!(!out.contains("Compiling app"), "{out}");
}

#[test]
fn output_diff_and_prev_last_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let p1 = dir.path().join("h-111111111111.txt");
    let p2 = dir.path().join("h-222222222222.txt");
    fs::write(&p1, "alpha\nbeta\ngamma\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&p2, "alpha\nbeta_mod\ngamma\ndelta\n").unwrap();

    let prev = resolve_handle_id(dir.path(), "prev").unwrap();
    let last = resolve_handle_id(dir.path(), "last").unwrap();
    assert_eq!(prev, "h-111111111111");
    assert_eq!(last, "h-222222222222");

    let (diff, added, removed) = unified_diff(
        &prev,
        "alpha\nbeta\ngamma\n",
        &last,
        "alpha\nbeta_mod\ngamma\ndelta\n",
    );
    assert_eq!(added, 2);
    assert_eq!(removed, 1);
    assert!(diff.contains("-beta"), "{diff}");
    assert!(diff.contains("+beta_mod"), "{diff}");
    assert!(diff.contains("+delta"), "{diff}");
}

#[test]
fn partial_failure_semantic_delta_formats_fixed_unchanged_and_new() {
    let prev_raw = "\
test a ... FAILED
test b ... FAILED

---- a stdout ----
panicked at a
---- b stdout ----
panicked at b
test result: FAILED. 0 passed; 2 failed; 0 ignored;
";
    let curr_raw = "\
test b ... FAILED
test c ... FAILED

---- b stdout ----
panicked at b
---- c stdout ----
panicked at c
test result: FAILED. 1 passed; 2 failed; 0 ignored;
";
    let prev_failed = extract_failed_tests(prev_raw);
    let curr_failed = extract_failed_tests(curr_raw);
    assert_eq!(prev_failed, vec!["a", "b"]);
    assert_eq!(curr_failed, vec!["b", "c"]);

    let delta = PartialFailureDelta {
        prior_handle: "h-prev123".to_string(),
        fixed: vec!["a".to_string()],
        unchanged: vec!["b".to_string()],
        new: vec!["c".to_string()],
    };
    let out = format_partial_delta(&delta, curr_raw, curr_raw);
    assert!(out.contains("fixed: [a]"), "{out}");
    assert!(out.contains("unchanged: [b]"), "{out}");
    assert!(out.contains("new: [c]"), "{out}");
    assert!(out.contains("panicked at c"), "{out}");
    assert!(!out.contains("panicked at b"), "{out}");
}

#[test]
fn agy_reread_deduplicates_slices_and_invalidates_on_change() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).unwrap();

    let file = dir.path().join("sample.rs");
    fs::write(&file, "line1\nline2\nline3\nline4\nline5\n").unwrap();

    let make_event = |step: u64, start: Option<u64>, end: Option<u64>| {
        let mut args = serde_json::Map::new();
        args.insert("Path".into(), json!(file.to_string_lossy().to_string()));
        if let Some(s) = start {
            args.insert("StartLine".into(), json!(s));
        }
        if let Some(e) = end {
            args.insert("EndLine".into(), json!(e));
        }
        json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-slice-test",
            "stepIdx": step,
            "toolCall": {
                "name": "read_file",
                "args": args
            }
        })
    };

    // 1. First slice read (1..10): allowed
    let ev1 = make_event(1, Some(1), Some(10));
    assert!(
        agy_reread_check_and_record_in(&ev1, tool_input_object(&ev1).unwrap(), &state_dir)
            .is_none()
    );

    // 2. Identical slice read (1..10): denied
    let ev2 = make_event(2, Some(1), Some(10));
    let deny2 = agy_reread_check_and_record_in(&ev2, tool_input_object(&ev2).unwrap(), &state_dir);
    assert!(
        deny2.is_some(),
        "expected identical slice to be deduplicated"
    );

    // 3. Sub-slice read (3..7): denied
    let ev3 = make_event(3, Some(3), Some(7));
    let deny3 = agy_reread_check_and_record_in(&ev3, tool_input_object(&ev3).unwrap(), &state_dir);
    assert!(deny3.is_some(), "expected sub-slice to be deduplicated");

    // 4. Disjoint slice read (11..20): allowed
    let ev4 = make_event(4, Some(11), Some(20));
    assert!(
        agy_reread_check_and_record_in(&ev4, tool_input_object(&ev4).unwrap(), &state_dir)
            .is_none()
    );

    // 5. Modify file -> invalidates cache -> slice (1..10) allowed again
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(&file, "line1\nchanged\nline3\nline4\nline5\n").unwrap();
    let ev5 = make_event(5, Some(1), Some(10));
    assert!(
        agy_reread_check_and_record_in(&ev5, tool_input_object(&ev5).unwrap(), &state_dir)
            .is_none()
    );

    // 6. Missing `stepIdx` falls back to monotonic counter and still deduplicates repeats.
    let no_step_ev = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-no-step-unit",
        "toolCall": {
            "name": "read_file",
            "args": {"Path": file.to_string_lossy().to_string()}
        }
    });
    assert!(
        agy_reread_check_and_record_in(
            &no_step_ev,
            tool_input_object(&no_step_ev).unwrap(),
            &state_dir,
        )
        .is_none()
    );
    let deny_no_step = agy_reread_check_and_record_in(
        &no_step_ev,
        tool_input_object(&no_step_ev).unwrap(),
        &state_dir,
    )
    .expect("repeat read without stepIdx must be denied");
    assert!(
        deny_no_step.contains("unchanged since step 1"),
        "{deny_no_step}"
    );
}

#[test]
fn concurrent_reread_cache_updates_do_not_lose_entries() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    fs::create_dir_all(&state_dir).unwrap();
    let files: Vec<PathBuf> = (0..6)
        .map(|i| {
            let p = dir.path().join(format!("file_{i}.txt"));
            fs::write(&p, format!("content {i}\nline2\n")).unwrap();
            p
        })
        .collect();

    let barrier = std::sync::Barrier::new(files.len());
    std::thread::scope(|scope| {
        for (i, file) in files.iter().enumerate() {
            let (barrier, state_dir) = (&barrier, &state_dir);
            scope.spawn(move || {
                let ev = json!({
                    "hookEventName": "PreToolUse",
                    "conversationId": "conv-concurrent",
                    "stepIdx": (i as u64) + 1,
                    "toolCall": {
                        "name": "read_file",
                        "args": {
                            "Path": file.to_string_lossy()
                        }
                    }
                });
                barrier.wait();
                assert!(
                    agy_reread_check_and_record_in(&ev, tool_input_object(&ev).unwrap(), state_dir)
                        .is_none()
                );
            });
        }
    });

    let cache_path = reread_cache_file(&state_dir, "conv-concurrent");
    let raw: Value = serde_json::from_str(&fs::read_to_string(&cache_path).unwrap()).unwrap();
    let entries = raw["entries"].as_object().unwrap();
    assert_eq!(
        entries.len(),
        files.len(),
        "concurrent lean-read-cache RMW lost entries: {:?}",
        entries.keys().collect::<Vec<_>>()
    );
}

#[test]
fn pre_tool_use_hook_in_respects_usage_lean_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let ev = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-lean-flag",
        "toolCall": {
            "name": "run_command",
            "args": {"CommandLine": "cargo test"}
        }
    });
    assert!(
        pre_tool_use_hook_in(state, &ev).is_some(),
        "default usage.lean_enabled should rewrite"
    );
    fs::write(state.join("usage.json"), r#"{"lean_enabled": false}"#).unwrap();
    assert!(
        pre_tool_use_hook_in(state, &ev).is_none(),
        "usage.lean_enabled = false must suppress PreToolUse Lean rewrite"
    );
}

#[test]
fn agy_reread_and_read_cap_cover_isolation_window_binary_write_and_unindexed() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    fs::create_dir_all(&state).unwrap();

    let file = tmp.path().join("arch.md");
    fs::write(&file, "# Architecture\nLine one\nLine two\n").unwrap();
    let path_str = file.to_string_lossy().into_owned();
    let agy_read = |conv: &str, step: Option<u64>, path: &str| {
        let mut ev = json!({
            "hookEventName": "PreToolUse",
            "conversationId": conv,
            "toolCall": {"name": "read_file", "args": {"Path": path}}
        });
        if let Some(s) = step {
            ev["stepIdx"] = json!(s);
        }
        pre_tool_use_hook_in(&state, &ev)
    };

    assert!(agy_read("conv-a", Some(4), &path_str).is_none());
    let repeat = agy_read("conv-a", Some(7), &path_str).expect("repeat read must deny");
    assert_eq!(repeat["decision"], "deny", "{repeat}");

    // Different conversation is isolated.
    assert!(agy_read("conv-other", Some(8), &path_str).is_none());

    // After > K (20) intervening steps, the window expires.
    assert!(agy_read("conv-a", Some(35), &path_str).is_none());

    // Binary/image files are exempt from repeat read denial.
    let img = tmp.path().join("screen.png");
    fs::write(&img, b"\x89PNG\r\n\x1a\nfake-png-bytes").unwrap();
    let img_str = img.to_string_lossy().into_owned();
    assert!(agy_read("conv-a", Some(36), &img_str).is_none());
    assert!(agy_read("conv-a", Some(37), &img_str).is_none());

    // Missing stepIdx tracks monotonic counter, and write_file invalidates cached entry.
    let cfg = tmp.path().join("config.toml");
    fs::write(&cfg, "mode = \"fast\"\n").unwrap();
    let cfg_str = cfg.to_string_lossy().into_owned();
    assert!(agy_read("conv-nostep", None, &cfg_str).is_none());
    let cfg_repeat =
        agy_read("conv-nostep", None, &cfg_str).expect("repeat without stepIdx must deny");
    assert_eq!(cfg_repeat["decision"], "deny", "{cfg_repeat}");
    let write_ev = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-nostep",
        "toolCall": {"name": "write_file", "args": {"Path": cfg_str}}
    });
    assert!(pre_tool_use_hook_in(&state, &write_ev).is_none());
    assert!(agy_read("conv-nostep", None, &cfg_str).is_none());

    #[cfg(feature = "code")]
    {
        let other_dir = tmp.path().join("other");
        fs::create_dir_all(&other_dir).unwrap();
        let grep_unindexed = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-code",
            "stepIdx": 4,
            "workspacePaths": [other_dir.to_string_lossy()],
            "toolCall": {"name": "grep_search", "args": {"Query": "foo"}}
        });
        assert!(pre_tool_use_hook_in(&state, &grep_unindexed).is_none());

        let log_file = tmp.path().join("huge.log");
        let body: String = (1..=2500).map(|i| format!("log line {i}\n")).collect();
        fs::write(&log_file, body).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "USER_INPUT", "content": "Investigate the failure"})
            ),
        )
        .unwrap();
        let cap_ev = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-cap",
            "stepIdx": 1,
            "transcriptPath": transcript.to_string_lossy(),
            "toolCall": {"name": "read_file", "args": {"Path": log_file.to_string_lossy()}}
        });
        let cap_resp =
            pre_tool_use_hook_in(&state, &cap_ev).expect("huge unindexed file must deny");
        assert_eq!(cap_resp["decision"], "deny", "{cap_resp}");
        let cap_reason = cap_resp["reason"].as_str().unwrap();
        assert!(cap_reason.contains("2500 lines"), "{cap_reason}");
        assert!(cap_reason.contains("StartLine and EndLine"), "{cap_reason}");
    }
}

fn capped_options(max_bytes: usize) -> RunOptions {
    RunOptions {
        raw: false,
        no_store: false,
        stdin_mode: false,
        rewrite: None,
        family_override: None,
        no_footer: false,
        raw_stderr: false,
        max_bytes: Some(max_bytes),
        command: vec!["tool".to_string()],
    }
}

/// `body` through the clip and footer `footnote run` prints, under `--max-bytes 8800`.
fn clipped(body: &str, handle: Option<&str>, has_secrets: bool) -> String {
    let cap = OutputCap::new(8_800);
    let out = fit_to_cap(cap, body, None, None, |len| {
        build_footer(
            CommandFamily::Generic,
            body.len(),
            len,
            handle,
            false,
            has_secrets,
        )
    });
    // The host's ceilings, measured by serde_json and not by the code under test.
    assert!(out.len() <= 8_800, "raw {}", out.len());
    let wire = serde_json::to_string(&out).unwrap().len() - 2;
    assert!(wire <= 9_200, "wire {wire}");
    assert_eq!(open_fence(&out), None, "{out}");
    out
}

/// #1003: prose over the cap keeps its first and last lines and ends with the handle of the full output.
#[test]
fn inline_cap_keeps_head_tail_and_handle_of_prose() {
    let body: String = (0..600)
        .map(|i| format!("line {i}: the quick brown fox jumps over the lazy dog\n"))
        .collect();
    let out = clipped(&body, Some("h-abcdef012345"), false);
    assert!(out.starts_with("line 0:"), "{out}");
    assert!(out.contains("line 599:"), "{out}");
    assert!(!out.contains("line 300:"), "{out}");
    assert!(out.contains("B clipped to fit the inline cap"), "{out}");
    assert!(
        out.ends_with("| full: footnote output h-abcdef012345 [--grep|--search pat]]\n"),
        "{out}"
    );
    assert!(out.len() > 8_000, "the budget is used: {}", out.len());
}

/// #1003: quotes, CRLF, backslashes and control bytes grow in JSON, so the escaped ceiling cuts first.
#[test]
fn inline_cap_counts_json_escaping() {
    let every_ascii: String = (0u8..128).map(char::from).chain("é€😀".chars()).collect();
    assert_eq!(
        json_wire_len(&every_ascii),
        serde_json::to_string(&every_ascii).unwrap().len() - 2
    );

    for unit in ["\"C:\\a\\b\" \"q\"\r\n", "\u{1}\u{2}\u{1b}x\n", "\"\"\"\""] {
        let body = unit.repeat(4_000);
        let out = clipped(&body, Some("h-abcdef012345"), false);
        assert!(out.len() < 8_800, "escaped ceiling binds: {}", out.len());
        assert!(out.contains("B clipped"), "{out}");
        assert!(out.contains("footnote output h-abcdef012345"), "{out}");
    }

    // Under the raw cap, but not once escaped.
    let quotes = "\"".repeat(6_000);
    assert!(!OutputCap::new(8_800).fits(&quotes));
    clipped(&quotes, None, false);
}

/// #1003: one long line of multi-byte characters is cut between characters.
#[test]
fn inline_cap_cuts_on_utf8_boundaries() {
    for unit in ["é", "€", "😀", "a€"] {
        let out = clipped(&unit.repeat(20_000), None, false);
        assert!(out.starts_with(unit) && out.contains("B clipped"), "{unit}");
    }
}

/// #1003: a fence cut open is closed before the notice, reopened for the tail and closed before the footer.
#[test]
fn inline_cap_closes_markdown_fences() {
    let code = "let x = 1;\n".repeat(2_000);
    for fence in ["```", "~~~", "````"] {
        let closed = format!("intro\n{fence}rust\n{code}{fence}\noutro\n");
        let out = clipped(&closed, None, false);
        let (head, tail) = out.split_once("[... ").unwrap();
        assert!(head.ends_with(&format!("\n{fence}\n")), "{out}");
        assert!(tail.contains(&format!("...]\n{fence}\n")), "{out}");
        assert!(tail.contains(&format!("\n{fence}\noutro")), "{out}");

        let unclosed = format!("{fence}\n{code}");
        let out = clipped(&unclosed, None, false);
        assert!(
            out.contains(&format!("\n{fence}\n[footnote: generic ")),
            "{out}"
        );
    }
    assert_eq!(open_fence("```a``` inline\n    ```indented\n"), None);
    assert_eq!(open_fence("````\n```\n"), Some("````".to_string()));
    assert_eq!(open_fence("~~~\n```\n"), Some("~~~".to_string()));
}

/// #1003: `--raw` has no cap; without it the cap is the one asked for.
#[test]
fn inline_cap_does_not_apply_to_raw() {
    let mut opts = capped_options(8_800);
    assert_eq!(opts.cap().map(|c| (c.raw, c.wire)), Some((8_800, 9_200)));
    opts.raw = true;
    assert!(opts.cap().is_none());
    opts.raw = false;
    opts.max_bytes = None;
    assert!(opts.cap().is_none());
}

/// #1003: clipping stores nothing that shortening would not: no credentials, nothing under `--no-store`.
#[test]
fn inline_cap_never_stores_secrets() {
    let mut opts = capped_options(8_800);
    let never = |_: &str| -> anyhow::Result<String> { panic!("must not store") };
    let body = format!(
        "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n{}",
        "noise line\n".repeat(2_000)
    );
    assert!(contains_secrets(&body));
    assert_eq!(clip_handle(&opts, true, &body, never), None);
    let out = clipped(&body, None, true);
    assert!(
        out.contains("full output not stored: potential credentials detected"),
        "{out}"
    );
    assert!(!out.contains("footnote output h-"), "{out}");

    opts.no_store = true;
    assert_eq!(clip_handle(&opts, false, "text", never), None);
    opts.no_store = false;
    assert_eq!(
        clip_handle(&opts, false, "text", |_| Ok("h-1".to_string())),
        Some("h-1".to_string())
    );
}

/// #1003: with no footer (`| tail`) the notice names the handle, and a Python hint printed after counts too.
#[test]
fn inline_cap_without_footer_and_with_hint() {
    let cap = OutputCap::new(MIN_OUTPUT_CAP);
    let body = "word ".repeat(2_000);
    let hint = "footnote hint: 'pkg' lives under src/ — rerun with PYTHONPATH=src";
    let out = fit_to_cap(cap, &body, Some("h-abcdef012345"), Some(hint), |_| {
        "\n".to_string()
    });
    assert!(
        out.contains("B clipped: footnote output h-abcdef012345 ...]"),
        "{out}"
    );
    assert!(
        cap.fits(&format_output_with_hint(&out, Some(hint))),
        "{out}"
    );
}

/// #1003: the summary of an output too large to store whole is clipped too, with its footer kept.
#[test]
fn inline_cap_clips_a_spooled_summary() {
    let mut spooler = OutputSpooler::new(false, None);
    let line = format!("{}\n", "\"spooled\" ".repeat(150));
    spooler.push_chunk(line.repeat(100).as_bytes());
    let (summary, _, _) = spooler.finish(CommandFamily::Generic, false);
    assert!(summary.len() > 30_000);
    let cap = OutputCap::new(8_800);
    let out = cap_summary(cap, &summary, false);
    assert!(cap.fits(&out), "{}", out.len());
    // The footer stays, and states the size that is shown.
    let (body, footer) = out.split_once("\n[footnote: ").unwrap();
    assert!(footer.contains(&format!("-> {}B ", body.len())), "{footer}");
    assert!(footer.contains("| 100 lines |"), "{footer}");
    assert_eq!(cap_summary(cap, "short\n", false), "short\n");
}

/// #1003: only the Antigravity rewrite carries the cap, on every part it rewrites.
#[test]
fn antigravity_rewrite_passes_the_inline_cap() {
    let line = "git status && cargo test 2>&1 | tail -5";
    let agy = json!({"hookEventName": "PreToolUse", "conversationId": "c",
        "toolCall": {"name": "run_command", "args": {"CommandLine": line}}});
    let out = pre_tool_use_hook(&agy).expect("rewritten");
    let rewritten = out["overwrite"]["CommandLine"].as_str().unwrap();
    assert_eq!(
        rewritten.matches(" run --max-bytes 8800 ").count(),
        2,
        "{rewritten}"
    );
    assert!(
        rewritten.contains(" run --max-bytes 8800 --no-footer -- cargo test"),
        "{rewritten}"
    );
    assert!(!rewritten.contains('\0'), "{rewritten}");

    let claude = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
        "tool_input": {"command": line}});
    let out = pre_tool_use_hook(&claude).expect("rewritten");
    let rewritten = out["hookSpecificOutput"]["updatedInput"]["command"]
        .as_str()
        .unwrap();
    assert!(!rewritten.contains("--max-bytes"), "{rewritten}");
}

#[cfg(all(feature = "memory", feature = "code"))]
#[test]
fn argv_is_read_only_accepts_max_bytes_digits_only() {
    assert!(rewrite::argv_is_read_only(&[
        "footnote",
        "run",
        "--max-bytes",
        "8800",
        "--",
        "git",
        "status",
    ]));
    assert!(rewrite::argv_is_read_only(&[
        "footnote",
        "run",
        "--max-bytes=8800",
        "--",
        "git",
        "status",
    ]));
    assert!(!rewrite::argv_is_read_only(&[
        "footnote",
        "run",
        "--max-bytes",
        "8800x",
        "--",
        "git",
        "status",
    ]));
    assert!(!rewrite::argv_is_read_only(&[
        "footnote",
        "run",
        "--max-bytes",
        "--",
        "git",
        "status",
    ]));
}

/// #1244: valued or boolean non-watch `-w` and non-follow `-f` flags must not prevent wrapping.
#[test]
fn keeps_running_distinguishes_valued_w_and_f_flags() {
    let v = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
    let not_running = [
        "pnpm -w add x",
        "pnpm add -w x",
        "pnpm -w install",
        "pnpm -w run build",
        "pnpm -F web build",
        "npm -w pkg ci",
        "npm ci -w pkg",
        "npm -w pkg install",
        "npm install -f",
        "npm run build -w",
        "yarn -w build",
        "bun -w add x",
        "docker build -f Dockerfile .",
        "docker compose -f compose.yml ps",
        "docker compose -f compose.yml logs",
        "docker ps -f status=running",
        "kubectl get -f manifest.yaml",
        "kubectl apply -f manifest.yaml",
        "kubectl describe -f manifest.yaml",
        "make -f Makefile",
        "make -f Makefile -w",
        "make -W target",
        "just -f Justfile",
        "git log -f",
        "gh api -f key=val",
        "docker build -- -f",
    ];
    for cmd in not_running {
        assert!(
            !rewrite::keeps_running(&v(cmd)),
            "expected false for {cmd:?}"
        );
    }

    let running = [
        "docker logs -f api",
        "docker logs -ft api",
        "docker compose logs -f",
        "docker compose -f compose.yml logs -f",
        "docker compose -f compose.yml logs -f api",
        "podman logs -f api",
        "kubectl logs -f pod-1",
        "kubectl -n default logs -f pod-1",
        "kubectl get pods -w",
        "kubectl -n x get pods -w",
        "tail -f app.log",
        "tail -F app.log",
        "tail -fn 50 app.log",
        "journalctl -f",
        "jest -w",
        "vitest -w",
        "tsc -w",
        "npx tsc -w",
        "cargo watch -x test",
        "npm run dev",
        "npm run build -- --watch",
        "npm run build -- -w",
        "pnpm run build -w",
        "yarn build -w",
        "bun run build -w",
        "pnpm -w run build -- -w",
        "vite --watch",
        "docker logs --follow api",
    ];
    for cmd in running {
        assert!(rewrite::keeps_running(&v(cmd)), "expected true for {cmd:?}");
    }

    let rewritten = [
        ("pnpm -w add x", Some("footnote run -- pnpm -w add x")),
        ("npm -w pkg ci", Some("footnote run -- npm -w pkg ci")),
        (
            "docker build -f Dockerfile .",
            Some("footnote run -- docker build -f Dockerfile ."),
        ),
        (
            "kubectl get -f manifest.yaml",
            Some("footnote run -- kubectl get -f manifest.yaml"),
        ),
        ("make -f Makefile", Some("footnote run -- make -f Makefile")),
        ("docker logs -f api", None),
        ("kubectl logs -f pod-1", None),
        ("docker compose -f compose.yml logs -f", None),
    ];
    for (cmd, want) in rewritten {
        assert_eq!(rewrite_command(cmd).as_deref(), want, "{cmd:?}");
    }
}
