//! Long commands in Claude Code: a guessed `timeout` below the user's own default is dropped, and the second look at a
//! background task that is still running is answered instead of run.
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

/// What `footnote hook lean` answers to `event`, or `Null` when it lets the call through as sent.
fn hook(state: &Path, default_ms: Option<&str>, event: &Value) -> Value {
    run_hook(&["hook", "lean"], state, default_ms, event)
}

fn run_hook(args: &[&str], state: &Path, default_ms: Option<&str>, event: &Value) -> Value {
    let mut cmd = crate::common::cli_cmd(state);
    if let Some(ms) = default_ms {
        cmd.env("BASH_DEFAULT_TIMEOUT_MS", ms);
    }
    let out = cmd
        .args(args)
        .write_stdin(event.to_string())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    if out.stdout.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&out.stdout).unwrap()
}

fn bash_event(input: &Value) -> Value {
    json!({"hook_event_name": "PreToolUse", "session_id": "s", "tool_name": "Bash", "tool_input": input})
}

#[test]
fn a_timeout_below_the_users_default_is_dropped() {
    let state = TempDir::new().unwrap();
    let call = |command: &str| {
        let input = json!({"command": command, "description": "Validate", "timeout": 60_000});
        hook(state.path(), Some("1800000"), &bash_event(&input))
    };
    // A command Footnote does not wrap: only the timeout goes, and no decision is made for the user (#546).
    assert_eq!(
        call("bash validate.sh"),
        json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "updatedInput": {"command": "bash validate.sh", "description": "Validate"},
        }})
    );
    let out = call("cargo test");
    let input = &out["hookSpecificOutput"]["updatedInput"];
    assert!(
        input["command"]
            .as_str()
            .unwrap()
            .ends_with(" run -- cargo test"),
        "{out}"
    );
    assert_eq!(input["description"], "Validate");
    assert!(input.get("timeout").is_none(), "{out}");
}

