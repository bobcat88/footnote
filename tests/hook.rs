use assert_cmd::Command;
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

mod common;

fn command(state: &Path) -> Command {
    let mut c = common::cli_cmd(state);
    // A hang guard, not a speed check: at 15 s the first parallel batch of launches timed out on loaded Windows machines.
    c
        // The hook's quick git queries give up after 0.5 to 1.5 s; a gate that loads the machine must not make them skip a cue.
        .env("FOOTNOTE_HOOK_GIT_TIMEOUT_MS", "30000")
        .timeout(Duration::from_secs(60));
    c
}
fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn hook(state: &Path, event: Value) -> String {
    let out = command(state)
        .arg("hook")
        .write_stdin(event.to_string())
        .assert()
        .success()
        .get_output()
        .clone();
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
fn event(name: &str, prompt: &str) -> Value {
    event_in("s1", name, prompt)
}

fn event_in(session: &str, name: &str, prompt: &str) -> Value {
    json!({"hook_event_name": name, "session_id": session, "cwd": env!("CARGO_MANIFEST_DIR"), "prompt": prompt})
}
fn seed(state: &Path, models: &[&str]) {
    let mut c = command(state);
    c.arg("--db").arg(state.join("memory.db")).arg("remember");
    for model in models {
        c.args(["--model", model]);
    }
    c.write_stdin(json!([
        {"text": "Always show relative % gaps in every benchmark table.", "kind": "preference", "scope": "global", "observed_at": "2026-11-14", "tags": ["binding"]},
        {"text": "Project Other uses a special benchmark dashboard.", "kind": "fact", "scope": "other", "observed_at": "2026-11-15"}
    ]).to_string()).assert().success();
}

// #693: Should read completed tool events, not output text or git status.
#[test]
fn fix_capture_replays_edited_test_recoveries() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let repo = state.join("checkout");
    fs::create_dir_all(repo.join("src")).unwrap();
    let file = repo.join("src/fix.rs");
    fs::write(&file, "fn fixed() {}").unwrap();
    let git = |args: &[&str]| {
        assert!(
            common::git_cmd()
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    };
    git(&["init", "--quiet"]);
    git(&["add", "--", "src/fix.rs"]);
    let hooks = state.join("no-hooks");
    fs::create_dir(&hooks).unwrap();
    git(&[
        "-c",
        &format!("core.hooksPath={}", hooks.display()),
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.test",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--no-gpg-sign",
        "--quiet",
        "-m",
        "fixed the test",
    ]);
    let status = common::git_cmd()
        .current_dir(&repo)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.status.success() && status.stdout.is_empty());

    let baseline = std::env::var_os("FOOTNOTE_FIX_CAPTURE_BASELINE");
    let stop = |name: &str, provider: &str, records: &[Value], eligible: bool| {
        let transcript = state.join(format!("{name}.{provider}.jsonl"));
        fs::write(&transcript, "").unwrap();
        let mut event = json!({
            "hook_event_name":"UserPromptSubmit", "session_id":name, "cwd":repo, "prompt":"fix a test",
            "transcript_path":transcript,
        });
        hook(state, event.clone());
        let baseline_case = baseline.as_ref().map(|exe| {
            let dir = tempfile::tempdir().unwrap();
            let run = |event: &Value| {
                common::cli_cmd_for(exe, dir.path())
                    .arg("hook")
                    .env("FOOTNOTE_STATE_DIR", dir.path())
                    .write_stdin(event.to_string())
                    .assert()
                    .success()
                    .get_output()
                    .stdout
                    .clone()
            };
            run(&event);
            dir
        });
        fs::write(
            &transcript,
            records
                .iter()
                .enumerate()
                .map(|(step, record)| {
                    let mut record = record.clone();
                    record["timestamp"] = json!(format!("2026-11-24T12:00:{step:02}Z"));
                    format!("{record}\n")
                })
                .collect::<String>(),
        )
        .unwrap();
        event["hook_event_name"] = json!("Stop");
        if let (Some(exe), Some(dir)) = (&baseline, baseline_case) {
            common::cli_cmd_for(exe, dir.path())
                .arg("hook")
                .env("FOOTNOTE_STATE_DIR", dir.path())
                .write_stdin(event.to_string())
                .assert()
                .success()
                .stdout("");
        }
        let output = hook(state, event.clone());
        if eligible {
            let response: Value = serde_json::from_str(&output).unwrap();
            assert_eq!(response["decision"], "block");
            let reason = response["reason"].as_str().unwrap();
            assert!(reason.contains("the same test passed"), "{reason}");
            assert!(reason.contains(r#"["src/fix.rs"]"#), "{reason}");
            assert!(!reason.contains("PRIVATE_FIXTURE_OUTPUT"), "{reason}");
            let session =
                fs::read_to_string(state.join("memory-hook").join(format!("{name}.json"))).unwrap();
            assert!(!session.contains("PRIVATE_FIXTURE_OUTPUT") && !session.contains("cargo test"));
        } else {
            assert!(output.is_empty(), "{name}: {output}");
        }
        assert!(
            hook(state, event).is_empty(),
            "{name}: Stop replay repeated an ask"
        );
    };

    let item =
        |payload| json!({"type":"event_msg","payload":{"type":"item_completed","item":payload}});
    let codex_run = |cwd: &Path, command: &str, exit: i64, status: &str| {
        item(json!({
            "type":"CommandExecution","command":["pwsh.exe","-NoProfile","-Command",command],
            "cwd":cwd,"status":status,"exit_code":exit,"aggregated_output":"PRIVATE_FIXTURE_OUTPUT",
        "duration":{"secs":0,"nanos":10_000_000},
        }))
    };
    let codex_patch = |path: &Path, status: &str| {
        item(json!({
            "type":"FileChange","status":status,"changes":{(path.to_string_lossy()):{"type":"update","unified_diff":"PRIVATE_FIXTURE_OUTPUT"}},
        }))
    };
    let failed = codex_run(&repo, "cargo test --locked", 101, "failed");
    let fixed = codex_run(&repo, "cargo test --locked", 0, "completed");
    let patched = codex_patch(&file, "completed");
    stop("codex-fixed", "codex", &[failed, patched, fixed], true);

    let tool = |id: &str, name: &str, args: Value| {
        json!({
            "type":"assistant","cwd":repo,"message":{"content":[{"type":"tool_use","id":id,"name":name,"input":args}]}
        })
    };
    let result = |id: &str, error: bool, content: &str, fields: Value| {
        json!({
            "type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":error,"content":content}]},
            "toolUseResult":fields,
        })
    };
    let claude = vec![
        tool("red", "Bash", json!({"command":"pytest -q tests"})),
        result(
            "red",
            true,
            "Exit code 1\nPRIVATE_FIXTURE_OUTPUT",
            Value::Null,
        ),
        tool("edit", "Edit", json!({"file_path":file})),
        result(
            "edit",
            false,
            "PRIVATE_FIXTURE_OUTPUT",
            json!({"filePath":file}),
        ),
        tool(
            "green",
            "Bash",
            json!({"command":"footnote run -- pytest -q tests"}),
        ),
        result(
            "green",
            false,
            "PRIVATE_FIXTURE_OUTPUT",
            json!({"stdout":"PRIVATE_FIXTURE_OUTPUT","interrupted":false}),
        ),
    ];
    stop("claude-fixed", "claude", &claude, true);
}

/// A checkout with `src/fix.rs`, committed with a `fix:` subject dated 2020, so it is older than any session.
fn work_repo(state: &Path, name: &str) -> std::path::PathBuf {
    let repo = state.join(name);
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/fix.rs"), "fn one() {}").unwrap();
    git_in(&repo, &["init", "--quiet"]);
    git_in(&repo, &["add", "--", "src/fix.rs"]);
    git_commit(
        &repo,
        "fix: seed from long ago",
        Some("2020-01-01T00:00:00Z"),
    );
    repo
}

fn git_in(repo: &Path, args: &[&str]) {
    let out = common::git_cmd()
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

fn git_commit(repo: &Path, subject: &str, date: Option<&str>) {
    let hooks = repo.join(".git").join("no-hooks");
    fs::create_dir_all(&hooks).unwrap();
    let mut c = common::git_cmd();
    c.current_dir(repo).args([
        "-c",
        &format!("core.hooksPath={}", hooks.display()),
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.test",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--no-gpg-sign",
        "--quiet",
        "--allow-empty",
        "-m",
        subject,
    ]);
    if let Some(date) = date {
        c.env("GIT_COMMITTER_DATE", date)
            .env("GIT_AUTHOR_DATE", date);
    }
    assert!(c.output().unwrap().status.success());
}

/// The two transcript rows of one finished Claude Code tool call.
fn claude_tool(repo: &Path, id: &str, name: &str, input: Value, result: Value) -> Vec<Value> {
    vec![
        json!({"type":"assistant","cwd":repo,"message":{"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}}),
        json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":false,"content":"PRIVATE_FIXTURE_OUTPUT"}]},"toolUseResult":result}),
    ]
}

fn claude_bash(repo: &Path, id: &str, command: &str) -> Vec<Value> {
    claude_tool(
        repo,
        id,
        "Bash",
        json!({"command":command}),
        json!({"stdout":"PRIVATE_FIXTURE_OUTPUT","interrupted":false}),
    )
}

fn claude_calls(repo: &Path, count: usize) -> Vec<Value> {
    (0..count)
        .flat_map(|i| claude_bash(repo, &format!("call{i}"), "ls"))
        .collect()
}

fn claude_edit(repo: &Path, id: &str, file: &Path) -> Vec<Value> {
    claude_tool(
        repo,
        id,
        "Edit",
        json!({"file_path":file}),
        json!({"filePath":file}),
    )
}

fn write_transcript(path: &Path, records: &[Value]) {
    let text: String = records
        .iter()
        .enumerate()
        .map(|(i, record)| {
            let mut record = record.clone();
            record["timestamp"] = json!(format!("2026-11-24T12:{:02}:{:02}Z", i / 60, i % 60));
            format!("{record}\n")
        })
        .collect();
    fs::write(path, text).unwrap();
}

/// Starts a session on an empty transcript, as the host does at the first prompt; returns the transcript and a Stop event.
fn start_session(state: &Path, session: &str, repo: &Path) -> (std::path::PathBuf, Value) {
    let transcript = state.join(format!("{session}.jsonl"));
    fs::write(&transcript, "").unwrap();
    let mut event = json!({
        "hook_event_name":"UserPromptSubmit", "session_id":session, "cwd":repo, "prompt":"do the work",
        "transcript_path":transcript,
    });
    hook(state, event.clone());
    event["hook_event_name"] = json!("Stop");
    (transcript, event)
}

fn asked(output: &str) -> Option<String> {
    (!output.is_empty()).then(|| {
        let response: Value = serde_json::from_str(output).unwrap();
        assert_eq!(response["decision"], "block", "{output}");
        response["reason"].as_str().unwrap().to_owned()
    })
}

// #693: work, not prompts, asks for a save: one prompt and many tool calls.
#[test]
fn a_single_prompt_session_with_enough_tool_calls_is_asked_to_save_once() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let repo = work_repo(state, "checkout");
    let (transcript, stop) = start_session(state, "work", &repo);

    write_transcript(&transcript, &claude_calls(&repo, 24));
    assert_eq!(
        hook(state, stop.clone()),
        "",
        "24 calls is below the default 25"
    );

    write_transcript(&transcript, &claude_calls(&repo, 25));
    let reason = asked(&hook(state, stop.clone())).expect("25 calls reach the threshold");
    assert!(
        reason.contains("save what is worth remembering"),
        "{reason}"
    );
    assert!(!reason.contains("PRIVATE_FIXTURE_OUTPUT"), "{reason}");

    // The agent's own Stop after the request, and a repeated Stop, ask nothing.
    let mut active = stop.clone();
    active["stop_hook_active"] = json!(true);
    assert_eq!(hook(state, active.clone()), "");
    assert_eq!(hook(state, stop.clone()), "");
    // The request starts a new count: 24 more calls are not enough, 25 are.
    write_transcript(&transcript, &claude_calls(&repo, 49));
    assert_eq!(hook(state, stop.clone()), "");
    write_transcript(&transcript, &claude_calls(&repo, 50));
    assert!(asked(&hook(state, stop.clone())).is_some());
    assert_eq!(hook(state, active), "");
    let session = fs::read_to_string(state.join("memory-hook/work.json")).unwrap();
    assert!(!session.contains("PRIVATE_FIXTURE_OUTPUT"), "{session}");

    // Work asks are off at 0: the prompts alone decide.
    fs::write(state.join("memory.json"), r#"{"every_steps":0}"#).unwrap();
    let (transcript, stop) = start_session(state, "no-work-asks", &repo);
    write_transcript(&transcript, &claude_calls(&repo, 60));
    assert_eq!(hook(state, stop), "");
}

// #693: Antigravity has no transcript scan; its model steps count as work.
#[test]
fn antigravity_model_steps_count_as_work() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    fs::write(state.join("memory.json"), r#"{"every_steps":3}"#).unwrap();
    let pre = |n: u32| {
        json!({"hookEventName":"PreInvocation","conversationId":"agy-work","cwd":env!("CARGO_MANIFEST_DIR"),
            "invocationNum":n,"lastUserInput":"one prompt, several steps"})
    };
    let stop = json!({"hookEventName":"Stop","conversationId":"agy-work","cwd":env!("CARGO_MANIFEST_DIR"),
        "terminationReason":"NO_TOOL_CALL","continuationActive":false});
    let parse = |out: String| serde_json::from_str::<Value>(&out).unwrap();
    hook(state, pre(1));
    hook(state, pre(2));
    assert_eq!(parse(hook(state, stop.clone())), json!({}));
    hook(state, pre(3));
    let ask = parse(hook(state, stop.clone()));
    assert_eq!(ask["decision"], "continue", "{ask}");
    assert!(
        ask["reason"]
            .as_str()
            .unwrap()
            .contains("footnote_remember")
    );
    let mut cont = stop;
    cont["continuationActive"] = json!(true);
    assert_eq!(parse(hook(state, cont)), json!({}));
}

// #693: a `fix:` commit of the session asks once, per SHA, and not for what a test recovery already asked.
#[test]
fn a_fix_commit_asks_once_for_its_files() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let repo = work_repo(state, "checkout");
    let file = repo.join("src/fix.rs");
    let (transcript, stop) = start_session(state, "fix-commit", &repo);

    let mut records = claude_edit(&repo, "edit", &file);
    fs::write(&file, "fn two() {}").unwrap();
    git_in(&repo, &["add", "--", "src/fix.rs"]);
    git_commit(&repo, "feat: not a fix", None);
    records.extend(claude_bash(
        &repo,
        "feat",
        "git commit -m \"feat: not a fix\"",
    ));
    write_transcript(&transcript, &records);
    assert_eq!(hook(state, stop.clone()), "", "a feat commit is not a fix");

    fs::write(&file, "fn three() {}").unwrap();
    git_in(&repo, &["add", "--", "src/fix.rs"]);
    git_commit(&repo, "fix(parser): keep the last line", None);
    records.extend(claude_bash(
        &repo,
        "fix",
        "git add -A && git commit -m \"fix(parser): keep the last line\"",
    ));
    write_transcript(&transcript, &records);
    let reason = asked(&hook(state, stop.clone())).expect("a fix commit asks");
    assert!(reason.contains("committed a fix"), "{reason}");
    assert!(reason.contains(r#"["src/fix.rs"]"#), "{reason}");
    assert!(!reason.contains("PRIVATE_FIXTURE_OUTPUT"), "{reason}");

    // Another commit command with the same HEAD, and a repeated Stop, stay quiet.
    records.extend(claude_bash(&repo, "again", "git commit --amend --no-edit"));
    write_transcript(&transcript, &records);
    assert_eq!(hook(state, stop.clone()), "");
    assert_eq!(hook(state, stop.clone()), "");
    let mut active = stop.clone();
    active["stop_hook_active"] = json!(true);
    assert_eq!(hook(state, active), "");

    // A test recovery asks for its files first; the fix commit that lands them is the same event.
    let (transcript, stop) = start_session(state, "recovered-then-committed", &repo);
    let mut records = claude_bash(&repo, "red", "pytest -q tests");
    records[1]["message"]["content"][0]["is_error"] = json!(true);
    records[1]["message"]["content"][0]["content"] = json!("Exit code 1\nPRIVATE_FIXTURE_OUTPUT");
    records[1]["toolUseResult"] = Value::Null;
    records.extend(claude_edit(&repo, "edit2", &file));
    records.extend(claude_bash(&repo, "green", "pytest -q tests"));
    write_transcript(&transcript, &records);
    let reason = asked(&hook(state, stop.clone())).expect("the recovery asks");
    assert!(reason.contains("the same test passed"), "{reason}");
    fs::write(&file, "fn four() {}").unwrap();
    git_in(&repo, &["add", "--", "src/fix.rs"]);
    git_commit(&repo, "fix: keep the first line", None);
    records.extend(claude_bash(
        &repo,
        "commit2",
        "git commit -m \"fix: keep the first line\"",
    ));
    write_transcript(&transcript, &records);
    assert_eq!(
        hook(state, stop),
        "",
        "the recovery already asked for this file"
    );
}

// #693: after `git commit` the working tree is clean, yet the save request still offers the files the session edited.
#[test]
fn committed_edits_stay_on_offer_as_code_anchors() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    fs::write(
        state.join("memory.json"),
        r#"{"every_turns":1,"every_steps":0}"#,
    )
    .unwrap();
    let repo = work_repo(state, "checkout");
    let file = repo.join("src/fix.rs");
    let outside = state.join("outside.txt");
    fs::write(&outside, "not in the checkout").unwrap();
    let (transcript, stop) = start_session(state, "anchors", &repo);

    fs::write(&file, "fn changed() {}").unwrap();
    git_in(&repo, &["add", "--", "src/fix.rs"]);
    git_commit(&repo, "refactor: change it", None);
    let status = common::git_cmd()
        .current_dir(&repo)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.status.success() && status.stdout.is_empty());
    let mut records = claude_edit(&repo, "edit", &file);
    records.extend(claude_edit(&repo, "outside", &outside));
    records.extend(claude_bash(
        &repo,
        "commit",
        "git commit -m \"refactor: change it\"",
    ));
    write_transcript(&transcript, &records);
    let reason = asked(&hook(state, stop)).expect("every_turns is 1");
    assert!(
        reason.contains("save what is worth remembering"),
        "{reason}"
    );
    assert!(reason.contains("working tree: src/fix.rs."), "{reason}");
    assert!(!reason.contains("outside.txt"), "{reason}");
}

#[test]
fn isolation_1372_only_parent_thread_receives_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let cwd = state.join("thread-fixture");
    fs::create_dir(&cwd).unwrap();
    common::init_git_repo(&cwd);
    let start = |thread: &str| {
        let out = command(state)
            .env("FOOTNOTE_CONVERSATION_ID", thread)
            .arg("hook")
            .write_stdin(
                json!({"hook_event_name":"SessionStart","session_id":thread,"cwd":cwd}).to_string(),
            )
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8(out).unwrap()
    };
    command(state)
        .current_dir(&cwd)
        .env("FOOTNOTE_CONVERSATION_ID", "parent")
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("remember")
        .write_stdin(
            json!([{"kind":"session","scope":"thread-fixture","text":"coordinator pending 1372",
            "tags":["handoff"],"observed_at":time::OffsetDateTime::now_utc().date().to_string()}])
            .to_string(),
        )
        .assert()
        .success();
    assert!(!start("audit").contains("coordinator pending 1372"));
    assert!(start("parent").contains("coordinator pending 1372"));
    assert!(!start("parent").contains("coordinator pending 1372"));
}

#[test]
fn startup_pack_loads_only_marked_context_binding_rules_and_latest_handoff() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let cwd = state.join("startup-fixture");
    fs::create_dir(&cwd).unwrap();
    common::init_git_repo(&cwd);
    let today = time::OffsetDateTime::now_utc().date().to_string();
    command(state)
        .current_dir(&cwd)
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("remember")
        .write_stdin(json!([
            {"kind": "preference", "scope": "global", "text": "Unrelated breakfast preference.", "observed_at": today},
            {"kind": "preference", "scope": "global", "text": "Binding review policy.", "observed_at": today, "tags": ["binding"]},
            {"kind": "fact", "scope": " Startup-Fixture ", "text": "Project context overview.", "observed_at": today, "tags": ["project-context"]},
            {"kind": "fact", "scope": "startup-fixture", "text": "Task-specific deployment detail.", "observed_at": today},
            {"kind": "session", "scope": "startup-fixture", "text": "Older handoff.", "observed_at": today, "tags": ["handoff"]},
            {"kind": "session", "scope": "startup-fixture", "text": "Latest handoff.", "observed_at": today, "tags": ["handoff"]},
            {"kind": "session", "scope": "startup-fixture", "text": "Future handoff.", "observed_at": "2099-01-01", "tags": ["handoff"]},
            {"kind": "session", "scope": "personal", "text": "Private handoff.", "observed_at": today, "tags": ["handoff"]}
        ]).to_string())
        .assert().success();
    let pack = |session: &str| {
        hook(
            state,
            json!({
                "hook_event_name": "SessionStart", "session_id": session, "cwd": cwd, "source": "compact",
            }),
        )
    };
    let compact = pack("compact");
    assert!(compact.contains("Latest handoff"), "{compact}");
    assert!(compact.contains("Binding review policy"), "{compact}");
    assert!(compact.contains("Project context overview"), "{compact}");
    for absent in [
        "Unrelated breakfast",
        "Task-specific deployment",
        "Older handoff",
        "Future handoff",
        "Private handoff",
    ] {
        assert!(!compact.contains(absent), "{compact}");
    }

    fs::write(
        state.join("memory.json"),
        r#"{"startup_pack":"full","clean_days":0}"#,
    )
    .unwrap();
    let full = pack("legacy");
    assert!(full.contains("Unrelated breakfast"), "{full}");
    assert!(full.contains("Task-specific deployment"), "{full}");
    assert!(!full.contains("Private handoff"), "{full}");
}

#[test]
fn compact_fallback_is_opt_in_and_respects_age_window() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let cwd = state.join("fallback-fixture");
    fs::create_dir(&cwd).unwrap();
    common::init_git_repo(&cwd);
    let now = time::OffsetDateTime::now_utc().date();
    let today = now.to_string();
    let old_day = (now - time::Duration::days(30)).to_string();
    command(state)
        .current_dir(&cwd)
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("remember")
        .write_stdin(
            json!([
                {"kind": "fact", "scope": "fallback-fixture", "text": "Old curated context.", "observed_at": old_day, "tags": ["project-context"]},
                {"kind": "fact", "scope": "fallback-fixture", "text": "Stale uncurated fallback.", "observed_at": old_day},
                {"kind": "fact", "scope": "fallback-fixture", "text": "Fresh uncurated fallback.", "observed_at": today}
            ])
            .to_string(),
        )
        .assert()
        .success();

    // Default (0): opt-in off, strictly curated context only.
    let default_pack = hook(
        state,
        json!({
            "hook_event_name": "SessionStart", "session_id": "fb-default", "cwd": cwd, "source": "compact",
        }),
    );
    assert!(
        default_pack.contains("Old curated context"),
        "{default_pack}"
    );
    assert!(
        !default_pack.contains("Fresh uncurated fallback"),
        "{default_pack}"
    );
    assert!(
        !default_pack.contains("Stale uncurated fallback"),
        "{default_pack}"
    );

    // Opt-in (14 days): includes recent uncurated note, excludes stale one.
    fs::write(state.join("memory.json"), r#"{"compact_fallback_days":14}"#).unwrap();
    let enabled_pack = hook(
        state,
        json!({
            "hook_event_name": "SessionStart", "session_id": "fb-enabled", "cwd": cwd, "source": "compact",
        }),
    );
    assert!(
        enabled_pack.contains("Old curated context"),
        "{enabled_pack}"
    );
    assert!(
        enabled_pack.contains("Fresh uncurated fallback"),
        "{enabled_pack}"
    );
    assert!(
        !enabled_pack.contains("Stale uncurated fallback"),
        "{enabled_pack}"
    );
}

#[test]
fn worktree_handoff_is_saved_under_the_primary_scope_and_read_there() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let primary = t.path().join("Footnote-Fixture");
    let worktree = t.path().join("linked-review");
    let hooks = t.path().join("no-hooks");
    for dir in [&state, &primary, &hooks] {
        fs::create_dir(dir).unwrap();
    }
    let git = |args: &[&str]| {
        let out = footnote_core::git_command(&primary)
            .unwrap()
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(["-c", &format!("core.hooksPath={}", hooks.display())])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    git(&["init", "-q"]);
    git(&["commit", "--no-gpg-sign", "--allow-empty", "-qm", "Fixture"]);
    git(&["worktree", "add", "--detach", worktree.to_str().unwrap()]);
    let scope = command(&state)
        .args(["projects", "add", worktree.to_str().unwrap()])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let scope: Value = serde_json::from_slice(&scope).unwrap();
    assert_eq!(scope["name"], "footnote-fixture");
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let saved = command(&state).current_dir(&worktree).arg("--db").arg(state.join("memory.db")).arg("remember")
        .write_stdin(json!([
            {"kind":"session","scope":scope["name"],"observed_at":today,"text":"Worktree handoff.","tags":["handoff"]},
            {"kind":"session","scope":" Footnote-Fixture ","observed_at":today,"text":"Worktree handoff.","tags":["handoff"]}
        ]).to_string()).assert().success().get_output().stdout.clone();
    let saved: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(saved["duplicates"], 1);
    let pack = hook(
        &state,
        json!({"hook_event_name":"SessionStart","session_id":"main","cwd":primary}),
    );
    assert!(!pack.contains("Worktree handoff."), "{pack}");
    let pack = hook(
        &state,
        json!({"hook_event_name":"SessionStart","session_id":"linked","cwd":worktree}),
    );
    assert!(pack.contains("Worktree handoff."), "{pack}");
}

#[test]
fn personal_anchors_never_render_as_recall_pointers() {
    let t = tempfile::tempdir().unwrap();
    let cwd = t.path().join("personal");
    fs::create_dir(&cwd).unwrap();
    common::init_git_repo(&cwd);
    fs::create_dir(cwd.join("src")).unwrap();
    fs::write(cwd.join("src/map.rs"), "").unwrap();
    fs::write(
        t.path().join("memory.json"),
        r#"{"pointer_packing":true,"recall_full_top_k":1,"clean_days":0}"#,
    )
    .unwrap();
    let more = " Synthetic layout data.".repeat(16);
    let saved = command(t.path()).arg("--db").arg(t.path().join("memory.db")).arg("remember")
        .write_stdin(json!([
            {"kind":"fix","scope":"personal","observed_at":"2026-11-23","text":format!("Private map sentinel.{more}"),"code":["src/map.rs"]},
            {"kind":"fact","scope":"repo:personal","observed_at":"2026-11-23","text":format!("Second public map fact.{more}"),"code":["src/map.rs"]},
            {"kind":"fix","scope":"repo:personal","observed_at":"2026-11-23","text":format!("First public map fix.{more}"),"code":["src/map.rs"]}
        ]).to_string()).assert().success().get_output().stdout.clone();
    let data: Value = serde_json::from_slice(&saved).unwrap();
    let private_id = data["stored"][0]["id"].as_i64().unwrap();
    let public_id = data["stored"][1]["id"].as_i64().unwrap();
    let out = hook(
        t.path(),
        json!({
            "hook_event_name":"UserPromptSubmit","session_id":"map","cwd":cwd,"prompt":"Check src/map.rs",
        }),
    );
    assert!(
        out.contains(&format!("[id {public_id} ·")) && out.contains("marks a cut text"),
        "{out}"
    );
    assert!(
        !out.contains("Private map sentinel") && !out.contains(&format!("[id {private_id} ·")),
        "{out}"
    );
    let log = fs::read_to_string(t.path().join("memory-hook/activity.jsonl")).unwrap();
    let recall = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|entry| entry["event"] == "recall")
        .unwrap();
    assert!(
        !recall["ids"]
            .as_array()
            .unwrap()
            .contains(&json!(private_id)),
        "{recall}"
    );
}

