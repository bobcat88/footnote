//! Integration tests for #65 & #569: Antigravity (`agy`) PreToolUse interception,
//! unchanged re-read guard, large-file outline/cap, grep guidance, and install/uninstall wiring.
use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn run_lean_hook(state: &Path, event: &Value) -> Value {
    let out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .args(["hook", "lean"])
        .write_stdin(event.to_string())
        .output()
        .expect("spawn footnote hook lean");
    assert!(
        out.status.success(),
        "footnote hook lean failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid JSON output from Antigravity hook")
}

fn agy_read_event(conv: &str, step: Option<u64>, args: Value) -> Value {
    let mut ev = json!({
        "hookEventName": "PreToolUse",
        "conversationId": conv,
        "toolCall": {
            "id": "toolu_read",
            "name": "read_file",
            "args": args,
        }
    });
    if let Some(s) = step {
        ev["stepIdx"] = json!(s);
    }
    ev
}

#[test]
fn antigravity_unchanged_reread_guard_denies_hot_repeat_and_respects_all_fail_open_invariants() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let file = tmp.path().join("notes.md");
    fs::write(&file, "# Architecture\nLine one\nLine two\n").unwrap();
    let path_str = file.to_string_lossy().into_owned();

    // 1. First whole-file read is allowed and recorded.
    let first = run_lean_hook(
        &state,
        &agy_read_event("conv-reread", Some(4), json!({"Path": path_str})),
    );
    assert_eq!(first, json!({"decision": "allow"}));

    // 2. Identical whole-file re-read within K=20 steps is denied with step reference.
    let second = run_lean_hook(
        &state,
        &agy_read_event("conv-reread", Some(7), json!({"Path": path_str})),
    );
    assert_eq!(second["decision"], "deny", "{second}");
    let reason = second["reason"].as_str().unwrap();
    assert!(reason.contains("unchanged since step 4"), "{reason}");
    assert!(reason.contains("StartLine and EndLine"), "{reason}");

    // 3. A line-range sub-slice of an already whole-file-read unchanged file is deduplicated (#669).
    let ranged = run_lean_hook(
        &state,
        &agy_read_event(
            "conv-reread",
            Some(8),
            json!({"Path": path_str, "StartLine": 1, "EndLine": 2}),
        ),
    );
    assert_eq!(ranged["decision"], "deny", "{ranged}");
    let ranged_reason = ranged["reason"].as_str().unwrap();
    assert!(
        ranged_reason.contains("unchanged since whole-file read at step 4"),
        "{ranged_reason}"
    );

    // 4. A different conversation is never blocked by the first conversation's cache.
    let other_conv = run_lean_hook(
        &state,
        &agy_read_event("conv-other", Some(8), json!({"Path": path_str})),
    );
    assert_eq!(other_conv, json!({"decision": "allow"}));

    // 5. Calling edit_file on the path invalidates the cache immediately so the next read passes.
    let edit_ev = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-reread",
        "stepIdx": 9,
        "toolCall": {
            "id": "toolu_edit",
            "name": "edit_file",
            "args": {"Path": path_str}
        }
    });
    assert_eq!(
        run_lean_hook(&state, &edit_ev),
        json!({"decision": "allow"})
    );
    let after_edit = run_lean_hook(
        &state,
        &agy_read_event("conv-reread", Some(10), json!({"Path": path_str})),
    );
    assert_eq!(after_edit, json!({"decision": "allow"}));

    // 6. Changing file content externally (without edit_file) invalidates via size/mtime/hash.
    fs::write(
        &file,
        "# Architecture\nLine one\nLine two\nLine three added!\n",
    )
    .unwrap();
    let after_external_change = run_lean_hook(
        &state,
        &agy_read_event("conv-reread", Some(11), json!({"Path": path_str})),
    );
    assert_eq!(after_external_change, json!({"decision": "allow"}));

    // 7. After > K (20) intervening steps, the window expires so the agent is never wedged.
    let after_window = run_lean_hook(
        &state,
        &agy_read_event("conv-reread", Some(35), json!({"Path": path_str})),
    );
    assert_eq!(after_window, json!({"decision": "allow"}));

    // 8. Images and binary files are never blocked on repeat whole-file reads.
    let img = tmp.path().join("screen.png");
    fs::write(&img, b"\x89PNG\r\n\x1a\nfake-png-bytes").unwrap();
    let img_str = img.to_string_lossy().into_owned();
    assert_eq!(
        run_lean_hook(
            &state,
            &agy_read_event("conv-reread", Some(36), json!({"Path": img_str}))
        ),
        json!({"decision": "allow"})
    );
    assert_eq!(
        run_lean_hook(
            &state,
            &agy_read_event("conv-reread", Some(37), json!({"Path": img_str}))
        ),
        json!({"decision": "allow"})
    );

    // 9. Privacy check: cache lives under state/lean-read-cache and stores no plaintext file path.
    let cache_dir = state.join("lean-read-cache");
    assert!(cache_dir.is_dir(), "expected lean-read-cache dir");
    for entry in fs::read_dir(&cache_dir).unwrap().flatten() {
        let raw = fs::read_to_string(entry.path()).unwrap();
        assert!(
            !raw.contains("notes.md"),
            "plaintext filename leaked: {raw}"
        );
        assert!(
            !raw.contains("conv-reread"),
            "plaintext conversationId leaked: {raw}"
        );
    }
}

