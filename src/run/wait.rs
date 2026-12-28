//! Long commands in Claude Code. The harness sends a message when a command ends, so an agent should neither guess how
//! long it runs nor keep looking at it.
use super::*;
use std::io::{Seek, SeekFrom};

/// Drop a foreground `timeout` below the user's own `BASH_DEFAULT_TIMEOUT_MS` from a Bash call, and say whether it did.
/// It is the model's guess: when too short, it moves a healthy command to the background, where the agent polls it. In
/// the background `timeout` is the limit that stops the command, so it stays.
pub(super) fn drop_guessed_timeout(input: &mut serde_json::Map<String, Value>) -> bool {
    let guessed = input.get("run_in_background") != Some(&Value::Bool(true))
        && input
            .get("timeout")
            .and_then(Value::as_u64)
            .is_some_and(|guess| user_default_timeout().is_some_and(|default| guess < default));
    if guessed {
        input.remove("timeout");
    }
    guessed
}

/// Claude Code passes the `env` of its settings on to hooks.
fn user_default_timeout() -> Option<u64> {
    std::env::var("BASH_DEFAULT_TIMEOUT_MS")
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// The answer to the second look at a background command that is still running, or `None` to let the look run.
///
/// Claude Code writes the output of shell task `<id>` to `.../tasks/<id>.output`. Only the second look is answered: the
/// first may be useful, and an agent that sends the command again means it (a server's log, say). Any doubt lets it run.
pub(super) fn second_look_in(
    state: Option<&Path>,
    event: &Value,
    cmd: &str,
    agent: &str,
    tool: &str,
) -> Option<String> {
    if agent != "claude-code" || !tool.eq_ignore_ascii_case("bash") || !cmd.contains(".output") {
        return None;
    }
    let find = |pattern: &str| Regex::new(pattern).ok()?.find(cmd).map(|m| m.as_str());
    // A loop that sleeps until something happens is the right way to wait.
    if find(r"(?s)\b(?:until|while|for)\b.*\bsleep\b").is_some() {
        return None;
    }
    // Shell task ids start with `b`. The files of subagents and workflows have no line that says they ended.
    let id = find(r"\bb[0-9a-z]{8}\.output\b")?;
    let dir = find(r#"(?:[A-Za-z]:)?[\\/][^\s"'`;|&<>$]*[\\/]tasks\b"#)?.replace('\\', "/");
    let path = match dir.as_bytes() {
        // Git Bash writes `C:/x` as `/c/x`.
        [b'/', drive, b'/', ..] if cfg!(windows) && drive.is_ascii_alphabetic() => {
            format!("{}:{}/{id}", char::from(*drive), &dir[2..])
        }
        _ => format!("{dir}/{id}"),
    };
    let file = Path::new(&path);
    if task_ended(file)? {
        return None;
    }

    // An empty mark: looked at once. A mark with content: answered, never again.
    let marks = state?.join("lean-read-cache");
    crate::state::ensure_private_dir(&marks).ok()?;
    let mark = marks.join(format!("{}.look", &canonical_path_hash(file)?[..16]));
    let new_mark = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&mark);
    if new_mark.is_ok() {
        prune_dir_ttl_and_count(&marks, &["look"], "look", HANDLE_TTL_SECS, MAX_HANDLES);
        return None;
    }
    if fs::metadata(&mark).ok()?.len() > 0 {
        return None;
    }
    fs::write(&mark, "answered").ok()?;

    let advice = if event["agent_id"].is_string() {
        "A subagent's background tasks can stop when it ends, so wait for it here:"
    } else {
        "Claude Code sends you a message when it ends: do other work, or end your turn. To wait for it here instead:"
    };
    let id = id.trim_end_matches(".output");
    Some(format!(
        "Not run: background task {id} is still running, and you already looked at its output. {advice}\n\
         F='{path}'; until tail -n 1 \"$F\" | grep -qE '^\\[(exited|killed|process exited)'; do sleep 5; done; tail -n 40 \"$F\"\n\
         Sent again, your command runs as is."
    ))
}

/// Whether a task's output file ends with the line Claude Code adds when the task ends; `None` when it cannot be read.
/// Claude Code does not document that line; checked against 2.1.358.
fn task_ended(file: &Path) -> Option<bool> {
    const TAIL_BYTES: u64 = 128;
    let mut output = fs::File::open(file).ok()?;
    let len = output.metadata().ok()?.len();
    output
        .seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))
        .ok()?;
    let mut tail = Vec::new();
    output.take(TAIL_BYTES).read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    let last = tail.trim_end().rsplit('\n').next()?;
    Some(
        ["[exited", "[killed]", "[process exited"]
            .iter()
            .any(|end| last.starts_with(end)),
    )
}