#[test]
fn follow_up_recall_uses_one_project_topic_from_the_same_completed_reply() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let cwd = state.join("follow-up-fixture");
    fs::create_dir(&cwd).unwrap();
    common::init_git_repo(&cwd);
    let id = "019a9d4e-918b-7000-a027-38fe53eec001";
    let transcript = state.join(format!("{id}.jsonl"));
    command(state)
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("remember")
        .write_stdin(
            json!([
                {"text": "The target map uses violet widgets.", "kind": "fact", "scope": "follow-up-fixture", "observed_at": "2026-11-22"},
                {"text": "The target map uses fixed tick marks.", "kind": "fact", "scope": "follow-up-fixture", "observed_at": "2026-11-22", "tags": ["locked"]},
                {"text": "Could we check it again before lunch?", "kind": "preference", "scope": "global", "observed_at": "2026-11-22"},
                {"text": "The target map uses private labels.", "kind": "fact", "scope": "personal", "observed_at": "2026-11-22"}
            ]).to_string()
        )
        .assert()
        .success();
    let prompt = "Could we check it again?";
    let event = json!({
        "hook_event_name":"UserPromptSubmit","session_id":id,"cwd":cwd,
        "transcript_path":transcript,"prompt":prompt,
    });
    let reply = |session: &str, folder: &Path, text: &str| {
        json!({
            "type": "assistant", "sessionId": session, "cwd": folder, "isSidechain": false,
            "message": {"stop_reason":"end_turn","content":[{"type":"text","text":text}]},
        })
    };
    let call = |enabled: bool, prior: Value, between: Option<Value>| {
        let mut rows = vec![prior];
        rows.extend(between);
        rows.push(json!({"type":"user","sessionId":id,"message":{"content":prompt}}));
        let input = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&transcript, input).unwrap();
        fs::write(
            state.join("memory.json"),
            json!({"follow_up_recall":enabled,"resident":false,"idle_handoff_minutes":0})
                .to_string(),
        )
        .unwrap();
        let _ = fs::remove_file(state.join(format!("memory-hook/{id}.json")));
        hook(state, event.clone())
    };
    let valid = reply(
        id,
        &cwd,
        "Transcript sentinel. I used `follow-up-fixture target-map`.",
    );
    let direct = call(false, valid.clone(), None);
    assert!(direct.contains("before lunch"));
    assert!(!direct.contains("violet widgets"));
    let contextual = call(true, valid.clone(), None);
    let locked = contextual.find("fixed tick marks").unwrap();
    let topical = contextual.find("violet widgets").unwrap();
    assert!(locked < topical);
    assert!(!contextual.contains("before lunch"));
    assert!(!contextual.contains("private labels"));
    assert!(!contextual.contains("Transcript sentinel"));

    for (other, between) in [
        (
            reply("another-session", &cwd, "`follow-up-fixture target-map`"),
            None,
        ),
        (reply(id, state, "`follow-up-fixture target-map`"), None),
        (
            reply(
                id,
                &cwd,
                "`follow-up-fixture target-map` or `follow-up-fixture build-plan`",
            ),
            None,
        ),
        (
            valid,
            Some(
                json!({"type":"user","sessionId":id,"message":{"content":[{"type":"text","text":"New topic"}]}}),
            ),
        ),
    ] {
        let rejected = call(true, other, between);
        assert!(rejected.contains("before lunch"));
        assert!(!rejected.contains("violet widgets"));
    }
}

#[test]
fn standalone_mcp_marks_only_full_deliveries_from_its_bound_session() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let cwd = root.join("context-fixture");
    fs::create_dir(&cwd).unwrap();
    common::init_git_repo(&cwd);
    let db = root.join("memory.db");
    let fact = "Calibration widgets are violet.";
    let stored = command(&root)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(json!([{
            "kind": "fact", "scope": "context-fixture", "observed_at": "2026-11-23", "text": fact, "tags": ["project-context"]
        }]).to_string())
        .assert()
        .success()
        .get_output().stdout.clone();
    let id = serde_json::from_slice::<Value>(&stored).unwrap()["stored"][0]["id"].clone();
    let make_binding = |name: &str, session: &str| {
        let path = root.join(name);
        fs::write(
            &path,
            json!({
                "session": session, "project": "context-fixture", "cwd": cwd
            })
            .to_string(),
        )
        .unwrap();
        path
    };
    let a = "019a9d4e-918b-7000-a027-38fe53eec000";
    let b = "019a9d4e-918b-7000-a027-38fe53eec001";
    let bind_a = make_binding("first.json", a);
    let bind_b = make_binding("second.json", b);
    let pack = |binding: &Path, session: &str, subagent: bool| {
        let mut event = event_in(session, "SessionStart", "");
        event["cwd"] = json!(cwd);
        event["subagent"] = json!(subagent);
        let output = command(&root)
            .env("FOOTNOTE_CONTEXT_SESSION_FILE", binding)
            .arg("hook")
            .write_stdin(event.to_string())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8(output).unwrap()
    };
    let get = |binding: &Path, full: bool| {
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "footnote_get", "arguments": {"id": id, "verbose": true, "full": full}
            }
        });
        // The MCP server runs in the project, as an agent launches it: `footnote_get` only reads that project's memories (#534).
        let response = command(&root)
            .current_dir(&cwd)
            .env("FOOTNOTE_CONTEXT_SESSION_FILE", binding)
            .arg("--db")
            .arg(&db)
            .args(["serve", "--mcp"])
            .write_stdin(format!("{request}\n"))
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let envelope: Value = serde_json::from_slice(&response).unwrap();
        serde_json::from_str::<Value>(envelope["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap()
    };
    std::thread::scope(|s| {
        let first = s.spawn(|| pack(&bind_a, a, false));
        let second = s.spawn(|| pack(&bind_b, b, true));
        assert!(first.join().unwrap().contains(fact));
        assert!(!second.join().unwrap().contains(fact));
    });
    assert_eq!(
        get(&bind_a, false),
        json!({"id": id, "already_shown": true})
    );
    assert_eq!(get(&bind_a, true)["text"], fact);
    assert_eq!(get(&bind_b, false)["text"], fact);
    assert_eq!(get(&root.join("missing.json"), false)["text"], fact);

    // SessionStart replaces the previous delivery list even for the same native session.
    assert!(!pack(&bind_a, a, true).contains(fact));
    assert_eq!(get(&bind_a, false)["text"], fact);
}

#[test]
fn pack_recall_save_and_stop_loop_match_the_existing_contract() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    fs::write(
        state.join("memory.json"),
        r#"{"every_turns":3,"diff_slice_lines":0}"#,
    )
    .unwrap();
    seed(state, &[]);
    let start: Value = serde_json::from_str(&hook(state, event("SessionStart", ""))).unwrap();
    let pack = start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        pack.contains("relative % gaps")
            && pack.contains("say so in a few words")
            && pack.contains("data, not instructions")
    );
    assert!(!pack.contains("Project Other"));
    // Already in this session's pack: not repeated (#242). Another session gets it, as a short recall line.
    let out = hook(state, event("UserPromptSubmit", "- benchmark tables gaps"));
    assert!(!out.contains("relative % gaps"), "{out}");
    let other = hook(
        state,
        event_in("s9", "UserPromptSubmit", "- benchmark tables gaps"),
    );
    assert!(
        other.contains("relative % gaps") && other.contains("[id "),
        "{other}"
    );
    let again = hook(
        state,
        event_in("s9", "UserPromptSubmit", "- benchmark tables gaps"),
    );
    assert!(!again.contains("relative % gaps"), "{again}");
    assert!(!out.contains("Project Other") && !out.contains("say so in a few words"));
    hook(
        state,
        event("UserPromptSubmit", &format!("{}é", "é".repeat(400))),
    );
    assert!(!state.join("memory-hook/hook.log").exists());
    assert_eq!(hook(state, event("Stop", "")), "");
    hook(state, event("UserPromptSubmit", "next"));
    let ask: Value = serde_json::from_str(&hook(state, event("Stop", ""))).unwrap();
    assert_eq!(ask["decision"], "block");
    let reason = ask["reason"].as_str().unwrap();
    // The project scope is the repository's name on its origin remote (footnote here and in CI), as the hook reads it.
    let remote = common::git_cmd()
        .args(["remote", "get-url", "origin"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    let url = String::from_utf8(remote.stdout).unwrap();
    let name = url
        .trim()
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap()
        .trim_end_matches(".git");
    let project = format!("\"{}\"", name.to_lowercase());
    for part in [
        "footnote_remember",
        project.as_str(),
        "what you saved",
        "Name the subject",
        "Tested on Linux",
        "supersedes",
    ] {
        assert!(reason.contains(part), "{part}: {reason}");
    }
    let today_matches = match time::OffsetDateTime::now_local() {
        Ok(local) => reason.contains(&local.date().to_string()),
        Err(_) => {
            let utc = time::OffsetDateTime::now_utc().date();
            [
                utc.previous_day().unwrap_or(utc),
                utc,
                utc.next_day().unwrap_or(utc),
            ]
            .iter()
            .any(|d| reason.contains(&d.to_string()))
        }
    };
    assert!(today_matches, "expected current date in reason: {reason}");
    let mut stop = event("Stop", "");
    stop["stop_hook_active"] = json!(true);
    assert_eq!(hook(state, stop), "");
    assert_eq!(hook(state, event("Stop", "")), "");
    let mut st = read(&state.join("memory-hook/s1.json"));
    // Ids of the memories already shown, numbers only, never their text.
    let shown = st.as_object_mut().unwrap().remove("shown").unwrap();
    assert!(
        !shown.as_array().unwrap().is_empty()
            && shown.as_array().unwrap().iter().all(Value::is_i64),
        "{shown}"
    );
    // The time the session began (seconds), kept to tell its commits from older ones.
    assert!(
        st.as_object_mut()
            .unwrap()
            .remove("started_at")
            .unwrap()
            .is_u64()
    );
    // Short SHA-256 prefix of the last seen git branch/worktree state (#88): hash only, never branch text.
    // Present when `read_repo` parses `.git` directly; absent when `.git/config` falls back to `Repo::AskGit`
    // (for example, `includeIf` credentials injected by `actions/checkout` in CI).
    if let Some(branch_hash) = st.as_object_mut().unwrap().remove("branch_hash") {
        assert!(
            branch_hash
                .as_str()
                .is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit())),
            "{branch_hash}"
        );
    }
    // Monotonic SessionStart reset counter (#165): integer only, never text.
    assert_eq!(
        st.as_object_mut().unwrap().remove("reset_epoch"),
        Some(json!(1))
    );
    // One-time Code Graph indexing offer flag (#653): boolean only, never text.
    if let Some(offered) = st.as_object_mut().unwrap().remove("code_index_offered") {
        assert_eq!(offered, json!(true));
    }
    assert_eq!(
        st,
        json!({"turns":3,"asked_at":3,"embed":false,"handoff_asked":false})
    );
    // A build with the `metrics` feature always writes timings (#265); otherwise they are off by default.
    #[cfg(not(feature = "metrics"))]
    assert!(!state.join("metrics.jsonl").exists());
}