#[test]
fn antigravity_write_file_also_invalidates_cached_read_and_missing_step_idx_still_works() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let file = tmp.path().join("config.toml");
    fs::write(&file, "mode = \"fast\"\n").unwrap();
    let path_str = file.to_string_lossy().into_owned();

    // Without stepIdx, the fallback monotonic counter tracks steps cleanly.
    assert_eq!(
        run_lean_hook(
            &state,
            &agy_read_event("conv-nostep", None, json!({"Path": path_str}))
        ),
        json!({"decision": "allow"})
    );
    let repeat = run_lean_hook(
        &state,
        &agy_read_event("conv-nostep", None, json!({"Path": path_str})),
    );
    assert_eq!(repeat["decision"], "deny", "{repeat}");
    assert!(
        repeat["reason"]
            .as_str()
            .unwrap()
            .contains("unchanged since step 1"),
        "{repeat}"
    );

    // write_file invalidates the entry immediately.
    let write_ev = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-nostep",
        "toolCall": {
            "name": "write_file",
            "args": {"Path": path_str}
        }
    });
    assert_eq!(
        run_lean_hook(&state, &write_ev),
        json!({"decision": "allow"})
    );
    assert_eq!(
        run_lean_hook(
            &state,
            &agy_read_event("conv-nostep", None, json!({"Path": path_str}))
        ),
        json!({"decision": "allow"})
    );
}

