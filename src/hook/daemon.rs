use super::{Event, Settings};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const DAEMON_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_ACTIVE_PROBES: usize = 4;
const DAEMON_STALL_BACKOFF_MS: u64 = 15_000;
const MAX_DAEMON_QUERY_BYTES: usize = 512;
const MAX_DAEMON_FILTER_BYTES: usize = 200;
const MAX_DAEMON_ANCHORS: usize = 32;
#[cfg(any(test, feature = "library"))]
const MAX_DAEMON_SEEN: usize = 64;
#[cfg(any(test, feature = "library"))]
const MAX_DAEMON_MODELS: usize = 3;
static DAEMON_SKIP_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

fn bound_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    &s[..s.floor_char_boundary(max_bytes.min(s.len()))]
}

#[cfg(any(test, feature = "library"))]
fn extract_user_request(text: &str) -> Option<&str> {
    let mut last: Option<(usize, &str)> = None;
    for (open, close) in [
        ("<user_request>", "</user_request>"),
        ("<USER_REQUEST>", "</USER_REQUEST>"),
    ] {
        let mut offset = 0;
        while let Some(rel_start) = text[offset..].find(open) {
            let after_open = offset + rel_start + open.len();
            let Some(rel_end) = text[after_open..].find(close) else {
                break;
            };
            let inner = text[after_open..after_open + rel_end].trim();
            if !inner.is_empty() && last.is_none_or(|(prev, _)| after_open >= prev) {
                last = Some((after_open, inner));
            }
            offset = after_open + rel_end + close.len();
        }
    }
    last.map(|(_, inner)| inner)
}

#[cfg(any(test, feature = "library"))]
pub(super) fn bound_skills_query(prompt: &str) -> String {
    let trimmed = prompt.trim();
    if trimmed.len() <= MAX_DAEMON_QUERY_BYTES {
        return trimmed.to_string();
    }
    let effective = extract_user_request(trimmed).unwrap_or(trimmed);
    let built = super::budget::build_recall_query(
        effective,
        &super::budget::extract_task_signals(effective, ""),
    );
    bound_utf8_bytes(&built, MAX_DAEMON_QUERY_BYTES).to_string()
}

#[cfg(any(test, feature = "library"))]
pub(super) fn skills_suggest_args(
    s: &Settings,
    prompt: &str,
    project: &str,
    seen: &[String],
) -> Value {
    skills_args(s, bound_skills_query(prompt), project, seen)
}

#[cfg(any(test, feature = "library"))]
fn skills_args(s: &Settings, query: String, project: &str, seen: &[String]) -> Value {
    let seen: Vec<&str> = seen
        .iter()
        .map(String::as_str)
        .filter(|x| !x.is_empty() && x.len() <= MAX_DAEMON_FILTER_BYTES)
        .take(MAX_DAEMON_SEEN)
        .collect();
    // The daemon refuses the whole call for a model list outside its bounds; null means the models in use.
    let models: Vec<&PathBuf> = s
        .models
        .iter()
        .filter(|m| (1..=MAX_DAEMON_FILTER_BYTES).contains(&m.as_os_str().len()))
        .take(MAX_DAEMON_MODELS)
        .collect();
    json!({
        "query": query,
        "project": bound_utf8_bytes(project, MAX_DAEMON_FILTER_BYTES),
        "seen": seen,
        "model": (!models.is_empty()).then_some(models),
    })
}

fn daemon_now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed().as_millis();
    u64::try_from(elapsed).unwrap_or(u64::MAX).saturating_add(1)
}

pub(super) enum DaemonProbe<T> {
    Ok(T),
    Absent,
    Stalled,
}

fn unix_now_ms() -> u64 {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(ms).unwrap_or(u64::MAX)
}

fn corpus_db_key(db: &Path) -> String {
    let absolute = std::path::absolute(db).unwrap_or_else(|_| db.to_owned());
    let canonical = absolute
        .parent()
        .and_then(|parent| {
            parent.ancestors().find_map(|dir| {
                let base = fs::canonicalize(dir).ok()?;
                Some(base.join(absolute.strip_prefix(dir).ok()?))
            })
        })
        .unwrap_or(absolute);
    let digest = footnote_core::hash(footnote_core::path_hash_key(&canonical).as_bytes());
    digest.get(..16).unwrap_or(&digest).to_string()
}

pub(super) fn backoff_path(state: &Path, db: &Path) -> PathBuf {
    state
        .join("memory-hook")
        .join("daemon-backoff")
        .join(corpus_db_key(db))
}

fn read_backoff_until(path: &Path, unix_now: u64) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_file()
        || footnote_core::is_link_meta(&meta)
        || footnote_core::no_links(path).is_err()
    {
        return 0;
    }
    if meta.len() > 32 {
        let _ = fs::remove_file(path);
        return 0;
    }
    let Ok(text) = fs::read_to_string(path) else {
        return 0;
    };
    let Ok(deadline) = text.trim().parse::<u64>() else {
        let _ = fs::remove_file(path);
        return 0;
    };
    if deadline <= unix_now || deadline > unix_now.saturating_add(DAEMON_STALL_BACKOFF_MS) {
        let _ = fs::remove_file(path);
        return 0;
    }
    deadline
}

fn write_backoff_until(path: &Path, deadline_ms: u64) {
    if footnote_core::no_links(path).is_err() {
        return;
    }
    if let Some(parent) = path.parent()
        && crate::state::ensure_private_dir(parent).is_err()
    {
        return;
    }
    let _ = crate::atomic::write_bytes_atomic(path, deadline_ms.to_string().as_bytes());
}

fn clear_backoff(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_file()
        && !footnote_core::is_link_meta(&meta)
        && footnote_core::no_links(path).is_ok()
    {
        let _ = fs::remove_file(path);
    }
}