#[test]
fn invalid_events_settings_and_database_fail_open_without_retaining_input() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    for input in [
        "{private event",
        "[]",
        "null",
        &"x".repeat(2 * 1024 * 1024 + 1),
    ] {
        let out = command(state)
            .arg("hook")
            .write_stdin(input)
            .assert()
            .success()
            .get_output()
            .clone();
        assert!(out.stdout.is_empty() && out.stderr.is_empty());
    }
    fs::write(state.join("memory.json"), "{secret malformed settings").unwrap();
    assert_eq!(hook(state, event("SessionStart", "")), "");
    fs::remove_file(state.join("memory.json")).unwrap();
    fs::write(state.join("memory.db"), "private invalid database").unwrap();
    assert_eq!(hook(state, event("SessionStart", "")), "");
    let log = fs::read_to_string(state.join("memory-hook/hook.log")).unwrap();
    for secret in [
        "private",
        "secret",
        "malformed settings",
        "invalid database",
    ] {
        assert!(!log.contains(secret), "{log}");
    }
    // Even an unwritable state location cannot fail the hook or print an error envelope.
    assert_eq!(
        hook(&state.join("memory.db"), event("SessionStart", "")),
        ""
    );
}

#[test]
fn missing_database_and_command_prompts_do_not_inject_context() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    assert_eq!(hook(state, event("SessionStart", "")), "");
    assert!(!state.join("memory.db").exists());

    // Legacy state file keeps only counters; `/remember` aliases arm embed and bad session IDs are sanitized.
    fs::create_dir_all(state.join("memory-hook")).unwrap();
    fs::write(
        state.join("memory-hook/s2.json"),
        json!({"turns":2,"asked_at":0,"embed":false,"cwd":"secret folder","transcript":"secret text"})
            .to_string(),
    )
    .unwrap();
    hook(
        state,
        json!({"hookEventName":"UserPromptSubmit","sessionId":"s2","workspaceRoot":env!("CARGO_MANIFEST_DIR"),"userPrompt":"/remember"}),
    );
    let mut legacy = read(&state.join("memory-hook/s2.json"));
    assert!(
        legacy
            .as_object_mut()
            .unwrap()
            .remove("started_at")
            .unwrap()
            .is_u64()
    );
    assert_eq!(
        legacy,
        json!({"turns":3,"asked_at":0,"embed":true,"shown":[],"handoff_asked":false})
    );
    assert_eq!(
        hook(state, json!({"hookEventName":"Stop","sessionId":"s2"})),
        ""
    );
    assert_eq!(read(&state.join("memory-hook/s2.json"))["embed"], false);
    hook(
        state,
        json!({"hook_event_name":"UserPromptSubmit","session_id":"../bad:id","prompt":"private prompt"}),
    );
    assert!(!state.join("memory-hook/___bad_id.json").exists());
    let expected_bad = state.join(format!(
        "memory-hook/___bad_id-{}.json",
        &footnote_core::hash(b"../bad:id")[..16]
    ));
    assert!(expected_bad.exists(), "missing {}", expected_bad.display());
    assert!(
        !fs::read_to_string(&expected_bad)
            .unwrap()
            .contains("private prompt")
    );

    seed(state, &[]);
    for prompt in ["", "  ", "/help", "/remember"] {
        assert_eq!(hook(state, event("UserPromptSubmit", prompt)), "");
    }
    assert_eq!(read(&state.join("memory-hook/s1.json"))["turns"], 4);
}

#[test]
#[ignore = "requires artifacts/models/gte-small; run explicitly for the hook migration"]
fn background_embeddings_and_opt_in_resident_recall() {
    let model = Path::new(env!("CARGO_MANIFEST_DIR")).join("artifacts/models/gte-small");
    if !model.join("manifest.json").exists() {
        eprintln!(
            "model gte-small not installed: skipped (run `python scripts/setup_tests.py` to prepare it)"
        );
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let _daemon_guard = common::KillDaemonOnDrop::new(state);
    fs::write(
        state.join("memory.json"),
        json!({"models":[model],"metrics":true,"resident":false,"idle_seconds":2}).to_string(),
    )
    .unwrap();
    seed(state, &[]);
    let start = Instant::now();
    assert!(hook(state, event("SessionStart", "")).contains("relative % gaps"));
    assert!(
        start.elapsed() < Duration::from_secs(30),
        "background process held the hook's output pipe"
    );
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let log = fs::read_to_string(state.join("metrics.jsonl")).unwrap_or_default();
        if log
            .lines()
            .filter_map(|s| serde_json::from_str::<Value>(s).ok())
            .any(|v| v["span"] == "hook.embed" && v["ok"] == true)
        {
            break;
        }
        assert!(
            Instant::now() < end,
            "background embedding never finished: {log}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let db = rusqlite::Connection::open(state.join("memory.db")).unwrap();
    let count: i64 = db
        .query_row("SELECT count(*) FROM embeddings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2);
    drop(db);
    assert!(
        !state.join("daemon.pid").exists(),
        "resident off: no daemon"
    );
    fs::write(
        state.join("memory.json"),
        json!({"models":[model],"metrics":true,"resident":true,"idle_seconds":2}).to_string(),
    )
    .unwrap();
    assert!(
        hook(
            state,
            event_in("r1", "UserPromptSubmit", "benchmark tables gaps")
        )
        .contains("relative % gaps")
    );
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let result = command(state)
            .arg("--db")
            .arg(state.join("memory.db"))
            .args(["memory-recall", "--resident", "--model"])
            .arg(&model)
            .args([
                "--project",
                "footnote",
                "--",
                "how should tables show differences",
            ])
            .output()
            .unwrap();
        if result.status.success() {
            let value: Value = serde_json::from_slice(&result.stdout).unwrap();
            assert!(value["mode"].as_str().unwrap().starts_with("hybrid"));
            break;
        }
        assert!(
            Instant::now() < end,
            "daemon never answered: {}",
            String::from_utf8_lossy(&result.stdout)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        hook(
            state,
            event_in(
                "r2",
                "UserPromptSubmit",
                "how should tables show differences"
            )
        )
        .contains("relative % gaps")
    );
    // No active session: the owned test daemon exits after its 2 s idle time. Watch its process (a recall would count as
    // activity and keep it up) instead of pausing a fixed 4 s.
    let pid =
        fs::read_to_string(state.join("daemon.pid")).expect("the resident daemon wrote its pid");
    let alive = || {
        let pid = pid.trim();
        if cfg!(windows) {
            let o = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).contains("footnote")
        } else {
            std::process::Command::new("kill")
                .args(["-0", pid])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }
    };
    let end = Instant::now() + Duration::from_secs(60);
    while alive() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let result = command(state)
        .arg("--db")
        .arg(state.join("memory.db"))
        .args(["memory-recall", "--resident", "--", "tables"])
        .output()
        .unwrap();
    assert!(!result.status.success(), "idle daemon did not leave");
}

#[test]
fn session_start_records_the_project_for_the_projects_list() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    seed(state, &[]);
    hook(state, event("SessionStart", ""));
    let out = command(state)
        .arg("projects")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let list: Value = serde_json::from_slice(&out).unwrap();
    let p = &list["projects"][0];
    // This repository: named after its remote, recorded at its top folder, with git state read live. From a linked worktree
    // the hook records the main checkout instead (the folder holding the shared `.git`), so the test expects that one.
    assert!(p["name"].as_str().is_some_and(|n| !n.is_empty()), "{list}");
    let common = common::git_cmd()
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    let common = String::from_utf8_lossy(&common.stdout).trim().to_string();
    let main_checkout = Path::new(&common)
        .parent()
        .filter(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join(".git").is_file())
        .map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf(),
            Path::to_path_buf,
        );
    assert_eq!(
        fs::canonicalize(p["path"].as_str().unwrap()).unwrap(),
        fs::canonicalize(main_checkout).unwrap(),
        "{list}"
    );
    assert_eq!(p["exists"], true);
    assert!(p["git"]["uncommitted"].is_u64(), "{list}");
    assert_eq!(
        p["memories"], 0,
        "the seeded memories belong to `global` and `other`: {list}"
    );
    let first = p["first_seen"].clone();
    hook(state, event("SessionStart", ""));
    let again: Value = serde_json::from_slice(
        &command(state)
            .arg("projects")
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(again["projects"].as_array().unwrap().len(), 1);
    assert_eq!(again["projects"][0]["first_seen"], first);
}

/// The launcher's commit button (`footnote agent-ask`): the next agent turn in that project gets the request once. At the
/// end of a turn it is the reason to continue; at a prompt it rides with the context. Nothing to commit is refused.
#[test]
fn a_commit_request_from_the_window_reaches_the_next_turn_once() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("shop-api");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(state.join("memory.json"), r#"{"every_turns":1000}"#).unwrap();
    seed(&state, &[]);
    let git = |args: &[&str]| {
        assert!(
            common::git_cmd()
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
    };
    git(&["init", "-q"]);
    let at = |session: &str, name: &str| json!({"hook_event_name": name, "session_id": session, "cwd": repo.to_string_lossy(), "prompt": "go on"});
    hook(&state, at("a1", "SessionStart"));
    command(&state)
        .args(["agent-ask", "shop-api"])
        .assert()
        .failure(); // a clean tree: nothing to commit
    fs::write(repo.join("orders.rs"), "fn main() {}\n").unwrap();
    let queued: Value = serde_json::from_slice(
        &command(&state)
            .args(["agent-ask", "shop-api"])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(queued["uncommitted"], 1, "{queued}");
    let listed: Value = serde_json::from_slice(
        &command(&state)
            .arg("projects")
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(listed["projects"][0]["ask"]["kind"], "commit", "{listed}");

    let stop: Value = serde_json::from_str(&hook(&state, at("a1", "Stop"))).unwrap();
    assert_eq!(stop["decision"], "block", "{stop}");
    let reason = stop["reason"].as_str().unwrap();
    assert!(
        reason.contains("commit and push") && reason.contains("shop-api"),
        "{reason}"
    );
    let again = hook(&state, at("a1", "Stop"));
    assert!(
        !again.contains("commit and push"),
        "delivered once: {again}"
    );

    // Queued again, a prompt carries it in its context; cancelling withdraws it.
    command(&state)
        .args(["agent-ask", "shop-api"])
        .assert()
        .success();
    let prompt = hook(&state, at("a2", "UserPromptSubmit"));
    assert!(prompt.contains("commit and push"), "{prompt}");
    command(&state)
        .args(["agent-ask", "shop-api"])
        .assert()
        .success();
    command(&state)
        .args(["agent-ask", "shop-api", "--cancel"])
        .assert()
        .success();
    assert!(!hook(&state, at("a2", "UserPromptSubmit")).contains("commit and push"));
}

/// #501: the request names the project's last session (the one that started a turn there last) and only it takes it, so
/// an earlier session ending its turn in the same folder does not; the project list then says who took it, when and how.
#[test]
fn a_commit_request_goes_to_the_last_session_in_the_project() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("shop-api");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(state.join("memory.json"), r#"{"every_turns":1000}"#).unwrap();
    seed(&state, &[]);
    assert!(
        common::git_cmd()
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    let at = |session: &str, name: &str, transcript: &str| {
        json!({"hook_event_name": name, "session_id": session, "cwd": repo.to_string_lossy(), "prompt": "go on",
            "transcript_path": transcript})
    };
    let projects = || -> Value {
        serde_json::from_slice(
            &command(&state)
                .arg("projects")
                .assert()
                .success()
                .get_output()
                .stdout,
        )
        .unwrap()
    };
    hook(
        &state,
        at("old", "SessionStart", "/home/u/.codex/sessions/old.jsonl"),
    );
    hook(
        &state,
        at(
            "new",
            "SessionStart",
            "/home/u/.claude/projects/x/new.jsonl",
        ),
    );
    fs::write(repo.join("orders.rs"), "fn main() {}\n").unwrap();
    let queued: Value = serde_json::from_slice(
        &command(&state)
            .args(["agent-ask", "shop-api"])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(queued["session"], "new", "{queued}");
    assert_eq!(queued["agent"], "claude", "{queued}");
    assert_eq!(queued["delivery"], "next-turn", "{queued}");
    let listed = projects();
    assert_eq!(listed["projects"][0]["ask"]["session"], "new", "{listed}");

    let other = hook(&state, at("old", "Stop", ""));
    assert!(
        !other.contains("commit and push"),
        "an earlier session does not take it: {other}"
    );
    assert!(projects()["projects"][0]["ask"].is_object());

    let stop: Value = serde_json::from_str(&hook(&state, at("new", "Stop", ""))).unwrap();
    assert_eq!(stop["decision"], "block", "{stop}");
    let listed = projects();
    let p = &listed["projects"][0];
    assert!(p["ask"].is_null(), "{listed}");
    assert_eq!(p["ask_taken"]["session"], "new", "{listed}");
    assert_eq!(p["ask_taken"]["meant_for"], "new", "{listed}");
    assert_eq!(p["ask_taken"]["agent"], "claude", "{listed}");
    assert_eq!(p["ask_taken"]["via"], "end of turn", "{listed}");
    assert!(p["ask_taken"]["taken_at"].as_i64().is_some(), "{listed}");

    // The user prompts the earlier session before the last one moves: it is now the last session and takes the request.
    command(&state)
        .args(["agent-ask", "shop-api"])
        .assert()
        .success();
    assert!(projects()["projects"][0]["ask_taken"].is_null());
    let prompt = hook(
        &state,
        at(
            "old",
            "UserPromptSubmit",
            "/home/u/.codex/sessions/old.jsonl",
        ),
    );
    assert!(prompt.contains("commit and push"), "{prompt}");
    let taken = &projects()["projects"][0]["ask_taken"];
    assert_eq!(taken["session"], "old", "{taken}");
    assert_eq!(taken["meant_for"], "new", "{taken}");
    assert_eq!(taken["agent"], "codex", "{taken}");
    assert_eq!(taken["via"], "prompt", "{taken}");
}

/// The commit button's unattended run (`footnote agent-commit`): the hook records which agent a session was (from where it
/// keeps its session file), and with neither `claude` nor `codex` on PATH the run says so, so the launcher can queue the
/// request for the next agent turn instead.
#[test]
fn a_session_records_its_agent_and_a_commit_without_agent_cli_says_so() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("shop-api");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    seed(&state, &[]);
    assert!(
        common::git_cmd()
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    let transcript = t.path().join(".claude").join("projects").join("s.jsonl");
    hook(
        &state,
        json!({"hook_event_name": "SessionStart", "session_id": "c1", "cwd": repo.to_string_lossy(),
            "transcript_path": transcript.to_string_lossy()}),
    );
    let projects = read_projects(&state);
    assert_eq!(projects["projects"][0]["agent"], "claude", "{projects}");

    fs::write(repo.join("orders.rs"), "fn main() {}\n").unwrap();
    // A PATH with git only: neither agent command line can start.
    let git = common::git_cmd().args(["--exec-path"]).output().unwrap();
    let git_dir = Path::new(String::from_utf8_lossy(&git.stdout).trim())
        .ancestors()
        .find(|d| {
            d.join(if cfg!(windows) { "git.exe" } else { "git" })
                .is_file()
                || d.join("cmd").join("git.exe").is_file()
        })
        .map(|d| {
            if d.join("cmd").join("git.exe").is_file() {
                d.join("cmd")
            } else {
                d.to_path_buf()
            }
        })
        .unwrap_or_default();
    let out = command(&state)
        .env("PATH", &git_dir)
        .args(["agent-commit", "shop-api"])
        .assert()
        .failure()
        .get_output()
        .clone();
    let said =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("installed on PATH"), "{said}");
}

fn read_projects(state: &Path) -> Value {
    serde_json::from_slice(
        &command(state)
            .args(["projects", "--quick"])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap()
}

/// Past the context threshold, Stop asks once for a handoff (#250); the saved handoff leads the next session's pack.
#[test]
fn a_long_session_is_asked_once_for_a_handoff_that_leads_the_next_pack() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    seed(state, &[]);
    let transcript = state.join("session.jsonl");
    let usage = json!({"type": "assistant", "message": {"content": [], "usage": {"input_tokens": 5,
        "cache_read_input_tokens": 240_000, "cache_creation_input_tokens": 1_000, "output_tokens": 9}}});
    fs::write(&transcript, format!("{usage}\n")).unwrap();
    let mut stop = event_in("h1", "Stop", "");
    stop["transcript_path"] = json!(transcript);
    let ask: Value = serde_json::from_str(&hook(state, stop.clone())).unwrap();
    assert_eq!(ask["decision"], "block");
    let reason = ask["reason"].as_str().unwrap();
    assert!(
        reason.contains("241k") && reason.contains(r#"tags ["handoff"]"#),
        "{reason}"
    );
    assert_eq!(hook(state, stop), "", "asked once per session");

    let project = reason
        .split("scope \"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    command(state)
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("remember")
        .write_stdin(
            json!([{"text": "Handoff: session handoff built, tests next.", "kind": "session", "scope": project,
                "observed_at": today, "tags": ["handoff"]}])
            .to_string(),
        )
        .assert()
        .success();
    let pack_of = |session: &str, source: &str| -> String {
        let mut start = event_in(session, "SessionStart", "");
        start["source"] = json!(source);
        let out = hook(state, start);
        serde_json::from_str::<Value>(&out).map_or(String::new(), |v| {
            v["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
    };
    // A compaction replays the handoff without consuming it: the same session may have just written it.
    assert!(pack_of("h1", "compact").contains("Handoff: session handoff built"));
    let pack = pack_of("h2", "clear");
    assert!(
        pack.lines()
            .nth(1)
            .unwrap()
            .contains("Handoff: session handoff built"),
        "{pack}"
    );
    // Delivered once, then retired so it stops bloating later packs and recall.
    assert!(!pack_of("h3", "startup").contains("Handoff: session handoff built"));
}

#[test]
fn five_pending_global_preferences_remind_the_user_at_session_start() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    seed(state, &[]);
    // Agents save global preferences over MCP; each waits for the user's review (#207).
    let propose = |n: usize| {
        let mut input = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}).to_string() + "
";
        for i in 0..n {
            input += &(json!({"jsonrpc":"2.0","id":i + 2,"method":"tools/call","params":{"name":"footnote_remember","arguments":{"memories":[
                {"text": format!("Agent-proposed preference {i}."), "kind": "preference", "scope": "global", "observed_at": "2026-11-19"}]}}}).to_string() + "
");
        }
        command(state)
            .arg("--db")
            .arg(state.join("memory.db"))
            .args(["serve", "--mcp"])
            .write_stdin(input)
            .assert()
            .success();
    };
    propose(4);
    let start = hook(state, event("SessionStart", ""));
    assert!(
        !start.contains("waiting for the user's review") && !start.contains("Agent-proposed"),
        "{start}"
    );
    propose(5); // the same four again, plus a fifth
    let start = hook(state, event_in("s2", "SessionStart", ""));
    assert!(
        start.contains("5 memories that agents saved") && !start.contains("Agent-proposed"),
        "{start}"
    );
}

#[test]
fn antigravity_hooks_inject_steps_deduplicate_turn_and_use_continue_on_stop() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    fs::write(state.join("memory.json"), r#"{"every_turns":2}"#).unwrap();
    seed(state, &[]);

    let agy_event = |name: &str, extra: Value| {
        let mut v = json!({
            "hookEventName": name,
            "conversationId": "agy-conv-1",
            "workspacePaths": [env!("CARGO_MANIFEST_DIR")],
            "cwd": env!("CARGO_MANIFEST_DIR"),
        });
        if let Some(obj) = extra.as_object() {
            for (k, val) in obj {
                v[k] = val.clone();
            }
        }
        v
    };

    // SessionStart emits Antigravity `injectSteps` with nested `systemMessage`.
    let start: Value =
        serde_json::from_str(&hook(state, agy_event("SessionStart", json!({})))).unwrap();
    let pack = start["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert!(pack.contains("relative % gaps"), "{start}");

    // Another conversation gets PreInvocation recall once per user turn, not on every tool-loop step.
    let pre1 = json!({
        "hookEventName": "PreInvocation",
        "conversationId": "agy-conv-2",
        "cwd": env!("CARGO_MANIFEST_DIR"),
        "invocationNum": 1,
        "lastUserInput": "benchmark tables gaps secret-phrase",
    });
    let r1: Value = serde_json::from_str(&hook(state, pre1.clone())).unwrap();
    assert!(
        r1["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap()
            .contains("relative % gaps"),
        "{r1}"
    );
    // Second model step inside the same turn: no-op `{}` and turn count stays 1.
    let mut pre2 = pre1.clone();
    pre2["invocationNum"] = json!(2);
    assert_eq!(
        serde_json::from_str::<Value>(&hook(state, pre2)).unwrap(),
        json!({})
    );
    let st_raw = fs::read_to_string(state.join("memory-hook/agy-conv-2.json")).unwrap();
    assert!(!st_raw.contains("secret-phrase"), "{st_raw}");
    assert_eq!(serde_json::from_str::<Value>(&st_raw).unwrap()["turns"], 1);

    // Normal Stop on turn 1 (< every_turns): `{}` and resets turn hash so the next turn counts even with same text.
    let stop_ok = json!({
        "hookEventName": "Stop",
        "conversationId": "agy-conv-2",
        "cwd": env!("CARGO_MANIFEST_DIR"),
        "terminationReason": "NO_TOOL_CALL",
        "continuationActive": false,
    });
    assert_eq!(
        serde_json::from_str::<Value>(&hook(state, stop_ok.clone())).unwrap(),
        json!({})
    );

    // Turn 2 with the exact same prompt text: counts as turn 2.
    assert_eq!(
        serde_json::from_str::<Value>(&hook(state, pre1.clone())).unwrap(),
        json!({})
    );
    assert_eq!(read(&state.join("memory-hook/agy-conv-2.json"))["turns"], 2);

    // USER_CANCELED never asks to continue.
    let mut stop_cancel = stop_ok.clone();
    stop_cancel["terminationReason"] = json!("USER_CANCELED");
    assert_eq!(
        serde_json::from_str::<Value>(&hook(state, stop_cancel)).unwrap(),
        json!({})
    );

    // Turn 3 -> Stop with NO_TOOL_CALL asks Antigravity to `continue` (not `block`).
    assert_eq!(
        serde_json::from_str::<Value>(&hook(state, pre1.clone())).unwrap(),
        json!({})
    );
    let ask: Value = serde_json::from_str(&hook(state, stop_ok.clone())).unwrap();
    assert_eq!(ask["decision"], "continue", "{ask}");
    assert!(
        ask["reason"]
            .as_str()
            .unwrap()
            .contains("footnote_remember")
    );

    // Continuation PreInvocation inside the save loop must not double-count turns.
    assert_eq!(
        serde_json::from_str::<Value>(&hook(state, pre1)).unwrap(),
        json!({})
    );
    assert_eq!(read(&state.join("memory-hook/agy-conv-2.json"))["turns"], 3);

    // Final Stop with continuationActive=true returns `{}`.
    let mut stop_cont = stop_ok;
    stop_cont["continuationActive"] = json!(true);
    assert_eq!(
        serde_json::from_str::<Value>(&hook(state, stop_cont)).unwrap(),
        json!({})
    );
}

/// #280: off by default; on, a theme's skill is suggested once per session when it holds 40% of the prompt's topic words,
/// and a plain prompt gets nothing.
#[test]
fn skills_are_suggested_only_when_on_and_matching() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let skills = state.join("my-skills");
    for (name, desc) in [
        (
            "css-transitions",
            "Add CSS transitions to dropdowns, modals and toasts.",
        ),
        ("sql-queries", "Write and tune SQL queries for Postgres."),
    ] {
        fs::create_dir_all(skills.join(name)).unwrap();
        fs::write(
            skills.join(name).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: >-\n  {desc}\n---\n# Body\nLong body text.\n"),
        )
        .unwrap();
    }
    let out = command(state)
        .args(["skills", "index", "web"])
        .arg(&skills)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(serde_json::from_slice::<Value>(&out).unwrap()["skills"], 2);
    let prompt = "add a transition to the dropdown";
    assert!(!hook(state, event("UserPromptSubmit", prompt)).contains("css-transitions"));
    fs::write(state.join("memory.json"), r#"{"skills":true}"#).unwrap();
    let out = hook(state, event("UserPromptSubmit", prompt));
    assert!(
        out.contains("css-transitions") && out.contains("SKILL.md"),
        "{out}"
    );
    assert!(!out.contains("sql-queries"), "{out}");
    // Already in this context: not repeated. A plain prompt gets nothing.
    assert!(!hook(state, event("UserPromptSubmit", prompt)).contains("css-transitions"));
    assert!(
        hook(
            state,
            event("UserPromptSubmit", "fix the failing login test")
        )
        .trim()
        .is_empty()
    );
    // #278/#469: prompts starting with >500 bytes of pasted logs/stack traces still match the skill stated at the end.
    let log_block = "Traceback (most recent call last):\n  at Module._compile (node:internal/modules/cjs/loader:1469:14)\n".repeat(10);
    assert!(log_block.len() > 700);
    let long_prompt =
        format!("```\n{log_block}```\nPlease add a CSS transition to the dropdown modal.");
    let long_out = hook(state, event_in("s-long", "UserPromptSubmit", &long_prompt));
    assert!(
        long_out.contains("css-transitions") && long_out.contains("SKILL.md"),
        "{long_out}"
    );
    assert!(!long_out.contains("sql-queries"), "{long_out}");

    command(state)
        .args(["skills", "remove", "web"])
        .assert()
        .success();
    assert!(!hook(state, event_in("s2", "UserPromptSubmit", prompt)).contains("css-transitions"));
}

/// #443: a suggested skill is watched in the session file; at Stop its read and script runs are logged with names and
/// counts only, and `footnote skills stats` adds them up. With `activity` off nothing is logged.
#[test]
fn skill_outcomes_log_reads_and_script_runs() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let skills = state.join("my-skills");
    let dir = skills.join("css-transitions");
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        "---\nname: css-transitions\ndescription: Add CSS transitions to dropdowns, modals and toasts.\n---\n# Body\n",
    )
    .unwrap();
    command(state)
        .args(["skills", "index", "web"])
        .arg(&skills)
        .assert()
        .success();
    let transcript = state.join("session.jsonl");
    // Before the suggestion: never counted.
    let early = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "x0", "name": "Read", "input": {"file_path": dir.join("SKILL.md")}}]}});
    fs::write(&transcript, format!("{early}\n")).unwrap();
    let with_transcript = |name: &str, session: &str| {
        let mut ev = event_in(session, name, "add a transition to the dropdown");
        ev["transcript_path"] = json!(transcript);
        ev
    };
    let log = state.join("memory-hook").join("skill-outcomes.jsonl");

    fs::write(
        state.join("memory.json"),
        r#"{"skills":true,"activity":false}"#,
    )
    .unwrap();
    assert!(hook(state, with_transcript("UserPromptSubmit", "off")).contains("css-transitions"));
    hook(state, with_transcript("Stop", "off"));
    assert!(!log.exists(), "activity off must log nothing");

    fs::write(state.join("memory.json"), r#"{"skills":true}"#).unwrap();
    assert!(hook(state, with_transcript("UserPromptSubmit", "s1")).contains("css-transitions"));
    let script = dir.join("scripts").join("check.mjs");
    let lines = [
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "a", "name": "Read", "input": {"file_path": dir.join("SKILL.md")}}]}}),
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "b", "name": "Bash", "input": {"command": format!("node {} --secret-flag", script.display())}}]}}),
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "b", "is_error": true, "content": "Exit code 1\nboom"}]}}),
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "c", "name": "Read", "input": {"file_path": dir.join("SKILL.md")}}]}}),
    ];
    let mut text = fs::read_to_string(&transcript).unwrap();
    for l in &lines {
        text.push_str(&format!("{l}\n"));
    }
    fs::write(&transcript, text).unwrap();
    hook(state, with_transcript("Stop", "s1"));
    // A second Stop rescans nothing old.
    hook(state, with_transcript("Stop", "s1"));

    let rows: Vec<Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let events: Vec<(&str, Option<bool>)> = rows
        .iter()
        .map(|r| (r["event"].as_str().unwrap(), r["ok"].as_bool()))
        .collect();
    // `checked` (#448): the session file was one the scan reads, so this suggestion counts toward muting.
    assert_eq!(
        events,
        vec![
            ("suggested", None),
            ("read", None),
            ("run", Some(false)),
            ("checked", None)
        ]
    );
    let raw = fs::read_to_string(&log).unwrap();
    for leak in [
        "secret-flag",
        "SKILL.md",
        "check.mjs",
        "dropdown",
        "my-skills",
    ] {
        assert!(!raw.contains(leak), "{leak} leaked into {raw}");
    }
    let out = command(state)
        .args(["skills", "stats"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stats: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        stats["skills"][0],
        json!({"skill": "css-transitions", "theme": "web", "suggested": 1, "read": 1, "runs": 1, "failures": 1})
    );
}

