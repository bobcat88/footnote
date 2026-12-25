//! Which session saves a memory or edits a skill (#988): the hooks record it for their agent process, and the MCP
//! server reads that record at save time. Each "agent" here is a process of its own that spawns Footnote the way an
//! agent does. Temporary state only.
use super::common;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const AGENT_ENV: &str = "FOOTNOTE_TEST_AGENT";
/// Every variable a host may name its session or conversation with: none may leak in from the machine running the test.
const SESSION_VARS: [&str; 8] = [
    "FOOTNOTE_SKILL_SESSION",
    "FOOTNOTE_SESSION",
    "CLAUDE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_THREAD_ID",
    "FOOTNOTE_CONVERSATION_ID",
    "T3_THREAD_ID",
    "T3CODE_THREAD_ID",
];

/// The body of an agent process: it runs each command it is sent as its own child and sends back the output. A normal
/// test run passes through it.
#[test]
fn agent_process() {
    let Ok(state) = std::env::var(AGENT_ENV) else {
        return;
    };
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let exe = assert_cmd::cargo::cargo_bin!("footnote");
        let args: Vec<&str> = request["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        let mut cmd = if request["shell"] == true {
            // A shell between the agent and the hook, as agents on every system run their hooks.
            let mut shell;
            if cfg!(windows) {
                shell = Command::new("cmd");
                shell.arg("/C").arg(exe).args(&args);
            } else {
                shell = Command::new("sh");
                shell.args(["-c", "\"$0\" \"$@\"; :"]).arg(exe).args(&args);
            }
            let template = common::std_cmd(Path::new(&state));
            for (key, value) in template.get_envs() {
                match value {
                    Some(value) => shell.env(key, value),
                    None => shell.env_remove(key),
                };
            }
            shell
        } else {
            let mut direct = common::std_cmd(Path::new(&state));
            direct.args(&args);
            direct
        };
        for var in SESSION_VARS {
            cmd.env_remove(var);
        }
        cmd.env("FOOTNOTE_CONVERSATION_ID", "thread-1")
            .env_remove(AGENT_ENV)
            .current_dir(Path::new(&state).join("atlas"));
        for (key, value) in request["env"].as_object().into_iter().flatten() {
            cmd.env(key, value.as_str().unwrap());
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(request["stdin"].as_str().unwrap().as_bytes())
            .unwrap();
        let mut seen = Vec::new();
        if args.contains(&"mcp") {
            // An agent keeps the proxy's input open while it waits: once closed, the proxy drops a slow reply.
            stdin.flush().unwrap();
            let mut replies = BufReader::new(child.stdout.as_mut().unwrap());
            loop {
                let start = seen.len();
                if replies.read_until(b'\n', &mut seen).unwrap() == 0
                    || serde_json::from_slice::<Value>(&seen[start..]).is_ok_and(|v| v["id"] == 2)
                {
                    break;
                }
            }
        }
        drop(stdin);
        let mut out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        seen.append(&mut out.stdout);
        out.stdout = seen;
        println!(
            "\nREPLY:{}",
            json!({"out": String::from_utf8(out.stdout).unwrap(), "err": String::from_utf8_lossy(&out.stderr)})
        );
    }
}

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let dir = common::tmp();
        let project = dir.path().join("atlas");
        fs::create_dir(&project).unwrap();
        let init = common::git_cmd()
            .current_dir(&project)
            .args(["init", "--quiet"])
            .status()
            .unwrap();
        assert!(init.success());
        Self { dir }
    }

    fn state(&self) -> &Path {
        self.dir.path()
    }

    fn project(&self) -> PathBuf {
        self.state().join("atlas")
    }

    fn agent(&self) -> Agent<'_> {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "memory_identity::agent_process",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(AGENT_ENV, self.state())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Agent {
            machine: self,
            child,
            input: Some(input),
            output,
        }
    }
}

struct Agent<'a> {
    machine: &'a Machine,
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Drop for Agent<'_> {
    fn drop(&mut self) {
        self.input.take();
        let _ = self.child.wait();
    }
}