fn record_probe_outcome<T>(
    outcome: std::result::Result<Option<Result<T>>, std::sync::mpsc::RecvTimeoutError>,
    backoff_file: Option<&Path>,
    skip_until_ms: &AtomicU64,
    mono_now_ms: u64,
    unix_now: u64,
) -> DaemonProbe<T> {
    match outcome {
        Ok(Some(Ok(v))) => {
            skip_until_ms.store(0, Ordering::Relaxed);
            if let Some(bp) = backoff_file {
                clear_backoff(bp);
            }
            DaemonProbe::Ok(v)
        }
        Ok(None) => DaemonProbe::Absent,
        // A tool-level error (`daemon: ...` from `parse_tool_reply`) is the tool failing, not the daemon stalling.
        Ok(Some(Err(ref err))) if err.to_string().starts_with("daemon: ") => DaemonProbe::Stalled,
        Ok(Some(Err(_))) | Err(_) => {
            skip_until_ms.store(
                mono_now_ms.saturating_add(DAEMON_STALL_BACKOFF_MS),
                Ordering::Relaxed,
            );
            if let Some(bp) = backoff_file {
                write_backoff_until(bp, unix_now.saturating_add(DAEMON_STALL_BACKOFF_MS));
            }
            DaemonProbe::Stalled
        }
    }
}

#[cfg(test)]
pub(super) fn probe_daemon_with<T: Send + 'static>(
    db: &Path,
    timeout: Duration,
    skip_until_ms: &AtomicU64,
    now_ms: u64,
    call: impl FnOnce(&interprocess::local_socket::Stream) -> Result<T> + Send + 'static,
) -> DaemonProbe<T> {
    probe_daemon_with_backoff(db, None, timeout, skip_until_ms, now_ms, 0, |stream, _| {
        call(stream)
    })
}

struct ProbeSlot<'a>(&'a AtomicUsize);

impl<'a> ProbeSlot<'a> {
    fn acquire(active: &'a AtomicUsize) -> Option<Self> {
        active
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_ACTIVE_PROBES).then_some(count + 1)
            })
            .ok()
            .map(|_| Self(active))
    }
}

impl Drop for ProbeSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) fn probe_daemon_with_backoff<T: Send + 'static>(
    db: &Path,
    backoff_file: Option<&Path>,
    timeout: Duration,
    skip_until_ms: &AtomicU64,
    mono_now_ms: u64,
    unix_now: u64,
    call: impl FnOnce(&interprocess::local_socket::Stream, Instant) -> Result<T> + Send + 'static,
) -> DaemonProbe<T> {
    let resident_db = db.to_path_buf();
    probe_streaming(
        move || crate::daemon::connect(&resident_db).ok(),
        backoff_file,
        timeout,
        skip_until_ms,
        mono_now_ms,
        unix_now,
        move |stream, deadline, _| call(stream, deadline),
        |_, _| {},
    )
}

enum ProbeMessage<T> {
    Reply(usize, Result<Value>),
    Done(Option<Result<T>>),
}

/// [`probe_daemon_with_backoff`] for an exchange with several replies: each one `call` emits reaches `on_reply`, even
/// when the probe then ends `Stalled` because a later one never came.
#[allow(clippy::too_many_arguments)]
pub(super) fn probe_streaming<S, T: Send + 'static>(
    connect: impl FnOnce() -> Option<S> + Send + 'static,
    backoff_file: Option<&Path>,
    timeout: Duration,
    skip_until_ms: &AtomicU64,
    mono_now_ms: u64,
    unix_now: u64,
    call: impl FnOnce(&S, Instant, &mut crate::daemon::OnReply) -> Result<T> + Send + 'static,
    mut on_reply: impl FnMut(usize, Result<Value>),
) -> DaemonProbe<T> {
    if mono_now_ms < skip_until_ms.load(Ordering::Relaxed) {
        return DaemonProbe::Stalled;
    }
    if let Some(bp) = backoff_file {
        let disk_until = read_backoff_until(bp, unix_now);
        if disk_until > unix_now {
            let remaining = disk_until
                .saturating_sub(unix_now)
                .min(DAEMON_STALL_BACKOFF_MS);
            skip_until_ms.store(mono_now_ms.saturating_add(remaining), Ordering::Relaxed);
            return DaemonProbe::Stalled;
        }
    }
    static ACTIVE_PROBES: AtomicUsize = AtomicUsize::new(0);
    let Some(slot) = ProbeSlot::acquire(&ACTIVE_PROBES) else {
        return DaemonProbe::Stalled;
    };
    let deadline = Instant::now() + timeout;
    let (send, recv) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new().spawn(move || {
        let outcome = connect().map(|stream| {
            call(&stream, deadline, &mut |index, reply| {
                let _ = send.send(ProbeMessage::Reply(index, reply));
            })
        });
        drop(slot);
        let _ = send.send(ProbeMessage::Done(outcome));
    });
    let outcome = match worker {
        Ok(_) => loop {
            match recv.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(ProbeMessage::Reply(index, reply)) => on_reply(index, reply),
                Ok(ProbeMessage::Done(outcome)) => break Ok(outcome),
                Err(e) => break Err(e),
            }
        },
        Err(_) => Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
    };
    record_probe_outcome(outcome, backoff_file, skip_until_ms, mono_now_ms, unix_now)
}

#[cfg(windows)]
pub(super) fn windows_arg(arg: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let (mut out, mut slashes) = (vec![b'"' as u16], 0);
    for c in arg.encode_wide() {
        if c == b'\\' as u16 {
            slashes += 1;
            continue;
        }
        out.extend(std::iter::repeat_n(
            b'\\' as u16,
            if c == b'"' as u16 {
                slashes * 2 + 1
            } else {
                slashes
            },
        ));
        slashes = 0;
        out.push(c);
    }
    out.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    out.push(b'"' as u16);
    out
}