#[cfg(feature = "code")]
#[test]
fn antigravity_large_indexed_code_file_gets_outline_and_grep_search_gets_guidance() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();

    // Build a >500-line Rust file with real symbols for the Code Graph index.
    let mut big_rs = String::from("// Large module for Antigravity outline-first test.\n\n");
    for i in 0..75 {
        big_rs.push_str(&format!(
            "pub fn helper_{i}(x: i64) -> i64 {{\n\
             \x20   let a = x.saturating_add({i});\n\
             \x20   let b = a.saturating_mul(2);\n\
             \x20   let c = b.saturating_sub(1);\n\
             \x20   let d = c.max(0);\n\
             \x20   d\n\
             }}\n\n"
        ));
    }
    let big_path = repo.join("src/engine.rs");
    fs::write(&big_path, &big_rs).unwrap();

    // Index the repo via CLI into the isolated state dir.
    let idx_out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .args(["code-index", &repo.to_string_lossy()])
        .output()
        .unwrap();
    assert!(
        idx_out.status.success(),
        "code-index failed: {}",
        String::from_utf8_lossy(&idx_out.stderr)
    );

    // 1. Whole-file read_file on >500-line indexed file is denied with the Code Graph outline.
    let whole_ev = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-code",
        "stepIdx": 1,
        "workspacePaths": [repo.to_string_lossy()],
        "toolCall": {
            "name": "read_file",
            "args": {"Path": big_path.to_string_lossy()}
        }
    });
    let resp = run_lean_hook(&state, &whole_ev);
    assert_eq!(resp["decision"], "deny", "{resp}");
    let reason = resp["reason"].as_str().unwrap();
    assert!(reason.contains("src/engine.rs"), "{reason}");
    assert!(
        reason.contains("helper_0") && reason.contains("more symbols"),
        "{reason}"
    );
    assert!(reason.contains("StartLine and EndLine"), "{reason}");

    // 2. Follow-up ranged read with StartLine/EndLine passes cleanly.
    let ranged_ev = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-code",
        "stepIdx": 2,
        "workspacePaths": [repo.to_string_lossy()],
        "toolCall": {
            "name": "read_file",
            "args": {
                "Path": big_path.to_string_lossy(),
                "StartLine": 1,
                "EndLine": 40
            }
        }
    });
    assert_eq!(
        run_lean_hook(&state, &ranged_ev),
        json!({"decision": "allow"})
    );

    // 3. grep_search in an indexed workspace is allowed with concise Code Graph guidance.
    let grep_ev = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-code",
        "stepIdx": 3,
        "workspacePaths": [repo.to_string_lossy()],
        "toolCall": {
            "name": "grep_search",
            "args": {"Query": "helper_42", "SearchPath": repo.to_string_lossy()}
        }
    });
    let grep_resp = run_lean_hook(&state, &grep_ev);
    assert_eq!(grep_resp["decision"], "allow", "{grep_resp}");
    assert!(
        grep_resp["reason"]
            .as_str()
            .is_some_and(|r| r.contains("footnote_code") && r.contains("footnote grep")),
        "{grep_resp}"
    );

    // 4. grep_search in an unindexed workspace passes cleanly without extra reason.
    let unindexed_dir = tmp.path().join("other");
    fs::create_dir_all(&unindexed_dir).unwrap();
    let grep_unindexed = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-code",
        "stepIdx": 4,
        "workspacePaths": [unindexed_dir.to_string_lossy()],
        "toolCall": {
            "name": "grep_search",
            "args": {"Query": "foo"}
        }
    });
    assert_eq!(
        run_lean_hook(&state, &grep_unindexed),
        json!({"decision": "allow"})
    );
}

#[cfg(feature = "code")]
#[test]
fn antigravity_huge_unindexed_file_gets_read_cap_summary_with_start_end_hint() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let log_file = tmp.path().join("huge.log");
    let body: String = (1..=2500).map(|i| format!("log line {i}\n")).collect();
    fs::write(&log_file, body).unwrap();
    let transcript = tmp.path().join("transcript.jsonl");
    fs::write(
        &transcript,
        json!({"type": "USER_INPUT", "content": "Investigate the failure"}).to_string(),
    )
    .unwrap();

    let ev = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-cap",
        "stepIdx": 1,
        "transcriptPath": transcript.to_string_lossy(),
        "toolCall": {
            "name": "read_file",
            "args": {"Path": log_file.to_string_lossy()}
        }
    });
    let resp = run_lean_hook(&state, &ev);
    assert_eq!(resp["decision"], "deny", "{resp}");
    let reason = resp["reason"].as_str().unwrap();
    assert!(reason.contains("2500 lines"), "{reason}");
    assert!(reason.contains("StartLine and EndLine"), "{reason}");
}