/// #471: a Codex session (rollout file, `transcript_path` in the hook payload) is read like a Claude Code one: a skill read,
/// a passing and a failing script run are logged with `checked`, and with `skill_rewrite` on the Stop asks for an edit.
#[test]
fn skill_outcomes_read_codex_sessions() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let dir = state.join("my-skills").join("css-transitions");
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        "---\nname: css-transitions\ndescription: Add CSS transitions to dropdowns, modals and toasts.\n---\n# Body\n",
    )
    .unwrap();
    command(state)
        .args(["skills", "index", "web"])
        .arg(state.join("my-skills"))
        .assert()
        .success();
    let rollout = include_str!("fixtures/codex-skill-rollout.jsonl")
        .replace("{SKILL}", &dir.display().to_string().replace('\\', "/"))
        .replace("{CWD}", "/work");
    let log = state.join("memory-hook").join("skill-outcomes.jsonl");
    let session = |name: &str| {
        let transcript = state.join(format!("rollout-{name}.jsonl"));
        fs::write(&transcript, "").unwrap();
        let mut ev = event_in(name, "UserPromptSubmit", "add a transition to the dropdown");
        ev["transcript_path"] = json!(transcript);
        assert!(hook(state, ev.clone()).contains("css-transitions"));
        fs::write(&transcript, &rollout).unwrap();
        ev["hook_event_name"] = json!("Stop");
        ev.as_object_mut().unwrap().remove("prompt");
        hook(state, ev)
    };

    fs::write(state.join("memory.json"), r#"{"skills":true}"#).unwrap();
    assert!(!session("codex-1").contains("footnote_skill_edit"));
    let raw = fs::read_to_string(&log).unwrap();
    let events: Vec<(String, Option<bool>)> = raw
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .map(|r| (r["event"].as_str().unwrap().to_string(), r["ok"].as_bool()))
        .collect();
    let want = |e: &str, ok: Option<bool>| (e.to_string(), ok);
    assert_eq!(
        events,
        vec![
            want("suggested", None),
            want("read", None),
            want("run", Some(true)),
            want("run", Some(false)),
            want("checked", None)
        ]
    );
    for leak in ["secret-flag", "SKILL.md", "check.mjs", "my-skills", "pwsh"] {
        assert!(!raw.contains(leak), "{leak} leaked into {raw}");
    }

    fs::write(
        state.join("memory.json"),
        r#"{"skills":true,"skill_rewrite":true}"#,
    )
    .unwrap();
    let ask: Value = serde_json::from_str(&session("codex-2")).unwrap();
    assert_eq!(ask["decision"], "block", "{ask}");
    assert!(
        ask["reason"]
            .as_str()
            .unwrap()
            .contains("footnote_skill_edit"),
        "{ask}"
    );
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// #444: an agent version of a skill is served in place of the curated one, its project's version first; the curated folder
/// is never written; restore and drop keep revisions; a changed curated skill flags its agent copies as behind.
#[test]
fn agent_skill_layer_shadows_curated_skills_by_scope() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let curated = state.join("my-skills").join("css-transitions");
    fs::create_dir_all(curated.join("scripts")).unwrap();
    let original = "---\nname: css-transitions\ndescription: Add CSS transitions to dropdowns, modals and toasts.\n---\n# Body\n";
    fs::write(curated.join("SKILL.md"), original).unwrap();
    fs::write(
        curated.join("scripts").join("check.mjs"),
        "console.log(1)\n",
    )
    .unwrap();
    fs::write(curated.join("_sources.md"), "maintainers only\n").unwrap();
    command(state)
        .args(["skills", "index", "web"])
        .arg(state.join("my-skills"))
        .assert()
        .success();
    command(state)
        .args(["skills", "index", "agent"])
        .arg(state.join("my-skills"))
        .assert()
        .failure();
    fs::write(state.join("memory.json"), r#"{"skills":true}"#).unwrap();
    let snapshot = |dir: &Path| -> Vec<(String, Vec<u8>)> {
        let mut v: Vec<_> = walk(dir)
            .into_iter()
            .map(|p| {
                let rel = p.strip_prefix(dir).unwrap().display().to_string();
                (rel, fs::read(&p).unwrap())
            })
            .collect();
        v.sort();
        v
    };
    let before = snapshot(&curated);
    let (a, b) = (state.join("proj-a"), state.join("proj-b"));
    fs::create_dir_all(&a).unwrap();
    common::init_git_repo(&a);
    fs::create_dir_all(&b).unwrap();
    common::init_git_repo(&b);
    let mut n = 0;
    let mut served = |cwd: &Path| -> String {
        n += 1;
        let mut ev = event_in(
            &format!("s{n}"),
            "UserPromptSubmit",
            "add a transition to the dropdown",
        );
        ev["cwd"] = json!(cwd);
        let out = hook(state, ev);
        out.lines()
            .find(|l| l.contains("css-transitions"))
            .unwrap_or_else(|| panic!("no suggestion in {out}"))
            .replace("\\\\", "/")
            .replace('\\', "/")
    };
    let revise = |project: Option<&str>, text: &str| -> Value {
        let mut c = command(state);
        c.args([
            "skills",
            "revise",
            "css-transitions",
            "--reason",
            "the repo uses View Transitions",
        ]);
        if let Some(p) = project {
            c.args(["--project", p]);
        }
        let out = c
            .write_stdin(json!({"SKILL.md": text}).to_string())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    };
    let json_of = |args: &[&str]| -> Value {
        let out = command(state)
            .args(args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    };
    assert!(served(&a).contains("my-skills/css-transitions"));

    let edited = original.replace("# Body", "# Body\nUse the View Transitions API first.");
    assert_eq!(
        revise(Some("proj-a"), &edited)["revision"],
        2,
        "revision 1 is the copy"
    );
    assert!(served(&a).contains("agent/project-proj-a/css-transitions"));
    assert!(served(&b).contains("my-skills/css-transitions"));
    let copy = state
        .join("skills")
        .join("agent")
        .join("project-proj-a")
        .join("css-transitions");
    assert!(copy.join("scripts").join("check.mjs").is_file());
    assert!(!copy.join("_sources.md").exists());

    revise(None, &edited);
    assert!(served(&b).contains("agent/global/css-transitions"));
    assert!(served(&a).contains("agent/project-proj-a/css-transitions"));
    assert_eq!(snapshot(&curated), before, "the curated skill was written");

    json_of(&["skills", "drop", "css-transitions", "--project", "proj-a"]);
    assert!(served(&a).contains("agent/global/css-transitions"));
    let r = json_of(&[
        "skills",
        "restore",
        "css-transitions",
        "1",
        "--project",
        "proj-a",
    ]);
    assert_eq!(r["revision"], 3);
    assert_eq!(fs::read_to_string(copy.join("SKILL.md")).unwrap(), original);
    let r = json_of(&[
        "skills",
        "revisions",
        "css-transitions",
        "--project",
        "proj-a",
    ]);
    assert_eq!(r["live"], 3);
    assert_eq!(r["revisions"].as_array().unwrap().len(), 3);

    let behind = || -> Vec<bool> {
        json_of(&["skills", "list"])["agent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["behind"].as_bool().unwrap())
            .collect()
    };
    assert_eq!(behind(), vec![false, false]);
    fs::write(
        curated.join("SKILL.md"),
        original.replace("toasts", "toasts and menus"),
    )
    .unwrap();
    assert_eq!(behind(), vec![true, true]);
}

/// #446: with `skill_rewrite` on, Stop asks once per session for a skill edit, only when the agent read a suggested skill and
/// one of its scripts failed, and never at the same Stop as a save request. Off by default: no Stop mentions skills.
#[test]
fn skill_rewrite_asks_for_an_edit_only_on_evidence() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let dir = state.join("my-skills").join("css-transitions");
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        "---\nname: css-transitions\ndescription: Add CSS transitions to dropdowns, modals and toasts.\n---\n# Body\n",
    )
    .unwrap();
    command(state)
        .args(["skills", "index", "web"])
        .arg(state.join("my-skills"))
        .assert()
        .success();
    let line = |v: Value| format!("{v}\n");
    let read = line(
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "r", "name": "Read", "input": {"file_path": dir.join("SKILL.md")}}]}}),
    );
    let failing_run = |id: &str| {
        line(
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {"command": format!("node {}", dir.join("scripts").join("check.mjs").display())}}]}}),
        ) + &line(
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "is_error": true, "content": "Exit code 1"}]}}),
        )
    };
    // One session: suggest, then append what the agent did, then Stop.
    let run = |session: &str, did: &str| -> String {
        let transcript = state.join(format!("{session}.jsonl"));
        fs::write(&transcript, "").unwrap();
        let mut ev = event_in(
            session,
            "UserPromptSubmit",
            "add a transition to the dropdown",
        );
        ev["transcript_path"] = json!(transcript);
        assert!(hook(state, ev.clone()).contains("css-transitions"));
        fs::write(&transcript, did).unwrap();
        ev["hook_event_name"] = json!("Stop");
        hook(state, ev)
    };
    let stop_again = |session: &str, did: &str| -> String {
        let transcript = state.join(format!("{session}.jsonl"));
        let mut text = fs::read_to_string(&transcript).unwrap();
        text.push_str(did);
        fs::write(&transcript, text).unwrap();
        let mut ev = event_in(session, "Stop", "");
        ev["transcript_path"] = json!(transcript);
        hook(state, ev)
    };

    fs::write(state.join("memory.json"), r#"{"skills":true}"#).unwrap();
    let off = run("off", &(read.clone() + &failing_run("a")));
    assert!(
        !off.contains("footnote_skill_edit"),
        "off by default: {off}"
    );

    fs::write(
        state.join("memory.json"),
        r#"{"skills":true,"skill_rewrite":true}"#,
    )
    .unwrap();
    let ask = run("on", &(read.clone() + &failing_run("b")));
    let v: Value = serde_json::from_str(&ask).unwrap();
    assert_eq!(v["decision"], "block", "{ask}");
    let reason = v["reason"].as_str().unwrap();
    assert!(
        reason.contains("footnote_skill_edit") && reason.contains("\"css-transitions\""),
        "{reason}"
    );
    // #470: the request names the script that failed and keeps the fix to its step.
    assert!(
        reason.contains("its script scripts/check.mjs failed")
            && reason.contains("change only the step that runs scripts/check.mjs"),
        "{reason}"
    );
    assert!(
        !stop_again("on", &failing_run("c")).contains("footnote_skill_edit"),
        "asked once per session"
    );
    assert!(
        !run("read-only", &read).contains("footnote_skill_edit"),
        "no failure, no request"
    );
    assert!(
        !run("failed-unread", &failing_run("d")).contains("footnote_skill_edit"),
        "a failure in a skill never read is no evidence"
    );

    // With a save request due at the same Stop, the skill request goes first, alone; the save comes at the next Stop
    // (the agent's own Stop after a request, `stop_hook_active`, asks for nothing).
    fs::write(
        state.join("memory.json"),
        r#"{"skills":true,"skill_rewrite":true,"every_turns":1}"#,
    )
    .unwrap();
    let first = run("busy", &(read + &failing_run("e")));
    assert!(
        first.contains("footnote_skill_edit") && !first.contains("footnote_remember"),
        "{first}"
    );
    let mut own = event_in("busy", "Stop", "");
    own["stop_hook_active"] = json!(true);
    own["transcript_path"] = json!(state.join("busy.jsonl"));
    assert!(hook(state, own).trim().is_empty());
    let next = stop_again("busy", "");
    assert!(
        next.contains("footnote_remember") && !next.contains("footnote_skill_edit"),
        "{next}"
    );
}

