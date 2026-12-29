//! Long commands in Claude Code. The harness sends a message when a command ends, so an agent should neither guess how
//! long it runs nor keep looking at it.
use super::*;
use std::{
    ffi::OsStr,
    io::{Seek, SeekFrom},
    path::Component,
    sync::LazyLock,
};

#[allow(clippy::expect_used)]
fn static_regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex must compile")
}

// A loop that sleeps until something happens is the right way to wait.
static WAIT_LOOP_RE: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r"(?s)\b(?:until|while|for)\b.*\bsleep\b"));
// Shell task ids start with `b`. The files of subagents and workflows have no line that says they ended.
static TASK_ID_RE: LazyLock<Regex> = LazyLock::new(|| static_regex(r"\bb[0-9a-z]{8}\.output\b"));
static TASK_DIR_RE: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r#"(?:[A-Za-z]:)?[\\/][^\s"'`;|&<>$]*[\\/]tasks\b"#));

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
    let state = state?;
    let (id, path, root) = resolve_task_output(cmd)?;
    let file = Path::new(&path);
    no_links_under(&root, file.parent()?)?;
    if task_ended(file)? {
        return None;
    }

    // An empty mark: looked at once. A mark with content: answered, never again.
    let marks = state.join("lean-read-cache");
    let mark = marks.join(format!("{}.look", &canonical_path_hash(file)?[..16]));
    let lock = lock_run_state_file(&mark)?;
    let new_mark = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&mark);
    match new_mark {
        Ok(_) => {
            drop(lock);
            prune_dir_ttl_and_count(&marks, &["look"], "look", HANDLE_TTL_SECS, MAX_HANDLES);
            return None;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    let len = {
        let existing = footnote_core::state::open_regular_read(&mark).ok()?;
        existing.metadata().ok()?.len()
    };
    if len > 0 {
        return None;
    }
    crate::atomic::write_bytes_atomic(&mark, b"answered").ok()?;
    drop(lock);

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

/// Extract `(task_id_file, normalized_path, trusted_root)` from `cmd` without touching the filesystem.
/// Rejects remote/device paths, traversal segments, and directories outside trusted local Claude task roots.
fn resolve_task_output(cmd: &str) -> Option<(&str, String, PathBuf)> {
    if WAIT_LOOP_RE.is_match(cmd) {
        return None;
    }
    let id = TASK_ID_RE.find(cmd)?.as_str();
    let raw_dir = TASK_DIR_RE.find(cmd)?.as_str();
    if raw_dir.contains('\0') || crate::readiness::is_unc_or_device_path(raw_dir) {
        return None;
    }
    let dir = raw_dir.replace('\\', "/");
    let dir = match dir.as_bytes() {
        // Git Bash writes `C:/x` as `/c/x`.
        [b'/', drive, b'/', ..] if cfg!(windows) && drive.is_ascii_alphabetic() => {
            format!("{}:{}", char::from(*drive), &dir[2..])
        }
        _ => dir,
    };
    if crate::readiness::is_unc_or_device_path(&dir) {
        return None;
    }
    let root = trusted_task_dir_root(Path::new(&dir))?;
    Some((id, format!("{dir}/{id}"), root))
}

fn trusted_task_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty()
            && p.is_absolute()
            && !p
                .to_str()
                .is_some_and(crate::readiness::is_unc_or_device_path)
            && !roots.contains(&p)
        {
            roots.push(p);
        }
    };
    let temp = std::env::temp_dir();
    #[cfg(target_os = "macos")]
    if let Ok(rest) = temp.strip_prefix("/var") {
        push(Path::new("/private/var").join(rest));
    }
    push(temp);
    #[cfg(unix)]
    {
        push(PathBuf::from("/tmp"));
        push(PathBuf::from("/private/tmp"));
    }
    roots
}

