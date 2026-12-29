//! Agent CLI selection and subprocess invocation for claude and codex.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use wait_timeout::ChildExt;

use super::TIMEOUT;

pub(super) const MAX_REPLY_BYTES: u64 = 4 * 1024 * 1024;

fn validate_model(agent: &str, model: &str) -> Result<()> {
    if model.is_empty() {
        anyhow::ensure!(agent != "claude", "claude model name must not be empty");
        return Ok(());
    }
    anyhow::ensure!(
        !model.starts_with('-'),
        "invalid model name `{model}`: must not start with `-`"
    );
    anyhow::ensure!(
        model.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/' | b'[' | b']')
        }),
        "invalid model name `{model}`: contains disallowed characters"
    );
    Ok(())
}

pub(super) fn pick(agent: Option<&str>, model: Option<&str>) -> Result<(String, String)> {
    let agent = match agent {
        Some(a) => a.to_string(),
        None => {
            let registered = crate::install::memory_registrations()?;
            let has = |name: &str| {
                registered
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|r| r["agent"] == name)
            };
            if has("claude-code") {
                "claude".to_string()
            } else if has("codex") {
                "codex".to_string()
            } else {
                bail!(
                    "no agent registered with Footnote Memory can run the cleaning (Claude Code or Codex)"
                );
            }
        }
    };
    anyhow::ensure!(
        matches!(agent.as_str(), "claude" | "codex"),
        "unknown cleaning agent"
    );
    let model = match (agent.as_str(), model) {
        (_, Some(m)) => m.to_string(),
        ("claude", None) => "haiku".to_string(),
        ("codex", None) => String::new(), // Codex's own default model
        (other, _) => bail!("unknown agent `{other}`: use claude or codex"),
    };
    validate_model(&agent, &model)?;
    Ok((agent, model))
}

/// The tool-free Claude Code call every pass (retire and merge) uses: no tools, no MCP servers, nothing saved, in an empty
/// folder, with Footnote's own hook off.
pub(super) fn claude_command(program: &Path, model: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.args([
        "-p",
        "--model",
        model,
        "--tools",
        "",
        "--strict-mcp-config",
        "--no-session-persistence",
        "--output-format",
        "json",
    ]);
    cmd.current_dir(dir).env("FOOTNOTE_HOOK_OFF", "1");
    cmd
}

pub(super) fn run_prompt_cmd(mut cmd: Command, label: &str, prompt: &str) -> Result<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("cannot start {label}"))?;
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            footnote_core::kill_process_tree(&mut child);
            bail!("no stdout");
        }
    };
    let mut stdin = match child.stdin.take() {
        Some(s) => s,
        None => {
            footnote_core::kill_process_tree(&mut child);
            bail!("no stdin");
        }
    };
    // Read stdout on a thread before writing stdin so a child writing a large reply
    // cannot deadlock with a full stdin pipe, and bound reads to MAX_REPLY_BYTES + 1.
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let res = std::io::Read::take(stdout, MAX_REPLY_BYTES + 1).read_to_end(&mut buf);
        res.map(|_| buf)
    });
    // Write prompt on a separate thread so wait_timeout stays armed even if the child stalls on stdin.
    let prompt_bytes = prompt.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let res = stdin.write_all(&prompt_bytes);
        drop(stdin);
        res
    });
    let status = match child.wait_timeout(TIMEOUT) {
        Ok(Some(status)) => status,
        Ok(None) => {
            footnote_core::kill_process_tree(&mut child);
            bail!("{label} timed out after {} minutes", TIMEOUT.as_secs() / 60);
        }
        Err(e) => {
            footnote_core::kill_process_tree(&mut child);
            return Err(e.into());
        }
    };
    let read_res = reader
        .join()
        .map_err(|_| anyhow::anyhow!("{label} stdout reader panicked"))?;
    let write_res = writer
        .join()
        .map_err(|_| anyhow::anyhow!("{label} stdin writer panicked"))?;
    // Check reply-size overflow before exit status so a child exiting on BrokenPipe
    // after stdout closes still reports the oversized reply clearly.
    if let Ok(buf) = &read_res
        && buf.len() as u64 > MAX_REPLY_BYTES
    {
        bail!("{label} reply exceeded {MAX_REPLY_BYTES} bytes");
    }
    if !status.success() {
        bail!("{label} failed ({status})");
    }
    if let Err(e) = write_res
        && e.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(e).with_context(|| format!("failed to write prompt to {label}"));
    }
    let buf = read_res.with_context(|| format!("failed to read output from {label}"))?;
    let stdout = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    };
    Ok(stdout)
}