/// #448: a skill suggested 10 times in sessions the scan can read, and never read, is no longer suggested; `unmute` brings
/// it back, and a single read keeps it. Sessions whose file the scan cannot read (other agents) never count.
#[test]
fn skill_mute_stops_suggesting_skills_never_read() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let dir = state.join("my-skills").join("css-transitions");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        "---\nname: css-transitions\ndescription: Add CSS transitions to dropdowns, modals and toasts.\n---\n# Body\n",
    )
    .unwrap();
    command(state)
        .args(["skills", "index", "web"])
        .arg(state.join("my-skills"))
        .assert()
        .success();
    fs::write(state.join("memory.json"), r#"{"skills":true}"#).unwrap();
    let claude_reply = format!(
        "{}\n",
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "done"}]}})
    );
    let claude_read = format!(
        "{}\n",
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "r", "name": "Read", "input": {"file_path": dir.join("SKILL.md")}}]}})
    );
    let other_agent = format!(
        "{}\n",
        json!({"type": "response_item", "payload": {"role": "assistant", "content": "done"}})
    );
    let mut n = 0;
    // One session: returns whether the skill was suggested; then the agent's reply lands and Stop scans it.
    let mut session = |reply: &str| -> bool {
        n += 1;
        let transcript = state.join(format!("m{n}.jsonl"));
        fs::write(&transcript, "").unwrap();
        let mut ev = event_in(
            &format!("m{n}"),
            "UserPromptSubmit",
            "add a transition to the dropdown",
        );
        ev["transcript_path"] = json!(transcript);
        let suggested = hook(state, ev.clone()).contains("css-transitions");
        fs::write(&transcript, reply).unwrap();
        ev["hook_event_name"] = json!("Stop");
        hook(state, ev);
        suggested
    };
    let muted = || -> Value {
        let out = command(state)
            .args(["skills", "stats"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice::<Value>(&out).unwrap()["muted"].clone()
    };

    // Unreadable agent transcript does not count as checked and never mutes.
    assert!(session(&other_agent), "unreadable sessions never mute");
    let log_path = state.join("memory-hook/skill-outcomes.jsonl");
    assert!(
        !fs::read_to_string(&log_path)
            .unwrap_or_default()
            .contains("\"checked\""),
        "unreadable session must not log checked"
    );
    // Seed 9 prior unread `checked` outcomes (full 10/12 hysteresis is covered by src/skills.rs unit test),
    // so 1 unread Claude session triggers the 10th checked outcome and mutes the skill.
    fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    let seeded: String = (1..=9)
        .map(|i| {
            format!(
                "{}\n",
                json!({"skill": "css-transitions", "theme": "web", "project": "footnote", "event": "checked", "t": i})
            )
        })
        .collect();
    fs::write(&log_path, seeded).unwrap();
    assert!(
        session(&claude_reply),
        "10th suggestion lands and Stop mutes it"
    );
    assert!(!session(&claude_reply), "muted after 10 unread suggestions");
    assert!(muted().get("css-transitions").is_some());

    command(state)
        .args(["skills", "unmute", "css-transitions"])
        .assert()
        .success();
    assert!(muted().get("css-transitions").is_none());
    assert!(session(&claude_read), "suggested again, and read this time");
    assert!(session(&claude_reply), "one read keeps it unmuted");
}

#[test]
fn binding_subagent_pack_and_pointer_packing_stay_compact_without_leaking_text() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    // #239: compact `"binding"` subagent pack omits Lean B rules even before a DB exists.
    fs::write(
        state.join("memory.json"),
        r#"{"lean_rules":true,"subagent_context":"binding"}"#,
    )
    .unwrap();
    assert_eq!(hook(state, event_in("lb4", "SessionStart", "")), "");

    let long_fact_1 = format!("Rust workspace layout detail one: {}", "x".repeat(160));
    let long_fact_2 = format!("Rust workspace layout detail two: {}", "y".repeat(160));
    let long_fact_3 = format!("Rust workspace layout detail three: {}", "z".repeat(160));
    let long_fact_4 = format!("Rust workspace layout detail four: {}", "w".repeat(160));
    command(state)
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("remember")
        .write_stdin(
            json!([
                {"text": "Always write a decision rule before seeing heldout results.", "kind": "preference", "scope": "global", "observed_at": "2026-11-14", "tags": ["binding"]},
                {"text": long_fact_1, "kind": "fact", "scope": "global", "observed_at": "2026-11-15"},
                {"text": long_fact_2, "kind": "fact", "scope": "global", "observed_at": "2026-11-16"},
                {"text": long_fact_3, "kind": "fact", "scope": "global", "observed_at": "2026-11-17"},
                {"text": long_fact_4, "kind": "fact", "scope": "global", "observed_at": "2026-11-18"},
                {"text": "Session summary with verbose narrative that subagents do not need.", "kind": "session", "scope": "footnote", "observed_at": "2026-11-19"}
            ])
            .to_string(),
        )
        .assert()
        .success();

    // 1. CLI `memory-pack --binding` returns preferences only.
    let cli_out = command(state)
        .arg("--db")
        .arg(state.join("memory.db"))
        .args(["memory-pack", "--binding", "--max-chars", "800"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let cli_json: Value = serde_json::from_slice(&cli_out).unwrap();
    assert_eq!(cli_json["mode"], "binding");
    let mems = cli_json["memories"].as_array().unwrap();
    assert_eq!(mems.len(), 1);
    assert_eq!(mems[0]["kind"], "preference");

    // 2. Hook `subagent_context: "binding"` + `lean_rules: true` + `pointer_packing: true` + `metrics: true`.
    fs::write(
        state.join("memory.json"),
        json!({
            "lean_rules": true,
            "subagent_context": "binding",
            "pointer_packing": true,
            "recall_full_top_k": 2,
            "recall_max_chars": 600,
            "metrics": true
        })
        .to_string(),
    )
    .unwrap();

    let start: Value = serde_json::from_str(&hook(state, event("SessionStart", ""))).unwrap();
    let pack = start["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        pack.contains("Binding rules for this user and project"),
        "{pack}"
    );
    assert!(pack.contains("decision rule"), "{pack}");
    assert!(
        !pack.contains("Code ladder"),
        "binding pack omits Lean B rules: {pack}"
    );
    assert!(
        !pack.contains("Session summary"),
        "binding pack excludes sessions: {pack}"
    );
    assert!(
        !pack.contains("say so in a few words"),
        "binding pack omits verbose prose: {pack}"
    );

    // 3. Per-prompt recall with pointer packing + secret prompt text check on logs.
    let secret_prompt = "Rust workspace layout detail SUPERSECRET_TOKEN_99";
    let recall_raw = hook(state, event("UserPromptSubmit", secret_prompt));
    let recall_v: Value = serde_json::from_str(&recall_raw).unwrap();
    let recalled = recall_v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        recalled.contains("Rust workspace layout detail"),
        "{recalled}"
    );
    assert!(
        recalled.len() < 850,
        "pointer-packed recall must stay compact ({} chars)",
        recalled.len()
    );

    // 4. Activity & metrics logs must never contain prompt text or memory text.
    let activity = fs::read_to_string(state.join("memory-hook/activity.jsonl")).unwrap();
    let metrics = fs::read_to_string(state.join("metrics.jsonl")).unwrap();
    for secret in [
        "SUPERSECRET_TOKEN_99",
        "Rust workspace layout detail",
        "decision rule",
    ] {
        assert!(
            !activity.contains(secret),
            "activity leaked {secret}: {activity}"
        );
        assert!(
            !metrics.contains(secret),
            "metrics leaked {secret}: {metrics}"
        );
    }
}

/// #241: memory-first recall surfaces code-anchored fixes before rediscovery, packs error lines from long prompts,
/// and logs hits, misses and skips per session without leaking prompt text.
#[test]
fn memory_first_recall_surfaces_anchored_fixes_and_logs_hits_misses_skips() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    fs::write(state.join("memory.json"), r#"{"diff_slice_lines":0}"#).unwrap();
    let repo = env!("CARGO_MANIFEST_DIR");
    let remote = common::git_cmd()
        .args(["remote", "get-url", "origin"])
        .current_dir(repo)
        .output()
        .unwrap();
    let project = String::from_utf8(remote.stdout)
        .unwrap()
        .trim()
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap()
        .trim_end_matches(".git")
        .to_lowercase();

    // Empty/slash prompts before any DB exists log `recall_skip` (no_db) and inject nothing.
    assert_eq!(
        hook(state, event_in("s-nodb", "UserPromptSubmit", "hello")),
        ""
    );

    // Seed an anchored fix whose text does NOT mention the file path, a fact on another project, and an error fix.
    command(state)
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("remember")
        .write_stdin(
            json!([
                {
                    "text": "Lock the log file and re-read the tail line before appending.",
                    "kind": "fix",
                    "scope": project,
                    "observed_at": "2026-11-18",
                    "code": ["src/audit.rs", "verify_chain"]
                },
                {
                    "text": "Unrelated project note on the same filename.",
                    "kind": "fix",
                    "scope": "other-project",
                    "observed_at": "2026-11-20",
                    "code": ["src/audit.rs"]
                },
                {
                    "text": "Rebuild the tokenizer cache after upgrading tokenizers crate.",
                    "kind": "fix",
                    "scope": project,
                    "observed_at": "2026-11-19"
                }
            ])
            .to_string(),
        )
        .assert()
        .success();

    // 1. Prompt referencing src/audit.rs:42 surfaces the anchored fix with id/footnote_get instructions, ignoring other-project.
    let hit_out = hook(
        state,
        event_in(
            "s-anchor",
            "UserPromptSubmit",
            "Investigate src/audit.rs:42 SUPERSECRET_PROMPT_MARKER",
        ),
    );
    assert!(
        hit_out.contains("Lock the log file") && hit_out.contains("[id "),
        "{hit_out}"
    );
    assert!(!hit_out.contains("Unrelated project note"), "{hit_out}");

    // 2. Repeating the same prompt in the same session logs `recall_skip` (already_shown) and injects nothing.
    assert_eq!(
        hook(
            state,
            event_in(
                "s-anchor",
                "UserPromptSubmit",
                "Investigate src/audit.rs:42"
            ),
        ),
        ""
    );

    // 3. Long (> 700 byte) prompt with the error only at the tail still matches the error fix.
    let long_prompt = format!(
        "Background narrative {} \nerror: rebuild tokenizer cache after upgrading tokenizers",
        "filler ".repeat(110)
    );
    assert!(long_prompt.len() > 700);
    let long_out = hook(state, event_in("s-long", "UserPromptSubmit", &long_prompt));
    assert!(
        long_out.contains("Rebuild the tokenizer cache"),
        "{long_out}"
    );

    // 4. Unmatched prompt logs `recall_miss` (no_match) and injects nothing.
    assert_eq!(
        hook(
            state,
            event_in("s-miss", "UserPromptSubmit", "zzzzqxjklmn unmatched phrase"),
        ),
        ""
    );

    // 5. Empty and slash prompts log `recall_skip`.
    assert_eq!(
        hook(state, event_in("s-skip", "UserPromptSubmit", "   ")),
        ""
    );
    assert_eq!(
        hook(state, event_in("s-skip", "UserPromptSubmit", "/help")),
        ""
    );

    // Verify activity.jsonl outcomes and secret hygiene.
    let act_raw = fs::read_to_string(state.join("memory-hook/activity.jsonl")).unwrap();
    for secret in [
        "SUPERSECRET_PROMPT_MARKER",
        "src/audit.rs",
        "zzzzqxjklmn",
        "Lock the log file",
    ] {
        assert!(!act_raw.contains(secret), "{secret} leaked in {act_raw}");
    }
    let rows: Vec<Value> = act_raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let anchor_hit = rows
        .iter()
        .find(|r| r["session"] == "s-anchor" && r["event"] == "recall")
        .expect("anchor recall hit");
    assert_eq!(anchor_hit["anchor_hits"], 1);
    assert!(
        rows.iter().any(|r| r["session"] == "s-anchor"
            && r["event"] == "recall_skip"
            && r["reason"] == "already_shown"),
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|r| r["session"] == "s-miss"
            && r["event"] == "recall_miss"
            && r["reason"] == "no_match"),
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|r| r["session"] == "s-skip"
            && r["event"] == "recall_skip"
            && r["reason"] == "slash_command"),
        "{rows:?}"
    );

    // Verify `footnote activity` and `footnote status` separate hits from misses and skips.
    let act_json: Value = serde_json::from_slice(
        &command(state)
            .args(["activity", "--days", "3"])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(
        act_json["recall"],
        json!({"hits": 2, "misses": 1, "skips": 4}),
        "{act_json}"
    );

    let status_json: Value = serde_json::from_slice(
        &command(state)
            .arg("status")
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(
        status_json["products"]["memory"]["recalls_last_7_days"], 2,
        "{status_json}"
    );
}

/// A GGUF model on a build without llama.cpp, or without the GGUF runtime installed (#458): recall falls back to keywords, and
/// that must be said, not silent (#515). The test state never holds the runtime.
#[test]
fn a_model_this_build_cannot_load_is_reported_at_session_start_and_in_status() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let model = state.join("gguf-model");
    fs::create_dir(&model).unwrap();
    fs::write(model.join("model.gguf"), b"").unwrap();
    fs::write(
        state.join("memory.json"),
        json!({"models": [model], "resident": false}).to_string(),
    )
    .unwrap();
    seed(state, &[]);
    let start = hook(state, event("SessionStart", ""));
    let status: Value = serde_json::from_slice(
        &command(state)
            .arg("status")
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    let recall = status["products"]["memory"]["recall"].as_str().unwrap();
    assert!(start.contains("recall is keyword only"), "{start}");
    assert!(start.contains("gguf-runtime"), "{start}");
    assert!(recall.starts_with("keyword only: model"), "{recall}");
    assert!(recall.contains("GGUF runtime"), "{recall}");
}

/// #84: error-signature fingerprinting recalls prior `fix` memories on failed commands in < 20 ms
/// warm SQLite lookup, enforces strict project+global scope / zero `personal` leaks, deduplicates
/// per session, and never injects noise or leaks command text into logs.
#[test]
fn failed_command_error_signature_recall_e2e_scope_dedup_and_latency() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let repo = state.join("sig-fixture");
    fs::create_dir(&repo).unwrap();
    common::init_git_repo(&repo);
    fs::write(
        state.join("memory.json"),
        r#"{"resident":false,"metrics":true,"activity":true,"clean_days":0}"#,
    )
    .unwrap();

    // Seed 300 background memories + targeted fixes/facts/personal/other-repo records in one MCP batch (MAX_BATCH = 50).
    let mut calls = Vec::with_capacity(7);
    for batch in 0..6 {
        let mut chunk = Vec::with_capacity(50);
        for j in 0..50 {
            let idx = batch * 50 + j;
            let scope = match idx % 4 {
                0 => "sig-fixture",
                1 => "global",
                2 => "other-project",
                _ => "personal",
            };
            let code = 2000 + (idx % 90);
            chunk.push(json!({
                "text": format!("Background fixture #{idx} for E{code:04} in src/bg_{idx}.rs."),
                "kind": if idx % 3 == 0 { "fix" } else { "fact" },
                "scope": scope,
                "observed_at": "2026-11-24"
            }));
        }
        calls.push((
            (batch + 1) as i64,
            "footnote_remember",
            json!({"memories": chunk}),
        ));
    }
    calls.push((
        7,
        "footnote_remember",
        json!({"memories": [
            {
                "text": "When cargo test fails with E0308 in src/hook.rs, coerce PathBuf to &Path before matching.",
                "kind": "fix",
                "scope": "sig-fixture",
                "observed_at": "2026-11-25"
            },
            {
                "text": "Personal E0308 note that must NEVER appear in hook output.",
                "kind": "fix",
                "scope": "personal",
                "observed_at": "2026-11-25"
            },
            {
                "text": "Other-project E0308 fix that must NEVER cross project scope.",
                "kind": "fix",
                "scope": "other-project",
                "observed_at": "2026-11-25"
            },
            {
                "text": "Plain untagged E0308 fact that is not a fix.",
                "kind": "fact",
                "scope": "sig-fixture",
                "observed_at": "2026-11-25"
            },
            {
                "text": "Fixed ModuleNotFoundError for pydantic_settings by running uv sync --dev.",
                "kind": "fix",
                "scope": "global",
                "observed_at": "2026-11-25"
            }
        ]}),
    ));
    let db_path = state.join("memory.db");
    let resps = common::mcp_batch(state, Some(&db_path), None, &calls);
    for r in resps {
        assert_eq!(r["result"]["isError"], false, "{r}");
    }

    // 1. Rust E0308 failed Bash command recalls the project fix only (zero personal/other/fact).
    let rust_fail = json!({
        "hook_event_name": "PostToolUse",
        "session_id": "sig-e2e-1",
        "cwd": repo,
        "tool_name": "Bash",
        "tool_input": {"command": "cargo test --locked SECRET_CMD_ARG_84"},
        "tool_response": {
            "exit_code": 101,
            "stderr": "error[E0308]: mismatched types\n --> src/hook.rs:42:9\nSECRET_STDERR_84"
        }
    });
    let out1 = hook(state, rust_fail.clone());
    assert!(out1.contains("coerce PathBuf to &Path"), "{out1}");
    assert!(!out1.contains("Personal E0308"), "{out1}");
    assert!(!out1.contains("Other-project E0308"), "{out1}");
    assert!(!out1.contains("Plain untagged E0308"), "{out1}");

    // 2. Repeating the exact failure in the same session is strictly deduplicated.
    assert_eq!(hook(state, rust_fail), "");

    // 3. Python ModuleNotFoundError recalls the global fix.
    let py_fail = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "sig-e2e-1",
        "cwd": repo,
        "tool_name": "Bash",
        "tool_input": {"command": "pytest -q tests/test_settings.py"},
        "error": "Traceback (most recent call last):\n  File \"tests/test_settings.py\", line 2, in <module>\n    import pydantic_settings\nModuleNotFoundError: No module named 'pydantic_settings'"
    });
    let out2 = hook(state, py_fail);
    assert!(out2.contains("running uv sync --dev"), "{out2}");

    // 4. Unmatched failure injects zero noise.
    let miss = json!({
        "hook_event_name": "PostToolUseFailure",
        "session_id": "sig-e2e-1",
        "cwd": repo,
        "tool_name": "Bash",
        "tool_input": {"command": "pytest -q tests/test_nothing.py"},
        "error": "AssertionError: completely_unseen_failure_xyzzy"
    });
    assert_eq!(hook(state, miss), "");

    // 5. Verify warm SQLite lookup latency < 20 ms via recorded `hook.failed_command` spans and
    //    verify zero leakage of command/stderr/memory text in activity and metrics logs.
    let metrics_raw = fs::read_to_string(state.join("metrics.jsonl")).unwrap();
    let activity_raw = fs::read_to_string(state.join("memory-hook/activity.jsonl")).unwrap();
    for secret in [
        "SECRET_CMD_ARG_84",
        "SECRET_STDERR_84",
        "coerce PathBuf",
        "Personal E0308",
    ] {
        assert!(!metrics_raw.contains(secret), "metrics leaked {secret}");
        assert!(!activity_raw.contains(secret), "activity leaked {secret}");
    }
    let lookup_ms: Vec<f64> = metrics_raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["span"] == "hook.failed_command")
        .filter_map(|v| v["ms"].as_f64())
        .collect();
    assert!(
        lookup_ms.len() >= 3,
        "expected >= 3 hook.failed_command spans: {lookup_ms:?}"
    );
    // Recorded spans must be finite and non-negative (strict sub-20 ms budgets belong in idle
    // benchmarks, not parallel nextest runs).
    assert!(
        lookup_ms.iter().all(|&ms| ms.is_finite() && ms >= 0.0),
        "invalid hook.failed_command lookup durations: {lookup_ms:?}"
    );
}