/// Spawn a detached background command on Windows with `bInheritHandles = FALSE`.
///
/// Only `command.get_program()` and `command.get_args()` are forwarded to `CreateProcessW`
/// (`lpEnvironment = null`, inheriting the parent environment). Explicit `.env(...)` /
/// `.env_remove(...)` and `.current_dir(...)` overrides are rejected.
///
/// # Limitation
/// `Command::env_clear()` is invisible to `std::process::Command::get_envs()`, so calling
/// `env_clear()` alone is not detected and the child still inherits the parent environment on
/// Windows. Signature kept as `&mut Command` to avoid churning callers in other modules; do not
/// pass commands that rely on `env_clear()`.
#[cfg(windows)]
pub(crate) fn spawn_background(command: &mut Command) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION,
            STARTUPINFOW,
        },
    };
    // Note: `Command::env_clear()` is not visible in `get_envs()`, so Windows still inherits
    // the parent environment when callers only invoke `env_clear()`.
    anyhow::ensure!(
        command.get_envs().next().is_none(),
        "background command cannot set environment overrides on Windows"
    );
    anyhow::ensure!(
        command.get_current_dir().is_none(),
        "background command cannot set a working directory override on Windows"
    );
    let exe: Vec<u16> = command.get_program().encode_wide().chain(Some(0)).collect();
    let mut line = windows_arg(command.get_program());
    for arg in command.get_args() {
        line.push(b' ' as u16);
        line.extend(windows_arg(arg));
    }
    anyhow::ensure!(!line.contains(&0), "background command contains NUL");
    line.push(0);
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    // Command::spawn still let the surrounding agent's inheritable pipes reach this child on Windows.
    // CreateProcessW with bInheritHandles=FALSE prevents that, including handles other than stdin/out/err.
    // SAFETY: UTF-16 buffers are NUL-terminated and live through the call; both structs are initialized.
    let created = unsafe {
        CreateProcessW(
            exe.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut process,
        )
    };
    if created == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: a successful CreateProcessW returned these two owned handles. The child owns its own lifetime.
    unsafe {
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn spawn_background(command: &mut Command) -> Result<()> {
    use std::process::Stdio;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    // A long-lived caller (the MCP server) would keep each finished child as a zombie: a thread reaps it. When the caller
    // exits first, the child is re-parented to init, which reaps it.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub(super) fn embed_in_background(s: &Settings, db: &Path) -> Result<()> {
    embed_in_background_with_exe(s, db, || std::env::current_exe().map_err(Into::into))
}

pub(super) fn embed_in_background_with_exe(
    s: &Settings,
    db: &Path,
    exe: impl FnOnce() -> Result<std::path::PathBuf>,
) -> Result<()> {
    if s.models.is_empty() || !db.exists() {
        return Ok(());
    }
    if s.models.iter().all(|m| m.join("model.gguf").exists())
        && !footnote_search::gguf_runtime_ready()
    {
        return Ok(());
    }
    embed_if_behind(
        db,
        &s.models,
        crate::app::open(db, false).ok().as_ref(),
        exe,
    )
}

/// Spawns `footnote hook embed` unless `ro` shows that `models` have every vector and nothing waits in the queue.
/// Without a readable database the worker is spawned.
pub(super) fn embed_if_behind(
    db: &Path,
    models: &[PathBuf],
    ro: Option<&rusqlite::Connection>,
    exe: impl FnOnce() -> Result<PathBuf>,
) -> Result<()> {
    debug_assert!(db.exists() && !models.is_empty());
    if let Some(ro) = ro
        && matches!(crate::semantic::needs_rebuild(ro, models), Ok(false))
        && matches!(has_queued_embeds(ro), Ok(false))
    {
        return Ok(());
    }
    spawn_background(Command::new(exe()?).args(["hook", "embed"]))?;
    Ok(())
}

/// `has_pending_async_embeds` or `has_failed_async_embeds`, in one query.
fn has_queued_embeds(c: &rusqlite::Connection) -> Result<bool> {
    let table: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='async_embed_queue')",
        [],
        |r| r.get(0),
    )?;
    if !table {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM async_embed_queue WHERE status IN ('pending', 'in_progress', 'failed'))",
        [],
        |r| r.get(0),
    )?)
}