#[test]
fn every_other_timeout_is_left_alone() {
    let state = TempDir::new().unwrap();
    let set = Some("1800000");
    for (default_ms, extra) in [
        // The user set no default, or one that cannot be read.
        (None, json!({"timeout": 60_000})),
        (Some(""), json!({"timeout": 60_000})),
        (Some("long"), json!({"timeout": 60_000})),
        // Not below the default.
        (set, json!({"timeout": 1_800_000})),
        (set, json!({"timeout": 3_600_000})),
        // In the background it is the limit that stops the command.
        (set, json!({"timeout": 60_000, "run_in_background": true})),
        // No number to compare.
        (set, json!({})),
        (set, json!({"timeout": null})),
        (set, json!({"timeout": "soon"})),
        (set, json!({"timeout": -5})),
    ] {
        let mut input = json!({"command": "bash validate.sh"});
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let out = hook(state.path(), default_ms, &bash_event(&input));
        assert_eq!(out, Value::Null, "{default_ms:?} {extra}");
    }

    let input = json!({"command": "bash validate.sh", "timeout": 60_000});
    let mut codex = bash_event(&input);
    codex["turn_id"] = json!("t");
    assert_eq!(hook(state.path(), set, &codex), Value::Null);
    let mut pwsh_raw = bash_event(&json!({"command": "Get-ChildItem", "timeout": 60_000}));
    pwsh_raw["tool_name"] = json!("PowerShell");
    assert_eq!(
        hook(state.path(), set, &pwsh_raw),
        Value::Null,
        "PowerShell"
    );
    let mut pwsh_wrapped = bash_event(&json!({"command": "cargo test", "timeout": 60_000}));
    pwsh_wrapped["tool_name"] = json!("PowerShell");
    let pwsh_out = hook(state.path(), set, &pwsh_wrapped);
    assert_eq!(
        pwsh_out["hookSpecificOutput"]["updatedInput"]["timeout"],
        json!(60_000),
        "PowerShell timeout preserved: {pwsh_out}"
    );
    let agy = json!({"hookEventName": "PreToolUse", "conversationId": "c", "toolCall": {"name": "run_command",
        "args": {"CommandLine": "bash validate.sh", "timeout": 60_000}}});
    assert_eq!(
        hook(state.path(), set, &agy),
        json!({"decision": "allow"}),
        "Antigravity"
    );
    let mut after = bash_event(&input);
    after["hook_event_name"] = json!("PostToolUse");
    assert_eq!(hook(state.path(), set, &after), Value::Null);
    fs::write(state.path().join("usage.json"), r#"{"lean_enabled":false}"#).unwrap();
    assert_eq!(hook(state.path(), set, &bash_event(&input)), Value::Null);
}

/// A background task's output file, laid out as Claude Code does, and its path with forward slashes.
fn task(dir: &Path, id: &str, output: &str) -> (PathBuf, String) {
    let tasks = dir.join("claude").join("tasks");
    fs::create_dir_all(&tasks).unwrap();
    let file = tasks.join(format!("{id}.output"));
    fs::write(&file, output).unwrap();
    let path = file.to_string_lossy().replace('\\', "/");
    (file, path)
}

fn look(state: &Path, command: &str) -> Value {
    hook(state, None, &bash_event(&json!({"command": command})))
}

/// The reason of a refusal; panics when the call was let through.
fn refusal(out: &Value) -> &str {
    let answer = &out["hookSpecificOutput"];
    assert_eq!(answer["permissionDecision"], "deny", "{out}");
    answer["permissionDecisionReason"].as_str().unwrap()
}

#[test]
fn the_second_look_at_a_running_task_is_answered_once() {
    let t = TempDir::new().unwrap();
    let state = t.path().join("state");
    let (_, path) = task(t.path(), "brun00001", "compiling a\n");
    let first = format!("tail -n 5 \"{path}\"");
    let again = format!("sleep 45; tail -n 20 \"{path}\"");
    assert_eq!(look(&state, &first), Value::Null, "the first look runs");
    let out = look(&state, &again);
    let reason = refusal(&out);
    assert!(
        reason.contains("brun00001") && reason.contains("end your turn"),
        "{reason}"
    );
    assert_eq!(look(&state, &again), Value::Null, "sent again, it runs");
    assert_eq!(look(&state, &first), Value::Null, "one answer per task");

    // The other ways agents write the path. Each names a task of its own.
    let dir = path.rsplit_once('/').unwrap().0;
    let mut forms = vec![
        (
            "bvar00001",
            format!("D={dir}; tail -n 5 $D/bvar00001.output"),
        ),
        (
            "bcd000001",
            format!("cd '{dir}' && tail -n 5 bcd000001.output"),
        ),
    ];
    if cfg!(windows) {
        let back = dir.replace('/', "\\");
        forms.push(("bback0001", format!("cat \"{back}\\bback0001.output\"")));
        let (drive, rest) = dir.split_once(':').unwrap();
        let drive = drive.to_ascii_lowercase();
        forms.push(("bmsys0001", format!("cat /{drive}{rest}/bmsys0001.output")));
    }
    for (id, command) in forms {
        let (_, path) = task(t.path(), id, "");
        assert_eq!(look(&state, &command), Value::Null, "{command}");
        let out = look(&state, &command);
        // The drive letter keeps the case the agent wrote.
        let reason = refusal(&out).to_ascii_lowercase();
        assert!(
            reason.contains(&path.to_ascii_lowercase()),
            "{command}: {out}"
        );
    }

    // A subagent that ends its turn loses its background tasks, so it is only told how to wait.
    let (_, path) = task(t.path(), "bsub00001", "");
    let mut event = bash_event(&json!({"command": format!("cat {path}")}));
    event["agent_id"] = json!("a1");
    assert_eq!(hook(&state, None, &event), Value::Null);
    let out = hook(&state, None, &event);
    let reason = refusal(&out);
    assert!(
        !reason.contains("end your turn") && reason.contains("until "),
        "{reason}"
    );
}

#[test]
fn a_look_that_may_be_useful_always_runs() {
    let t = TempDir::new().unwrap();
    let state = t.path().join("state");
    for (id, end) in [
        ("bdone0001", "[exited with code 0]"),
        ("bfail0001", "[exited with code 101]"),
        ("bkill0001", "[killed]"),
        (
            "blost0001",
            "[process exited while detached; exit code unknown]",
        ),
    ] {
        let (_, path) = task(t.path(), id, &format!("some output\n\n{end}\n"));
        for _ in 0..3 {
            assert_eq!(
                look(&state, &format!("cat \"{path}\"")),
                Value::Null,
                "{end}"
            );
        }
    }

    // A subagent's or a workflow's file has no end line, so Footnote cannot tell whether it still runs.
    for id in ["a0123456789abcdef", "wabcdefgh"] {
        let (_, path) = task(t.path(), id, "");
        for _ in 0..3 {
            assert_eq!(
                look(&state, &format!("cat \"{path}\"")),
                Value::Null,
                "{id}"
            );
        }
    }

    // The suggested command is Bash, so a hook that also covers PowerShell leaves its looks alone.
    let (_, path) = task(t.path(), "bpwsh0001", "");
    let mut event = bash_event(&json!({"command": format!("Get-Content '{path}'")}));
    event["tool_name"] = json!("PowerShell");
    for _ in 0..3 {
        assert_eq!(hook(&state, None, &event), Value::Null, "PowerShell");
    }

    // The task ends between two looks.
    let (file, path) = task(t.path(), "bends0001", "compiling\n");
    let command = format!("tail \"{path}\"");
    assert_eq!(look(&state, &command), Value::Null);
    fs::write(&file, "compiling\nok\n\n[exited with code 0]\n").unwrap();
    assert_eq!(look(&state, &command), Value::Null);

    // Nothing to read, no task named, or a state folder that cannot be written.
    let (file, path) = task(t.path(), "bgone0001", "");
    fs::remove_file(file).unwrap();
    let (_, alive) = task(t.path(), "blive0001", "");
    let no_state = t.path().join("a-file");
    fs::write(&no_state, "").unwrap();
    for _ in 0..3 {
        assert_eq!(look(&state, &format!("cat \"{path}\"")), Value::Null);
        assert_eq!(look(&state, "cat build.output"), Value::Null);
        assert_eq!(look(&no_state, &format!("cat \"{alive}\"")), Value::Null);
    }
}

/// Git Bash on Windows (not WSL's `bash.exe` in System32), `bash` elsewhere; `None` when there is none.
fn test_bash() -> Option<PathBuf> {
    let bash = PathBuf::from(if cfg!(windows) {
        "C:/Program Files/Git/bin/bash.exe"
    } else {
        "bash"
    });
    Command::new(&bash)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
        .then_some(bash)
}

/// The command the refusal gives is let through every time, does not count as a look, and returns when the task ends.
#[test]
fn the_wait_it_suggests_ends_with_the_task() {
    let t = TempDir::new().unwrap();
    let state = t.path().join("state");
    let (file, path) = task(t.path(), "bwait0001", "compiling\n");
    let command = format!("cat \"{path}\"");
    assert_eq!(look(&state, &command), Value::Null);
    let out = look(&state, &command);
    let wait = refusal(&out)
        .lines()
        .find(|line| line.contains("until "))
        .expect("a command on a line of its own")
        .to_string();
    assert_eq!(look(&state, &wait), Value::Null);

    let (_, other) = task(t.path(), "bother001", "");
    let own_wait = format!("until grep -q done \"{other}\"; do sleep 5; done");
    for _ in 0..2 {
        // `grep` may still go through `footnote run`.
        let out = look(&state, &own_wait);
        assert!(
            out["hookSpecificOutput"]["permissionDecision"].is_null(),
            "{out}"
        );
    }
    let command = format!("cat \"{other}\"");
    assert_eq!(look(&state, &command), Value::Null, "still the first look");

    let Some(bash) = test_bash() else {
        eprintln!("skipped: no bash");
        return;
    };
    let mut running = Command::new(bash)
        .args(["-c", &wait])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        running.try_wait().unwrap().is_none(),
        "it waits while the task runs"
    );
    fs::write(&file, "compiling\n3 passed\n\n[exited with code 0]\n").unwrap();
    let out = running.wait_with_output().unwrap();
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && shown.contains("3 passed"),
        "{out:?}"
    );
}

/// An install with memory registers `footnote hook` alone, which applies the same rules.
#[cfg(feature = "memory")]
#[test]
fn the_memory_hook_applies_both_rules() {
    let t = TempDir::new().unwrap();
    let state = t.path().join("state");
    let hook = |input: Value| run_hook(&["hook"], &state, Some("1800000"), &bash_event(&input));
    let out = hook(json!({"command": "bash validate.sh", "timeout": 60_000}));
    assert_eq!(
        out["hookSpecificOutput"]["updatedInput"],
        json!({"command": "bash validate.sh"})
    );
    let (_, path) = task(t.path(), "bmemo0001", "");
    let command = format!("cat \"{path}\"");
    assert_eq!(hook(json!({"command": command})), Value::Null);
    assert!(refusal(&hook(json!({"command": command}))).contains("bmemo0001"));
    assert_eq!(hook(json!({"command": command})), Value::Null);
}