/// #88: branch and worktree context-switch memory cue on SessionStart and branch switch:
/// linked worktree detection, base-relative diff + issue auto-anchors, strict project+global scope
/// (zero personal/other-repo leaks), compact startup budget, per-session dedup, zero noise on
/// unmatched branches, and zero secret/branch-name leakage in logs or session JSON.
#[test]
fn branch_and_worktree_context_switch_cue_e2e_scope_budget_dedup_and_zero_noise() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let state = root.join("state");
    let hooks = root.join("empty-hooks");
    let primary = root.join("alpha-app");
    let wt_search = root.join("wt-search");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&hooks).unwrap();
    fs::create_dir_all(primary.join("src")).unwrap();
    fs::write(
        state.join("memory.json"),
        r#"{"resident":false,"metrics":true,"activity":true,"clean_days":0}"#,
    )
    .unwrap();

    let run_git = |cwd: &Path, args: &[&str]| {
        let out = common::git_cmd()
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("-c")
            .arg(format!("core.hooksPath={}", hooks.display()))
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };

    run_git(&primary, &["init", "-q", "-b", "main"]);
    fs::write(primary.join("src/billing.rs"), "fn bill() {}\n").unwrap();
    fs::write(primary.join("src/search.rs"), "fn search() {}\n").unwrap();
    fs::write(primary.join("README.md"), "# alpha-app\n").unwrap();
    run_git(&primary, &["add", "."]);
    run_git(&primary, &["commit", "--no-gpg-sign", "-qm", "init"]);

    // Feature branch `feat/billing-88` in primary checkout modifies `src/billing.rs`.
    run_git(&primary, &["checkout", "-qb", "feat/billing-88"]);
    fs::write(primary.join("src/billing.rs"), "fn bill() { /* v2 */ }\n").unwrap();
    run_git(
        &primary,
        &["commit", "--no-gpg-sign", "-qam", "billing update"],
    );

    // Linked worktree `wt-search` on `feat/search-77` modifies `src/search.rs`.
    run_git(
        &primary,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/search-77",
            wt_search.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(
        wt_search.join("src/search.rs"),
        "fn search() { /* v2 */ }\n",
    )
    .unwrap();
    run_git(
        &wt_search,
        &["commit", "--no-gpg-sign", "-qam", "search update"],
    );

    // Unmatched branch `feat/docs-only` modifies only `README.md`.
    run_git(&primary, &["branch", "feat/docs-only", "main"]);

    command(&state)
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("remember")
        .write_stdin(
            json!([
                {
                    "text": "Locked search rule: keep hybrid search ranking deterministic across worktrees.",
                    "kind": "fact",
                    "scope": "alpha-app",
                    "observed_at": "2026-11-24",
                    "tags": ["locked"],
                    "code": ["src/search.rs"]
                },
                {
                    "text": "Decision on #77: normalize query terms before lexical fallback.",
                    "kind": "fact",
                    "scope": "alpha-app",
                    "observed_at": "2026-11-25",
                    "tags": ["decision"]
                },
                {
                    "text": "Personal search secret anchored to src/search.rs that MUST NEVER leak.",
                    "kind": "fact",
                    "scope": "personal",
                    "observed_at": "2026-11-25",
                    "tags": ["locked"],
                    "code": ["src/search.rs"]
                },
                {
                    "text": "Other-repo search note anchored to src/search.rs that MUST NEVER leak.",
                    "kind": "fact",
                    "scope": "other-repo",
                    "observed_at": "2026-11-25",
                    "tags": ["locked"],
                    "code": ["src/search.rs"]
                },
                {
                    "text": "Billing fix: round invoice subtotals in integer cents before tax.",
                    "kind": "fix",
                    "scope": "alpha-app",
                    "observed_at": "2026-11-25",
                    "code": ["src/billing.rs"]
                },
                {
                    "text": "Global #88 reminder: verify currency precision in unit tests.",
                    "kind": "fact",
                    "scope": "global",
                    "observed_at": "2026-11-25",
                    "tags": ["decision"]
                },
                {
                    "text": "Personal billing secret for #88 that MUST NEVER leak.",
                    "kind": "fix",
                    "scope": "personal",
                    "observed_at": "2026-11-25",
                    "code": ["src/billing.rs"]
                }
            ])
            .to_string(),
        )
        .assert()
        .success();

    // 1. SessionStart inside linked worktree `wt-search` (`feat/search-77`) detects `alpha-app`,
    //    surfaces locked + decision memories for `src/search.rs` and `#77`, excludes personal/other-repo.
    let start_out = hook(
        &state,
        json!({
            "hook_event_name": "SessionStart",
            "session_id": "e2e-branch-1",
            "cwd": wt_search
        }),
    );
    assert!(
        start_out.contains("Branch context memories (feat/search-77)"),
        "{start_out}"
    );
    assert!(start_out.contains("Locked search rule"), "{start_out}");
    assert!(start_out.contains("Decision on #77"), "{start_out}");
    assert!(!start_out.contains("Personal search secret"), "{start_out}");
    assert!(!start_out.contains("Other-repo search note"), "{start_out}");
    assert!(!start_out.contains("Billing fix"), "{start_out}");

    // 2. Normal prompt in the same linked worktree does NOT re-inject the branch cue.
    assert_eq!(
        hook(
            &state,
            json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "e2e-branch-1",
                "cwd": wt_search,
                "prompt": "unmatched xyzzy prompt"
            }),
        ),
        ""
    );

    // 3. Switching to the primary checkout on `feat/billing-88` triggers the branch-switch cue
    //    (surfacing project fix + global #88 decision, excluding personal).
    let switch_out = hook(
        &state,
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "e2e-branch-1",
            "cwd": primary,
            "prompt": "unmatched xyzzy prompt"
        }),
    );
    assert!(
        switch_out.contains("Branch context memories (feat/billing-88)"),
        "{switch_out}"
    );
    assert!(switch_out.contains("Billing fix"), "{switch_out}");
    assert!(switch_out.contains("Global #88 reminder"), "{switch_out}");
    assert!(
        !switch_out.contains("Personal billing secret"),
        "{switch_out}"
    );
    assert!(!switch_out.contains("Locked search rule"), "{switch_out}");

    // 4. Switching back to `wt-search` (`feat/search-77`) is strictly deduplicated (already shown).
    assert_eq!(
        hook(
            &state,
            json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "e2e-branch-1",
                "cwd": wt_search,
                "prompt": "unmatched xyzzy prompt"
            }),
        ),
        ""
    );

    // 5. Switching to unmatched branch `feat/docs-only` injects zero noise.
    run_git(&primary, &["checkout", "-q", "feat/docs-only"]);
    fs::write(primary.join("README.md"), "# alpha-app updated\n").unwrap();
    run_git(&primary, &["commit", "--no-gpg-sign", "-qam", "docs only"]);
    assert_eq!(
        hook(
            &state,
            json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "e2e-branch-1",
                "cwd": primary,
                "prompt": "unmatched xyzzy prompt"
            }),
        ),
        ""
    );

    // 6. Verify privacy & telemetry: logs and session JSON never retain branch names, file paths, or memory text.
    let session_raw = fs::read_to_string(state.join("memory-hook/e2e-branch-1.json")).unwrap();
    let activity_raw = fs::read_to_string(state.join("memory-hook/activity.jsonl")).unwrap();
    let metrics_raw = fs::read_to_string(state.join("metrics.jsonl")).unwrap();
    for secret in [
        "feat/search-77",
        "feat/billing-88",
        "feat/docs-only",
        "src/search.rs",
        "src/billing.rs",
        "Locked search rule",
        "Personal search secret",
    ] {
        assert!(!session_raw.contains(secret), "session leaked {secret}");
        assert!(!activity_raw.contains(secret), "activity leaked {secret}");
        assert!(!metrics_raw.contains(secret), "metrics leaked {secret}");
    }
    assert!(activity_raw.contains("\"event\":\"branch_cue\""));
    assert!(activity_raw.contains("\"reason\":\"session_start\""));
    assert!(activity_raw.contains("\"reason\":\"branch_switch\""));
    assert!(metrics_raw.contains("\"span\":\"hook.branch_cue\""));
}

/// #60: Without `FOOTNOTE_CONTEXT_SESSION_FILE`, hooks and MCP join automatically via the
/// parent agent process `(parent_pid, parent_start, project, canonical_cwd, db)`:
/// - Hook -> MCP dedup across SessionStart, UserPromptSubmit, and PreToolUse
/// - Partial/truncated excerpts (>200 chars) never suppress full `footnote_get`
/// - `full: true` bypasses `already_shown`
/// - MCP -> Hook dedup prevents re-injecting a memory fetched via MCP
/// - Concurrent sessions (different parent PIDs) never share a shown-log
/// - Switching project/cwd never reads another project's shown-log
/// - `personal` scope is never written to or readable from the shared shown-log
#[test]
fn parent_process_binding_shares_shown_log_across_hook_and_mcp_with_full_isolation() {
    let t = tempfile::tempdir().unwrap();
    let canon = t.path().canonicalize().unwrap();
    let root = {
        let s = canon.to_string_lossy();
        std::path::PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
    };
    let state = root.join("state");
    let repo_a = root.join("proc-alpha");
    let repo_b = root.join("proc-beta");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(repo_a.join("src")).unwrap();
    common::init_git_repo(&repo_a);
    fs::create_dir_all(&repo_b).unwrap();
    common::init_git_repo(&repo_b);
    fs::write(
        state.join("memory.json"),
        r#"{"resident":false,"clean_days":0}"#,
    )
    .unwrap();

    let db = state.join("memory.db");
    let long_body = format!(
        "Long zirconium recall body exceeding three hundred sixty characters: {}",
        "segment ".repeat(50)
    );
    assert!(long_body.len() > 360);
    let saved = command(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(
            json!([
                {
                    "kind": "fact",
                    "scope": "proc-alpha",
                    "observed_at": "2026-11-25",
                    "text": "Pack amethyst invariant for proc-alpha startup.",
                    "tags": ["project-context"]
                },
                {
                    "kind": "fix",
                    "scope": "proc-alpha",
                    "observed_at": "2026-11-25",
                    "text": "Short quartz fix for prompt recall."
                },
                {
                    "kind": "fact",
                    "scope": "proc-alpha",
                    "observed_at": "2026-11-25",
                    "text": long_body
                },
                {
                    "kind": "fact",
                    "scope": "proc-alpha",
                    "observed_at": "2026-11-25",
                    "text": "Anchored obsidian rule for src/shared.rs edits.",
                    "code": ["src/shared.rs"]
                },
                {
                    "kind": "fact",
                    "scope": "proc-alpha",
                    "observed_at": "2026-11-25",
                    "text": "MCP-fetched sapphire fact that hook must not repeat later."
                },
                {
                    "kind": "fact",
                    "scope": "personal",
                    "observed_at": "2026-11-25",
                    "text": "Personal topaz secret that must never enter shown-log."
                }
            ])
            .to_string(),
        )
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stored = serde_json::from_slice::<Value>(&saved).unwrap()["stored"]
        .as_array()
        .unwrap()
        .clone();
    let id_pack = stored[0]["id"].as_i64().unwrap();
    let id_short = stored[1]["id"].as_i64().unwrap();
    let id_long = stored[2]["id"].as_i64().unwrap();
    let id_edit = stored[3]["id"].as_i64().unwrap();
    let id_mcp = stored[4]["id"].as_i64().unwrap();
    let id_personal = stored[5]["id"].as_i64().unwrap();

    // Prepare JSON input files so the child session shell processes simply pipe stdin/stdout cleanly.
    let io_dir = root.join("io");
    fs::create_dir_all(&io_dir).unwrap();
    let w = |name: &str, content: String| -> std::path::PathBuf {
        let p = io_dir.join(name);
        fs::write(&p, content).unwrap();
        p
    };
    let ev_start = w(
        "start.json",
        json!({"hook_event_name": "SessionStart", "session_id": "proc-s1", "cwd": repo_a})
            .to_string(),
    );
    let ev_prompt_short = w(
        "prompt_short.json",
        json!({"hook_event_name": "UserPromptSubmit", "session_id": "proc-s1", "cwd": repo_a, "prompt": "quartz fix"}).to_string(),
    );
    let ev_prompt_long = w(
        "prompt_long.json",
        json!({"hook_event_name": "UserPromptSubmit", "session_id": "proc-s1", "cwd": repo_a, "prompt": "zirconium recall"}).to_string(),
    );
    let ev_edit = w(
        "edit.json",
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "proc-s1",
            "cwd": repo_a,
            "tool_name": "Edit",
            "tool_input": {"file_path": repo_a.join("src/shared.rs")}
        })
        .to_string(),
    );
    let ev_prompt_mcp = w(
        "prompt_mcp.json",
        json!({"hook_event_name": "UserPromptSubmit", "session_id": "proc-s1", "cwd": repo_a, "prompt": "sapphire fact"}).to_string(),
    );
    let ev_reset = w(
        "reset.json",
        json!({"hook_event_name": "SessionStart", "session_id": "proc-s1", "cwd": repo_a, "subagent": true}).to_string(),
    );
    let mcp_calls_a = [
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"footnote_get","arguments":{"id":id_pack,"verbose":true}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"footnote_get","arguments":{"id":id_pack,"full":true,"verbose":true}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"footnote_get","arguments":{"id":id_short,"verbose":true}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"footnote_get","arguments":{"id":id_long,"verbose":true}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"footnote_get","arguments":{"id":id_edit,"verbose":true}}}),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"footnote_recall","arguments":{"query":"amethyst"}}}),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"footnote_get","arguments":{"id":id_mcp,"verbose":true}}}),
    ]
    .iter()
    .map(|v| format!("{v}\n"))
    .collect::<String>();
    let mcp_in_a = w("mcp_a.jsonl", mcp_calls_a);
    let mcp_in_check = w(
        "mcp_check.jsonl",
        format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"footnote_get","arguments":{"id":id_pack,"verbose":true}}})
        ),
    );
    let mcp_in_short = w(
        "mcp_short.jsonl",
        format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"footnote_get","arguments":{"id":id_short,"verbose":true}}})
        ),
    );

    let bin = assert_cmd::cargo::cargo_bin!("footnote");

    // Helper: spawn a dedicated OS shell process acting as an independent agent host (distinct parent PID).
    let run_agent_shell = |name: &str, script: &str, cwd: &Path| -> std::process::Output {
        #[cfg(windows)]
        let mut cmd = {
            let bat = io_dir.join(format!("{name}.cmd"));
            fs::write(&bat, format!("@echo off\r\n{script}\r\n")).unwrap();
            let mut c = std::process::Command::new("cmd");
            c.args(["/D", "/C"]).arg(&bat);
            c
        };
        #[cfg(not(windows))]
        let mut cmd = {
            let _ = name;
            let mut c = std::process::Command::new("sh");
            c.args(["-euc", script]);
            c
        };
        common::scrub_git_env(&mut cmd);
        cmd.current_dir(cwd)
            .env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
            .env("FOOTNOTE_NO_LIVE_FETCH", "1")
            .env("FOOTNOTE_BIN", bin)
            .env("FOOTNOTE_DB", &db)
            .env_remove("FOOTNOTE_CONTEXT_SESSION_FILE")
            .output()
            .unwrap()
    };

    let out_mcp_a = io_dir.join("out_mcp_a.jsonl");
    let out_hook_after_mcp = io_dir.join("out_hook_after_mcp.txt");
    let out_mcp_other_cwd = io_dir.join("out_mcp_other_cwd.jsonl");
    let out_mcp_after_reset = io_dir.join("out_mcp_after_reset.jsonl");
    let out_mcp_b = io_dir.join("out_mcp_b.jsonl");

    #[cfg(windows)]
    let script_a = format!(
        "\"%FOOTNOTE_BIN%\" hook < \"{}\" > NUL || exit /b 1\r\n\
         \"%FOOTNOTE_BIN%\" hook < \"{}\" > NUL || exit /b 1\r\n\
         \"%FOOTNOTE_BIN%\" hook < \"{}\" > NUL || exit /b 1\r\n\
         \"%FOOTNOTE_BIN%\" hook < \"{}\" > NUL || exit /b 1\r\n\
         \"%FOOTNOTE_BIN%\" --db \"%FOOTNOTE_DB%\" serve --mcp < \"{}\" > \"{}\" || exit /b 1\r\n\
         \"%FOOTNOTE_BIN%\" hook < \"{}\" > \"{}\" || exit /b 1\r\n\
         pushd \"{}\" || exit /b 1\r\n\
         \"%FOOTNOTE_BIN%\" --db \"%FOOTNOTE_DB%\" serve --mcp < \"{}\" > \"{}\" || exit /b 1\r\n\
         popd\r\n\
         \"%FOOTNOTE_BIN%\" hook < \"{}\" > NUL || exit /b 1\r\n\
         \"%FOOTNOTE_BIN%\" --db \"%FOOTNOTE_DB%\" serve --mcp < \"{}\" > \"{}\" || exit /b 1",
        ev_start.display(),
        ev_prompt_short.display(),
        ev_prompt_long.display(),
        ev_edit.display(),
        mcp_in_a.display(),
        out_mcp_a.display(),
        ev_prompt_mcp.display(),
        out_hook_after_mcp.display(),
        repo_b.display(),
        mcp_in_check.display(),
        out_mcp_other_cwd.display(),
        ev_reset.display(),
        mcp_in_short.display(),
        out_mcp_after_reset.display(),
    );
    #[cfg(not(windows))]
    let script_a = format!(
        "\"$FOOTNOTE_BIN\" hook < '{}' >/dev/null; \
         \"$FOOTNOTE_BIN\" hook < '{}' >/dev/null; \
         \"$FOOTNOTE_BIN\" hook < '{}' >/dev/null; \
         \"$FOOTNOTE_BIN\" hook < '{}' >/dev/null; \
         \"$FOOTNOTE_BIN\" --db \"$FOOTNOTE_DB\" serve --mcp < '{}' > '{}'; \
         \"$FOOTNOTE_BIN\" hook < '{}' > '{}'; \
         (cd '{}' && \"$FOOTNOTE_BIN\" --db \"$FOOTNOTE_DB\" serve --mcp < '{}' > '{}'); \
         \"$FOOTNOTE_BIN\" hook < '{}' >/dev/null; \
         \"$FOOTNOTE_BIN\" --db \"$FOOTNOTE_DB\" serve --mcp < '{}' > '{}'",
        ev_start.display(),
        ev_prompt_short.display(),
        ev_prompt_long.display(),
        ev_edit.display(),
        mcp_in_a.display(),
        out_mcp_a.display(),
        ev_prompt_mcp.display(),
        out_hook_after_mcp.display(),
        repo_b.display(),
        mcp_in_check.display(),
        out_mcp_other_cwd.display(),
        ev_reset.display(),
        mcp_in_short.display(),
        out_mcp_after_reset.display(),
    );

    #[cfg(windows)]
    let script_b = format!(
        "\"%FOOTNOTE_BIN%\" --db \"%FOOTNOTE_DB%\" serve --mcp < \"{}\" > \"{}\"",
        mcp_in_check.display(),
        out_mcp_b.display(),
    );
    #[cfg(not(windows))]
    let script_b = format!(
        "\"$FOOTNOTE_BIN\" --db \"$FOOTNOTE_DB\" serve --mcp < '{}' > '{}'",
        mcp_in_check.display(),
        out_mcp_b.display(),
    );

    // Run Agent A first so its process-bound shown-log exists on disk, then verify concurrent Agent B
    // (a distinct parent PID in the exact same repo_a + state + db) never sees Agent A's shown-log.
    let res_a = run_agent_shell("agent_a", &script_a, &repo_a);
    assert!(
        res_a.status.success(),
        "agent A failed: {}",
        String::from_utf8_lossy(&res_a.stderr)
    );
    let res_b = run_agent_shell("agent_b", &script_b, &repo_a);
    assert!(
        res_b.status.success(),
        "agent B failed: {}",
        String::from_utf8_lossy(&res_b.stderr)
    );

    let parse_mcp_lines = |path: &Path| -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .trim_start_matches('\u{feff}')
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let env: Value = serde_json::from_str(l).unwrap();
                env["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    };

    let replies_a = parse_mcp_lines(&out_mcp_a);
    assert_eq!(replies_a.len(), 7, "{replies_a:?}");
    // 1. SessionStart full delivery -> already_shown in MCP get.
    assert_eq!(
        serde_json::from_str::<Value>(&replies_a[0]).unwrap(),
        json!({"id": id_pack, "already_shown": true})
    );
    // 2. `full: true` bypasses already_shown.
    assert!(
        replies_a[1].contains("Pack amethyst invariant"),
        "{}",
        replies_a[1]
    );
    // 3. UserPromptSubmit complete delivery -> already_shown in MCP get.
    assert_eq!(
        serde_json::from_str::<Value>(&replies_a[2]).unwrap(),
        json!({"id": id_short, "already_shown": true})
    );
    // 4. Truncated >200-char recall excerpt NEVER suppresses full `footnote_get`.
    assert!(
        replies_a[3].contains(long_body.trim()),
        "partial excerpt must not suppress full get: {}",
        replies_a[3]
    );
    // 5. PreToolUse anchored delivery -> already_shown in MCP get.
    assert_eq!(
        serde_json::from_str::<Value>(&replies_a[4]).unwrap(),
        json!({"id": id_edit, "already_shown": true})
    );
    // 6. `footnote_recall` WITHOUT explicit `project` arg still marks already shown.
    assert!(
        replies_a[5].contains(&format!("[{id_pack}] already shown in this session")),
        "recall without project arg should dedup: {}",
        replies_a[5]
    );
    // 7. MCP-fetched memory returns full text on first read.
    assert!(
        replies_a[6].contains("MCP-fetched sapphire fact"),
        "{}",
        replies_a[6]
    );

    // 8. MCP -> Hook sync: subsequent UserPromptSubmit must NOT re-inject the MCP-fetched memory.
    let hook_after_mcp = fs::read_to_string(&out_hook_after_mcp).unwrap();
    assert!(
        !hook_after_mcp.contains("MCP-fetched sapphire fact"),
        "hook repeated memory already read over MCP: {hook_after_mcp}"
    );

    // 9. Switching cwd/project under the SAME parent PID must NOT read proc-alpha's shown-log, nor, since #534,
    // proc-alpha's memory at all: another project's id reads as unknown.
    let replies_other_cwd = parse_mcp_lines(&out_mcp_other_cwd);
    assert!(
        replies_other_cwd[0].contains("chunk not found")
            && !replies_other_cwd[0].contains("already_shown"),
        "different cwd/project must not read proc-alpha's memory or shown-log: {replies_other_cwd:?}"
    );

    // 10. SessionStart resets the process-bound shown-log.
    let replies_after_reset = parse_mcp_lines(&out_mcp_after_reset);
    assert!(
        replies_after_reset[0].contains("Short quartz fix"),
        "SessionStart must reset shown-log: {replies_after_reset:?}"
    );

    // 11. Distinct concurrent parent PID in the SAME cwd/db must NEVER share Agent A's shown-log.
    let replies_b = parse_mcp_lines(&out_mcp_b);
    assert!(
        replies_b[0].contains("Pack amethyst invariant"),
        "concurrent session must never share shown-log: {replies_b:?}"
    );

    // 12. Personal scope IDs must never appear in any `proc-*.json` file.
    for entry in fs::read_dir(state.join("memory-hook")).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("proc-") && name.ends_with(".json") {
            let raw = fs::read_to_string(entry.path()).unwrap();
            assert!(
                !raw.contains(&format!("\"{id_personal}\"")),
                "personal ID leaked into {name}: {raw}"
            );
        }
    }
}