impl Agent<'_> {
    fn run(&mut self, args: &[&str], stdin: String, env: Value, shell: bool) -> (String, String) {
        let input = self.input.as_mut().unwrap();
        writeln!(
            input,
            "{}",
            json!({"args": args, "stdin": stdin, "env": env, "shell": shell})
        )
        .unwrap();
        input.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(
                self.output.read_line(&mut line).unwrap() > 0,
                "the agent process ended"
            );
            if let Some(reply) = line.strip_prefix("REPLY:") {
                let reply: Value = serde_json::from_str(reply).unwrap();
                return (
                    reply["out"].as_str().unwrap().to_string(),
                    reply["err"].as_str().unwrap().to_string(),
                );
            }
        }
    }

    fn hook_with(&mut self, mut event: Value, env: Value, shell: bool) {
        event["cwd"] = json!(self.machine.project());
        self.run(&["hook"], event.to_string(), env, shell);
    }

    /// A session begins in this agent, as Claude Code announces it: `source` is `startup`, `clear` or `resume`.
    fn session(&mut self, session: &str, source: &str) {
        self.hook_with(
            json!({"hook_event_name": "SessionStart", "session_id": session, "source": source}),
            json!({"CLAUDE_CODE_SESSION_ID": session}),
            false,
        );
    }

    fn reads_external(&mut self, session: &str) {
        self.hook_with(
            json!({"hook_event_name": "PostToolUse", "session_id": session, "tool_name": "WebFetch",
                "tool_input": {"url": "https://example.com"}}),
            json!({}),
            false,
        );
    }

    fn call(&mut self, proxy: bool, env: Value, tool: &str, args: Value) -> (Value, String) {
        let input = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}}),
        ]
        .map(|v| v.to_string())
        .join("\n")
            + "\n";
        let db = self.machine.state().join("memory.db");
        let db = db.to_str().unwrap();
        let server: &[&str] = if proxy { &["mcp"] } else { &["serve", "--mcp"] };
        let args: Vec<&str> = ["--db", db]
            .into_iter()
            .chain(server.iter().copied())
            .collect();
        let (out, err) = self.run(&args, input, env, false);
        let reply: Value = out
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["id"] == 2)
            .unwrap_or_else(|| panic!("no reply: {out} {err}"));
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        (serde_json::from_str(text).unwrap(), err)
    }

    /// Saves a new preference and says whether it waits for review, with the reply.
    fn prefers(&mut self, what: &str, env: Value) -> (bool, Value) {
        let (report, _) = self.call(
            false,
            env,
            "footnote_remember",
            json!({"memories": [{"kind": "preference", "scope": "atlas", "observed_at": "2026-12-24",
                "text": format!("Prefer {what} in this project.")}]}),
        );
        (report["stored"][0]["pending_review"] == true, report)
    }

    /// The record the hooks wrote for this agent.
    fn record(&self) -> PathBuf {
        let prefix = format!("agent-{}-", self.child.id());
        fs::read_dir(self.machine.state().join("agent-sessions"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".json"))
            })
            .unwrap()
    }
}

fn held(result: (bool, Value)) -> bool {
    result.0
}

#[test]
fn a_clean_agent_is_not_affected_by_what_another_agent_read() {
    let machine = Machine::new();
    let mut reader = machine.agent();
    let mut clean = machine.agent();
    reader.session("s-reader", "startup");
    clean.session("s-clean", "startup");
    reader.reads_external("s-reader");
    let (pending, report) = clean.prefers("tabs", json!({}));
    assert!(!pending && report["note"].is_null(), "{report}");
    let (pending, report) = reader.prefers("spaces", json!({}));
    assert!(pending, "{report}");
    assert!(
        report["note"].as_str().unwrap().contains("(WebFetch)"),
        "{report}"
    );
    let (memories, _) = clean.call(
        false,
        json!({}),
        "footnote_wake_up",
        json!({"project": "atlas"}),
    );
    assert!(!memories.to_string().contains("mcp,"), "{memories}");
}

#[test]
fn clear_and_resume_move_the_identity_of_the_same_process() {
    let machine = Machine::new();
    let mut agent = machine.agent();
    agent.session("s-one", "startup");
    agent.reads_external("s-one");
    assert!(held(agent.prefers("one", json!({}))));
    agent.session("s-two", "clear");
    assert!(!held(agent.prefers("two", json!({}))));
    agent.reads_external("s-two");
    assert!(held(agent.prefers("three", json!({}))));
    agent.session("s-three", "clear");
    assert!(!held(agent.prefers("four", json!({}))));
    agent.session("s-one", "resume");
    assert!(held(agent.prefers("five", json!({}))));
}

#[test]
fn a_hook_run_through_a_shell_records_the_agent_behind_it() {
    let machine = Machine::new();
    let mut reader = machine.agent();
    reader.session("s-reader", "startup");
    reader.reads_external("s-reader");
    let mut agent = machine.agent();
    agent.hook_with(
        json!({"hook_event_name": "UserPromptSubmit", "session_id": "s-shell", "prompt": "hello"}),
        json!({}),
        true,
    );
    assert!(!held(agent.prefers("tabs", json!({}))));
}