#[test]
fn install_lean_wires_and_upgrades_antigravity_matchers_and_uninstall_cleans_all_profiles() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let global_cfg = home.join(".gemini/config");
    let t3_cfg = home.join(".t3/userdata/providers/antigravity/prov99/config");
    fs::create_dir_all(&global_cfg).unwrap();
    fs::create_dir_all(&t3_cfg).unwrap();

    // Seed an older single-matcher `footnote-lean` plus a `footnote-memory` and third-party hook.
    let legacy = json!({
        "custom-lint": {"Stop": [{"type": "command", "command": "lint.sh"}]},
        "footnote-memory": {"SessionStart": [{"type": "command", "command": "footnote hook"}]},
        "footnote-lean": {
            "PreToolUse": [{
                "matcher": "run_command",
                "hooks": [{"type": "command", "command": "footnote hook lean", "timeout": 5}]
            }]
        }
    });
    fs::write(t3_cfg.join("hooks.json"), legacy.to_string()).unwrap();

    let ins = cargo_bin_cmd!("footnote")
        .env("USERPROFILE", &home)
        .env("HOME", &home)
        .env("FOOTNOTE_STATE_DIR", &state)
        .args(["install", "--lean"])
        .output()
        .unwrap();
    assert!(ins.status.success(), "{ins:?}");

    for hooks_path in [global_cfg.join("hooks.json"), t3_cfg.join("hooks.json")] {
        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        let pre = parsed["footnote-lean"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2, "{}: {parsed}", hooks_path.display());
        assert_eq!(pre[0]["matcher"], "run_command");
        assert_eq!(
            pre[1]["matcher"],
            "read_file|view_file|edit_file|write_file|write_to_file|sed_file|multi_edit|replace_file_content|multi_replace_file_content|grep_search"
        );
    }

    // Preserved existing hooks in T3 config.
    let t3_parsed: Value =
        serde_json::from_str(&fs::read_to_string(t3_cfg.join("hooks.json")).unwrap()).unwrap();
    assert_eq!(t3_parsed["custom-lint"], legacy["custom-lint"]);
    assert_eq!(t3_parsed["footnote-memory"], legacy["footnote-memory"]);

    // Uninstall removes only `footnote-lean` from both global and T3 configs.
    let un = cargo_bin_cmd!("footnote")
        .env("USERPROFILE", &home)
        .env("HOME", &home)
        .env("FOOTNOTE_STATE_DIR", &state)
        .args(["uninstall", "--lean"])
        .output()
        .unwrap();
    assert!(un.status.success(), "{un:?}");

    for hooks_path in [global_cfg.join("hooks.json"), t3_cfg.join("hooks.json")] {
        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(
            parsed.get("footnote-lean").is_none(),
            "footnote-lean remained in {}: {parsed}",
            hooks_path.display()
        );
    }
    let t3_after: Value =
        serde_json::from_str(&fs::read_to_string(t3_cfg.join("hooks.json")).unwrap()).unwrap();
    assert_eq!(t3_after["custom-lint"], legacy["custom-lint"]);
    assert_eq!(t3_after["footnote-memory"], legacy["footnote-memory"]);
}