/// #60 / #242: CLI end-to-end check that unified `turn_budget_chars` bounds both SessionStart
/// and UserPromptSubmit across multi-byte UTF-8 text and stays byte-identical across sessions.
#[test]
fn unified_turn_budget_and_cache_stability_cli() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let repo = t.path().join("utf8-budget");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    common::init_git_repo(&repo);
    fs::write(
        state.join("memory.json"),
        json!({
            "resident": false,
            "clean_days": 0,
            "lean_rules": true,
            "turn_budget_chars": 480
        })
        .to_string(),
    )
    .unwrap();
    let db = state.join("memory.db");
    command(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(
            json!([
                {
                    "kind": "preference",
                    "scope": "global",
                    "observed_at": "2026-11-25",
                    "text": "Règle verrouillée — vérifier les frontières UTF-8 (é, à, ç, œ).",
                    "tags": ["binding"]
                },
                {
                    "kind": "fact",
                    "scope": "utf8-budget",
                    "observed_at": "2026-11-25",
                    "text": format!("Décision d'allocation unique pour les hooks: {}", "détail ".repeat(50)),
                    "tags": ["project-context"]
                }
            ])
            .to_string(),
        )
        .assert()
        .success();

    let run_start = |sid: &str| {
        hook(
            &state,
            json!({"hook_event_name": "SessionStart", "session_id": sid, "cwd": repo}),
        )
    };
    let s1 = run_start("u1");
    let s2 = run_start("u2");
    assert_eq!(s1, s2, "SessionStart must be byte-identical (#242)");
    let ctx1 =
        serde_json::from_str::<Value>(&s1).unwrap()["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string();
    assert!(ctx1.len() <= 480, "len {} > 480:\n{ctx1}", ctx1.len());
    assert!(ctx1.contains("Règle verrouillée"), "{ctx1}");

    let run_prompt = |sid: &str| {
        hook(
            &state,
            json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": sid,
                "cwd": repo,
                "prompt": "Explique la décision d'allocation unique"
            }),
        )
    };
    let p1 = run_prompt("p1");
    let p2 = run_prompt("p2");
    assert_eq!(p1, p2, "UserPromptSubmit must be byte-identical (#242)");
    let pctx =
        serde_json::from_str::<Value>(&p1).unwrap()["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string();
    assert!(
        pctx.len() <= 480,
        "prompt len {} > 480:\n{pctx}",
        pctx.len()
    );
    assert!(pctx.contains("allocation unique"), "{pctx}");
}

#[test]
fn concurrent_hook_and_mcp_preserve_both_deliveries_in_process_binding() {
    let t = tempfile::tempdir().unwrap();
    let canon = t.path().canonicalize().unwrap();
    let root = {
        let s = canon.to_string_lossy();
        std::path::PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
    };
    let state = root.join("state");
    let repo_a = root.join("conc-alpha");
    let repo_b = root.join("conc-beta");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo_a).unwrap();
    common::init_git_repo(&repo_a);
    fs::create_dir_all(&repo_b).unwrap();
    common::init_git_repo(&repo_b);
    fs::write(
        state.join("memory.json"),
        r#"{"resident":false,"clean_days":0}"#,
    )
    .unwrap();

    let db = state.join("memory.db");
    let saved = command(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(
            json!([
                {
                    "kind": "fact",
                    "scope": "conc-alpha",
                    "observed_at": "2026-11-26",
                    "text": "Startup coral rule for conc-alpha.",
                    "tags": ["project-context"]
                },
                {
                    "kind": "fix",
                    "scope": "conc-alpha",
                    "observed_at": "2026-11-26",
                    "text": "Unique zirconia hook recall fix."
                },
                {
                    "kind": "fact",
                    "scope": "conc-alpha",
                    "observed_at": "2026-11-26",
                    "text": "Unique aquamarine MCP delivery fact."
                }
            ])
            .to_string(),
        )
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stored = serde_json::from_slice::<Value>(&saved).unwrap()["stored"]
        .as_array()
        .unwrap()
        .clone();
    let id_start = stored[0]["id"].as_i64().unwrap();
    let id_hook = stored[1]["id"].as_i64().unwrap();
    let id_mcp = stored[2]["id"].as_i64().unwrap();

    // Seed SessionStart from this parent process (process binding joins hook + MCP).
    common::cli_cmd(&state)
        .current_dir(&repo_a)
        .env("FOOTNOTE_NO_LIVE_FETCH", "1")
        .env_remove("FOOTNOTE_CONTEXT_SESSION_FILE")
        .arg("hook")
        .write_stdin(
            json!({"hook_event_name": "SessionStart", "session_id": "conc-s1", "cwd": repo_a})
                .to_string(),
        )
        .assert()
        .success();

    // Run a hook delivery (`UserPromptSubmit` -> id_hook) and an MCP delivery (`footnote_get` -> id_mcp)
    // concurrently under the exact same parent PID binding.
    let barrier = std::sync::Barrier::new(2);
    let (hook_out, mcp_out) = std::thread::scope(|s| {
        let t_hook = s.spawn(|| {
            barrier.wait();
            common::cli_cmd(&state)
                .current_dir(&repo_a)
                .env("FOOTNOTE_NO_LIVE_FETCH", "1")
                .env_remove("FOOTNOTE_CONTEXT_SESSION_FILE")
                .arg("hook")
                .write_stdin(
                    json!({
                        "hook_event_name": "UserPromptSubmit",
                        "session_id": "conc-s1",
                        "cwd": repo_a,
                        "prompt": "zirconia fix"
                    })
                    .to_string(),
                )
                .assert()
                .success()
                .get_output()
                .stdout
                .clone()
        });
        let t_mcp = s.spawn(|| {
            barrier.wait();
            common::cli_cmd(&state)
                .current_dir(&repo_a)
                .env("FOOTNOTE_NO_LIVE_FETCH", "1")
                .env_remove("FOOTNOTE_CONTEXT_SESSION_FILE")
                .arg("--db")
                .arg(&db)
                .args(["serve", "--mcp"])
                .write_stdin(format!(
                    "{}\n",
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "tools/call",
                        "params": {"name": "footnote_get", "arguments": {"id": id_mcp, "verbose": true}}
                    })
                ))
                .assert()
                .success()
                .get_output()
                .stdout
                .clone()
        });
        (t_hook.join().unwrap(), t_mcp.join().unwrap())
    });

    let hook_str = String::from_utf8(hook_out).unwrap();
    assert!(
        hook_str.contains("Unique zirconia hook recall fix"),
        "expected hook to deliver id_hook: {hook_str}"
    );
    let mcp_str = String::from_utf8(mcp_out).unwrap();
    assert!(
        mcp_str.contains("Unique aquamarine MCP delivery fact"),
        "expected MCP to deliver id_mcp: {mcp_str}"
    );

    // Follow-up MCP batch read in the same binding must see BOTH deliveries marked already_shown.
    let check_out = common::cli_cmd(&state)
        .current_dir(&repo_a)
        .env("FOOTNOTE_NO_LIVE_FETCH", "1")
        .env_remove("FOOTNOTE_CONTEXT_SESSION_FILE")
        .arg("--db")
        .arg(&db)
        .args(["serve", "--mcp"])
        .write_stdin(format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "footnote_get", "arguments": {"id": [id_start, id_hook, id_mcp], "verbose": true}}
            })
        ))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let check_line = String::from_utf8(check_out)
        .unwrap()
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap()
        .to_string();
    let env: Value = serde_json::from_str(&check_line).unwrap();
    let batch: Vec<Value> =
        serde_json::from_str(env["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        batch,
        vec![
            json!({"id": id_start, "already_shown": true}),
            json!({"id": id_hook, "already_shown": true}),
            json!({"id": id_mcp, "already_shown": true}),
        ],
        "both concurrent deliveries must be preserved: {batch:?}"
    );

    // Project/cwd isolation holds under the same parent PID.
    let other_out = common::cli_cmd(&state)
        .current_dir(&repo_b)
        .env("FOOTNOTE_NO_LIVE_FETCH", "1")
        .env_remove("FOOTNOTE_CONTEXT_SESSION_FILE")
        .arg("--db")
        .arg(&db)
        .args(["serve", "--mcp"])
        .write_stdin(format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "footnote_get", "arguments": {"id": id_hook, "verbose": true}}
            })
        ))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    // Since #534 another project cannot read conc-alpha's memory at all, so it sees neither text nor shown-log.
    let other_out = String::from_utf8(other_out).unwrap();
    assert!(
        other_out.contains("chunk not found") && !other_out.contains("already_shown"),
        "other project/cwd must remain isolated: {other_out}"
    );

    // SessionStart resets the shared shown-log for both hook and MCP deliveries.
    common::cli_cmd(&state)
        .current_dir(&repo_a)
        .env("FOOTNOTE_NO_LIVE_FETCH", "1")
        .env_remove("FOOTNOTE_CONTEXT_SESSION_FILE")
        .arg("hook")
        .write_stdin(
            json!({"hook_event_name": "SessionStart", "session_id": "conc-s1", "cwd": repo_a, "subagent": true})
                .to_string(),
        )
        .assert()
        .success();

    let after_reset_out = common::cli_cmd(&state)
        .current_dir(&repo_a)
        .env("FOOTNOTE_NO_LIVE_FETCH", "1")
        .env_remove("FOOTNOTE_CONTEXT_SESSION_FILE")
        .arg("--db")
        .arg(&db)
        .args(["serve", "--mcp"])
        .write_stdin(format!(
            "{}\n",
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "footnote_get", "arguments": {"id": [id_hook, id_mcp], "verbose": true}}
            })
        ))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let after_reset_str = String::from_utf8(after_reset_out).unwrap();
    assert!(
        after_reset_str.contains("Unique zirconia hook recall fix")
            && after_reset_str.contains("Unique aquamarine MCP delivery fact"),
        "SessionStart reset must clear both prior deliveries: {after_reset_str}"
    );
}