/// One non-interactive call, with no tools, in an empty folder, with Footnote's own hook off. Returns the answer text and
/// the token usage when the agent reports it.
pub(super) fn ask_claude(
    program: &Path,
    state: &Path,
    model: &str,
    prompt: &str,
) -> Result<(String, Value)> {
    let dir = state.join("memory-clean");
    crate::state::ensure_private_dir(&dir)?;
    let stdout = run_prompt_cmd(claude_command(program, model, &dir), "Claude Code", prompt)?;
    let v: Value = serde_json::from_str(stdout.trim()).context("`claude` did not answer JSON")?;
    if v["is_error"] == true {
        bail!("`claude` reported an error");
    }
    let input: u64 = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .filter_map(|k| v["usage"][*k].as_u64())
    .sum();
    Ok((
        v["result"].as_str().unwrap_or_default().to_string(),
        json!({"input_tokens": input,
                "output_tokens": v["usage"]["output_tokens"], "cost_usd": v["total_cost_usd"]}),
    ))
}

/// Tool-free read-only Codex CLI call in an isolated empty directory with Footnote hooks disabled (#222).
pub(super) fn codex_command(program: &Path, model: &str, dir: &Path, out_path: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.args(["-a", "never", "exec"]);
    if !model.is_empty() {
        cmd.args(["-m", model]);
    }
    cmd.args([
        "--sandbox",
        "read-only",
        "--ephemeral",
        "--skip-git-repo-check",
        "--ignore-user-config",
        "--ignore-rules",
        "--disable",
        "shell_tool",
        "--disable",
        "unified_exec",
        "--disable",
        "hooks",
        "--disable",
        "apps",
        "--disable",
        "plugins",
        "--disable",
        "memories",
        "--disable",
        "view_image",
        "--disable",
        "image_generation",
        "--json",
        "-o",
    ]);
    cmd.arg(out_path);
    cmd.arg("-");
    cmd.current_dir(dir).env("FOOTNOTE_HOOK_OFF", "1");
    cmd
}

pub(super) fn parse_codex_jsonl(stdout: &str) -> (Option<String>, Value) {
    let mut last_message = None;
    let mut usage = Value::Null;
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["type"] == "item.completed"
            && v["item"]["type"] == "agent_message"
            && let Some(text) = v["item"]["text"].as_str()
        {
            last_message = Some(text.to_string());
        } else if v["type"] == "turn.completed" && v["usage"].is_object() {
            let input = v["usage"]["input_tokens"].as_u64().unwrap_or(0)
                + v["usage"]["cached_input_tokens"].as_u64().unwrap_or(0);
            usage = json!({
                "input_tokens": input,
                "output_tokens": v["usage"]["output_tokens"].as_u64().unwrap_or(0),
            });
        }
    }
    (last_message, usage)
}