/// Spawn `footnote hook embed` in the background when configured loadable memory models have
/// pending/failed queue jobs or missing vectors. Returns `true` only if a background worker spawned.
#[cfg(feature = "memory")]
pub(crate) fn spawn_memory_backfill_if_needed(state: &Path) -> bool {
    let Ok(s) = super::Settings::load(state) else {
        return false;
    };
    if !s.enabled || s.models.is_empty() {
        return false;
    }
    let db = s.db(state);
    if !db.exists() {
        return false;
    }
    let loadable = crate::async_embed::loadable_models(state, &s.models);
    if loadable.is_empty() {
        return false;
    }
    if let Ok(ro) = crate::app::open(&db, false)
        && matches!(crate::semantic::needs_rebuild(&ro, &loadable), Ok(false))
        && matches!(crate::memory::has_pending_async_embeds(&ro), Ok(false))
        && matches!(crate::memory::has_failed_async_embeds(&ro), Ok(false))
    {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut cmd = Command::new(exe);
    cmd.args(["hook", "embed"]);
    spawn_background(&mut cmd).is_ok()
}

pub(super) fn recall_args(
    s: &Settings,
    project: &str,
    query: &str,
    anchors: &[String],
    limit: usize,
) -> Value {
    let anchors: Vec<&str> = anchors
        .iter()
        .map(String::as_str)
        .filter(|a| !a.is_empty() && a.len() <= MAX_DAEMON_FILTER_BYTES)
        .take(MAX_DAEMON_ANCHORS)
        .collect();
    json!({
        "query": bound_utf8_bytes(query, MAX_DAEMON_QUERY_BYTES),
        "project": bound_utf8_bytes(project, MAX_DAEMON_FILTER_BYTES),
        "limit": limit,
        "model": s.models,
        "infer_tags": s.infer_tags,
        "anchors": anchors,
    })
}

pub(super) fn recall_local(
    db: &Path,
    s: &Settings,
    project: &str,
    query: &str,
    anchors: &[String],
    limit: usize,
) -> Result<Value> {
    let c = crate::app::open(db, false)?;
    let tags = if s.infer_tags {
        crate::memory::prompt_tags(&c, query, Some(project))?
    } else {
        vec![]
    };
    crate::mcp_shared::recall_around_anchors(&c, query, project, limit, &[], &tags, anchors, None)
}

pub(super) fn spawn_resident_daemon(s: &Settings, db: &Path) -> Result<()> {
    spawn_background(
        Command::new(std::env::current_exe()?)
            .arg("--db")
            .arg(db)
            .args(["serve", "--mcp", "--daemon", "--idle-seconds"])
            .arg(s.idle_seconds.to_string()),
    )
}

/// Start the daemon for the next prompts. A failed spawn (a locked or just-replaced executable, a process limit) is logged
/// and dropped: the prompt in hand is still answered from the local database (#531).
fn start_daemon_or_log(state: &Path, s: &Settings, db: &Path) {
    best_effort_spawn(
        || spawn_resident_daemon(s, db),
        |e| log_spawn_failure(state, e),
    );
}

pub(super) fn best_effort_spawn(
    spawn: impl FnOnce() -> Result<()>,
    log: impl FnOnce(&anyhow::Error),
) {
    if let Err(e) = spawn() {
        log(&e);
    }
}

/// One `hook.log` line: the time and the outer error only, like `hook::log_line`, so no path or user text lands in it.
fn log_spawn_failure(state: &Path, e: &anyhow::Error) {
    let dir = state.join("memory-hook");
    if crate::state::ensure_private_dir(&dir).is_ok() {
        let line = format!(
            "{} resident daemon spawn failed: {e}",
            time::OffsetDateTime::now_utc().unix_timestamp()
        );
        let _ =
            crate::state::append_line_capped(&dir.join("hook.log"), &line, crate::state::LOG_CAP);
    }
}

/// Whether settings call for a resident daemon: models to keep warm, or (`code` feature) the code-graph pool.
fn resident_daemon_wanted(s: &Settings, model_free: bool) -> bool {
    s.resident && ((model_free && cfg!(feature = "code")) || !s.models.is_empty())
}

/// Start the resident daemon for `db` on behalf of an MCP front-end that found none (#391), under the condition the hook
/// uses: `memory.resident` on and either models configured or, with the `code` feature, none (the daemon still pools the
/// code graph for #597). Without the `code` feature and without models there is nothing to keep warm. `Ok(false)`:
/// nothing was started.
pub(crate) fn start_resident_daemon(db: &Path, model_free: bool) -> Result<bool> {
    if cfg!(test) {
        return Ok(false); // the test harness is not the footnote binary
    }
    let s = Settings::load(&crate::state::state_dir()?).context("settings")?;
    if !resident_daemon_wanted(&s, model_free) {
        return Ok(false);
    }
    spawn_resident_daemon(&s, db)?;
    Ok(true)
}

/// Suggest skills for a prompt: when `memory.resident` is on with configured models, ask the running
/// daemon (`footnote_skills_suggest`) for hybrid + meaning-gated hits (`dense_cosine >= 0.65`),
/// falling back immediately on timeout or missing daemon to local lexical ranking + `COVERAGE` gate (#469).
#[cfg(feature = "library")]
pub(super) fn suggest_skills(
    state: &Path,
    db: &Path,
    s: &Settings,
    prompt: &str,
    project: &str,
    seen: &[String],
) -> Vec<Value> {
    suggest_skills_with(state, db, s, prompt, project, seen, &DAEMON_SKIP_UNTIL_MS)
}

#[cfg(feature = "library")]
pub(super) fn suggest_skills_with(
    state: &Path,
    db: &Path,
    s: &Settings,
    prompt: &str,
    project: &str,
    seen: &[String],
    skip_until_ms: &AtomicU64,
) -> Vec<Value> {
    if s.resident && !s.models.is_empty() {
        let args = skills_suggest_args(s, prompt, project, seen);
        let bp = backoff_path(state, db);
        if let DaemonProbe::Ok(v) = probe_daemon_with_backoff(
            db,
            Some(&bp),
            DAEMON_PROBE_TIMEOUT,
            skip_until_ms,
            daemon_now_ms(),
            unix_now_ms(),
            move |stream, deadline| {
                crate::daemon::probe_one(stream, "footnote_skills_suggest", &args, deadline)
            },
        ) && let Some(list) = v["skills"].as_array()
        {
            return list.clone();
        }
    }
    crate::skills::suggest(state, prompt, project, seen)
}

#[cfg(feature = "code")]
pub(super) fn call_running_daemon(
    state: &Path,
    mem_db: &Path,
    tool: &str,
    args: &Value,
    timeout: Duration,
) -> Option<Value> {
    let tool_name = tool.to_string();
    let args_owned = args.clone();
    let resident_db = mem_db.to_path_buf();
    call_running_daemon_with(
        state,
        mem_db,
        move || crate::daemon::connect(&resident_db).ok(),
        timeout,
        move |stream, deadline| crate::daemon::probe_one(stream, &tool_name, &args_owned, deadline),
    )
}

#[cfg(feature = "code")]
fn call_running_daemon_with<S: Send + 'static>(
    state: &Path,
    mem_db: &Path,
    connect: impl FnOnce() -> Option<S> + Send + 'static,
    timeout: Duration,
    call: impl FnOnce(&S, Instant) -> Result<Value> + Send + 'static,
) -> Option<Value> {
    if !crate::daemon::is_running(state, mem_db) {
        return None;
    }
    hidden_tool_probe(connect, timeout, call)
}