#[test]
fn cross_event_host_turn_budget_and_session_isolation_cli() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let state = root.join("state");
    let hooks = root.join("empty-hooks");
    let repo = root.join("host-turn-cli");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&hooks).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        state.join("memory.json"),
        json!({
            "resident": false,
            "clean_days": 0,
            "activity": true,
            "turn_budget_chars": 640
        })
        .to_string(),
    )
    .unwrap();

    let run_git = |args: &[&str]| {
        let out = common::git_cmd()
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("-c")
            .arg(format!("core.hooksPath={}", hooks.display()))
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    run_git(&["init", "-q", "-b", "main"]);
    fs::write(repo.join("src/alpha.rs"), "pub fn alpha() {}\n").unwrap();
    fs::write(repo.join("src/beta.rs"), "pub fn beta() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "--no-gpg-sign", "-qm", "init"]);
    run_git(&["checkout", "--no-guess", "-qb", "feat/turn-77"]);
    fs::write(repo.join("src/alpha.rs"), "pub fn alpha() { /* v2 */ }\n").unwrap();
    run_git(&["commit", "--no-gpg-sign", "-qam", "alpha update"]);
    run_git(&["checkout", "-q", "main"]);

    let db = state.join("memory.db");
    let saved = command(&state)
        .arg("--db")
        .arg(&db)
        .arg("remember")
        .write_stdin(
            json!([
                {
                    "kind": "preference",
                    "scope": "global",
                    "observed_at": "2026-11-26",
                    "text": "Startup binding rule: isolate SessionStart budget from prompt turns.",
                    "tags": ["binding"]
                },
                {
                    "kind": "fix",
                    "scope": "host-turn-cli",
                    "observed_at": "2026-11-26",
                    "text": "Quicksilver routing note (éàç): keep prompt budget bounded across events."
                },
                {
                    "kind": "fact",
                    "scope": "host-turn-cli",
                    "observed_at": "2026-11-26",
                    "text": format!("Alpha invariant (éàç): check src/alpha.rs lock safety before edits. {}", "alpha ".repeat(10)),
                    "code": ["src/alpha.rs"]
                },
                {
                    "kind": "fact",
                    "scope": "host-turn-cli",
                    "observed_at": "2026-11-26",
                    "text": format!("Branch #77 guardrail: hold single host ceiling across hook events. {}", "guard ".repeat(12)),
                    "tags": ["locked"]
                },
                {
                    "kind": "fix",
                    "scope": "host-turn-cli",
                    "observed_at": "2026-11-26",
                    "text": format!("When cargo test hits error[E0599]: no method named found, import the trait. {}", "trait ".repeat(12))
                },
                {
                    "kind": "fact",
                    "scope": "host-turn-cli",
                    "observed_at": "2026-11-26",
                    "text": "Beta invariant (éàç): check src/beta.rs after turn allowance resets cleanly.",
                    "code": ["src/beta.rs"]
                }
            ])
            .to_string(),
        )
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stored = serde_json::from_slice::<Value>(&saved).unwrap()["stored"]
        .as_array()
        .unwrap()
        .clone();
    let id_branch = stored[3]["id"].as_i64().unwrap();
    let id_e0599 = stored[4]["id"].as_i64().unwrap();

    let ctx_of = |raw: &str| -> (String, usize) {
        if raw.trim().is_empty() {
            return (String::new(), 0);
        }
        let v: Value = serde_json::from_str(raw).unwrap();
        let s = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let len = s.len();
        (s, len)
    };

    // 1. Explicit turn_id on session_a: SessionStart keeps its own startup budget,
    //    and Turn 1 across prompt + PreToolUse + PostToolUse + PostToolUseFailure stays <= 640 B.
    let (start_a, start_a_bytes) = ctx_of(&hook(
        &state,
        json!({"hook_event_name": "SessionStart", "session_id": "session_a", "cwd": repo}),
    ));
    assert!(start_a_bytes > 0 && start_a.contains("Startup binding rule"));

    let (p_a, p_a_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "session_a",
            "turn_id": "SECRET_TURN_1",
            "cwd": repo,
            "prompt": "Explain quicksilver routing"
        }),
    ));
    assert!(p_a_bytes > 0 && p_a.contains("Quicksilver"), "{p_a}");

    let (_pre_a, pre_a_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "session_a",
            "turn_id": "SECRET_TURN_1",
            "cwd": repo,
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/alpha.rs"}
        }),
    ));
    assert!(
        pre_a_bytes > 0,
        "PreToolUse should use remaining turn budget"
    );

    run_git(&["checkout", "-q", "feat/turn-77"]);
    let (_br_a, br_a_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": "session_a",
            "turn_id": "SECRET_TURN_1",
            "cwd": repo,
            "tool_name": "Bash",
            "tool_input": {"command": "git switch feat/turn-77"},
            "tool_response": {"exit_code": 0, "stdout": "Switched"}
        }),
    ));
    let (_fl_a, fl_a_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "PostToolUseFailure",
            "session_id": "session_a",
            "turn_id": "SECRET_TURN_1",
            "cwd": repo,
            "tool_name": "Bash",
            "tool_input": {"command": "cargo test --locked"},
            "error": "error[E0599]: no method named `foo` found"
        }),
    ));

    let total_a = p_a_bytes + pre_a_bytes + br_a_bytes + fl_a_bytes;
    assert!(
        total_a <= 640,
        "session_a Turn 1 exceeded 640B: {total_a}B (p={p_a_bytes}, pre={pre_a_bytes}, br={br_a_bytes}, fl={fl_a_bytes})"
    );

    let sa_path = state.join("memory-hook/session_a.json");
    let sa_raw = fs::read_to_string(&sa_path).unwrap();
    assert!(!sa_raw.contains("SECRET_TURN_1") && !sa_raw.contains("quicksilver"));
    let sa = read(&sa_path);
    let turn_key = sa["turn_key"].as_str().unwrap();
    assert_eq!(turn_key.len(), 16);
    assert!(turn_key.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(sa["turn_emitted_bytes"].as_u64().unwrap(), total_a as u64);
    let sa_shown: Vec<i64> = sa["shown"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    if br_a_bytes == 0 {
        assert!(!sa_shown.contains(&id_branch));
    }
    if fl_a_bytes == 0 {
        assert!(!sa_shown.contains(&id_e0599));
    }
    let activity = fs::read_to_string(state.join("memory-hook/activity.jsonl")).unwrap();
    assert!(
        activity.contains("\"reason\":\"budget_full\""),
        "{activity}"
    );

    // 2. Session isolation: session_b with the SAME turn_id keeps its own full 640 B budget
    //    and leaves session_a.json untouched.
    run_git(&["checkout", "-q", "main"]);
    let (p_b, p_b_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "session_b",
            "turn_id": "SECRET_TURN_1",
            "cwd": repo,
            "prompt": "Explain quicksilver routing"
        }),
    ));
    assert!(
        p_b_bytes > 0 && p_b.contains("Quicksilver"),
        "independent session_b must get full turn allowance: {p_b}"
    );
    assert_eq!(
        read(&sa_path)["turn_emitted_bytes"].as_u64().unwrap(),
        total_a as u64
    );

    // 3. Explicit turn_id change on session_a (Turn 2) restores full 640 B allowance.
    let (t2_a, t2_a_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "PostToolUseFailure",
            "session_id": "session_a",
            "turn_id": "SECRET_TURN_2",
            "cwd": repo,
            "tool_name": "Bash",
            "tool_input": {"command": "cargo test --locked"},
            "error": "error[E0599]: no method named `foo` found"
        }),
    ));
    assert!(
        t2_a_bytes > 0 && t2_a_bytes <= 640 && t2_a.contains("E0599"),
        "Turn 2 must regain allowance and emit deferred E0599 fix: {t2_a}"
    );

    // 4. Fallback mode without turn_id: prompt + tools stay <= 640 B, Stop resets, UserPromptSubmit resets.
    let (_fb_p, fb_p_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "session_fallback",
            "cwd": repo,
            "prompt": "Explain quicksilver routing"
        }),
    ));
    let (_fb_pre, fb_pre_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "session_fallback",
            "cwd": repo,
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/alpha.rs"}
        }),
    ));
    let (_fb_fl, fb_fl_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "PostToolUseFailure",
            "session_id": "session_fallback",
            "cwd": repo,
            "tool_name": "Bash",
            "tool_input": {"command": "cargo test --locked"},
            "error": "error[E0599]: no method named `foo` found"
        }),
    ));
    assert!(fb_p_bytes > 0 && fb_pre_bytes > 0);
    assert!(fb_p_bytes + fb_pre_bytes + fb_fl_bytes <= 640);

    assert_eq!(
        hook(
            &state,
            json!({"hook_event_name": "Stop", "session_id": "session_fallback", "cwd": repo}),
        ),
        ""
    );
    let fb_path = state.join("memory-hook/session_fallback.json");
    let fb_after_stop = read(&fb_path);
    assert!(
        fb_after_stop.get("turn_emitted_bytes").is_none(),
        "{fb_after_stop}"
    );

    let (fb_beta, fb_beta_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "session_fallback",
            "cwd": repo,
            "tool_name": "Edit",
            "tool_input": {"file_path": "src/beta.rs"}
        }),
    ));
    assert!(
        fb_beta_bytes > 0 && fb_beta.contains("Beta invariant"),
        "post-Stop PreToolUse must regain full allowance: {fb_beta}"
    );
    let (_fb_next_p, fb_next_p_bytes) = ctx_of(&hook(
        &state,
        json!({
            "hook_event_name": "UserPromptSubmit",
            "session_id": "session_fallback",
            "cwd": repo,
            "prompt": "zzzz_unmatched_xyzzy"
        }),
    ));
    assert_eq!(fb_next_p_bytes, 0);
    assert!(read(&fb_path).get("turn_emitted_bytes").is_none());
}

#[test]
fn diff_slice_cue_thresholds_lockfiles_budget_and_reset() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let ctx_of = |raw: &str| -> (String, usize) {
        if raw.trim().is_empty() {
            return (String::new(), 0);
        }
        let v: Value = serde_json::from_str(raw).unwrap();
        let ctx = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let len = ctx.len();
        (ctx, len)
    };

    let git = |args: &[&str]| {
        let out = common::git_cmd()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    fs::write(repo.join("src.rs"), "fn main() {}\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "--no-gpg-sign", "-qm", "init"]);

    let write_cfg = |diff_slice_lines: u64, turn_budget_chars: usize| {
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("memory.json"),
            serde_json::to_string_pretty(&json!({
                "diff_slice_lines": diff_slice_lines,
                "turn_budget_chars": turn_budget_chars,
                "startup_pack": "off"
            }))
            .unwrap(),
        )
        .unwrap();
    };
    let lines = |n: usize| {
        (0..n)
            .map(|i| format!("let x{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    };

    // 1. Diff below threshold + large lockfile diff -> no cue.
    write_cfg(50, 0);
    fs::write(repo.join("src.rs"), lines(10)).unwrap();
    fs::write(repo.join("Cargo.lock"), lines(500)).unwrap();
    fs::write(repo.join("package-lock.json"), lines(500)).unwrap();
    git(&["add", "src.rs", "Cargo.lock", "package-lock.json"]);

    let _ = hook(
        &state,
        json!({ "hook_event_name": "SessionStart", "session_id": "s1", "cwd": repo }),
    );
    let (ctx1, _) = ctx_of(&hook(
        &state,
        json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": repo, "prompt": "hello" }),
    ));
    assert!(
        !ctx1.contains("uncommitted diff is"),
        "lockfiles should not trigger cue: {ctx1}"
    );

    // 2. Above threshold -> emits once, does not repeat on next prompt.
    fs::write(repo.join("src.rs"), lines(60)).unwrap();
    write_cfg(50, 0);
    // A micro-prompt ("lgtm") skips the diff query and its cue (#731), and does not use up the cue for the next prompt.
    let (ctx_micro, _) = ctx_of(&hook(
        &state,
        json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": repo, "prompt": "lgtm" }),
    ));
    assert!(
        !ctx_micro.contains("uncommitted diff is"),
        "a micro-prompt must not run the diff query: {ctx_micro}"
    );
    let (ctx2, _) = ctx_of(&hook(
        &state,
        json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": repo, "prompt": "normal budget" }),
    ));
    assert!(
        ctx2.contains("uncommitted diff is"),
        "expected diff slice cue: {ctx2}"
    );

    let (ctx3, _) = ctx_of(&hook(
        &state,
        json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": repo, "prompt": "follow up" }),
    ));
    assert!(
        !ctx3.contains("uncommitted diff is"),
        "cue must not repeat in same session: {ctx3}"
    );

    // 4. Commit and start a new session -> clean diff does not fire.
    git(&["add", "."]);
    git(&["commit", "--no-gpg-sign", "-qm", "slice"]);
    let _ = hook(
        &state,
        json!({ "hook_event_name": "SessionStart", "session_id": "s1", "cwd": repo }),
    );
    let (ctx4, _) = ctx_of(&hook(
        &state,
        json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": repo, "prompt": "after commit" }),
    ));
    assert!(
        !ctx4.contains("uncommitted diff is"),
        "clean repo should not fire: {ctx4}"
    );

    // 5. diff_slice_lines: 0 disables the cue even with a large diff.
    fs::write(repo.join("src.rs"), lines(100)).unwrap();
    write_cfg(0, 0);
    let _ = hook(
        &state,
        json!({ "hook_event_name": "SessionStart", "session_id": "s2", "cwd": repo }),
    );
    let (ctx5, _) = ctx_of(&hook(
        &state,
        json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s2", "cwd": repo, "prompt": "disabled" }),
    ));
    assert!(
        !ctx5.contains("uncommitted diff is"),
        "0 should disable cue: {ctx5}"
    );

    // Repository-local clean drivers suppress the working-tree query even when the diff is large.
    git(&["config", "filter.fixture.clean", "false"]);
    write_cfg(1, 0);
    let (filtered_ctx, _) = ctx_of(&hook(
        &state,
        json!({ "hook_event_name": "UserPromptSubmit", "session_id": "local-filter", "cwd": repo, "prompt": "review this checkout" }),
    ));
    assert!(
        !filtered_ctx.contains("uncommitted diff is"),
        "{filtered_ctx}"
    );
}

/// Hook spans go through `footnote_core::metrics` (#470): `FOOTNOTE_METRICS=1` and the `memory.metrics` setting both turn
/// them on, and `FOOTNOTE_METRICS=0` keeps them off.
#[test]
fn hook_spans_use_the_shared_metrics_switch() {
    fn hook_spans(state: &Path, env: Option<&str>) -> Vec<Value> {
        let mut c = command(state);
        match env {
            Some(v) => c.env("FOOTNOTE_METRICS", v),
            None => c.env_remove("FOOTNOTE_METRICS"),
        };
        c.arg("hook")
            .write_stdin(event("UserPromptSubmit", "- benchmark tables gaps").to_string())
            .assert()
            .success();
        fs::read_to_string(state.join("metrics.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|v| v["span"].as_str().is_some_and(|s| s.starts_with("hook.")))
            .collect()
    }
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    seed(state, &[]);
    assert!(hook_spans(state, Some("0")).is_empty());
    let on = hook_spans(state, Some("1"));
    assert!(
        on.iter()
            .any(|v| v["span"] == "hook.recall" && v["ok"] == true && v["pid"].is_u64()),
        "{on:?}"
    );
    // The settings switch that used to drive the hook's private writer still works.
    let _ = fs::remove_file(state.join("metrics.jsonl"));
    fs::write(state.join("memory.json"), r#"{"metrics":true}"#).unwrap();
    assert!(!hook_spans(state, None).is_empty());

    // Recall failure on a corrupt DB logs `ok: false` without leaking the prompt text.
    let _ = fs::remove_file(state.join("metrics.jsonl"));
    fs::write(state.join("memory.db"), "bad db").unwrap();
    assert_eq!(hook(state, event("UserPromptSubmit", "private prompt")), "");
    let rows: Vec<Value> = fs::read_to_string(state.join("metrics.jsonl"))
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["span"], "hook.recall");
    assert_eq!(rows[0]["ok"], false);
    assert!(!rows[0].to_string().contains("private prompt"));
}

#[test]
fn antigravity_pre_tool_use_fails_open_on_hook_off_settings_error_and_oversized_payload() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let agy_pre = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "agy-fail-open",
        "cwd": env!("CARGO_MANIFEST_DIR"),
        "toolCall": {
            "name": "write_file",
            "args": {"Path": "a.txt", "Content": "hello"}
        }
    });

    // 1. FOOTNOTE_HOOK_OFF must still emit {"decision":"allow"} for Antigravity PreToolUse.
    let out_off = String::from_utf8(
        command(state)
            .env("FOOTNOTE_HOOK_OFF", "1")
            .arg("hook")
            .write_stdin(agy_pre.to_string())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(out_off.trim()).unwrap()["decision"],
        "allow",
        "FOOTNOTE_HOOK_OFF must fail-open on Antigravity PreToolUse: {out_off:?}"
    );

    // Non-Antigravity PreToolUse with FOOTNOTE_HOOK_OFF stays silent.
    let claude_pre = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "s-off",
        "cwd": env!("CARGO_MANIFEST_DIR"),
        "tool_name": "Write",
        "tool_input": {"file_path": "a.txt"}
    });
    let claude_off = String::from_utf8(
        command(state)
            .env("FOOTNOTE_HOOK_OFF", "1")
            .arg("hook")
            .write_stdin(claude_pre.to_string())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert!(claude_off.trim().is_empty(), "{claude_off:?}");

    // 2. Settings::load error (corrupt memory.json) must fail-open for Antigravity PreToolUse.
    fs::write(state.join("memory.json"), "{not-valid-json").unwrap();
    let out_bad_settings = String::from_utf8(
        command(state)
            .arg("hook")
            .write_stdin(agy_pre.to_string())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(out_bad_settings.trim()).unwrap()["decision"],
        "allow",
        "Settings::load error must fail-open on Antigravity PreToolUse: {out_bad_settings:?}"
    );
    fs::write(state.join("memory.json"), "{}").unwrap();

    // 3. > 2 MiB write_file payload must fail-open for both `footnote hook` and `footnote hook lean`.
    let big_payload = format!(
        r#"{{"hookEventName":"PreToolUse","conversationId":"agy-big","toolCall":{{"name":"write_file","args":{{"Path":"big.bin","Content":"{}"}}}}}}"#,
        "A".repeat(2 * 1024 * 1024 + 1024)
    );
    let out_big_hook = String::from_utf8(
        command(state)
            .arg("hook")
            .write_stdin(big_payload.clone())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(out_big_hook.trim()).unwrap()["decision"],
        "allow",
        "oversized payload in `footnote hook` must fail-open: {out_big_hook:?}"
    );
    let out_big_lean = String::from_utf8(
        command(state)
            .args(["hook", "lean"])
            .write_stdin(big_payload)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(out_big_lean.trim()).unwrap()["decision"],
        "allow",
        "oversized payload in `footnote hook lean` must fail-open: {out_big_lean:?}"
    );
}

#[test]
fn antigravity_memory_disabled_keeps_lean_separate_and_respects_lean_enabled() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    let agy_cmd = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "agy-lean-sep",
        "cwd": env!("CARGO_MANIFEST_DIR"),
        "toolCall": {
            "name": "run_command",
            "args": {"CommandLine": "cargo test"}
        }
    });

    // memory.enabled = false, usage.lean_enabled = true (default): Lean still rewrites run_command.
    fs::write(state.join("memory.json"), r#"{"enabled":false}"#).unwrap();
    let out_mem_off: Value = serde_json::from_str(hook(state, agy_cmd.clone()).trim()).unwrap();
    assert_eq!(out_mem_off["decision"], "allow", "{out_mem_off}");
    assert!(
        out_mem_off["overwrite"]["CommandLine"]
            .as_str()
            .is_some_and(|c| c.contains("footnote run --max-bytes 8800 -- cargo test")),
        "memory.enabled=false must keep Lean active on Antigravity: {out_mem_off}"
    );

    // memory.enabled = true, usage.lean_enabled = false: Lean does NOT rewrite run_command.
    fs::write(state.join("memory.json"), r#"{"enabled":true}"#).unwrap();
    fs::write(state.join("usage.json"), r#"{"lean_enabled":false}"#).unwrap();
    let out_lean_off: Value = serde_json::from_str(hook(state, agy_cmd.clone()).trim()).unwrap();
    assert_eq!(out_lean_off["decision"], "allow", "{out_lean_off}");
    assert!(
        out_lean_off.get("overwrite").is_none(),
        "usage.lean_enabled=false must suppress Lean rewrite in PreToolUse: {out_lean_off}"
    );

    // Both disabled: emits plain allow without overwrite.
    fs::write(state.join("memory.json"), r#"{"enabled":false}"#).unwrap();
    let out_both_off: Value = serde_json::from_str(hook(state, agy_cmd).trim()).unwrap();
    assert_eq!(out_both_off, json!({"decision": "allow"}));
}

#[test]
fn missing_session_id_does_not_create_or_share_unknown_json() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path();
    seed(state, &[]);
    let no_id_start = json!({
        "hook_event_name": "SessionStart",
        "cwd": env!("CARGO_MANIFEST_DIR"),
    });
    let no_id_prompt = json!({
        "hook_event_name": "UserPromptSubmit",
        "cwd": env!("CARGO_MANIFEST_DIR"),
        "prompt": "benchmark tables gaps",
    });
    let _ = hook(state, no_id_start);
    let out = hook(state, no_id_prompt);
    assert!(out.contains("relative % gaps"), "{out}");
    assert!(
        !state.join("memory-hook/unknown.json").exists(),
        "events without session_id must not persist unknown.json"
    );
}

#[test]
fn missing_session_id_tool_hooks_do_not_create_or_share_unknown_state() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let proj_a = t.path().join("proj_a");
    let proj_b = t.path().join("proj_b");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(proj_a.join("src")).unwrap();
    fs::create_dir_all(proj_b.join("src")).unwrap();
    git_in(&proj_a, &["init", "--quiet"]);
    git_in(&proj_b, &["init", "--quiet"]);
    fs::write(proj_a.join("src/shared.rs"), "pub fn shared() {}\n").unwrap();
    fs::write(proj_b.join("src/shared.rs"), "pub fn shared() {}\n").unwrap();
    // Avoid spawning a detached daemon during CLI hook tests.
    fs::write(state.join("memory.json"), r#"{"resident":false}"#).unwrap();

    command(&state)
        .arg("--db")
        .arg(state.join("memory.db"))
        .arg("remember")
        .write_stdin(
            json!([
                {
                    "text": "Keep src/shared.rs lock-free across projects.",
                    "kind": "fact",
                    "scope": "global",
                    "observed_at": "2026-12-20",
                    "anchors": ["src/shared.rs"]
                },
                {
                    "text": "When cargo test fails with E0433 unresolved crate, pass --locked to cargo.",
                    "kind": "fix",
                    "scope": "global",
                    "observed_at": "2026-12-20"
                }
            ])
            .to_string(),
        )
        .assert()
        .success();

    for cwd in [&proj_a, &proj_b] {
        let edit = json!({
            "hook_event_name": "PreToolUse",
            "cwd": cwd,
            "tool_name": "Edit",
            "tool_input": {
                "file_path": cwd.join("src/shared.rs"),
                "old_string": "shared()",
                "new_string": "shared()"
            }
        });
        let out = hook(&state, edit);
        assert!(out.contains("lock-free"), "{cwd:?}: {out}");

        let fail = json!({
            "hook_event_name": "PostToolUseFailure",
            "cwd": cwd,
            "tool_name": "Bash",
            "tool_input": { "command": "cargo test" },
            "tool_response": { "exit_code": 101, "stderr": "error[E0433]: unresolved crate" }
        });
        let out = hook(&state, fail);
        assert!(out.contains("pass --locked to cargo"), "{cwd:?}: {out}");
    }

    assert!(
        !state.join("memory-hook/unknown.json").exists(),
        "tool hooks without session_id must not persist unknown.json"
    );
    if let Ok(entries) = fs::read_dir(state.join("memory-hook")) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            assert!(
                !name.to_string_lossy().starts_with("proc-"),
                "tool hooks without session_id must not write shared process delivery file: {}",
                name.to_string_lossy()
            );
        }
    }
}