fn components_match(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        match (a, b) {
            (Component::Prefix(pa), Component::Prefix(pb)) => match (pa.kind(), pb.kind()) {
                (Prefix::Disk(da), Prefix::Disk(db)) => da.eq_ignore_ascii_case(&db),
                _ => false,
            },
            (Component::Normal(sa), Component::Normal(sb)) => match (sa.to_str(), sb.to_str()) {
                (Some(na), Some(nb)) => na.eq_ignore_ascii_case(nb),
                _ => sa == sb,
            },
            (ca, cb) => ca == cb,
        }
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn is_tasks_component(c: Component<'_>) -> bool {
    let Component::Normal(seg) = c else {
        return false;
    };
    let Some(name) = seg.to_str() else {
        return false;
    };
    if cfg!(windows) {
        name.eq_ignore_ascii_case("tasks")
    } else {
        name == "tasks"
    }
}

fn is_claude_dir_component(c: Component<'_>) -> bool {
    let Component::Normal(seg) = c else {
        return false;
    };
    let Some(name) = seg.to_str() else {
        return false;
    };
    let matches_exact = if cfg!(windows) {
        name.eq_ignore_ascii_case("claude")
    } else {
        name == "claude"
    };
    if matches_exact {
        return true;
    }
    let Some((prefix, rest)) = name.split_once('-') else {
        return false;
    };
    let prefix_ok = if cfg!(windows) {
        prefix.eq_ignore_ascii_case("claude")
    } else {
        prefix == "claude"
    };
    prefix_ok && !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

fn has_windows_drive_prefix(seg: &OsStr) -> bool {
    let bytes = seg.as_encoded_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn trusted_task_dir_root(dir: &Path) -> Option<PathBuf> {
    if !dir.is_absolute() {
        return None;
    }
    let comps: Vec<Component<'_>> = dir.components().collect();
    if comps.iter().any(|c| match c {
        Component::ParentDir | Component::CurDir => true,
        Component::Normal(seg) => has_windows_drive_prefix(seg),
        _ => false,
    }) {
        return None;
    }
    if !comps.last().copied().is_some_and(is_tasks_component) {
        return None;
    }
    for root in trusted_task_roots() {
        let root_comps: Vec<Component<'_>> = root.components().collect();
        if comps.len() <= root_comps.len() + 1 {
            continue;
        }
        if root_comps
            .iter()
            .zip(comps.iter())
            .all(|(&rc, &dc)| components_match(rc, dc))
        {
            let middle = &comps[root_comps.len()..comps.len() - 1];
            if middle.iter().copied().any(is_claude_dir_component) {
                return Some(root);
            }
        }
    }
    None
}

/// Ensure every component below `root` up to and including `dir` exists and is a real directory (not a symlink/reparse
/// point). Only inspects components under the trusted root so OS symlinks like macOS `/var -> /private/var` still work.
fn no_links_under(root: &Path, dir: &Path) -> Option<()> {
    let root_len = root.components().count();
    let mut cur = root.to_path_buf();
    for comp in dir.components().skip(root_len) {
        match comp {
            Component::Normal(seg) if !has_windows_drive_prefix(seg) => cur.push(seg),
            _ => return None,
        }
        let meta = fs::symlink_metadata(&cur).ok()?;
        if footnote_core::is_link_meta(&meta) || !meta.is_dir() {
            return None;
        }
    }
    Some(())
}

/// Whether a task's output file ends with the line Claude Code adds when the task ends; `None` when it cannot be read.
/// Claude Code does not document that line; checked against 2.1.358.
fn task_ended(file: &Path) -> Option<bool> {
    const TAIL_BYTES: u64 = 128;
    let mut output = footnote_core::state::open_regular_read(file).ok()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use tempfile::TempDir;

    fn make_task(root: &Path, id: &str, output: &str) -> (PathBuf, String) {
        let tasks = root.join("claude").join("tasks");
        fs::create_dir_all(&tasks).unwrap();
        let file = tasks.join(format!("{id}.output"));
        fs::write(&file, output).unwrap();
        let path = file.to_string_lossy().replace('\\', "/");
        (file, path)
    }

    #[test]
    fn unc_device_and_untrusted_paths_are_rejected_without_touching_fs() {
        let t = TempDir::new().unwrap();
        let state = t.path().join("state");
        let event = json!({"session_id": "s"});
        for cmd in [
            r"cat \\server\share\claude\tasks\b12345678.output",
            "cat //server/share/claude/tasks/b12345678.output",
            r"cat \\?\UNC\server\share\claude\tasks\b12345678.output",
            r"cat \\.\pipe\claude\tasks\b12345678.output",
            r"cat \\?\C:\claude\tasks\b12345678.output",
            r"cat \??\C:\claude\tasks\b12345678.output",
            "cat /??/C:/claude/tasks/b12345678.output",
            "cat ///tmp/claude/tasks/b12345678.output",
            "cat /tmp/claude/../other/tasks/b12345678.output",
            "cat /etc/claude/tasks/b12345678.output",
            "cat /tmp/other/tasks/b12345678.output",
            "cat /tmp/tasks/b12345678.output",
        ] {
            assert!(resolve_task_output(cmd).is_none(), "should reject: {cmd}");
            for _ in 0..2 {
                assert_eq!(
                    second_look_in(Some(&state), &event, cmd, "claude-code", "Bash"),
                    None,
                    "hook should ignore: {cmd}"
                );
            }
            assert!(
                !state.join("lean-read-cache").exists(),
                "must not create state for rejected path: {cmd}"
            );
        }

        let valid = t
            .path()
            .join("claude-1000")
            .join("proj")
            .join("sess")
            .join("tasks")
            .join("b12345678.output");
        let valid_cmd = format!("cat \"{}\"", valid.to_string_lossy().replace('\\', "/"));
        assert!(resolve_task_output(&valid_cmd).is_some(), "{valid_cmd}");
    }

    #[test]
    fn embedded_drive_prefix_is_rejected() {
        let t = TempDir::new().unwrap();
        let state = t.path().join("state");
        let event = json!({"session_id": "s"});
        let base = t.path().to_string_lossy().replace('\\', "/");
        let base = base.trim_end_matches('/');

        for seg in ["c:", "Z:foo", "d:bar"] {
            // Format directly so `PathBuf::join` on Windows does not collapse the test path before we pass it in.
            let embedded_dir = format!("{base}/claude/{seg}/tasks");
            let cmd = format!("cat \"{embedded_dir}/b12345678.output\"");
            assert!(resolve_task_output(&cmd).is_none(), "should reject: {cmd}");
            let direct_dir = format!("{base}/{seg}/tasks");
            assert!(
                no_links_under(t.path(), Path::new(&direct_dir)).is_none(),
                "no_links_under should reject: {direct_dir}"
            );
            for _ in 0..2 {
                assert_eq!(
                    second_look_in(Some(&state), &event, &cmd, "claude-code", "Bash"),
                    None,
                    "hook should ignore: {cmd}"
                );
            }
            assert!(
                !state.join("lean-read-cache").exists(),
                "must not create state for rejected path: {cmd}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_fifo_are_rejected() {
        let t = TempDir::new().unwrap();
        let state = t.path().join("state");
        let event = json!({"session_id": "s"});

        let (real_file, _) = make_task(t.path(), "breal0001", "running\n");
        let tasks = real_file.parent().unwrap();

        // Leaf symlink to a regular running task file.
        let sym_leaf = tasks.join("bsym00001.output");
        std::os::unix::fs::symlink(&real_file, &sym_leaf).unwrap();
        assert_eq!(task_ended(&sym_leaf), None);
        let sym_cmd = format!("cat \"{}\"", sym_leaf.display());
        for _ in 0..2 {
            assert_eq!(
                second_look_in(Some(&state), &event, &sym_cmd, "claude-code", "Bash"),
                None
            );
        }

        // Symlinked `tasks` directory pointing to a real directory.
        let real_dir = t.path().join("real-tasks");
        fs::create_dir_all(&real_dir).unwrap();
        fs::write(real_dir.join("bsymdir01.output"), "running\n").unwrap();
        let link_dir = t.path().join("claude-42").join("tasks");
        fs::create_dir_all(link_dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let sym_dir_cmd = format!("cat \"{}/bsymdir01.output\"", link_dir.display());
        for _ in 0..2 {
            assert_eq!(
                second_look_in(Some(&state), &event, &sym_dir_cmd, "claude-code", "Bash"),
                None
            );
        }

        // FIFO (must not block when opened without a writer).
        let fifo = tasks.join("bfifo0001.output");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path created from `CString` for this call.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
        assert_eq!(task_ended(&fifo), None);
        let fifo_cmd = format!("cat \"{}\"", fifo.display());
        for _ in 0..2 {
            assert_eq!(
                second_look_in(Some(&state), &event, &fifo_cmd, "claude-code", "Bash"),
                None
            );
        }
        assert!(
            !state.join("lean-read-cache").exists(),
            "rejected symlinks/FIFOs must not create marks"
        );
    }

    #[test]
    fn concurrent_second_looks_deny_exactly_once() {
        let t = TempDir::new().unwrap();
        let state = t.path().join("state");
        let event = json!({"session_id": "s"});
        const WORKERS: usize = 8;

        for i in 0..16 {
            let id = format!("brace{i:04}");
            let (_, path) = make_task(t.path(), &id, "compiling\n");
            let cmd = format!("cat \"{path}\"");
            // First look creates the empty marker.
            assert_eq!(
                second_look_in(Some(&state), &event, &cmd, "claude-code", "Bash"),
                None
            );
            let barrier = Arc::new(Barrier::new(WORKERS));
            let handles: Vec<_> = (0..WORKERS)
                .map(|_| {
                    let barrier = Arc::clone(&barrier);
                    let state = state.clone();
                    let event = event.clone();
                    let cmd = cmd.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        second_look_in(Some(&state), &event, &cmd, "claude-code", "Bash").is_some()
                    })
                })
                .collect();
            let denied = handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|&d| d)
                .count();
            assert_eq!(
                denied, 1,
                "task {id}: expected exactly 1 deny, got {denied}"
            );
            assert_eq!(
                second_look_in(Some(&state), &event, &cmd, "claude-code", "Bash"),
                None
            );
        }
    }
}