fn read_codex_out_file(path: &Path) -> Result<String> {
    footnote_core::no_links(path)?;
    let file = match footnote_core::state::open_regular_read(path) {
        Ok(f) => f,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(String::new());
        }
        Err(e) => return Err(e),
    };
    let mut buf = Vec::new();
    file.take(MAX_REPLY_BYTES + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read Codex output file {}", path.display()))?;
    if buf.len() as u64 > MAX_REPLY_BYTES {
        bail!("Codex output file exceeded {MAX_REPLY_BYTES} bytes");
    }
    Ok(match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

fn collect_codex_reply(out: &Path, stdout: String) -> Result<(String, Value)> {
    let file_text = read_codex_out_file(out)?;
    let (jsonl_text, usage) = parse_codex_jsonl(&stdout);
    let reply = if !file_text.trim().is_empty() {
        file_text
    } else if let Some(text) = jsonl_text {
        text
    } else {
        stdout
    };
    anyhow::ensure!(!reply.trim().is_empty(), "`codex` returned an empty answer");
    Ok((reply, usage))
}

pub(super) fn ask_codex(
    program: &Path,
    state: &Path,
    model: &str,
    prompt: &str,
) -> Result<(String, Value)> {
    let dir = state.join("memory-clean");
    crate::state::ensure_private_dir(&dir)?;
    let out = tempfile::Builder::new()
        .prefix("codex-out-")
        .suffix(".txt")
        .tempfile_in(&dir)?
        .into_temp_path();
    let stdout = run_prompt_cmd(codex_command(program, model, &dir, &out), "Codex", prompt)?;
    collect_codex_reply(&out, stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dir_link(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
    }

    #[test]
    fn codex_output_file_rejects_oversized_and_linked_files() {
        let dir = tempfile::tempdir().unwrap();
        let exact = dir.path().join("exact.txt");
        std::fs::write(&exact, "answer").unwrap();
        let (reply, _) = collect_codex_reply(&exact, String::new()).unwrap();
        assert_eq!(reply, "answer");

        // Missing or empty -o file falls back cleanly to stdout.
        let missing = dir.path().join("missing.txt");
        let (reply, _) = collect_codex_reply(&missing, "from-stdout".into()).unwrap();
        assert_eq!(reply, "from-stdout");

        // Oversized -o file is refused even when stdout is non-empty.
        let oversized = dir.path().join("oversized.txt");
        let file = std::fs::File::create(&oversized).unwrap();
        file.set_len(MAX_REPLY_BYTES + 1).unwrap();
        drop(file);
        let err = collect_codex_reply(&oversized, "from-stdout".into())
            .expect_err("oversized -o file must fail cleanly");
        assert!(err.to_string().contains("exceeded"), "{err:#}");

        // Linked ancestor dir is refused without reading through the link.
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("reply.txt"), "secret").unwrap();
        let linked = dir.path().join("linked");
        make_dir_link(&real, &linked);
        let err = collect_codex_reply(&linked.join("reply.txt"), "from-stdout".into())
            .expect_err("linked -o path must be refused");
        assert!(err.to_string().contains("symlinks/reparse"), "{err:#}");
    }

    #[test]
    fn pick_validates_model_names() {
        for ok in [
            "haiku",
            "claude-sonnet-4-5[1m]",
            "claude-3.5-sonnet",
            "anthropic/claude-3-7-sonnet:latest",
            "gpt_5-codex",
        ] {
            assert_eq!(pick(Some("claude"), Some(ok)).unwrap().1, ok);
            assert_eq!(pick(Some("codex"), Some(ok)).unwrap().1, ok);
        }
        assert_eq!(pick(Some("codex"), Some("")).unwrap().1, "");
        assert!(pick(Some("claude"), Some("")).is_err());

        for bad in [
            "-m",
            "--help",
            "haiku sonnet",
            "haiku\t",
            "haiku\n",
            "haiku\u{0007}",
            "haiku%PATH%",
            "haiku^x",
            "haiku&whoami",
            "haiku|cat",
            "haiku\"quoted",
            "haiku<in",
            "haiku>out",
            "café",
        ] {
            assert!(pick(Some("claude"), Some(bad)).is_err(), "claude: {bad:?}");
            assert!(pick(Some("codex"), Some(bad)).is_err(), "codex: {bad:?}");
        }
    }
}