/// A hidden code-tool call (#1139) must never arm the recall backoff: a slow or failing tool is not a stalled recall.
/// It gets its own throwaway skip slot and no backoff file, so it neither reads nor writes the shared state.
#[cfg(feature = "code")]
fn hidden_tool_probe<S: Send + 'static>(
    connect: impl FnOnce() -> Option<S> + Send + 'static,
    timeout: Duration,
    call: impl FnOnce(&S, Instant) -> Result<Value> + Send + 'static,
) -> Option<Value> {
    let private_skip = AtomicU64::new(0);
    match probe_streaming(
        connect,
        None,
        timeout,
        &private_skip,
        daemon_now_ms(),
        unix_now_ms(),
        move |stream, deadline, _| call(stream, deadline),
        |_, _| {},
    ) {
        DaemonProbe::Ok(v) => Some(v),
        DaemonProbe::Absent | DaemonProbe::Stalled => None,
    }
}

#[cfg(feature = "library")]
pub(super) fn decode_pipelined_prompt_replies(
    replies: Vec<Result<Value>>,
) -> (Option<Value>, Option<Vec<Value>>) {
    let mut iter = replies.into_iter();
    let recall_val = iter.next().and_then(Result::ok);
    let skills_val = iter
        .next()
        .and_then(Result::ok)
        .and_then(|v| v["skills"].as_array().cloned());
    (recall_val, skills_val)
}

#[cfg(feature = "library")]
#[allow(clippy::too_many_arguments)]
pub(super) fn recall_and_skills_pipelined(
    state: &Path,
    db: &Path,
    s: &Settings,
    project: &str,
    recall_query: &str,
    anchors: &[String],
    recall_limit: usize,
    prompt: &str,
    seen: &[String],
) -> Result<(Value, Vec<Value>)> {
    recall_and_skills_pipelined_with(
        state,
        db,
        s,
        project,
        recall_query,
        anchors,
        recall_limit,
        prompt,
        seen,
        || start_daemon_or_log(state, s, db),
    )
}

#[cfg(feature = "library")]
#[allow(clippy::too_many_arguments)]
pub(super) fn recall_and_skills_pipelined_with(
    state: &Path,
    db: &Path,
    s: &Settings,
    project: &str,
    recall_query: &str,
    anchors: &[String],
    recall_limit: usize,
    prompt: &str,
    seen: &[String],
    start_daemon: impl FnOnce(),
) -> Result<(Value, Vec<Value>)> {
    let r_args = recall_args(s, project, recall_query, anchors, recall_limit);
    // A long prompt with no request wrapper bounds to the recall query, already built from the same text.
    let trimmed = prompt.trim();
    let reuse = trimmed.len() > MAX_DAEMON_QUERY_BYTES
        && trimmed == prompt
        && extract_user_request(trimmed).is_none();
    let s_args = skills_args(
        s,
        if reuse {
            bound_utf8_bytes(recall_query, MAX_DAEMON_QUERY_BYTES).to_string()
        } else {
            bound_skills_query(prompt)
        },
        project,
        seen,
    );
    let bp = backoff_path(state, db);
    let resident_db = db.to_path_buf();
    // Filled reply by reply: a stall on the second call keeps the first.
    let mut replies: [Option<Result<Value>>; 2] = [None, None];
    let probe = probe_streaming(
        move || crate::daemon::connect(&resident_db).ok(),
        Some(&bp),
        DAEMON_PROBE_TIMEOUT,
        &DAEMON_SKIP_UNTIL_MS,
        daemon_now_ms(),
        unix_now_ms(),
        move |stream, deadline, on_reply| {
            crate::daemon::probe_many(
                stream,
                &[
                    ("footnote_memory_recall", &r_args),
                    ("footnote_skills_suggest", &s_args),
                ],
                deadline,
                on_reply,
            )
        },
        |index, reply| {
            if let Some(slot) = replies.get_mut(index) {
                *slot = Some(reply);
            }
        },
    );
    if matches!(probe, DaemonProbe::Absent) {
        start_daemon();
    }
    let (daemon_recall, daemon_skills) = decode_pipelined_prompt_replies(
        replies
            .into_iter()
            .map(|slot| slot.unwrap_or_else(|| Err(anyhow::anyhow!("missing daemon reply"))))
            .collect(),
    );
    let hits = match daemon_recall {
        Some(v) => v,
        None => recall_local(db, s, project, recall_query, anchors, recall_limit)?,
    };
    let skills = match daemon_skills {
        Some(list) => list,
        None => crate::skills::suggest(state, prompt, project, seen),
    };
    Ok((hits, skills))
}