#[cfg(feature = "code")]
#[test]
fn outline_instead_outlines_markdown_with_separate_state_dir_and_respects_agy_threshold() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("isolated_state");
    let repo = tmp.path().join("isolated_repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("docs")).unwrap();

    // Medium indexed file (260 lines, > 6 KiB) + large indexed file (> 500 lines).
    let mut medium_rs = String::new();
    for i in 0..45 {
        medium_rs.push_str(&format!(
            "pub fn med_{i}(v: i64) -> i64 {{\n\
             \x20   let x = v.saturating_add({i});\n\
             \x20   let y = x.saturating_mul(3);\n\
             \x20   let z = y.saturating_sub(1);\n\
             \x20   z\n\
             }}\n"
        ));
    }
    assert!(medium_rs.lines().count() >= 250 && medium_rs.lines().count() < 400);
    assert!(medium_rs.len() >= 6 * 1024);
    let medium_path = repo.join("src/medium.rs");
    fs::write(&medium_path, &medium_rs).unwrap();

    let mut large_rs = String::new();
    for i in 0..90 {
        large_rs.push_str(&format!(
            "pub fn big_{i}(v: i64) -> i64 {{\n\
             \x20   let x = v.saturating_add({i});\n\
             \x20   let y = x.saturating_mul(2);\n\
             \x20   let z = y.saturating_sub(1);\n\
             \x20   z\n\
             }}\n"
        ));
    }
    assert!(large_rs.lines().count() >= 500);
    let large_path = repo.join("src/large.rs");
    fs::write(&large_path, &large_rs).unwrap();

    // Unindexed Markdown doc (>= 300 lines, >= 6 KiB).
    let mut spec = String::from("# System Spec\n\n## 1. Overview\nIntro.\n\n");
    for i in 0..80 {
        spec.push_str(&format!(
            "## 2.{i} Section {i}\nDetailed specification text line {i} with enough padding content for threshold testing.\nline b padding text\nline c padding text\nline d padding text\n"
        ));
    }
    assert!(spec.lines().count() >= 300 && spec.len() >= 6 * 1024);
    let spec_path = repo.join("docs/SPEC.md");
    fs::write(&spec_path, &spec).unwrap();

    let idx_out = cargo_bin_cmd!("footnote")
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .args(["code-index", &repo.to_string_lossy()])
        .output()
        .unwrap();
    assert!(
        idx_out.status.success(),
        "code-index failed: {}",
        String::from_utf8_lossy(&idx_out.stderr)
    );

    // 1. Separate state dir: Markdown outline works for BOTH Antigravity and Claude Code.
    let agy_md = run_lean_hook(
        &state,
        &json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-md",
            "stepIdx": 1,
            "workspacePaths": [repo.to_string_lossy()],
            "toolCall": {"name": "read_file", "args": {"Path": spec_path.to_string_lossy()}}
        }),
    );
    assert_eq!(agy_md["decision"], "deny", "{agy_md}");
    let agy_reason = agy_md["reason"].as_str().unwrap();
    assert!(agy_reason.contains("docs/SPEC.md"), "{agy_reason}");
    assert!(agy_reason.contains("System Spec"), "{agy_reason}");
    assert!(
        agy_reason.len() <= 1_750,
        "reason too large: {}",
        agy_reason.len()
    );

    let claude_md = run_lean_hook(
        &state,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "claude-md",
            "cwd": repo.to_string_lossy(),
            "tool_name": "Read",
            "tool_input": {"file_path": spec_path.to_string_lossy()}
        }),
    );
    assert_eq!(
        claude_md["hookSpecificOutput"]["permissionDecision"], "deny",
        "{claude_md}"
    );
    assert!(
        claude_md["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .contains("System Spec")
    );

    // 2. Medium file (260 lines): Antigravity passes cleanly, Claude Code gets outline deny.
    let agy_med = run_lean_hook(
        &state,
        &json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-md",
            "stepIdx": 2,
            "workspacePaths": [repo.to_string_lossy()],
            "toolCall": {"name": "read_file", "args": {"Path": medium_path.to_string_lossy()}}
        }),
    );
    assert_eq!(agy_med, json!({"decision": "allow"}), "{agy_med}");

    let claude_med = run_lean_hook(
        &state,
        &json!({
            "hook_event_name": "PreToolUse",
            "session_id": "claude-md",
            "cwd": repo.to_string_lossy(),
            "tool_name": "Read",
            "tool_input": {"file_path": medium_path.to_string_lossy()}
        }),
    );
    assert_eq!(
        claude_med["hookSpecificOutput"]["permissionDecision"], "deny",
        "{claude_med}"
    );

    // 3. Large file (>= 500 lines): Antigravity still receives outline deny (<= 1.7 KB).
    let agy_large = run_lean_hook(
        &state,
        &json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-md",
            "stepIdx": 3,
            "workspacePaths": [repo.to_string_lossy()],
            "toolCall": {"name": "read_file", "args": {"Path": large_path.to_string_lossy()}}
        }),
    );
    assert_eq!(agy_large["decision"], "deny", "{agy_large}");
    assert!(
        agy_large["reason"].as_str().unwrap().contains("big_0"),
        "{agy_large}"
    );
}