#[test]
fn a_second_session_nobody_announced_leaves_the_process_unverified() {
    let machine = Machine::new();
    let mut host = machine.agent();
    host.session("s-first", "startup");
    host.session("s-second", "startup");
    host.reads_external("s-first");
    let (pending, report) = host.prefers("tabs", json!({}));
    assert!(pending, "{report}");
    assert!(
        report["note"]
            .as_str()
            .unwrap()
            .contains("could not be verified"),
        "{report}"
    );
    // `clear` from a host that may hold several conversations does not say which one it replaced.
    host.hook_with(
        json!({"hook_event_name": "SessionStart", "session_id": "s-third", "source": "clear"}),
        json!({}),
        false,
    );
    assert!(held(host.prefers("spaces", json!({}))));
}

#[test]
fn the_record_outranks_an_environment_variable() {
    let machine = Machine::new();
    let mut reader = machine.agent();
    reader.session("s-reader", "startup");
    reader.reads_external("s-reader");
    let stale_clean = json!({"CLAUDE_SESSION_ID": "s-clean"});
    assert!(held(reader.prefers("tabs", stale_clean)));
    let mut clean = machine.agent();
    clean.session("s-clean", "startup");
    let stale_tainted = json!({"CLAUDE_SESSION_ID": "s-reader"});
    assert!(!held(clean.prefers("spaces", stale_tainted)));
}

#[test]
fn without_a_usable_record_nothing_is_assumed_clean() {
    let machine = Machine::new();
    let mut reader = machine.agent();
    reader.session("s-reader", "startup");
    reader.reads_external("s-reader");
    let mut agent = machine.agent();
    // No record yet: the environment decides, as before, and without one the session is unverified.
    assert!(held(agent.prefers("one", json!({}))));
    assert!(!held(
        agent.prefers("two", json!({"CLAUDE_SESSION_ID": "s-clean"}))
    ));
    agent.session("s-clean", "startup");
    fs::write(agent.record(), "not json").unwrap();
    assert!(held(
        agent.prefers("three", json!({"CLAUDE_SESSION_ID": "s-clean"}))
    ));
    // A record copied from another process names another process inside.
    let other = fs::read(reader.record()).unwrap();
    fs::write(agent.record(), other).unwrap();
    assert!(held(
        agent.prefers("four", json!({"CLAUDE_SESSION_ID": "s-clean"}))
    ));
}

#[test]
fn the_daemon_reads_the_record_of_the_process_behind_the_proxy() {
    let machine = Machine::new();
    fs::write(machine.state().join("memory.json"), r#"{"idle_seconds":2}"#).unwrap();
    let _daemon = common::KillDaemonOnDrop::new(machine.state());
    let mut reader = machine.agent();
    reader.session("s-reader", "startup");
    reader.reads_external("s-reader");
    let mut agent = machine.agent();
    agent.session("s-clean", "startup");
    let save = |agent: &mut Agent<'_>, what: &str| {
        let (report, err) = agent.call(
            true,
            json!({}),
            "footnote_remember",
            json!({"memories": [{"kind": "preference", "scope": "atlas", "observed_at": "2026-12-24",
                "text": format!("Prefer {what} in this project.")}]}),
        );
        assert!(!err.contains("serving in-process"), "{err}");
        report["stored"][0]["pending_review"] == true
    };
    assert!(!save(&mut agent, "tabs"));
    assert!(save(&mut reader, "spaces"));
    assert!(machine.state().join("daemon.pid").exists());
}

#[test]
fn skill_edits_use_the_same_identity() {
    let machine = Machine::new();
    let skill = machine.state().join("curated").join("sample");
    fs::create_dir_all(&skill).unwrap();
    let text =
        "---\nname: sample\ndescription: A fixture skill for tests.\n---\nFollow the steps.\n";
    fs::write(skill.join("SKILL.md"), text).unwrap();
    for args in [
        vec![
            "skills",
            "index",
            "web",
            machine.state().join("curated").to_str().unwrap(),
        ],
        vec!["config", "set", "memory.skill_rewrite", "true"],
    ] {
        common::cli_cmd(machine.state())
            .args(args)
            .assert()
            .success();
    }
    let edit = |agent: &mut Agent<'_>, project: &str, word: &str| {
        agent
            .call(
                false,
                json!({}),
                "footnote_skill_edit",
                json!({"name": "sample", "scope": project, "reason": "clarify the step",
                    "files": {"SKILL.md": text.replace("the steps", word)}}),
            )
            .0
    };
    let mut reader = machine.agent();
    reader.session("s-reader", "startup");
    reader.reads_external("s-reader");
    let mut clean = machine.agent();
    clean.session("s-clean", "startup");
    let live = edit(&mut clean, "atlas", "the listed steps");
    assert_eq!(live["status"], "live", "{live}");
    let pending = edit(&mut reader, "other", "the given steps");
    assert_eq!(pending["status"], "pending", "{pending}");
    assert_eq!(pending["review_reason"], "untrusted_content", "{pending}");
}