pub(super) fn recall(
    state: &Path,
    s: &Settings,
    db: &Path,
    project: &str,
    query: &str,
    anchors: &[String],
    limit: usize,
) -> Result<Value> {
    recall_with(state, s, db, project, query, anchors, limit, || {
        start_daemon_or_log(state, s, db)
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn recall_with(
    state: &Path,
    s: &Settings,
    db: &Path,
    project: &str,
    query: &str,
    anchors: &[String],
    limit: usize,
    start_daemon: impl FnOnce(),
) -> Result<Value> {
    recall_with_skip(
        state,
        s,
        db,
        project,
        query,
        anchors,
        limit,
        &DAEMON_SKIP_UNTIL_MS,
        start_daemon,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn recall_with_skip(
    state: &Path,
    s: &Settings,
    db: &Path,
    project: &str,
    query: &str,
    anchors: &[String],
    limit: usize,
    skip_until_ms: &AtomicU64,
    start_daemon: impl FnOnce(),
) -> Result<Value> {
    if s.resident && !s.models.is_empty() {
        let args = recall_args(s, project, query, anchors, limit);
        let bp = backoff_path(state, db);
        // A stalled daemon must not hold up the user's prompt or keep its connection open.
        match probe_daemon_with_backoff(
            db,
            Some(&bp),
            DAEMON_PROBE_TIMEOUT,
            skip_until_ms,
            daemon_now_ms(),
            unix_now_ms(),
            move |stream, deadline| {
                crate::daemon::probe_one(stream, "footnote_memory_recall", &args, deadline)
            },
        ) {
            DaemonProbe::Ok(value) => return Ok(value),
            // No daemon: start one for the next prompts; this one is answered by keyword.
            DaemonProbe::Absent => start_daemon(),
            // A daemon is there but late (still loading its models after a start, or busy) or it failed this call: answer
            // by keyword and leave it alone. Another daemon would take its socket over (on Unix the new listener replaces
            // the socket file) and leave this one holding its models with no new connection.
            DaemonProbe::Stalled => {}
        }
    }
    recall_local(db, s, project, query, anchors, limit)
}

pub(super) fn follow_up_topic(e: &Event, project: &str) -> Option<String> {
    use std::io::{Seek, SeekFrom};
    let prompt = e.prompt.trim();
    if matches!(project, "" | "global" | "personal")
        || prompt.len() > 500
        || !prompt
            .to_lowercase()
            .split(|c: char| !c.is_alphabetic())
            .any(|word| {
                matches!(
                    word,
                    "it" | "this"
                        | "that"
                        | "these"
                        | "those"
                        | "them"
                        | "continue"
                        | "same"
                        | "ça"
                        | "cela"
                        | "suite"
                        | "poursuis"
                )
            })
    {
        return None;
    }
    let path = Path::new(&e.transcript);
    if path.extension()?.to_str()? != "jsonl" || path.file_stem()?.to_str()? != e.session {
        return None;
    }
    const TAIL_BYTES: u64 = 512 * 1024;
    let mut file = fs::File::open(path).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut bytes).ok()?;
    let mut current_prompt_seen = false;
    for line in bytes.split(|&b| b == b'\n').rev() {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if row["sessionId"] != e.session || row["isSidechain"] == true || row["isMeta"] == true {
            continue;
        }
        let content = &row["message"]["content"];
        if row["type"] == "user" {
            let user = content.as_str().or_else(|| {
                content.as_array()?.iter().find_map(|block| {
                    (block["type"] == "text")
                        .then(|| block["text"].as_str())
                        .flatten()
                })
            });
            if let Some(user) = user {
                if !current_prompt_seen && user.trim() == prompt {
                    current_prompt_seen = true;
                    continue;
                }
                return None;
            }
        }
        if row["type"] != "assistant" || row["message"]["stop_reason"] != "end_turn" {
            continue;
        }
        let cwd = row["cwd"]
            .as_str()
            .map(footnote_core::path_map::map_host_path)?;
        if Path::new(&cwd) != Path::new(&e.cwd) {
            return None;
        }
        // Only unambiguous, explicit project commands. Surrounding prose is never searched.
        let mut topics = std::collections::BTreeSet::new();
        for text in content
            .as_array()?
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
        {
            for inline in text.split('`').skip(1).step_by(2) {
                let Some((command, action)) = inline.split_once(' ') else {
                    continue;
                };
                if command.eq_ignore_ascii_case(project)
                    && action.len() <= 64
                    && action.contains('-')
                    && action.split('-').all(|part| {
                        part.len() >= 2 && part.bytes().all(|b| b.is_ascii_alphanumeric())
                    })
                {
                    topics.insert(action.to_ascii_lowercase().replace('-', " "));
                }
            }
        }
        return (topics.len() == 1)
            .then(|| topics.into_iter().next())
            .flatten();
    }
    None
}

pub(super) fn follow_up_hits(
    s: &Settings,
    e: &Event,
    db: &Path,
    project: &str,
    shown: &[i64],
) -> Option<Vec<Value>> {
    let topic = follow_up_topic(e, project)?;
    let c = crate::app::open(db, false).ok()?;
    let tags = if s.infer_tags {
        crate::memory::prompt_tags(&c, &topic, Some(project)).ok()?
    } else {
        vec![]
    };
    let results = crate::memory::recall(&c, &topic, Some(project), 20, &[], &tags).ok()?;
    let mut matches: Vec<_> = results["memories"]
        .as_array()?
        .iter()
        .filter(|m| {
            m["scope"] == project
                && m["id"].as_i64().is_some_and(|id| !shown.contains(&id))
                && m["text"].as_str().is_some_and(|body| {
                    topic.split_whitespace().all(|term| {
                        body.split(|c: char| !c.is_ascii_alphanumeric())
                            .any(|word| word.eq_ignore_ascii_case(term))
                    })
                })
        })
        .cloned()
        .collect();
    if let Some(index) = matches.iter().position(|m| {
        m["tags"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|tag| tag == "locked"))
    }) {
        // Keep one matching locked decision ahead of regular topical hits.
        matches[..=index].rotate_right(1);
    }
    (!matches.is_empty()).then_some(matches)
}

#[cfg(test)]
mod resident_wanted_tests {
    use super::*;

    #[test]
    fn probe_slots_are_bounded_and_reusable() {
        let active = AtomicUsize::new(0);
        let mut slots: Vec<_> = (0..MAX_ACTIVE_PROBES)
            .map(|_| ProbeSlot::acquire(&active).unwrap())
            .collect();
        assert!(ProbeSlot::acquire(&active).is_none());
        drop(slots.pop());
        assert!(ProbeSlot::acquire(&active).is_some());
        drop(slots);
        assert_eq!(active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_tool_level_error_does_not_arm_the_recall_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let bp = dir.path().join("backoff");
        let skip = AtomicU64::new(0);
        let probe: DaemonProbe<()> = record_probe_outcome(
            Ok(Some(Err(anyhow::anyhow!("daemon: tool failed")))),
            Some(&bp),
            &skip,
            100,
            1_700_000_000_000,
        );
        assert!(matches!(probe, DaemonProbe::Stalled));
        assert_eq!(skip.load(Ordering::Relaxed), 0);
        assert!(!bp.exists());
        let probe: DaemonProbe<()> = record_probe_outcome(
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            Some(&bp),
            &skip,
            100,
            1_700_000_000_000,
        );
        assert!(matches!(probe, DaemonProbe::Stalled));
        assert!(skip.load(Ordering::Relaxed) > 100);
        assert!(bp.is_file(), "a real stall still arms the backoff");
    }

    #[cfg(feature = "code")]
    #[test]
    fn hidden_tool_errors_and_timeouts_leave_recall_reachable() {
        DAEMON_SKIP_UNTIL_MS.store(0, Ordering::Relaxed);
        let failed = hidden_tool_probe(
            || Some(()),
            Duration::from_millis(250),
            |_, _| Err(anyhow::anyhow!("daemon: isError")),
        );
        assert!(failed.is_none());
        let slow = hidden_tool_probe(
            || Some(()),
            Duration::from_millis(50),
            |_, _| {
                std::thread::sleep(Duration::from_millis(300));
                Ok(Value::Null)
            },
        );
        assert!(slow.is_none());
        assert_eq!(DAEMON_SKIP_UNTIL_MS.load(Ordering::Relaxed), 0);
        // The recall path shares that slot: it must still reach its daemon.
        let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&reached);
        let probe: DaemonProbe<()> = probe_streaming(
            move || {
                flag.store(true, Ordering::Relaxed);
                Some(())
            },
            None,
            Duration::from_secs(1),
            &DAEMON_SKIP_UNTIL_MS,
            daemon_now_ms(),
            unix_now_ms(),
            |_, _, _| Ok(()),
            |_, _| {},
        );
        assert!(matches!(probe, DaemonProbe::Ok(())));
        assert!(reached.load(Ordering::Relaxed));
    }

    #[cfg(feature = "library")]
    #[test]
    fn skills_args_keep_the_model_list_within_the_daemon_bounds() {
        let mut s = Settings::default();
        let long = PathBuf::from("m".repeat(MAX_DAEMON_FILTER_BYTES + 1));
        let fits = PathBuf::from("m".repeat(MAX_DAEMON_FILTER_BYTES));
        s.models = vec![
            long.clone(),
            "a".into(),
            fits.clone(),
            "b".into(),
            "c".into(),
        ];
        let args = skills_args(&s, "q".into(), "proj", &[]);
        assert_eq!(args["model"], json!(["a", fits, "b"]));

        // Nothing sendable: null makes the daemon use the models in use, an empty list is refused.
        for models in [vec![long], vec![]] {
            s.models = models;
            assert!(skills_args(&s, "q".into(), "proj", &[])["model"].is_null());
        }
    }

    #[test]
    fn model_free_install_wants_a_daemon_only_for_the_code_pool() {
        let mut s = Settings::default();
        s.models.clear();
        s.resident = true;
        assert_eq!(resident_daemon_wanted(&s, true), cfg!(feature = "code"));
        assert!(
            !resident_daemon_wanted(&s, false),
            "no respawn after a stop"
        );
        s.models = vec!["m".into()];
        assert!(resident_daemon_wanted(&s, false));
        s.resident = false;
        assert!(!resident_daemon_wanted(&s, true));
        s.models.clear();
        assert!(!resident_daemon_wanted(&s, true));
    }

    #[test]
    fn persisted_backoff_short_circuits_fresh_probe_expires_and_clears_on_ok() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let db = state.join("memory.db");
        let pid_file = state.join("daemon.pid");
        fs::write(&pid_file, "12345").unwrap();
        let bp = backoff_path(&state, &db);
        let unix_now = 1_700_000_000_000_u64;

        // Simulate a stalled probe persisting the 15s deadline.
        let skip_first = AtomicU64::new(0);
        let stalled: DaemonProbe<()> = record_probe_outcome(
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            Some(&bp),
            &skip_first,
            100,
            unix_now,
        );
        assert!(matches!(stalled, DaemonProbe::Stalled));
        assert!(bp.is_file());
        assert_eq!(fs::read_to_string(&pid_file).unwrap(), "12345");

        // A fresh process (fresh AtomicU64 = 0) within the window short-circuits immediately.
        let skip_second = AtomicU64::new(0);
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called_clone = called.clone();
        let short_circuited: DaemonProbe<()> = probe_daemon_with_backoff(
            &db,
            Some(&bp),
            Duration::from_millis(200),
            &skip_second,
            1,
            unix_now + 5_000,
            move |_, _| {
                called_clone.store(true, Ordering::Relaxed);
                Ok(())
            },
        );
        assert!(matches!(short_circuited, DaemonProbe::Stalled));
        assert!(!called.load(Ordering::Relaxed));
        assert!(skip_second.load(Ordering::Relaxed) > 1);

        // Once expired, the file is removed and the probe runs (Absent since no listener exists).
        let skip_expired = AtomicU64::new(0);
        let expired: DaemonProbe<()> = probe_daemon_with_backoff(
            &db,
            Some(&bp),
            Duration::from_secs(2),
            &skip_expired,
            1,
            unix_now + DAEMON_STALL_BACKOFF_MS,
            |_, _| Ok(()),
        );
        assert!(matches!(expired, DaemonProbe::Absent));
        assert!(!bp.exists());

        // A subsequent Ok clears an active backoff file and resets the atomic deadline.
        write_backoff_until(&bp, unix_now + 10_000);
        let skip_ok = AtomicU64::new(99_999);
        let ok: DaemonProbe<u32> =
            record_probe_outcome(Ok(Some(Ok(7))), Some(&bp), &skip_ok, 1, unix_now);
        assert!(matches!(ok, DaemonProbe::Ok(7)));
        assert_eq!(skip_ok.load(Ordering::Relaxed), 0);
        assert!(!bp.exists());

        // A clock-skewed deadline beyond the 15s window is discarded safely.
        write_backoff_until(&bp, unix_now + DAEMON_STALL_BACKOFF_MS * 10);
        assert_eq!(read_backoff_until(&bp, unix_now), 0);
        assert!(!bp.exists());
        assert_eq!(fs::read_to_string(&pid_file).unwrap(), "12345");
    }

    #[cfg(windows)]
    #[test]
    fn windows_spawn_background_rejects_env_and_cwd_overrides() {
        let t = tempfile::tempdir().unwrap();
        let mut with_env = Command::new("nonexistent-footnote-test-exe");
        with_env.env("FOOTNOTE_STATE_DIR", t.path());
        let env_err = spawn_background(&mut with_env).unwrap_err().to_string();
        assert!(env_err.contains("environment"), "{env_err}");

        let mut with_cwd = Command::new("nonexistent-footnote-test-exe");
        with_cwd.current_dir(t.path());
        let cwd_err = spawn_background(&mut with_cwd).unwrap_err().to_string();
        assert!(cwd_err.contains("working directory"), "{cwd_err}");
    }

    #[test]
    fn spawn_failure_logs_to_state_and_rotates_past_cap() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let dir = state.join("memory-hook");
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("hook.log");
        let old = dir.join("hook.log.old");
        let initial = vec![b'x'; crate::state::LOG_CAP as usize + 1];
        fs::write(&log, &initial).unwrap();

        log_spawn_failure(&state, &anyhow::anyhow!("spawn boom"));

        assert_eq!(fs::read(&old).unwrap().len(), initial.len());
        let active = fs::read_to_string(&log).unwrap();
        assert!(
            active.contains("resident daemon spawn failed: spawn boom"),
            "{active}"
        );
        assert!(active.len() < 256, "{active}");
    }

    #[test]
    fn recall_with_skip_uses_state_backoff_path_not_db_parent() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let db_dir = t.path().join("custom-db");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&db_dir).unwrap();
        let db = db_dir.join("memory.db");
        let conn = crate::app::open(&db, true).unwrap();
        drop(conn);

        let state_bp = backoff_path(&state, &db);
        write_backoff_until(&state_bp, unix_now_ms() + DAEMON_STALL_BACKOFF_MS);
        let s = Settings {
            resident: true,
            models: vec!["test-model".into()],
            ..Default::default()
        };
        let skip = AtomicU64::new(0);
        let started = std::cell::Cell::new(false);

        recall_with_skip(&state, &s, &db, "proj", "query", &[], 4, &skip, || {
            started.set(true);
        })
        .unwrap();

        assert!(
            !started.get(),
            "active backoff under state must short-circuit as Stalled instead of spawning"
        );
        assert!(skip.load(Ordering::Relaxed) > 0);
        assert!(!backoff_path(&db_dir, &db).exists());
        assert!(state_bp.is_file());
    }

    #[cfg(feature = "code")]
    #[test]
    fn call_running_daemon_gates_on_target_corpus_lock_not_daemon_pid() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db1 = state.join("corpus1.db");
        let db2 = state.join("corpus2.db");
        fs::write(&db1, b"").unwrap();
        fs::write(&db2, b"").unwrap();

        // Stale daemon.pid without a held lock for db2 must not dial.
        fs::write(state.join("daemon.pid"), "12345").unwrap();
        let dialed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dialed_c = dialed.clone();
        let res = call_running_daemon_with(
            state,
            &db2,
            move || {
                dialed_c.store(true, Ordering::Relaxed);
                Some(())
            },
            Duration::from_secs(1),
            |_, _| Ok(json!({"ok": true})),
        );
        assert!(res.is_none());
        assert!(!dialed.load(Ordering::Relaxed));

        // Daemon 1 exits (removing daemon.pid) and holds its own lock only; db2 still must not dial.
        fs::remove_file(state.join("daemon.pid")).unwrap();
        let lock1_path = state.join(format!("{}.lock", crate::daemon::endpoint_name(&db1)));
        let lock1 = footnote_core::state::open_lock_file(&lock1_path).unwrap();
        lock1.try_lock().unwrap();
        let _guard1 = footnote_core::state::FileUnlockGuard(lock1);
        let dialed_c = dialed.clone();
        let res = call_running_daemon_with(
            state,
            &db2,
            move || {
                dialed_c.store(true, Ordering::Relaxed);
                Some(())
            },
            Duration::from_secs(1),
            |_, _| Ok(json!({"ok": true})),
        );
        assert!(res.is_none());
        assert!(!dialed.load(Ordering::Relaxed));

        // Daemon 2 stays alive holding db2's lock with no daemon.pid: must dial and return reply.
        let lock2_path = state.join(format!("{}.lock", crate::daemon::endpoint_name(&db2)));
        let lock2 = footnote_core::state::open_lock_file(&lock2_path).unwrap();
        lock2.try_lock().unwrap();
        let _guard2 = footnote_core::state::FileUnlockGuard(lock2);
        let dialed_c = dialed.clone();
        let res = call_running_daemon_with(
            state,
            &db2,
            move || {
                dialed_c.store(true, Ordering::Relaxed);
                Some(())
            },
            Duration::from_secs(1),
            |_, _| Ok(json!({"ok": true})),
        );
        assert_eq!(res, Some(json!({"ok": true})));
        assert!(dialed.load(Ordering::Relaxed));
    }
}
