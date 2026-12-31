//! One shared, resident daemon per corpus, reachable by every agent.
//!
//! Transport is a local socket: a named pipe on Windows (`\\.\pipe\...`, local
//! only, owner-scoped) or a Unix domain socket elsewhere. There is no TCP port.
//! The first line on every connection is a token handshake read from a per-user
//! file, so a local process that guesses the endpoint still cannot talk to it.
//!
//! Agents never manage this process: their MCP entry points at `footnote
//! mcp`, which connects to the daemon and starts it when none answers (#391). That is what makes
//! one warm corpus shared by Claude Code, Codex and Gemini at the same time.
use crate::mcp::{Shared, session_loop};
use anyhow::{Context, Result};
use footnote_core::state::FileUnlockGuard;
#[cfg(not(windows))]
use interprocess::local_socket::GenericFilePath;
#[cfg(windows)]
use interprocess::local_socket::GenericNamespaced;
use interprocess::local_socket::{ListenerOptions, Name, Stream, prelude::*};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel},
    },
    time::{Duration, Instant},
};

struct SessionGuard;
impl SessionGuard {
    fn acquire() -> Option<Self> {
        // Not `then_some`: it would build a `Self` eagerly and its `Drop` would release a slot never taken.
        if acquire_slot(&ACTIVE, &STOPPING) {
            Some(Self)
        } else {
            None
        }
    }
}

/// Take a session slot unless the daemon is full or committed to exiting.
fn acquire_slot(active: &AtomicUsize, stopping: &AtomicBool) -> bool {
    // Count first, then look at `stopping`: paired (SeqCst) with `begin_exit`, either it sees this slot or this sees it.
    if active.fetch_add(1, Ordering::SeqCst) >= MAX_SESSIONS || stopping.load(Ordering::SeqCst) {
        active.fetch_sub(1, Ordering::SeqCst);
        return false;
    }
    true
}

/// Commit to exiting: stop admitting sessions, then confirm nothing is open or running. If something is, resume
/// admitting and report `false` (#719).
fn begin_exit(stopping: &AtomicBool, active: &AtomicUsize, in_flight: &AtomicUsize) -> bool {
    stopping.store(true, Ordering::SeqCst);
    if active.load(Ordering::SeqCst) == 0 && in_flight.load(Ordering::SeqCst) == 0 {
        return true;
    }
    stopping.store(false, Ordering::SeqCst);
    false
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Some(started) = STARTED.get() {
            LAST_END.store(started.elapsed().as_secs(), Ordering::SeqCst);
        }
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) const DEFAULT_IDLE_SECONDS: u64 = 1800;
const BULK_IDLE_DURATION: Duration = Duration::from_secs(30);

/// Return freed Rust memory to the OS when mimalloc is the allocator (#964). `footnote-search` trims the system heap after
/// each unload; that call does not reach mimalloc's pages. `mi_collect` covers the calling thread's heap and abandoned
/// pages; blocks owned by other live threads go back when those threads next allocate or exit.
pub(crate) fn trim_rust_allocator() {
    #[cfg(feature = "mimalloc")]
    {
        // SAFETY: `void mi_collect(bool force)` is a C function of the mimalloc library linked by the `mimalloc` crate.
        unsafe extern "C" {
            fn mi_collect(force: bool);
        }
        // SAFETY: `mi_collect` takes a flag and no pointers, and may be called from any thread.
        unsafe { mi_collect(true) };
    }
}

fn idle_state(
    mcp_in_flight: usize,
    bg_active: usize,
    mcp_last: u64,
    bg_last: u64,
    started_at: u64,
) -> (u64, usize) {
    (
        mcp_last.max(bg_last).max(started_at),
        mcp_in_flight.saturating_add(bg_active),
    )
}

fn trim_idle_caches(idle: Option<Duration>, started_at: u64, unloaded: &mut Option<u64>) {
    if footnote_search::semantic::unload_idle_bulk(BULK_IDLE_DURATION) > 0 {
        trim_rust_allocator();
    }
    #[cfg(feature = "memory")]
    let (bg_active, bg_last) = (
        crate::async_embed::ACTIVE_DRAINS.load(Ordering::SeqCst),
        crate::async_embed::LAST_ACTIVITY.load(Ordering::SeqCst),
    );
    #[cfg(not(feature = "memory"))]
    let (bg_active, bg_last) = (0, 0);
    let (last, in_flight) = idle_state(
        crate::mcp::IN_FLIGHT.load(Ordering::SeqCst),
        bg_active,
        crate::mcp::LAST_REQUEST.load(Ordering::SeqCst),
        bg_last,
        started_at,
    );
    trim_idle_caches_with_state(idle, last, in_flight, unloaded);
}

fn trim_idle_caches_with_state(
    idle: Option<Duration>,
    last: u64,
    in_flight: usize,
    unloaded: &mut Option<u64>,
) {
    if unload_due(idle, footnote_core::now_secs(), last, in_flight, unloaded) {
        footnote_search::lexical::flush_idle_tails();
        footnote_search::semantic::unload();
        crate::app::reader_pool::clear();
        footnote_core::stamped::clear();
        #[cfg(feature = "code")]
        crate::code_pool::global_pool().clear();
        #[cfg(feature = "code")]
        footnote_code::Freshness::clear_check_cache();
        #[cfg(feature = "code")]
        footnote_code::clear_rust_replay_cache();
        // Drops the candidate-pool cache and the memory hot index (#983) with the other idle RAM.
        #[cfg(feature = "memory")]
        footnote_memory::clear_candidate_cache();
        // Last, so it also returns what the clears above freed.
        trim_rust_allocator();
    }
}

struct InProcessIdleGuard {
    stop: Option<SyncSender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for InProcessIdleGuard {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_in_process_idle_watcher() -> InProcessIdleGuard {
    let (stop_tx, stop_rx) = sync_channel::<()>(0);
    let handle = std::thread::spawn(move || {
        let mut unloaded = None;
        let started_at = footnote_core::now_secs();
        while let Err(RecvTimeoutError::Timeout) = stop_rx.recv_timeout(Duration::from_secs(5)) {
            trim_idle_caches(None, started_at, &mut unloaded);
        }
    });
    InProcessIdleGuard {
        stop: Some(stop_tx),
        handle: Some(handle),
    }
}

/// A new request completion rearms the watcher, even if a whole idle interval passed between ticks.
fn unload_due(
    idle: Option<Duration>,
    now: u64,
    last: u64,
    in_flight: usize,
    unloaded: &mut Option<u64>,
) -> bool {
    let seconds = idle.map_or(DEFAULT_IDLE_SECONDS, |d| d.as_secs());
    if in_flight != 0 || now.saturating_sub(last) < seconds || *unloaded == Some(last) {
        return false;
    }
    *unloaded = Some(last);
    true
}

#[cfg(windows)]
type Owner = String;
#[cfg(unix)]
type Owner = libc::uid_t;

fn current_owner() -> Result<Owner> {
    #[cfg(windows)]
    return crate::state::current_user_sid_string();
    #[cfg(unix)]
    // SAFETY: geteuid has no arguments or preconditions.
    Ok(unsafe { libc::geteuid() })
}

fn verify_peer(stream: &Stream, owner: &Owner) -> Result<()> {
    // interprocess uses GetNamedPipeClientProcessId on accepted pipes and
    // SO_PEERCRED on Linux (the local equivalent on other Unix systems).
    let peer = stream.peer_creds()?;
    #[cfg(windows)]
    let actual =
        crate::state::process_user_sid_string(peer.pid().context("missing pipe peer PID")?)?;
    #[cfg(unix)]
    let actual = peer.euid().context("missing socket peer UID")?;
    anyhow::ensure!(&actual == owner, "daemon peer belongs to a different user");
    Ok(())
}

const DAEMONS_DIR: &str = "daemons";
const MAX_DAEMON_RECORD_BYTES: u64 = 512;

fn daemons_dir(state: &Path) -> std::path::PathBuf {
    state.join(DAEMONS_DIR)
}

fn instance_record_name(pid: u32, process_start: Option<u64>) -> String {
    match process_start {
        Some(start) => format!("{pid}-{start}.json"),
        None => format!("{pid}.json"),
    }
}

fn instance_record_path(state: &Path, pid: u32, process_start: Option<u64>) -> std::path::PathBuf {
    daemons_dir(state).join(instance_record_name(pid, process_start))
}

fn read_bounded_record(path: &Path) -> Option<Vec<u8>> {
    footnote_core::no_links(path).ok()?;
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_DAEMON_RECORD_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_DAEMON_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_DAEMON_RECORD_BYTES).then_some(bytes)
}

fn parse_instance_record(path: &Path) -> Option<(u32, Option<u64>)> {
    let bytes = read_bounded_record(path)?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let pid = u32::try_from(value["pid"].as_u64()?)
        .ok()
        .filter(|&p| p > 0)?;
    let process_start = match value.get("process_start") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(v.as_u64()?),
    };
    Some((pid, process_start))
}

fn record_is_alive(pid: u32, process_start: Option<u64>) -> bool {
    match process_start {
        Some(start) => footnote_core::jobs::process_identity_matches(pid, start),
        None => footnote_core::jobs::process_is_alive(pid),
    }
}

fn remove_instance_file(path: &Path) {
    if footnote_core::no_links(path).is_err() {
        return;
    }
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return;
    }
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("footnote daemon: could not remove {}: {e}", path.display());
    }
}

/// Scan `<state>/daemons/` for live verified daemon instance records, enforcing `no_links`
/// and safely removing stale/dead instance files (#826).
pub(crate) fn live_instance_records(state: &Path) -> Vec<(u32, Option<u64>)> {
    live_instance_records_inner(state, true, None)
}

fn live_instance_records_inner(
    state: &Path,
    clean_stale: bool,
    keep_path: Option<&Path>,
) -> Vec<(u32, Option<u64>)> {
    let dir = daemons_dir(state);
    if footnote_core::no_links(&dir).is_err()
        || !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
    {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut live = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') || !name_str.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        if footnote_core::no_links(&path).is_err()
            || !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
        {
            continue;
        }
        let Some((pid, start)) = parse_instance_record(&path) else {
            continue;
        };
        if record_is_alive(pid, start) {
            live.push((pid, start));
        } else if clean_stale && keep_path != Some(path.as_path()) {
            remove_instance_file(&path);
        }
    }
    live
}

// Several corpora may share a state directory. Serialize publication and cleanup
// so an older daemon cannot remove a newer daemon's discovery files.
fn records_lock(state: &Path) -> Result<FileUnlockGuard> {
    let path = state.join("daemon.records.lock");
    let lock = footnote_core::state::open_lock_file(&path)?;
    lock.lock()?;
    Ok(FileUnlockGuard(lock))
}

fn remove_startup_record(state: &Path) -> Result<()> {
    remove_startup_record_for(
        state,
        std::process::id(),
        footnote_core::jobs::current_process_start(),
    )
}

pub(crate) fn remove_startup_record_for(
    state: &Path,
    pid: u32,
    process_start: Option<u64>,
) -> Result<()> {
    let _lock = records_lock(state)?;
    let instance_path = instance_record_path(state, pid, process_start);
    remove_instance_file(&instance_path);
    let _ = live_instance_records_inner(state, true, None);

    let pid_path = state.join("daemon.pid");
    if footnote_core::no_links(&pid_path).is_err() {
        return Ok(());
    }
    match std::fs::read_to_string(&pid_path) {
        Ok(recorded) if recorded.trim() == pid.to_string() => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    for name in [ENDPOINT_FILE, "daemon.identity", "daemon.pid"] {
        let path = state.join(name);
        if footnote_core::no_links(&path).is_err() {
            continue;
        }
        if let Err(e) = std::fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("footnote daemon: could not remove {name}: {e}");
        }
    }
    Ok(())
}

/// Another live daemon (a different corpus) already published the shared discovery files (#719).
fn other_daemon_is_published_for(state: &Path, my_pid: u32) -> bool {
    let Some(pid) = read_bounded_record(&state.join("daemon.pid"))
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&pid| pid != my_pid)
    else {
        return false;
    };
    let start = read_bounded_record(&state.join("daemon.identity"))
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .filter(|v| v["pid"].as_u64() == Some(u64::from(pid)))
        .and_then(|v| v["process_start"].as_u64());
    start.is_some_and(|start| footnote_core::jobs::process_identity_matches(pid, start))
}

fn write_startup_record(state: &Path, endpoint: &str) -> Result<()> {
    write_startup_record_for(
        state,
        endpoint,
        std::process::id(),
        footnote_core::jobs::current_process_start(),
    )
}

pub(crate) fn write_startup_record_for(
    state: &Path,
    endpoint: &str,
    pid: u32,
    process_start: Option<u64>,
) -> Result<()> {
    let _lock = records_lock(state)?;
    let instance_path = instance_record_path(state, pid, process_start);
    let instance = serde_json::json!({
        "pid": pid,
        "process_start": process_start,
        "endpoint": endpoint,
    });
    crate::atomic::write_bytes_atomic(&instance_path, &serde_json::to_vec(&instance)?)?;
    let _ = live_instance_records_inner(state, true, Some(&instance_path));

    // The files name one daemon for the whole state folder: a later daemon for another corpus
    // leaves a live one's alone, while keeping its own per-instance record in `daemons/` (#826).
    if other_daemon_is_published_for(state, pid) {
        return Ok(());
    }
    let identity = serde_json::json!({
        "pid": pid,
        "process_start": process_start,
    });
    crate::atomic::write_bytes_atomic(
        &state.join("daemon.identity"),
        &serde_json::to_vec(&identity)?,
    )?;
    crate::atomic::write_bytes_atomic(&state.join(ENDPOINT_FILE), endpoint.as_bytes())?;
    // Publish the PID last so a reader that sees it can find its identity and endpoint.
    crate::atomic::write_bytes_atomic(&state.join("daemon.pid"), pid.to_string().as_bytes())
}

/// The state-folder file that names the running daemon's endpoint (#258).
const ENDPOINT_FILE: &str = "daemon.endpoint";
/// Sessions served at once. A handful of agents is normal; this only stops floods.
const MAX_SESSIONS: usize = 64;
/// Maximum time a newly accepted client gets to send its initial authentication line (#256).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a front-end that just started the daemon waits for it to listen, and how often it retries. A release build
/// listens in about 0.2 s (`BENCHMARKS.md` INF-35); the bound leaves room for a cold disk and antivirus scans.
const START_WAIT: Duration = Duration::from_secs(5);
const START_POLL: Duration = Duration::from_millis(100);
#[cfg(windows)]
const CONNECT_BUSY_WAIT: Duration = Duration::from_millis(250);
/// How long the proxy waits for the next reply once the agent has closed its input. Each reply restarts the wait, so a
/// piped batch of slow requests gets this long for every one, while a hung daemon cannot keep the proxy alive (#993).
const DRAIN_LIMIT: Duration = Duration::from_secs(60);
/// Bound on the wait for a relay's threads once their connection is closed; they normally end within milliseconds.
const RELAY_CLOSE_WAIT: Duration = Duration::from_secs(1);
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// Set once the watcher has decided to exit: no new session is admitted.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// When the last session ended, in seconds since `STARTED` (idle exit).
static LAST_END: AtomicU64 = AtomicU64::new(0);
static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Bound the whole CLI exchange, or just the first line for incoming sessions.
struct DeadlineReader<'a> {
    stream: &'a Stream,
    deadline: Option<Instant>,
    first_line_only: bool,
}

impl<'a> DeadlineReader<'a> {
    fn new(stream: &'a Stream, timeout: Duration) -> Self {
        Self::until(stream, Instant::now() + timeout)
    }

    fn until(stream: &'a Stream, deadline: Instant) -> Self {
        Self {
            stream,
            deadline: Some(deadline),
            first_line_only: false,
        }
    }

    fn handshake(stream: &'a Stream, timeout: Duration) -> Self {
        Self {
            first_line_only: true,
            ..Self::new(stream, timeout)
        }
    }

    fn remaining(deadline: Instant) -> std::io::Result<Duration> {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "daemon read timed out")
            })
    }

    #[cfg(not(windows))]
    fn read_until_deadline(&mut self, buf: &mut [u8], deadline: Instant) -> std::io::Result<usize> {
        self.stream
            .set_recv_timeout(Some(Self::remaining(deadline)?))?;
        self.stream.read(buf)
    }

    #[cfg(windows)]
    fn read_until_deadline(&mut self, buf: &mut [u8], deadline: Instant) -> std::io::Result<usize> {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;
        const ERROR_BROKEN_PIPE: i32 = 109;
        const ERROR_PIPE_NOT_CONNECTED: i32 = 233;

        let Stream::NamedPipe(pipe) = self.stream;
        let handle = pipe.as_handle().as_raw_handle();
        let mut pause = Duration::from_millis(2);
        let started = Instant::now();
        loop {
            Self::remaining(deadline)?;
            let mut avail: u32 = 0;
            // SAFETY: `handle` borrows this stream's live pipe handle for `PeekNamedPipe` and `avail` is stack-allocated.
            let ok = unsafe {
                PeekNamedPipe(
                    handle,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut avail,
                    std::ptr::null_mut(),
                )
            };
            if ok != 0 {
                if avail > 0 {
                    // This is the only reader. Read just the bytes already in the pipe.
                    let len = buf.len().min(avail as usize);
                    return self.stream.read(&mut buf[..len]);
                }
                std::thread::sleep(pause.min(Self::remaining(deadline)?));
                pause = (pause * 2).min(peek_pause_cap(started.elapsed()));
            } else {
                let err = std::io::Error::last_os_error();
                if matches!(
                    err.raw_os_error(),
                    Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
                ) {
                    return Ok(0);
                }
                return Err(err);
            }
        }
    }
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let Some(deadline) = self.deadline else {
            return self.stream.read(buf);
        };
        let n = self.read_until_deadline(buf, deadline)?;
        if self.first_line_only && buf[..n].contains(&b'\n') {
            self.deadline = None;
            #[cfg(unix)]
            self.stream.set_recv_timeout(None)?;
        }
        Ok(n)
    }
}

#[cfg(unix)]
impl Drop for DeadlineReader<'_> {
    fn drop(&mut self) {
        if self.deadline.is_some() {
            let _ = self.stream.set_recv_timeout(None);
        }
    }
}

#[cfg(any(windows, test))]
struct DeadlineWriter<W> {
    inner: W,
    deadline: Instant,
}

#[cfg(any(windows, test))]
impl<W: Write> Write for DeadlineWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut pause = Duration::from_millis(1);
        loop {
            DeadlineReader::remaining(self.deadline)?;
            match self.inner.write(buf) {
                // On Windows, a PIPE_NOWAIT byte-mode named pipe can complete with Ok(0) when the
                // buffer is full instead of WouldBlock; retry both until the deadline.
                Ok(0) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                other => return other,
            }
            let remaining = DeadlineReader::remaining(self.deadline)?;
            std::thread::sleep(pause.min(remaining));
            pause = (pause * 2).min(Duration::from_millis(16));
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut pause = Duration::from_millis(1);
        loop {
            match self.inner.flush() {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let remaining = DeadlineReader::remaining(self.deadline)?;
                    std::thread::sleep(pause.min(remaining));
                    pause = (pause * 2).min(Duration::from_millis(16));
                }
                other => return other,
            }
        }
    }
}

/// Longest sleep between two looks at an empty pipe, after `waited` without data.
#[cfg(windows)]
fn peek_pause_cap(waited: Duration) -> Duration {
    // A warm daemon answers within this window; a long sleep there only adds latency.
    if waited < Duration::from_millis(250) {
        Duration::from_millis(4)
    } else {
        Duration::from_millis(32)
    }
}

/// Endpoint name derived from the corpus path, so separate databases never share
/// a daemon and a moved corpus gets its own.
pub fn endpoint_name(db: &Path) -> String {
    // Resolve only the directory. On Windows canonicalize adds the verbatim prefix,
    // so falling back to the original path until the database exists changes the hash.
    let absolute = std::path::absolute(db).unwrap_or_else(|_| db.to_owned());
    let canonical = absolute
        .parent()
        .and_then(|parent| {
            parent.ancestors().find_map(|dir| {
                let base = std::fs::canonicalize(dir).ok()?;
                Some(base.join(absolute.strip_prefix(dir).ok()?))
            })
        })
        .unwrap_or(absolute);
    let digest = crate::app::hash(footnote_core::path_hash_key(&canonical).as_bytes());
    format!("footnote-{}", &digest[..16])
}

/// Local socket name: a namespaced pipe on Windows, a socket file in the private (0700) state folder elsewhere, so no other
/// local user can take the name first (#208; Linux's abstract namespace is open to everyone).
fn name_of(endpoint: &str) -> Result<Name<'static>> {
    #[cfg(windows)]
    {
        Ok(endpoint.to_string().to_ns_name::<GenericNamespaced>()?)
    }
    #[cfg(not(windows))]
    {
        let dir = crate::state::state_dir()?;
        crate::state::ensure_private_dir(&dir)?;
        Ok(dir
            .join(format!("{endpoint}.sock"))
            .to_fs_name::<GenericFilePath>()?)
    }
}

#[cfg(windows)]
fn pipe_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})")
}

fn spawn_session<F>(
    session: F,
    spawn: impl FnOnce(F) -> std::io::Result<std::thread::JoinHandle<()>>,
) where
    F: FnOnce() + Send + 'static,
{
    if let Err(e) = spawn(session) {
        // The rejected closure owns the stream and slot, so both drop on error.
        eprintln!("footnote daemon: could not start a session: {e}");
    }
}

/// Run the daemon: accept many concurrent agents, one thread each.
pub fn run(shared: Shared, idle: Option<Duration>) -> Result<()> {
    crate::metrics::keep_fresh();
    let endpoint = endpoint_name(&shared.db);
    let state = crate::state::state_dir()?;
    crate::state::fix_private_dir(&state)?;
    // One daemon per corpus: several MCP servers may start one at the same moment. The loser leaves quietly (on Unix its
    // listener would otherwise replace the winner's socket file and strand the winner's models).
    let Some(single_instance) = lock_single_instance(&state, &endpoint)? else {
        eprintln!("footnote daemon: another daemon already serves this corpus; exiting");
        return Ok(());
    };
    let owner = current_owner()?;
    let options = ListenerOptions::new().name(name_of(&endpoint)?);
    // A crashed daemon leaves its socket file behind; replace it (the client connects first, so a live daemon is found).
    #[cfg(not(windows))]
    let options = options.try_overwrite(true);
    // Owner and SYSTEM only (#208): Windows' default pipe access also lets Everyone and Anonymous open it read-only.
    #[cfg(windows)]
    let options = {
        use interprocess::os::windows::{
            local_socket::ListenerOptionsExt, security_descriptor::SecurityDescriptor,
        };
        let sddl = widestring::U16CString::from_str(pipe_sddl(&owner))?;
        options.security_descriptor(SecurityDescriptor::deserialize(&sddl)?)
    };
    let listener = options.create_sync().map_err(|err| {
        // WSL's /mnt/<drive> (9p) and some network shares cannot hold a Unix socket: say so, not "another daemon" (#360).
        let hint = if err.kind() == std::io::ErrorKind::Unsupported {
            "the state folder's filesystem does not support Unix sockets (a Windows drive under WSL?); \
             set FOOTNOTE_STATE_DIR to a folder on a Linux filesystem"
        } else {
            "another daemon may already serve it"
        };
        anyhow::Error::new(err).context(format!(
            "cannot create a daemon endpoint for {} ({hint})",
            shared.db.display()
        ))
    })?;
    let exe = std::env::current_exe().ok();
    let built = exe.as_deref().and_then(binary_stamp);
    if let Err(e) = write_startup_record(&state, &endpoint) {
        eprintln!("footnote: could not safely record daemon identity: {e:#}");
    }
    // Free what interrupted builds left (#286), off the startup path.
    let sweep_state = state.clone();
    std::thread::spawn(move || {
        crate::find::sweep_orphan_indexes(&sweep_state, false);
    });
    // Idle exit, when started on demand (the memory hook): leave once no session has been open for `idle`, so nothing
    // stays resident that nobody uses. Agents' MCP sessions stay open, so the daemon lives as long as one of them does.
    // Update exit (#515): leave between requests once `footnote update` (or anything else) replaces the binary, so a fix
    // reaches the recall path at once. The next hook call starts the new build; open agent sessions serve in-process.
    let started = *STARTED.get_or_init(Instant::now);
    crate::app::reader_pool::enable();
    let shared = Arc::new(shared);
    #[cfg(feature = "memory")]
    let startup_backfill = {
        let shared = Arc::clone(&shared);
        let state = state.clone();
        spawn_startup_backfill(move || check_startup_backfill(&shared, &state))
    };
    // The memory health check (#312) rides on this watcher: once at start, then looked at once an hour (it runs once a day).
    #[cfg(feature = "memory")]
    let shared_for_watcher = Arc::clone(&shared);
    let watched_exe = exe.clone();
    let (listener_closed, wait_closed) = channel::<FileUnlockGuard>();
    let stop_accepting = Arc::new(AtomicBool::new(false));
    let stop_for_watcher = Arc::clone(&stop_accepting);
    let watcher = std::thread::spawn(move || {
        let mut unloaded = None;
        let started_at = footnote_core::now_secs();
        #[cfg(feature = "memory")]
        let mut next_health = Instant::now();
        loop {
            #[cfg(feature = "memory")]
            if Instant::now() >= next_health {
                crate::memory_health::run_if_due(&state);
                next_health = Instant::now() + Duration::from_secs(3600);
            }
            std::thread::sleep(
                idle.unwrap_or(Duration::from_secs(5))
                    .clamp(Duration::from_secs(1), Duration::from_secs(5)),
            );
            if let (Some(exe), Some(built)) = (&watched_exe, built)
                && replaced(exe, built)
                && begin_exit(&STOPPING, &ACTIVE, &crate::mcp::IN_FLIGHT)
            {
                eprintln!(
                    "footnote daemon: the binary was replaced; exiting so the new build serves"
                );
                break;
            }
            if let Some(limit) = idle
                && idle_elapsed(
                    started.elapsed().as_secs(),
                    ACTIVE.load(Ordering::SeqCst),
                    LAST_END.load(Ordering::SeqCst),
                    limit,
                )
                && begin_exit(&STOPPING, &ACTIVE, &crate::mcp::IN_FLIGHT)
            {
                break;
            }
            // An open session keeps the process alive, but unused models and graphs can leave RAM.
            trim_idle_caches(idle, started_at, &mut unloaded);
        }
        stop_for_watcher.store(true, Ordering::Release);
        // Wake a blocking accept. Keep the stream open until the listener closes:
        // a Windows pipe client that disconnects early can be skipped by accept.
        let wake = connect_endpoint(&endpoint);
        let single_instance = match wait_closed.recv_timeout(Duration::from_secs(2)) {
            Ok(guard) => Some(guard),
            Err(_) => {
                eprintln!("footnote daemon: listener did not confirm shutdown");
                if let Err(e) = &wake {
                    eprintln!("footnote daemon: could not wake the listener: {e:#}");
                }
                None
            }
        };
        drop(wake);
        if let Err(e) = remove_startup_record(&state) {
            eprintln!("footnote daemon: could not clear discovery files: {e:#}");
        }
        // Release the corpus lock before slow drains so a new daemon can start immediately.
        drop(single_instance);
        #[cfg(feature = "code")]
        if !crate::code_pool::shutdown_background_sync(Duration::from_secs(2)) {
            eprintln!("footnote daemon: background code sync did not drain before shutdown");
        }
        #[cfg(feature = "memory")]
        {
            if let Some(worker) = startup_backfill {
                let _ = worker.join();
            }
            shared_for_watcher.shutdown_async_embed();
        }
        std::process::exit(0);
    });
    let mut accept_backoff = Duration::from_millis(10);
    while !stop_accepting.load(Ordering::Acquire) {
        let connection = listener.accept();
        if stop_accepting.load(Ordering::Acquire) {
            break;
        }
        let stream = match connection {
            Ok(stream) => {
                accept_backoff = Duration::from_millis(10);
                stream
            }
            Err(e) => {
                eprintln!("footnote daemon: accept failed: {e}");
                std::thread::sleep(accept_backoff);
                accept_backoff = (accept_backoff * 2).min(Duration::from_millis(100));
                continue;
            }
        };
        if let Err(e) = verify_peer(&stream, &owner) {
            eprintln!("footnote daemon: refused a connection: {e:#}");
            continue;
        }
        // Bound the number of concurrent sessions so a flood of connections
        // cannot exhaust threads or memory. Real use is a handful of agents.
        let Some(slot) = SessionGuard::acquire() else {
            eprintln!("footnote daemon: refused a connection (limit {MAX_SESSIONS})");
            continue;
        };
        let shared = Arc::clone(&shared);
        let exe = exe.clone();
        spawn_session(
            move || {
                let _slot = slot;
                let mut reader =
                    BufReader::new(DeadlineReader::handshake(&stream, HANDSHAKE_TIMEOUT));
                let mut out = &stream;
                let result =
                    crate::mcp::session_loop_with(&mut reader, &mut out, &shared, true, |meta| {
                        // A Launcher pipe can span several requests. Let the watcher retire an updated daemon.
                        !meta.window
                            || !exe
                                .as_deref()
                                .zip(built)
                                .is_some_and(|(path, stamp)| replaced(path, stamp))
                    });
                if let Err(e) = result {
                    // A rejected handshake or a dropped agent is routine, not fatal.
                    eprintln!("footnote daemon: session ended: {e:#}");
                }
            },
            |session| std::thread::Builder::new().spawn(session),
        );
    }
    drop(listener);
    let _ = listener_closed.send(single_instance);
    let _ = watcher.join();
    Ok(())
}

#[cfg(feature = "memory")]
fn spawn_startup_backfill(
    work: impl FnOnce() + Send + 'static,
) -> Option<std::thread::JoinHandle<()>> {
    match std::thread::Builder::new()
        .name("daemon-backfill".into())
        .spawn(work)
    {
        Ok(worker) => Some(worker),
        Err(err) => {
            eprintln!("footnote daemon: could not start backfill check: {err}");
            None
        }
    }
}

#[cfg(feature = "memory")]
fn check_startup_backfill(shared: &Shared, state: &Path) {
    if shared.db.exists()
        && let Ok(ro) = crate::app::open(&shared.db, false)
        && crate::memory::is_memory_db(&ro).unwrap_or(false)
    {
        let models: Vec<std::path::PathBuf> = crate::models::in_use(state)
            .unwrap_or_default()
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect();
        let loadable = crate::async_embed::loadable_models(state, &models);
        let resolved = crate::memory::resolve_drain_models(&loadable);
        let model_ids: Vec<&str> = resolved.iter().map(|(id, _)| id.as_str()).collect();
        if !model_ids.is_empty()
            && (crate::memory::has_pending_async_embeds_for_models(&ro, &model_ids)
                .unwrap_or(false)
                || crate::memory::has_failed_async_embeds_for_models(&ro, &model_ids)
                    .unwrap_or(false)
                || matches!(crate::semantic::needs_rebuild(&ro, &loadable), Ok(true)))
        {
            drop(ro);
            shared.schedule_startup_backfill(&loadable);
        }
    }
}

/// Hold the corpus's daemon lock for the life of the process: `None` when another daemon holds it. The OS drops the lock
/// when the process ends, however it ends.
pub(crate) fn lock_single_instance(
    state: &Path,
    endpoint: &str,
) -> Result<Option<FileUnlockGuard>> {
    crate::state::ensure_private_dir(state)?;
    let file = footnote_core::state::open_lock_file(&state.join(format!("{endpoint}.lock")))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(FileUnlockGuard(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Whether the daemon has had no active sessions for at least `idle`.
fn idle_elapsed(now_secs: u64, active: usize, last_end: u64, idle: Duration) -> bool {
    active == 0 && now_secs.saturating_sub(last_end) >= idle.as_secs()
}

/// Size and write time of the binary: a different build at the same path changes at least one of them.
fn binary_stamp(exe: &Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(exe).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// The file at `exe` is another build than the one this process started from. A missing file (mid-update) is not yet.
fn replaced(exe: &Path, built: (u64, std::time::SystemTime)) -> bool {
    binary_stamp(exe).is_some_and(|now| now != built)
}

#[cfg(windows)]
fn connect_endpoint(endpoint: &str) -> Result<Stream> {
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_SEM_TIMEOUT: i32 = 121;
    const ERROR_PIPE_BUSY: i32 = 231;

    let deadline = Instant::now() + CONNECT_BUSY_WAIT;
    loop {
        match Stream::connect(name_of(endpoint)?) {
            Ok(stream) => return Ok(stream),
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                let Some(remaining) = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
                else {
                    return Err(err.into());
                };
                let wait_ms = u32::try_from(remaining.as_millis())
                    .unwrap_or(u32::MAX)
                    .max(1);
                let pipe_name = widestring::U16CString::from_str(format!(r"\\.\pipe\{endpoint}"))?;
                // SAFETY: `pipe_name` is a NUL-terminated UTF-16 named pipe path valid for this call.
                let ok = unsafe { WaitNamedPipeW(pipe_name.as_ptr(), wait_ms) };
                if ok == 0 {
                    let wait_err = std::io::Error::last_os_error();
                    match wait_err.raw_os_error() {
                        Some(ERROR_FILE_NOT_FOUND) => return Err(wait_err.into()),
                        Some(ERROR_SEM_TIMEOUT) => {
                            if Instant::now() >= deadline {
                                return Err(err.into());
                            }
                        }
                        _ => return Err(wait_err.into()),
                    }
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(not(windows))]
fn connect_endpoint(endpoint: &str) -> Result<Stream> {
    Ok(Stream::connect(name_of(endpoint)?)?)
}

/// Whether a daemon currently holds the single-instance lock for `db` in `state`, without connecting to its socket or
/// opening a session (#562).
#[cfg(any(feature = "memory", test))]
pub fn is_running(state: &Path, db: &Path) -> bool {
    let lock_path = state.join(format!("{}.lock", endpoint_name(db)));
    if footnote_core::no_links(&lock_path).is_err() {
        return false;
    }
    let Ok(file) = footnote_core::state::open_regular_read(&lock_path) else {
        return false;
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _guard = FileUnlockGuard(file);
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

/// Connect to this corpus's daemon. Never spawns anything itself; `proxy` and the memory hook start one when none
/// answers, through `hook::spawn_background`, which keeps the agent's stdout pipe out of the child (a daemon that
/// inherited it on Windows would hold the pipe open after this process exits and hang the agent).
pub fn connect(db: &Path) -> Result<Stream> {
    let stream = connect_endpoint(&endpoint_name(db))?;
    verify_peer(&stream, &current_owner()?)?;
    Ok(stream)
}

/// One tool call on the running daemon (`memory-recall --resident`, `footnote find`). Fails when no daemon runs: the caller falls back.
pub fn call(db: &Path, tool: &str, arguments: &serde_json::Value) -> Result<serde_json::Value> {
    call_over(&connect(db).context("no resident daemon")?, tool, arguments)
}

/// One tool call over a connection already open to the daemon, for a caller that must tell "no daemon" (`connect`
/// failed) from "the daemon has not answered yet" (the memory hook's recall).
pub fn call_over(
    stream: &Stream,
    tool: &str,
    arguments: &serde_json::Value,
) -> Result<serde_json::Value> {
    call_many_over(stream, &[(tool, arguments)])?
        .into_iter()
        .next()
        .context("missing daemon reply")?
}

type TokenStamp = footnote_core::config::FileStamp;

#[derive(Default)]
struct TokenCache(Option<(std::path::PathBuf, TokenStamp, Arc<str>)>);

impl TokenCache {
    fn get(&mut self, path: &Path, load: impl FnOnce() -> Result<String>) -> Result<Arc<str>> {
        let stamp = || {
            std::fs::symlink_metadata(path)
                .ok()
                .map(|m| TokenStamp::from_metadata(&m))
                .filter(|s| s.is_file && s.is_cacheable())
        };
        footnote_core::no_links(path)?;
        let before = stamp();
        if let Some((cached_path, cached_stamp, token)) = &self.0
            && cached_path == path
            && before.as_ref() == Some(cached_stamp)
        {
            return Ok(Arc::clone(token));
        }
        self.0 = None;
        let token: Arc<str> = load()?.into();
        if let Some(after) = stamp()
            && before.as_ref() == Some(&after)
        {
            self.0 = Some((path.to_path_buf(), after, Arc::clone(&token)));
        }
        Ok(token)
    }
}

fn client_token() -> Result<Arc<str>> {
    static CACHE: std::sync::Mutex<TokenCache> = std::sync::Mutex::new(TokenCache(None));
    let path = crate::state::token_path()?;
    CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&path, crate::state::load_or_create_token)
}

/// Pipeline multiple `tools/call` requests over one authenticated daemon connection.
/// Each tool result is returned independently in the order of `calls`, so one tool failure
/// never fails its siblings.
pub fn call_many_over(
    stream: &Stream,
    calls: &[(&str, &serde_json::Value)],
) -> Result<Vec<Result<serde_json::Value>>> {
    if calls.is_empty() {
        return Ok(Vec::new());
    }
    call_many_with_timeout(
        stream,
        calls,
        &client_token()?,
        // One deadline across authentication and all replies, including notifications.
        Duration::from_secs(60),
    )
}

fn call_many_with_timeout(
    stream: &Stream,
    calls: &[(&str, &serde_json::Value)],
    token: &str,
    timeout: Duration,
) -> Result<Vec<Result<serde_json::Value>>> {
    let deadline = Instant::now() + timeout;
    collect_replies(calls.len(), |on_reply| {
        call_many_until(stream, calls, token, deadline, on_reply)
    })
}

/// Where each reply of a pipelined exchange goes as it arrives: the call's index and its result.
pub(crate) type OnReply<'a> = dyn FnMut(usize, Result<serde_json::Value>) + 'a;

/// Every reply of an exchange, in call order.
fn collect_replies(
    count: usize,
    exchange: impl FnOnce(&mut OnReply) -> Result<()>,
) -> Result<Vec<Result<serde_json::Value>>> {
    let mut results: Vec<Option<Result<serde_json::Value>>> = (0..count).map(|_| None).collect();
    exchange(&mut |index, reply| results[index] = Some(reply))?;
    Ok(results
        .into_iter()
        .map(|slot| slot.unwrap_or_else(|| Err(anyhow::anyhow!("missing daemon reply"))))
        .collect())
}

fn call_many_until(
    stream: &Stream,
    calls: &[(&str, &serde_json::Value)],
    token: &str,
    deadline: Instant,
    on_reply: &mut OnReply,
) -> Result<()> {
    let mut reader = BufReader::new(DeadlineReader::until(stream, deadline));
    let mut writer = stream;
    call_each_over_rw(
        &mut reader,
        &mut writer,
        token,
        &crate::state::random_hex(32)?,
        calls,
        on_reply,
    )
}

/// A hook probe owns its connection and uses one deadline across the exchange.
/// Replies reach `on_reply` as they arrive, so a later stall does not lose earlier ones.
#[cfg(feature = "memory")]
pub(crate) fn probe_many(
    stream: &Stream,
    calls: &[(&str, &serde_json::Value)],
    deadline: Instant,
    on_reply: &mut OnReply,
) -> Result<()> {
    probe_many_with_token(stream, calls, &client_token()?, deadline, on_reply)
}

#[cfg(any(feature = "memory", test))]
pub(crate) fn probe_many_with_token(
    stream: &Stream,
    calls: &[(&str, &serde_json::Value)],
    token: &str,
    deadline: Instant,
    on_reply: &mut OnReply,
) -> Result<()> {
    #[cfg(windows)]
    {
        DeadlineReader::remaining(deadline)?;
        // A full pipe fails the probe instead of blocking its worker on a write.
        stream.set_nonblocking(true)?;
    }
    #[cfg(not(windows))]
    stream.set_send_timeout(Some(DeadlineReader::remaining(deadline)?))?;

    #[cfg(windows)]
    let result = {
        let mut reader = BufReader::new(DeadlineReader::until(stream, deadline));
        let mut writer = DeadlineWriter {
            inner: stream,
            deadline,
        };
        call_each_over_rw(
            &mut reader,
            &mut writer,
            token,
            &crate::state::random_hex(32)?,
            calls,
            on_reply,
        )
    };
    #[cfg(not(windows))]
    let result = call_many_until(stream, calls, token, deadline, on_reply);
    #[cfg(windows)]
    {
        let Stream::NamedPipe(pipe) = stream;
        // The probe owns this connection and discards unread requests on close.
        // Otherwise interprocess can keep the handle open while flushing them.
        pipe.inner().assume_flushed();
    }
    result
}

#[cfg(feature = "memory")]
pub(crate) fn probe_one(
    stream: &Stream,
    tool: &str,
    arguments: &serde_json::Value,
    deadline: Instant,
) -> Result<serde_json::Value> {
    let mut reply = None;
    probe_many(stream, &[(tool, arguments)], deadline, &mut |_, r| {
        reply = Some(r);
    })?;
    reply.context("missing daemon reply")?
}

fn parse_tool_reply(reply: &serde_json::Value) -> Result<serde_json::Value> {
    let result = &reply["result"];
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    if result["isError"] == true || !reply["error"].is_null() {
        anyhow::bail!(
            "daemon: {}",
            if text.is_empty() {
                reply["error"].to_string()
            } else {
                text.to_string()
            }
        );
    }
    serde_json::from_str(text).context("daemon result: not JSON")
}

#[cfg(test)]
pub(crate) fn call_many_over_rw<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    token: &str,
    client_nonce: &str,
    calls: &[(&str, &serde_json::Value)],
) -> Result<Vec<Result<serde_json::Value>>> {
    collect_replies(calls.len(), |on_reply| {
        call_each_over_rw(reader, writer, token, client_nonce, calls, on_reply)
    })
}

fn call_each_over_rw<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    token: &str,
    client_nonce: &str,
    calls: &[(&str, &serde_json::Value)],
    on_reply: &mut OnReply,
) -> Result<()> {
    if calls.is_empty() {
        return Ok(());
    }
    crate::mcp::client_handshake_with_meta(
        reader,
        writer,
        token,
        client_nonce,
        &crate::mcp::SessionMeta::internal_daemon(),
    )?;
    let mut payload = String::new();
    for (idx, (tool, arguments)) in calls.iter().enumerate() {
        let req_id = idx + 1;
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}
        });
        payload.push_str(&request.to_string());
        payload.push('\n');
    }
    writer.write_all(payload.as_bytes())?;
    writer.flush()?;

    let mut answered = vec![false; calls.len()];
    let mut remaining = calls.len();
    let mut buf = Vec::new();
    while remaining > 0 {
        buf.clear();
        if reader
            .by_ref()
            .take((crate::mcp::MAX_LINE + 1) as u64)
            .read_until(b'\n', &mut buf)?
            == 0
        {
            anyhow::bail!("daemon closed the connection");
        }
        if buf.len() > crate::mcp::MAX_LINE {
            anyhow::bail!("daemon reply exceeds {} bytes", crate::mcp::MAX_LINE);
        }
        let line = std::str::from_utf8(&buf).context("daemon reply: not UTF-8")?;
        let reply: serde_json::Value =
            serde_json::from_str(line).context("daemon reply: not JSON")?;
        if reply.get("id").is_some_and(serde_json::Value::is_null) && !reply["error"].is_null() {
            anyhow::bail!("daemon: {}", reply["error"]);
        }
        let Some(id_num) = reply["id"].as_u64() else {
            continue; // notification
        };
        if let Some(slot_idx) = usize::try_from(id_num)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .filter(|&i| i < answered.len())
            && !answered[slot_idx]
        {
            answered[slot_idx] = true;
            on_reply(slot_idx, parse_tool_reply(&reply));
            remaining -= 1;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn call_over_rw<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    token: &str,
    client_nonce: &str,
    tool: &str,
    arguments: &serde_json::Value,
) -> Result<serde_json::Value> {
    call_many_over_rw(reader, writer, token, client_nonce, &[(tool, arguments)])?
        .into_iter()
        .next()
        .context("missing daemon reply")?
}

/// Start the resident daemon for `db` unless `memory.resident` is off, or no models are configured and the build has no
/// `code` pool to serve. `model_free` is true only for the first start of a session: a relay whose daemon just stopped
/// keeps serving in-process rather than respawning a model-free one. `Ok(false)`: nothing was started.
fn start_resident_daemon(db: &Path, model_free: bool) -> Result<bool> {
    #[cfg(feature = "memory")]
    return crate::hook::start_resident_daemon(db, model_free);
    #[cfg(not(feature = "memory"))]
    {
        let _ = (db, model_free);
        Ok(false)
    }
}

/// A connection to the daemon, starting it when none answers: `connect` once; if that fails, `start` it and retry every
/// `poll` for up to `wait`. `None`: no daemon (switched off, failed to start, or not listening in time).
fn connect_or_start<S>(
    mut connect: impl FnMut() -> Result<S>,
    start: impl FnOnce() -> Result<bool>,
    wait: Duration,
    poll: Duration,
) -> Option<S> {
    if let Ok(stream) = connect() {
        return Some(stream);
    }
    match start() {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => {
            eprintln!("footnote: could not start the shared daemon: {e:#}");
            return None;
        }
    }
    let deadline = Instant::now() + wait;
    loop {
        std::thread::sleep(poll);
        if let Ok(stream) = connect() {
            return Some(stream);
        }
        if Instant::now() >= deadline {
            return None;
        }
    }
}

/// Stdio front-end for agents: use the shared daemon, starting it when none runs, otherwise serve this session
/// in-process.
///
/// The agent always speaks plain MCP on its stdin/stdout; the socket and the
/// token are invisible to it and to the user.
pub fn proxy(shared: &Shared) -> Result<()> {
    let db = &shared.db;
    // Stamped before connecting, so a swap from here on is noticed.
    let watch = std::env::current_exe().ok().and_then(EngineWatch::new);
    match connect_or_start(
        || connect(db),
        || start_resident_daemon(db, true),
        START_WAIT,
        START_POLL,
    ) {
        Some(stream) => proxy_over_stream(stream, shared, watch),
        None => {
            // The daemon is switched off or did not come up: stay functional, just not shared.
            eprintln!(
                "footnote: no shared daemon for this corpus; serving in-process (`memory.resident` \
                 is off, or the daemon did not start; see `footnote options`)"
            );
            let _idle_unload = spawn_in_process_idle_watcher();
            let stdin = std::io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            session_loop(&mut reader, &mut out, shared, false)
        }
    }
}

/// How often an idle relay looks whether the engine binary was replaced.
const BINARY_CHECK: Duration = Duration::from_secs(1);
/// How long a proxy that left a stale daemon waits for it to exit (its watcher looks every 5 s).
const RETIRE_WAIT: Duration = Duration::from_secs(8);
/// Wait before leaving the same daemon again, when other sessions kept it alive past `RETIRE_WAIT`.
const RETIRE_RETRY: Duration = Duration::from_secs(30);

/// The engine binary as this proxy last saw it. Once it is replaced, the proxy leaves the daemon between requests, so
/// that the old daemon reaches zero sessions and retires (#1087).
struct EngineWatch {
    exe: std::path::PathBuf,
    stamp: (u64, std::time::SystemTime),
    not_before: Instant,
}

impl EngineWatch {
    fn new(exe: std::path::PathBuf) -> Option<Self> {
        let stamp = binary_stamp(&exe)?;
        Some(Self {
            exe,
            stamp,
            not_before: Instant::now(),
        })
    }

    fn stale(&self) -> bool {
        Instant::now() >= self.not_before && replaced(&self.exe, self.stamp)
    }
}

/// What one relay shares with the next.
#[derive(Default)]
struct Link {
    watch: Option<EngineWatch>,
    /// The daemon answered a request on this connection.
    healthy: bool,
}

impl Link {
    fn stale(&self) -> bool {
        self.watch.as_ref().is_some_and(EngineWatch::stale)
    }
}

/// The process serving `stream`, where the platform tells.
fn daemon_pid(stream: &Stream) -> Option<u32> {
    let pid = stream.peer_creds().ok()?.pid()?;
    #[cfg(windows)]
    return Some(pid);
    #[cfg(unix)]
    u32::try_from(pid).ok()
}

/// Give a daemon this proxy left the time to exit: connecting before that would reach the old build again.
fn wait_retired(pid: u32) {
    let deadline = Instant::now() + RETIRE_WAIT;
    while footnote_core::jobs::process_is_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(START_POLL);
    }
}

/// Times in a row one session re-connects to a daemon that went away before it serves in-process for good. A healthy
/// reply resets the count, and leaving a replaced build never counts.
const MAX_RECONNECTS: usize = 3;
/// Maximum stdin frames queued ahead of the daemon writer so memory stays bounded while replies drain concurrently.
const MAX_IN_FLIGHT_INPUTS: usize = 64;

type InputGate = Arc<(Mutex<usize>, Condvar)>;

fn acquire_input_permit(gate: &InputGate) {
    let mut in_flight = gate
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while *in_flight >= MAX_IN_FLIGHT_INPUTS {
        in_flight = gate
            .1
            .wait(in_flight)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    *in_flight += 1;
}

fn release_input_permit(gate: &InputGate, count: usize) {
    if count == 0 {
        return;
    }
    let mut in_flight = gate
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *in_flight = in_flight.saturating_sub(count);
    gate.1.notify_all();
}

/// The daemon connection of one relay, shared by its reader and writer threads.
struct RelayStream {
    stream: Stream,
    closed: AtomicBool,
}

impl RelayStream {
    fn new(stream: Stream) -> Self {
        Self {
            stream,
            closed: AtomicBool::new(false),
        }
    }

    fn open(&self) -> std::io::Result<&Stream> {
        if self.closed.load(Ordering::Acquire) {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        Ok(&self.stream)
    }

    /// Fails the I/O blocked on this connection and refuses any new I/O. On Windows a call that had already passed
    /// `open` but not yet reached the pipe is missed: repeat until the threads have ended.
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        #[cfg(windows)]
        {
            use std::os::windows::io::{AsHandle, AsRawHandle};
            // Declared here: the root package does not enable `Win32_System_IO` of windows-sys (`footnote-core` does).
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn CancelIoEx(
                    file: windows_sys::Win32::Foundation::HANDLE,
                    overlapped: *const core::ffi::c_void,
                ) -> i32;
            }
            let Stream::NamedPipe(pipe) = &self.stream;
            // SAFETY: the handle is borrowed from a live pipe, and a null `overlapped` means every pending call on it.
            // Each canceled call still completes in its own thread, which owns the buffers. The result is not needed:
            // it only tells whether a call was pending.
            unsafe { CancelIoEx(pipe.as_handle().as_raw_handle(), std::ptr::null()) };
        }
        #[cfg(unix)]
        {
            let Stream::UdSocket(socket) = &self.stream;
            // lint-ignore: let-underscore-write - fails only if the peer is gone, which ends the blocked calls too
            let _ = socket.inner().shutdown(std::net::Shutdown::Both);
        }
    }
}

/// interprocess hands a pipe with unread data to a thread that waits for the peer to read it, forever if the daemon is
/// stuck. Close the handle at once instead.
#[cfg(windows)]
impl Drop for RelayStream {
    fn drop(&mut self) {
        let Stream::NamedPipe(pipe) = &self.stream;
        pipe.inner().assume_flushed();
    }
}

struct ArcStream(Arc<RelayStream>);

impl Read for ArcStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.open()?.read(buf)
    }
}

impl Write for ArcStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.open()?.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.open()?.flush()
    }
}

/// The reader and writer threads of one relay. Dropping it closes their connection and waits for them to end, so that a
/// relay that returns early leaves neither the threads nor the connection behind (#1008).
struct RelayThreads<'a> {
    close: &'a dyn Fn(),
    threads: [std::thread::JoinHandle<()>; 2],
}

impl Drop for RelayThreads<'_> {
    fn drop(&mut self) {
        let deadline = Instant::now() + RELAY_CLOSE_WAIT;
        loop {
            (self.close)();
            if self.threads.iter().all(|t| t.is_finished()) || Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn proxy_over_stream(stream: Stream, shared: &Shared, watch: Option<EngineWatch>) -> Result<()> {
    // A single stdin reader survives reconnects. An unbounded event channel paired with a bounded input permit gate
    // guarantees daemon replies and writer completions can never block behind inbound stdin frames.
    let (send, events) = channel::<Event>();
    let input_gate: InputGate = Arc::new((Mutex::new(0), Condvar::new()));
    let agent = send.clone();
    let stdin_gate = Arc::clone(&input_gate);
    std::thread::spawn(move || {
        let mut reader = std::io::stdin().lock();
        loop {
            acquire_input_permit(&stdin_gate);
            let line = next_input(&mut reader);
            let stop = !matches!(&line, Ok(Some(_))) && !is_oversize(&line);
            if agent.send(Event::Input(line)).is_err() {
                release_input_permit(&stdin_gate, 1);
                return;
            }
            if stop {
                return;
            }
        }
    });
    let db = &shared.db;
    let daemon = daemon_pid(&stream);
    let lost = proxy_session(
        (stream, daemon),
        &events,
        &send,
        &input_gate,
        &mut std::io::stdout().lock(),
        watch,
        |planned, retiring| {
            if let Some(pid) = retiring {
                wait_retired(pid);
            }
            // A planned move may start a model-free daemon again: the one just left was deliberately replaced.
            let next = connect_or_start(
                || connect(db),
                || start_resident_daemon(db, planned),
                START_WAIT,
                START_POLL,
            )?;
            let pid = daemon_pid(&next);
            Some((next, pid))
        },
    )?;
    let Some(lost) = lost else {
        return Ok(());
    };
    eprintln!(
        "footnote: the shared daemon closed; serving in-process for the rest of this session"
    );
    let _idle_unload = spawn_in_process_idle_watcher();
    let mut rest = BufReader::new(AgentInput {
        pending: Some(std::io::Cursor::new(lost)),
        events,
        input_gate,
    });
    session_loop(&mut rest, &mut std::io::stdout().lock(), shared, false)
}

/// Relay the agent's session, moving to another daemon when this one goes away or its build is replaced. `connect`
/// takes whether the move is planned and, if so, the daemon being left. `Some`: no daemon to be had; the request
/// still to be served in-process.
fn proxy_session(
    (mut stream, mut daemon): (Stream, Option<u32>),
    events: &Receiver<Event>,
    send: &Sender<Event>,
    input_gate: &InputGate,
    out: &mut impl Write,
    watch: Option<EngineWatch>,
    mut connect: impl FnMut(bool, Option<u32>) -> Option<(Stream, Option<u32>)>,
) -> Result<Option<Vec<u8>>> {
    let mut link = Link {
        watch,
        healthy: false,
    };
    let (mut pending, mut failures, mut attempt) = (Vec::new(), 0, 0);
    loop {
        link.healthy = false;
        let end = relay(
            stream,
            events,
            send.clone(),
            input_gate,
            attempt,
            std::mem::take(&mut pending),
            &mut link,
            out,
        )?;
        attempt += 1;
        if link.healthy {
            failures = 0;
        }
        match end {
            Relay::Done => return Ok(None),
            Relay::Retire(mut line) => {
                // Left while idle: nothing to connect for until the agent asks again.
                if line.is_empty() {
                    let Some(next) = next_request(events, input_gate, out)? else {
                        return Ok(None);
                    };
                    line = next;
                }
                let stamp = link.watch.as_ref().and_then(|w| binary_stamp(&w.exe));
                let Some((next, pid)) = connect(true, daemon) else {
                    return Ok(Some(line));
                };
                if let Some(watch) = &mut link.watch {
                    if pid.is_some() && pid == daemon {
                        // Other sessions still hold the old daemon: serve from it and try again later.
                        watch.not_before = Instant::now() + RETIRE_RETRY;
                    } else if let Some(stamp) = stamp {
                        watch.stamp = stamp;
                    }
                }
                (stream, daemon, pending) = (next, pid, line);
            }
            // The daemon went away (stopped or crashed): start it again for this corpus (#391), or keep this agent's
            // tools working in-process rather than closing its MCP connection. Either way the request that just failed
            // is sent first.
            // shortcut: a request already forwarded when the daemon died gets no answer (the agent sees a timeout for
            // that one call); replaying unanswered requests would need per-id tracking, worth it only if this shows up.
            Relay::DaemonLost(lost) => {
                let next = (failures < MAX_RECONNECTS)
                    .then(|| connect(false, None))
                    .flatten();
                failures += 1;
                let Some((next, pid)) = next else {
                    return Ok(Some(lost));
                };
                (stream, daemon, pending) = (next, pid, lost);
            }
        }
    }
}

/// The agent's next frame for a daemon, while none is connected. `None`: the agent closed its input.
fn next_request(
    events: &Receiver<Event>,
    input_gate: &InputGate,
    out: &mut impl Write,
) -> Result<Option<Vec<u8>>> {
    loop {
        // Anything else is left over from the connection just closed.
        let Event::Input(line) = events.recv()? else {
            continue;
        };
        release_input_permit(input_gate, 1);
        if is_oversize(&line) {
            out.write_all(&oversize_reply())?;
            out.flush()?;
            continue;
        }
        match line? {
            Some(line) if line.iter().all(u8::is_ascii_whitespace) => {}
            line => return Ok(line),
        }
    }
}

fn is_oversize(line: &std::io::Result<Option<Vec<u8>>>) -> bool {
    matches!(line, Err(e) if e.kind() == std::io::ErrorKind::InvalidData)
}

enum Relay {
    /// The agent closed its input or output.
    Done,
    /// The daemon disconnected. Keep any request that did not go through.
    DaemonLost(Vec<u8>),
    /// The engine binary was replaced and nothing is in flight: leave this daemon. Holds the request not yet sent,
    /// empty when the agent is idle.
    Retire(Vec<u8>),
}

enum Event {
    Input(std::io::Result<Option<Vec<u8>>>),
    // A failed write can race a response from the old connection.
    Output(usize, Option<Vec<u8>>),
    WriteDone(usize),
    WriteFailed(usize, Vec<u8>),
    WriterFinished(usize),
}

fn next_line(reader: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let n = reader
        .take((crate::mcp::MAX_LINE + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() > crate::mcp::MAX_LINE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("relay line exceeds {} bytes", crate::mcp::MAX_LINE),
        ));
    }
    // EOF ended the frame: terminate it, or the peer waits in `read_until` for a newline that never comes (#719).
    if !line.ends_with(b"\n") {
        line.push(b'\n');
    }
    Ok(Some(line))
}

/// `next_line` for the agent's stdin: an oversize frame is skipped up to its newline, so the next frame is intact and
/// the caller can answer with a parse error instead of ending the session (#719). If the discard limit is reached,
/// the framing is unknown and the session must end.
fn next_input(reader: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let n = (&mut *reader)
        .take((crate::mcp::MAX_LINE + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() > crate::mcp::MAX_LINE {
        if !line.ends_with(b"\n")
            && footnote_core::state::discard_until_newline_bounded(reader, 64 * 1024 * 1024)?
                .is_none()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "oversized stdin line exceeded discard limit; closing session",
            ));
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("stdin line exceeds {} bytes", crate::mcp::MAX_LINE),
        ));
    }
    if !line.ends_with(b"\n") {
        line.push(b'\n');
    }
    Ok(Some(line))
}

/// The JSON-RPC reply to a stdin frame over the size cap.
fn oversize_reply() -> Vec<u8> {
    let mut line = serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {"code": -32700, "message": "parse error: request line exceeds 1 MB"},
    }))
    .unwrap_or_default();
    line.push(b'\n');
    line
}

/// Adapt the same stdin queue to session_loop when reconnects run out.
struct AgentInput {
    pending: Option<std::io::Cursor<Vec<u8>>>,
    events: Receiver<Event>,
    input_gate: InputGate,
}

impl Read for AgentInput {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while let Some(pending) = &mut self.pending {
            let n = pending.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            match self.events.recv() {
                // An oversize frame was skipped: a malformed line makes the session answer `-32700` for it.
                Ok(Event::Input(line)) if is_oversize(&line) => {
                    release_input_permit(&self.input_gate, 1);
                    self.pending = Some(std::io::Cursor::new(b"{\n".to_vec()));
                }
                Ok(Event::Input(line)) => {
                    release_input_permit(&self.input_gate, 1);
                    self.pending = line?.map(std::io::Cursor::new);
                }
                Ok(
                    Event::Output(..)
                    | Event::WriteDone(_)
                    | Event::WriteFailed(..)
                    | Event::WriterFinished(_),
                ) => continue,
                Err(_) => self.pending = None,
            }
        }
        Ok(0)
    }
}

/// Whether this line is, or will be answered by, a JSON-RPC reply. Matches `mcp::handle`: malformed JSON, non-objects,
/// objects missing or mismatching `"jsonrpc": "2.0"`, and objects carrying `id` all produce one reply; only a valid
/// JSON-RPC notification does not.
fn has_rpc_id(line: &[u8]) -> bool {
    // Anything but an object, and any parse error, is answered.
    serde_json::from_slice::<Envelope>(line).map_or(true, |e| e.has_id || !e.jsonrpc_is_v2)
}

/// The two members of a request object [`has_rpc_id`] needs, read without building the request.
struct Envelope {
    has_id: bool,
    jsonrpc_is_v2: bool,
}

impl<'de> serde::Deserialize<'de> for Envelope {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Members;
        impl<'de> serde::de::Visitor<'de> for Members {
            type Value = Envelope;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Envelope, A::Error> {
                let mut envelope = Envelope {
                    has_id: false,
                    jsonrpc_is_v2: false,
                };
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    let value: Skim = map.next_value()?;
                    match key.as_ref() {
                        "id" => envelope.has_id = true,
                        // The last duplicate wins, as in `serde_json::Map::insert`.
                        "jsonrpc" => envelope.jsonrpc_is_v2 = value.0,
                        _ => {}
                    }
                }
                Ok(envelope)
            }
        }
        d.deserialize_map(Members)
    }
}

/// Any JSON value, read and dropped; keeps only whether it is the string `"2.0"`. Unlike `IgnoredAny` it rejects what
/// `serde_json::Value` rejects (bad escapes or UTF-8, numbers out of range, the depth limit), which the daemon answers
/// with a parse error.
struct Skim(bool);

impl<'de> serde::Deserialize<'de> for Skim {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Any;
        impl<'de> serde::de::Visitor<'de> for Any {
            type Value = Skim;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Skim, E> {
                Ok(Skim(false))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Skim, E> {
                Ok(Skim(false))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Skim, E> {
                Ok(Skim(false))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Skim, E> {
                Ok(Skim(false))
            }
            fn visit_str<E>(self, v: &str) -> Result<Skim, E> {
                Ok(Skim(v == "2.0"))
            }
            fn visit_unit<E>(self) -> Result<Skim, E> {
                Ok(Skim(false))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Skim, A::Error> {
                while seq.next_element::<Skim>()?.is_some() {}
                Ok(Skim(false))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Skim, A::Error> {
                while map.next_entry::<Skim, Skim>()?.is_some() {}
                Ok(Skim(false))
            }
        }
        d.deserialize_any(Any)
    }
}

#[allow(clippy::too_many_arguments)]
fn relay(
    stream: Stream,
    events: &Receiver<Event>,
    send: Sender<Event>,
    input_gate: &InputGate,
    attempt: usize,
    first: Vec<u8>,
    link: &mut Link,
    out: &mut impl Write,
) -> Result<Relay> {
    let token = crate::state::load_or_create_token()?;
    // Read before the deadline starts: finding the project and its bindings can take a while on a busy machine.
    let meta = crate::mcp::local_session_meta();
    {
        // A full daemon drops the pipe before sending a hello. Never send agent
        // traffic until the peer proves it holds the token.
        let mut reader = BufReader::new(DeadlineReader::new(&stream, HANDSHAKE_TIMEOUT));
        if let Err(e) = crate::mcp::client_handshake_with_meta(
            &mut reader,
            &mut &stream,
            &token,
            &crate::state::random_hex(32)?,
            &meta,
        ) {
            eprintln!("footnote: daemon handshake failed: {e:#}");
            return Ok(Relay::DaemonLost(first));
        }
    }
    let stream = Arc::new(RelayStream::new(stream));
    relay_io(
        ArcStream(Arc::clone(&stream)),
        ArcStream(Arc::clone(&stream)),
        &|| stream.close(),
        out,
        events,
        send,
        input_gate,
        attempt,
        first,
        DRAIN_LIMIT,
        link,
    )
}

/// `close` must make the blocked and later calls of `daemon_reader` and `daemon_writer` fail; it can be called repeatedly.
#[allow(clippy::too_many_arguments)]
fn relay_io<R: Read + Send + 'static, W: Write + Send + 'static, Out: Write>(
    daemon_reader: R,
    mut daemon_writer: W,
    close: &dyn Fn(),
    out: &mut Out,
    events: &Receiver<Event>,
    send: Sender<Event>,
    input_gate: &InputGate,
    attempt: usize,
    first: Vec<u8>,
    drain_limit: Duration,
    link: &mut Link,
) -> Result<Relay> {
    let send_out = send.clone();
    let reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(daemon_reader);
        while let Ok(Some(line)) = next_line(&mut reader) {
            if send_out.send(Event::Output(attempt, Some(line))).is_err() {
                return;
            }
        }
        let _ = send_out.send(Event::Output(attempt, None));
    });

    // Dedicated writer decouples outbound daemon writes from inbound response draining so full OS pipe/socket buffers
    // in both directions can never deadlock the proxy against the single-threaded per-connection daemon loop (#922).
    let (write_tx, write_rx) = channel::<Vec<u8>>();
    let writer = std::thread::spawn(move || {
        while let Ok(line) = write_rx.recv() {
            if daemon_writer
                .write_all(&line)
                .and_then(|()| daemon_writer.flush())
                .is_err()
            {
                let mut unsent = line;
                for queued in write_rx.try_iter() {
                    unsent.extend_from_slice(&queued);
                }
                let _ = send.send(Event::WriteFailed(attempt, unsent));
                return;
            }
            if send.send(Event::WriteDone(attempt)).is_err() {
                return;
            }
        }
        let _ = send.send(Event::WriterFinished(attempt));
    });

    let _threads = RelayThreads {
        close,
        threads: [reader, writer],
    };
    // Declared after `_threads`, so dropped before it: an idle writer ends only once its queue is closed.
    let mut write_tx = Some(write_tx);
    let mut write_has_permit = std::collections::VecDeque::<bool>::new();
    let mut outstanding = 0usize;
    let mut stdin_eof = false;
    let mut writer_finished = false;
    let mut drain = None::<Instant>;

    let release_all_permits = |queue: &mut std::collections::VecDeque<bool>| {
        let permits = queue.drain(..).filter(|&has_permit| has_permit).count();
        release_input_permit(input_gate, permits);
    };

    if !first.is_empty()
        && let Some(tx) = write_tx.as_ref()
    {
        for part in first.split_inclusive(|&b| b == b'\n') {
            if part.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if tx.send(part.to_vec()).is_err() {
                return Ok(Relay::DaemonLost(first));
            }
            write_has_permit.push_back(false);
            outstanding += usize::from(has_rpc_id(part));
        }
    }

    loop {
        if stdin_eof && writer_finished && outstanding == 0 {
            release_all_permits(&mut write_has_permit);
            return Ok(Relay::Done);
        }
        let event = if let Some(deadline) = drain {
            let left = deadline.saturating_duration_since(Instant::now());
            // Checked first: a zero wait still takes queued events, so a stream of notifications would never end.
            let next = if left.is_zero() {
                Err(RecvTimeoutError::Timeout)
            } else {
                events.recv_timeout(left)
            };
            match next {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    release_all_permits(&mut write_has_permit);
                    let cause = format!("no reply from the daemon for {drain_limit:?}");
                    return end_of_input(outstanding, &cause);
                }
            }
        } else {
            match events.recv_timeout(BINARY_CHECK) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => {
                    if !stdin_eof && outstanding == 0 && write_has_permit.is_empty() && link.stale()
                    {
                        return Ok(Relay::Retire(Vec::new()));
                    }
                    continue;
                }
                Err(e @ RecvTimeoutError::Disconnected) => return Err(e.into()),
            }
        };
        match event {
            Event::Input(line) => {
                if is_oversize(&line) {
                    release_input_permit(input_gate, 1);
                    let reply = oversize_reply();
                    if let Err(e) = out.write_all(&reply).and_then(|()| out.flush()) {
                        if e.kind() == std::io::ErrorKind::BrokenPipe {
                            release_all_permits(&mut write_has_permit);
                            return Ok(Relay::Done);
                        }
                        release_all_permits(&mut write_has_permit);
                        return Err(e.into());
                    }
                    continue;
                }
                let Some(line) = (match line {
                    Ok(v) => v,
                    Err(e) => {
                        release_input_permit(input_gate, 1);
                        release_all_permits(&mut write_has_permit);
                        return Err(e.into());
                    }
                }) else {
                    release_input_permit(input_gate, 1);
                    stdin_eof = true;
                    write_tx = None;
                    drain = Some(Instant::now() + drain_limit);
                    continue;
                };
                if line.iter().all(u8::is_ascii_whitespace) {
                    release_input_permit(input_gate, 1);
                    continue;
                }
                // Between requests only: a disconnect with one in flight would lose its reply.
                if outstanding == 0 && write_has_permit.is_empty() && link.stale() {
                    release_input_permit(input_gate, 1);
                    return Ok(Relay::Retire(line));
                }
                if let Some(tx) = write_tx.as_ref() {
                    let expects_reply = has_rpc_id(&line);
                    if let Err(e) = tx.send(line) {
                        release_input_permit(input_gate, 1);
                        release_all_permits(&mut write_has_permit);
                        return Ok(Relay::DaemonLost(e.0));
                    }
                    write_has_permit.push_back(true);
                    outstanding += usize::from(expects_reply);
                } else {
                    release_input_permit(input_gate, 1);
                }
            }
            Event::WriteDone(from) if from != attempt => continue,
            Event::WriteDone(_) => {
                if write_has_permit.pop_front() == Some(true) {
                    release_input_permit(input_gate, 1);
                }
            }
            Event::WriterFinished(from) if from != attempt => continue,
            Event::WriterFinished(_) => writer_finished = true,
            Event::WriteFailed(from, _) if from != attempt => continue,
            // After EOF a new relay would wait for a second EOF that never comes (#998), so do not reconnect: read the
            // replies already on the way, bounded by `drain`, and report the rest as dropped.
            Event::WriteFailed(..) if stdin_eof => {
                release_all_permits(&mut write_has_permit);
                writer_finished = true;
            }
            Event::WriteFailed(_, unsent) => {
                release_all_permits(&mut write_has_permit);
                return Ok(Relay::DaemonLost(unsent));
            }
            Event::Output(from, _) if from != attempt => continue,
            Event::Output(_, None) if stdin_eof => {
                release_all_permits(&mut write_has_permit);
                return end_of_input(outstanding, "the daemon closed the connection");
            }
            Event::Output(_, None) => {
                release_all_permits(&mut write_has_permit);
                return Ok(Relay::DaemonLost(Vec::new()));
            }
            Event::Output(_, Some(line)) => {
                if let Err(e) = out.write_all(&line).and_then(|()| out.flush()) {
                    release_all_permits(&mut write_has_permit);
                    if e.kind() == std::io::ErrorKind::BrokenPipe {
                        return Ok(Relay::Done);
                    }
                    return Err(e.into());
                }
                if has_rpc_id(&line) {
                    link.healthy = true;
                    outstanding = outstanding.saturating_sub(1);
                    drain = drain.map(|_| Instant::now() + drain_limit);
                }
            }
        }
    }
}

/// How a relay ends once the agent has closed its input: an error, so a non-zero exit, if replies never came.
fn end_of_input(outstanding: usize, cause: &str) -> Result<Relay> {
    anyhow::ensure!(
        outstanding == 0,
        "{cause} after input closed; dropped replies: {outstanding} (those requests may still have run)"
    );
    Ok(Relay::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_idle_unloads_once_and_rearms_after_work() {
        let mut unloaded = None;
        assert!(!unload_due(None, 1899, 100, 0, &mut unloaded));
        assert!(!unload_due(None, 1900, 100, 1, &mut unloaded));
        assert!(unload_due(None, 1900, 100, 0, &mut unloaded));
        assert!(!unload_due(None, 1905, 100, 0, &mut unloaded));
        assert!(unload_due(None, 3800, 2000, 0, &mut unloaded));
    }

    #[test]
    fn explicit_idle_unloads_only_once_per_window() {
        let mut unloaded = None;
        let idle = Some(Duration::from_secs(5));
        assert!(unload_due(idle, 10, 5, 0, &mut unloaded));
        assert!(!unload_due(idle, 15, 5, 0, &mut unloaded));
    }

    #[cfg(feature = "memory")]
    #[test]
    fn background_drain_blocks_unload_and_rearms_without_affecting_exit() {
        let stopping = AtomicBool::new(false);
        let active = AtomicUsize::new(0);
        let mcp_in_flight = AtomicUsize::new(0);

        // First idle unload happens at t=1900 with started_at=100.
        let mut unloaded = None;
        let (last, in_flight) = idle_state(0, 0, 0, 0, 100);
        assert!(unload_due(None, 1900, last, in_flight, &mut unloaded));
        assert_eq!(unloaded, Some(100));

        // While a background drain is active, unload_due refuses to unload,
        // while begin_exit still sees only mcp_in_flight == 0.
        let (last, in_flight) = idle_state(mcp_in_flight.load(Ordering::SeqCst), 1, 0, 0, 100);
        assert!(!unload_due(None, 1905, last, in_flight, &mut unloaded));
        assert!(begin_exit(&stopping, &active, &mcp_in_flight));

        // Drain ends at t=1910: refreshes bg_last with no MCP request.
        let (last, in_flight) = idle_state(0, 0, 0, 1910, 100);
        assert!(!unload_due(None, 3709, last, in_flight, &mut unloaded));
        assert!(unload_due(None, 3710, last, in_flight, &mut unloaded));
        assert_eq!(unloaded, Some(1910));
    }

    #[test]
    fn session_slots_recover_after_limit_panic_and_spawn_failure() {
        let slots: Vec<_> = (0..MAX_SESSIONS - 1)
            .map(|_| SessionGuard::acquire().unwrap())
            .collect();
        let last = SessionGuard::acquire().unwrap();
        assert!(SessionGuard::acquire().is_none());
        let panic = std::panic::catch_unwind(move || {
            let _slot = last;
            panic!("session panic");
        });
        assert!(panic.is_err());
        let (client, server) = connected_pair("spawn-failure");
        let slot = SessionGuard::acquire().unwrap();
        spawn_session(
            move || {
                let (_server, _slot) = (server, slot);
                panic!("rejected session ran");
            },
            |_| Err(std::io::Error::other("simulated spawn failure")),
        );
        assert_eq!(
            DeadlineReader::new(&client, Duration::from_secs(2))
                .read(&mut [0])
                .unwrap(),
            0
        );
        assert!(SessionGuard::acquire().is_some());
        drop(slots);
        assert_eq!(ACTIVE.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn request_panic_releases_in_flight() {
        // Other tests serve sessions concurrently. Isolate the process-wide counter.
        if std::env::var_os("FOOTNOTE_TEST_REQUEST_PANIC").is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "daemon::tests::request_panic_releases_in_flight"])
                .env("FOOTNOTE_TEST_REQUEST_PANIC", "1")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
            return;
        }
        struct PanicWriter;
        impl Write for PanicWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                panic!("write panic")
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let panic = std::panic::catch_unwind(|| {
            let shared = Shared::new(Path::new("memory.db"), None, None);
            let mut input = &b"{\"id\":1,\"method\":\"ping\"}\n"[..];
            let _ = session_loop(&mut input, &mut PanicWriter, &shared, false);
        });
        assert!(panic.is_err());
        assert_eq!(crate::mcp::IN_FLIGHT.load(Ordering::SeqCst), 0);
        assert_ne!(crate::mcp::LAST_REQUEST.load(Ordering::SeqCst), 0);
    }

    fn connected_pair(label: &str) -> (Stream, Stream) {
        let dir = tempfile::tempdir().unwrap();
        let name = test_name(dir.path(), &format!("{label}-{}", std::process::id()));
        let listener = ListenerOptions::new()
            .name(name.clone())
            .create_sync()
            .unwrap();
        let client = Stream::connect(name).unwrap();
        (client, listener.accept().unwrap())
    }

    #[test]
    fn peer_owner_mismatch_is_rejected() {
        let (_client, server) = connected_pair("owner");
        #[cfg(windows)]
        let wrong = "S-1-0-0".to_owned();
        #[cfg(unix)]
        let wrong = libc::uid_t::MAX;
        verify_peer(&server, &current_owner().unwrap()).unwrap();
        assert!(verify_peer(&server, &wrong).is_err());
    }

    #[test]
    fn stalled_probe_closes_even_if_the_server_never_reads() {
        let (client, server) = connected_pair("probe-deadline");
        let result = probe_many_with_token(
            &client,
            &[("test", &serde_json::Value::Null)],
            &"a".repeat(64),
            Instant::now() + Duration::from_millis(100),
            &mut |_, _| panic!("no reply can arrive"),
        );
        let error = result.unwrap_err();
        let io = error.downcast_ref::<std::io::Error>().unwrap();
        assert!(matches!(
            io.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ));
        drop(client);
        assert!((&server).write_all(b"reply").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn pipe_pause_stays_short_while_a_reply_is_likely() {
        let ms = Duration::from_millis;
        assert_eq!(peek_pause_cap(Duration::ZERO), ms(4));
        assert_eq!(peek_pause_cap(ms(249)), ms(4));
        assert_eq!(peek_pause_cap(ms(250)), ms(32));
        assert_eq!(peek_pause_cap(Duration::from_secs(60)), ms(32));
    }

    #[test]
    fn silent_after_handshake_times_out_pipeline() {
        let (client, server) = connected_pair("deadline");
        let token = "a".repeat(64);
        let secret = token.clone();
        let (send, recv) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let mut reader = BufReader::new(&server);
            server_handshake(&mut reader, &mut &server, &secret, SN).unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let _ = recv.recv_timeout(Duration::from_secs(3));
        });
        let result = call_many_with_timeout(
            &client,
            &[("test", &serde_json::Value::Null)],
            &token,
            Duration::from_millis(500),
        );
        drop(send);
        drop(client);
        worker.join().unwrap();
        let err = result.unwrap_err();
        assert!(
            err.downcast_ref::<std::io::Error>()
                .is_some_and(|e| matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                )),
            "{err:#}"
        );
    }

    #[test]
    fn endpoint_survives_database_creation() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(".").join("memory.db");
        let before = endpoint_name(&db);
        std::fs::write(&db, []).unwrap();
        assert_eq!(before, endpoint_name(&db));
        assert_eq!(before, endpoint_name(&std::fs::canonicalize(db).unwrap()));
    }

    #[cfg(windows)]
    #[test]
    fn endpoint_name_normalizes_windows_casing_slashes_and_verbatim() {
        let upper = endpoint_name(Path::new(r"C:\Temp\Fn898\Memory.db"));
        let lower = endpoint_name(Path::new("c:/temp/fn898/memory.db"));
        let verbatim = endpoint_name(Path::new(r"\\?\C:\Temp\Fn898\memory.db"));
        assert_eq!(upper, lower);
        assert_eq!(upper, verbatim);
    }

    #[test]
    fn null_id_error_ends_pipeline_immediately() {
        let token = "a".repeat(64);
        let input = format!(
            "{{\"footnote\":{{\"hello\":{{\"nonce\":\"{SN}\"}}}}}}\n\
             {{\"footnote\":{{\"ready\":{{\"proof\":\"{}\"}}}}}}\n\
             {{\"id\":null,\"error\":{{\"code\":-32700,\"message\":\"malformed\"}}}}\n",
            proof(&token, "s", SN, CN)
        );
        let err = call_over_rw(
            &mut input.as_bytes(),
            &mut Vec::new(),
            &token,
            CN,
            "test",
            &serde_json::Value::Null,
        )
        .unwrap_err();
        assert!(err.to_string().contains("malformed"), "{err:#}");
    }

    #[test]
    fn pre_handshake_disconnect_preserves_pending_request() {
        let (client, server) = connected_pair("refuse");
        drop(server);
        let pending = b"pending\n".to_vec();
        let (send, events) = channel::<Event>();
        let gate: InputGate = Arc::new((Mutex::new(0), Condvar::new()));
        let outcome = relay(
            client,
            &events,
            send,
            &gate,
            0,
            pending.clone(),
            &mut Link::default(),
            &mut Vec::new(),
        )
        .unwrap();
        assert!(matches!(outcome, Relay::DaemonLost(line) if line == pending));
    }

    #[test]
    fn cleanup_preserves_another_daemons_records() {
        let t = tempfile::tempdir().unwrap();
        write_startup_record(t.path(), "footnote-other").unwrap();
        std::fs::write(t.path().join("daemon.pid"), "0").unwrap();
        remove_startup_record(t.path()).unwrap();
        for name in [ENDPOINT_FILE, "daemon.pid", "daemon.identity"] {
            assert!(t.path().join(name).exists());
        }
    }

    #[test]
    fn startup_identity_is_atomic_bounded_and_pid_bound() {
        let t = tempfile::tempdir().unwrap();
        write_startup_record(t.path(), "footnote-test").unwrap();
        let pid: u32 = std::fs::read_to_string(t.path().join("daemon.pid"))
            .unwrap()
            .parse()
            .unwrap();
        let identity: serde_json::Value =
            serde_json::from_slice(&std::fs::read(t.path().join("daemon.identity")).unwrap())
                .unwrap();
        assert_eq!(identity["pid"].as_u64(), Some(u64::from(pid)));
        assert_eq!(
            identity["process_start"].as_u64(),
            footnote_core::jobs::current_process_start()
        );
        assert_eq!(identity.as_object().unwrap().len(), 2);
        assert!(std::fs::read_dir(t.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
    }

    #[test]
    fn startup_publishes_pid_only_after_identity_and_endpoint() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let endpoint_path = state.join(ENDPOINT_FILE);
        let pid_path = state.join("daemon.pid");
        std::fs::create_dir(&endpoint_path).unwrap();
        assert!(write_startup_record(state, "footnote-test").is_err());
        assert!(!pid_path.exists());
        assert!(state.join("daemon.identity").is_file());

        std::fs::remove_dir(&endpoint_path).unwrap();
        std::fs::create_dir(&pid_path).unwrap();
        assert!(write_startup_record(state, "footnote-test").is_err());
        assert_eq!(
            std::fs::read_to_string(endpoint_path).unwrap(),
            "footnote-test"
        );
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn live_non_footnote_pid_without_matching_identity_does_not_block_publication() {
        use std::process::{Command, Stdio};

        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        #[cfg(windows)]
        let mut command = {
            let mut command = Command::new("cmd.exe");
            command.args(["/d", "/c", "set /p answer="]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = Command::new("sh");
            command.args(["-c", "read answer"]);
            command
        };
        let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
        let pid = child.id();
        let start = footnote_core::jobs::process_start_identity(pid).unwrap();
        let my_pid = std::process::id();
        std::fs::write(state.join("daemon.pid"), pid.to_string()).unwrap();
        let without_identity = other_daemon_is_published_for(state, my_pid);
        let check_identity = |recorded_pid, recorded_start| {
            let identity =
                serde_json::json!({"pid": recorded_pid, "process_start": recorded_start});
            std::fs::write(state.join("daemon.identity"), identity.to_string()).unwrap();
            other_daemon_is_published_for(state, my_pid)
        };
        let wrong_pid = check_identity(my_pid, start);
        let wrong_start = check_identity(pid, start ^ 1);
        let matching = check_identity(pid, start);
        child.wait().unwrap();
        assert!(!without_identity);
        assert!(!wrong_pid);
        assert!(!wrong_start);
        assert!(matching);
    }
    use std::io::BufReader;

    use crate::mcp::{client_handshake, proof, server_handshake};

    const SN: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const CN: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn auth_line(token: &str, client_nonce: &str) -> String {
        format!(
            "{{\"footnote\":{{\"auth\":{{\"nonce\":\"{client_nonce}\",\"proof\":\"{}\"}}}}}}\n",
            proof(token, "c", SN, client_nonce)
        )
    }

    fn serve(input: &str, token: &str) -> (Result<Option<String>>, String) {
        let mut reader = BufReader::new(input.as_bytes());
        let mut out: Vec<u8> = Vec::new();
        let result = server_handshake(&mut reader, &mut out, token, SN);
        (result, String::from_utf8_lossy(&out).to_string())
    }

    #[test]
    fn a_daemon_absent_at_start_is_started_and_then_used() {
        let mut tries = 0;
        let mut started = 0;
        let got = connect_or_start(
            || {
                tries += 1;
                // Absent at the first try and until the start has had two polls.
                if tries >= 4 {
                    Ok("daemon")
                } else {
                    anyhow::bail!("none")
                }
            },
            || {
                started += 1;
                Ok(true)
            },
            Duration::from_secs(5),
            Duration::from_millis(1),
        );
        assert_eq!(got, Some("daemon"));
        assert_eq!(started, 1);
    }

    #[test]
    fn a_running_daemon_is_not_started_again() {
        let got = connect_or_start(
            || Ok(1),
            || panic!("a daemon answered; none must be started"),
            Duration::from_secs(1),
            Duration::from_millis(1),
        );
        assert_eq!(got, Some(1));
    }

    #[test]
    fn no_daemon_when_it_is_switched_off_fails_to_start_or_never_listens() {
        let never = || -> Result<()> { anyhow::bail!("none") };
        let tick = Duration::from_millis(1);
        assert!(connect_or_start(never, || Ok(false), tick * 50, tick).is_none());
        assert!(
            connect_or_start(never, || anyhow::bail!("spawn failed"), tick * 50, tick).is_none()
        );
        let t = Instant::now();
        assert!(connect_or_start(never, || Ok(true), tick * 20, tick).is_none());
        assert!(t.elapsed() < Duration::from_secs(10), "the wait is bounded");
    }

    #[test]
    fn a_correct_proof_is_accepted_and_the_server_proves_itself_back() {
        let token = "a".repeat(64);
        let (result, out) = serve(&auth_line(&token, CN), &token);
        assert!(result.is_ok(), "{result:?}");
        assert!(out.contains("\"hello\""), "{out}");
        assert!(out.contains(&proof(&token, "s", SN, CN)), "{out}");
        assert!(!out.contains(&token), "the token must never be sent");
    }

    #[test]
    fn a_wrong_token_is_rejected_and_gets_no_server_proof() {
        let token = "a".repeat(64);
        let (result, out) = serve(&auth_line(&"b".repeat(64), CN), &token);
        assert!(result.is_err(), "wrong token accepted");
        assert!(
            !out.contains("\"ready\""),
            "server proved itself to a stranger"
        );
    }

    #[test]
    fn a_proof_for_another_nonce_cannot_be_replayed() {
        let token = "a".repeat(64);
        let other = "3333333333333333333333333333333333333333333333333333333333333333";
        let recorded = format!(
            "{{\"footnote\":{{\"auth\":{{\"nonce\":\"{CN}\",\"proof\":\"{}\"}}}}}}\n",
            proof(&token, "c", other, CN)
        );
        assert!(serve(&recorded, &token).0.is_err(), "replay accepted");
    }

    #[test]
    fn skipping_oversized_or_malformed_handshakes_is_rejected() {
        let token = "a".repeat(64);
        let mcp = format!("{}\n", r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        assert!(
            serve(&mcp, &token).0.is_err(),
            "unauthenticated request accepted"
        );
        assert!(serve(&auth_line(&token, "short"), &token).0.is_err());
        assert!(
            serve(&"x".repeat(10_000), &token).0.is_err(),
            "oversized line accepted"
        );
        assert!(serve("", &token).0.is_err(), "closed connection accepted");
    }

    #[test]
    fn a_replaced_binary_is_noticed_and_a_missing_one_is_not() {
        let dir = std::env::temp_dir().join(format!("footnote-replaced-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("footnote.exe");
        std::fs::write(&exe, b"old build").unwrap();
        let built = binary_stamp(&exe).unwrap();
        assert!(!replaced(&exe, built), "same binary seen as replaced");
        std::fs::remove_file(&exe).unwrap();
        assert!(!replaced(&exe, built), "mid-update gap seen as replaced");
        std::fs::write(&exe, b"the new, longer build").unwrap();
        assert!(replaced(&exe, built), "new build not noticed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_daemon_without_a_token_fails_closed() {
        let dir = std::env::temp_dir().join(format!("footnote-notoken-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shared = Shared::new(&dir.join("corpus.db"), None, None);
        let mut reader = BufReader::new(&b""[..]);
        let mut out: Vec<u8> = Vec::new();
        assert!(session_loop(&mut reader, &mut out, &shared, true).is_err());
    }

    #[test]
    fn the_client_refuses_a_server_that_does_not_know_the_token() {
        let token = "a".repeat(64);
        let hello = format!("{{\"footnote\":{{\"hello\":{{\"nonce\":\"{SN}\"}}}}}}\n");
        let ready = |t: &str| {
            format!(
                "{{\"footnote\":{{\"ready\":{{\"proof\":\"{}\"}}}}}}\n",
                proof(t, "s", SN, CN)
            )
        };
        let run = |t: &str| {
            let input = format!("{hello}{}", ready(t));
            let mut reader = BufReader::new(input.as_bytes());
            let mut out: Vec<u8> = Vec::new();
            let result = client_handshake(&mut reader, &mut out, &token, CN);
            (result, String::from_utf8_lossy(&out).to_string())
        };
        let (good, sent) = run(&token);
        assert!(good.is_ok(), "{good:?}");
        assert!(!sent.contains(&token), "the client leaked the token");
        assert!(run(&"b".repeat(64)).0.is_err(), "impostor server accepted");
    }

    /// Test endpoint name. Unix sockets go in the test's own temp folder: the shared state folder (`target/test-state`) can sit
    /// on a filesystem without Unix socket support, such as WSL's /mnt/<drive> (#360).
    fn test_name(dir: &std::path::Path, endpoint: &str) -> Name<'static> {
        #[cfg(windows)]
        {
            let _ = dir;
            name_of(endpoint).unwrap()
        }
        #[cfg(not(windows))]
        {
            dir.join(format!("{endpoint}.sock"))
                .to_fs_name::<GenericFilePath>()
                .unwrap()
        }
    }

    /// Client side of `test_name`; on Windows the product connect, with its busy-pipe wait.
    fn connect_test(dir: &std::path::Path, endpoint: &str) -> Stream {
        #[cfg(windows)]
        {
            let _ = dir;
            connect_endpoint(endpoint).unwrap()
        }
        #[cfg(not(windows))]
        {
            Stream::connect(test_name(dir, endpoint)).unwrap()
        }
    }

    #[test]
    fn token_cache_reloads_on_stamp_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.token");
        let mut cache = TokenCache::default();
        std::fs::write(&path, "a".repeat(64)).unwrap();
        // Date past FileStamp's 50 ms racy window (#1027) so TokenCache caches the first read.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        let load = || Ok(std::fs::read_to_string(&path)?);
        let first = cache.get(&path, load).unwrap();
        let hit = cache
            .get(&path, || panic!("cache hit reopened token"))
            .unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        std::fs::write(&path, "b".repeat(65)).unwrap();
        let next = cache.get(&path, load).unwrap();
        assert_eq!(&*next, "b".repeat(65));
        std::fs::remove_file(&path).unwrap();
        assert!(cache.get(&path, load).is_err());
    }

    #[cfg(feature = "memory")]
    #[test]
    fn accepts_while_startup_backfill_is_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = format!("footnote-readiness-test-{}", std::process::id());
        let listener = ListenerOptions::new()
            .name(test_name(dir.path(), &endpoint))
            .create_sync()
            .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let worker = spawn_startup_backfill(move || {
                entered_tx.send(()).unwrap();
                let _ = finish_rx.recv_timeout(Duration::from_secs(5));
            })
            .unwrap();
            let stream = listener.accept().unwrap();
            accepted_tx.send(()).unwrap();
            worker.join().unwrap();
            drop(stream);
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let _client = connect_test(dir.path(), &endpoint);
        let accepted = accepted_rx.recv_timeout(Duration::from_secs(2));
        let _ = finish_tx.send(());
        server.join().unwrap();
        accepted.unwrap();
    }

    #[test]
    fn idle_elapsed_saturates_when_last_end_exceeds_now_secs() {
        assert!(!idle_elapsed(100, 0, 101, Duration::from_secs(60)));
        assert!(!idle_elapsed(100, 0, 101, Duration::from_secs(1)));
        assert!(!idle_elapsed(160, 1, 100, Duration::from_secs(60)));
        assert!(idle_elapsed(160, 0, 100, Duration::from_secs(60)));
    }

    #[test]
    fn pipelined_call_many_over_completes_multiple_calls_and_isolates_errors() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("corpus.db");
        crate::app::open(&db, true).unwrap();
        let token = "a".repeat(64);
        let shared = Shared::new(&db, None, Some(token.clone()));
        let endpoint = format!("footnote-pipe-many-{}-{}", std::process::id(), 1);
        let listener = ListenerOptions::new()
            .name(test_name(dir.path(), &endpoint))
            .create_sync()
            .unwrap();
        let server = std::thread::spawn(move || {
            let stream = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut out = &stream;
            let _ = session_loop(&mut reader, &mut out, &shared, true);
        });

        let client = Stream::connect(test_name(dir.path(), &endpoint)).unwrap();
        let mut reader = BufReader::new(&client);
        let mut writer = &client;
        let health_args = serde_json::json!({"op": "health"});
        let bad_args = serde_json::json!({});
        let stats_args = serde_json::json!({"op": "stats"});
        let results = call_many_over_rw(
            &mut reader,
            &mut writer,
            &token,
            CN,
            &[
                ("footnote_info", &health_args),
                ("footnote_no_such_tool", &bad_args),
                ("footnote_info", &stats_args),
            ],
        )
        .unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].as_ref().unwrap()["access"], "read_only");
        assert!(results[1].is_err(), "expected failing sibling tool error");
        assert!(results[2].as_ref().unwrap()["chunks"].is_number());
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn call_many_over_rw_orders_out_of_order_replies_and_ignores_notifications() {
        let token = "a".repeat(64);
        let hello = format!("{{\"footnote\":{{\"hello\":{{\"nonce\":\"{SN}\"}}}}}}\n");
        let ready = format!(
            "{{\"footnote\":{{\"ready\":{{\"proof\":\"{}\"}}}}}}\n",
            proof(&token, "s", SN, CN)
        );
        let notif = "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n";
        let r3 = "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"call\\\":3}\"}],\"isError\":false}}\n";
        let r4 = "{\"jsonrpc\":\"2.0\",\"id\":3,\"error\":{\"code\":-32602,\"message\":\"bad\"}}\n";
        let r2 = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"call\\\":2}\"}],\"isError\":false}}\n";
        let input = format!("{hello}{ready}{notif}{r3}{r4}{r2}");
        let mut reader = BufReader::new(input.as_bytes());
        let mut out: Vec<u8> = Vec::new();
        let a = serde_json::json!({"idx": 1});
        let b = serde_json::json!({"idx": 2});
        let c = serde_json::json!({"idx": 3});
        let results = call_many_over_rw(
            &mut reader,
            &mut out,
            &token,
            CN,
            &[("t1", &a), ("t2", &b), ("t3", &c)],
        )
        .unwrap();
        let sent: Vec<serde_json::Value> = std::str::from_utf8(&out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(sent.len(), 4);
        assert!(sent[0]["footnote"]["auth"].is_object());
        for (index, request) in sent[1..].iter().enumerate() {
            assert_eq!(request["method"], "tools/call");
            assert_eq!(request["id"], index + 1);
        }
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].as_ref().unwrap()["call"], 2);
        assert_eq!(results[1].as_ref().unwrap()["call"], 3);
        assert!(results[2].is_err());
    }

    #[test]
    fn call_many_over_rw_rejects_oversized_reply() {
        let token = "a".repeat(64);
        let hello = format!("{{\"footnote\":{{\"hello\":{{\"nonce\":\"{SN}\"}}}}}}\n");
        let ready = format!(
            "{{\"footnote\":{{\"ready\":{{\"proof\":\"{}\"}}}}}}\n",
            proof(&token, "s", SN, CN)
        );
        let big = "x".repeat(crate::mcp::MAX_LINE + 1);
        let input = format!("{hello}{ready}{big}\n");
        let mut reader = BufReader::new(input.as_bytes());
        let mut out: Vec<u8> = Vec::new();
        let args = serde_json::json!({});
        let err = call_many_over_rw(&mut reader, &mut out, &token, CN, &[("t1", &args)])
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds"), "{err}");
    }

    #[test]
    fn silent_client_times_out_during_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("corpus.db");
        crate::app::open(&db, true).unwrap();
        let token = "a".repeat(64);
        let shared = Shared::new(&db, None, Some(token));
        let endpoint = format!("footnote-timeout-test-{}", std::process::id());
        let listener = ListenerOptions::new()
            .name(test_name(dir.path(), &endpoint))
            .create_sync()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let stream = listener.accept().unwrap();
            let mut reader = BufReader::new(DeadlineReader::handshake(
                &stream,
                Duration::from_millis(150),
            ));
            let mut out = &stream;
            let res = session_loop(&mut reader, &mut out, &shared, true);
            let _ = tx.send(res);
        });

        let _silent_client = Stream::connect(test_name(dir.path(), &endpoint)).unwrap();
        let res = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("server must not hang on silent client");
        assert!(res.is_err(), "expected handshake timeout error");
        server.join().unwrap();
    }

    #[test]
    fn burst_connect_endpoint_handles_concurrent_clients() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("corpus.db");
        crate::app::open(&db, true).unwrap();
        let token = "a".repeat(64);
        let shared = Arc::new(Shared::new(&db, None, Some(token.clone())));
        let endpoint = format!("footnote-burst-test-{}", std::process::id());
        let listener = ListenerOptions::new()
            .name(test_name(dir.path(), &endpoint))
            .create_sync()
            .unwrap();
        let server = std::thread::spawn(move || {
            let mut workers = Vec::with_capacity(12);
            for _ in 0..12 {
                let stream = listener.accept().unwrap();
                let shared = Arc::clone(&shared);
                workers.push(std::thread::spawn(move || {
                    let mut reader =
                        BufReader::new(DeadlineReader::handshake(&stream, HANDSHAKE_TIMEOUT));
                    let mut out = &stream;
                    let _ = session_loop(&mut reader, &mut out, &shared, true);
                }));
            }
            for w in workers {
                w.join().unwrap();
            }
        });

        let mut clients = Vec::with_capacity(12);
        for _ in 0..12 {
            let ep = endpoint.clone();
            let sock_dir = dir.path().to_path_buf();
            let tok = token.clone();
            clients.push(std::thread::spawn(move || {
                let stream = connect_test(&sock_dir, &ep);
                let mut reader = BufReader::new(&stream);
                let mut writer = &stream;
                let res = call_over_rw(
                    &mut reader,
                    &mut writer,
                    &tok,
                    CN,
                    "footnote_info",
                    &serde_json::json!({"op": "health"}),
                )
                .unwrap();
                assert_eq!(res["access"], "read_only");
            }));
        }
        for c in clients {
            c.join().unwrap();
        }
        server.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn pipe_sddl_grants_current_user_and_system_only() {
        let sid = crate::state::current_user_sid_string().unwrap();
        let sddl = pipe_sddl(&sid);
        assert_eq!(sddl, format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})"));
        assert!(!sddl.contains("S-1-3-4"));
        assert!(!sddl.contains("S-1-5-32-544"));
    }

    #[cfg(windows)]
    #[test]
    fn duplicate_listener_on_same_endpoint_fails_closed() {
        use interprocess::os::windows::{
            local_socket::ListenerOptionsExt, security_descriptor::SecurityDescriptor,
        };

        let endpoint = format!("footnote-dup-listener-test-{}", std::process::id());
        let sddl = widestring::U16CString::from_str(pipe_sddl(&current_owner().unwrap())).unwrap();
        let first = ListenerOptions::new()
            .name(name_of(&endpoint).unwrap())
            .security_descriptor(SecurityDescriptor::deserialize(&sddl).unwrap())
            .create_sync()
            .expect("first listener should succeed");
        let second = ListenerOptions::new()
            .name(name_of(&endpoint).unwrap())
            .security_descriptor(SecurityDescriptor::deserialize(&sddl).unwrap())
            .create_sync();
        assert!(
            second.is_err(),
            "duplicate listener on same pipe must fail closed"
        );
        drop(first);
    }

    #[test]
    fn is_running_probes_lock_without_opening_daemon_session() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let db = state.join("memory.db");
        std::fs::write(&db, b"").unwrap();
        assert!(!is_running(state, &db), "absent lock means not running");

        let lock_path = state.join(format!("{}.lock", endpoint_name(&db)));
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock.try_lock().unwrap();
        // Unlock explicitly on drop: on Unix a concurrently forked child briefly inherits the fd
        // until `execve()`, keeping a `flock(2)` lock alive across plain `close(2)` (#1025).
        let lock = FileUnlockGuard(lock);
        assert!(is_running(state, &db), "held lock means running");

        drop(lock);
        assert!(
            !is_running(state, &db),
            "stale lock file after daemon exit must report not running"
        );
    }

    #[test]
    fn next_line_caps_line_length_at_max_line() {
        let mut exact = vec![b'a'; crate::mcp::MAX_LINE - 1];
        exact.push(b'\n');
        let mut reader = BufReader::new(std::io::Cursor::new(exact.clone()));
        let got = next_line(&mut reader).unwrap().unwrap();
        assert_eq!(got.len(), crate::mcp::MAX_LINE);

        let mut too_long = vec![b'b'; crate::mcp::MAX_LINE];
        too_long.push(b'\n');
        let mut reader = BufReader::new(std::io::Cursor::new(too_long));
        let err = next_line(&mut reader).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let unterminated = vec![b'c'; crate::mcp::MAX_LINE + 1024];
        let mut reader = BufReader::new(std::io::Cursor::new(unterminated));
        let err = next_line(&mut reader).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn next_line_terminates_an_unterminated_final_line() {
        let mut reader = BufReader::new(std::io::Cursor::new(br#"{"id":1}"#.to_vec()));
        assert_eq!(next_line(&mut reader).unwrap().unwrap(), b"{\"id\":1}\n");
        assert!(next_line(&mut reader).unwrap().is_none());
    }

    #[test]
    fn has_rpc_id_streaming_agrees_with_parsing_the_whole_request() {
        let deep = format!(
            r#"{{"jsonrpc":"2.0","method":"x","params":{}{}}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        let lines: [&[u8]; 14] = [
            br#"{"jsonrpc":"2.0","method":"x","params":{"a":[1,-2,3.5,true,null,"s"]}}"#,
            br#"{"jsonrpc":"1.0","jsonrpc":"2.0","method":"x"}"#,
            br#"{"jsonrpc":"2.0","jsonrpc":"1.0","method":"x"}"#,
            br#"{"jsonrpc":"2.0","jsonrpc":2,"method":"x"}"#,
            br#"{"\u006a\u0073onrpc":"2\u002e0","method":"x"}"#,
            br#"{"jsonrpc":"2.0","\u0069d":1}"#,
            br#"{"jsonrpc":"2.0","method":"x"} trailing"#,
            br#"{"jsonrpc":"2.0","method":"x","params":1e999}"#,
            br#"{"jsonrpc":"2.0","method":"x","params":"\ud800"}"#,
            b"{\"jsonrpc\":\"2.0\",\"method\":\"x\",\"params\":\"\xff\"}",
            br#""2.0""#,
            b"null",
            b"",
            deep.as_bytes(),
        ];
        for line in lines {
            let whole = serde_json::from_slice::<serde_json::Value>(line).map_or(true, |v| {
                !v.is_object()
                    || v.get("id").is_some()
                    || v.get("jsonrpc").and_then(serde_json::Value::as_str) != Some("2.0")
            });
            assert_eq!(has_rpc_id(line), whole, "{}", String::from_utf8_lossy(line));
        }
    }

    #[test]
    fn has_rpc_id_expects_replies_for_batches_and_malformed_json() {
        assert!(has_rpc_id(br#"{"id":1,"method":"ping"}"#));
        assert!(has_rpc_id(br#"{"id":null}"#));
        assert!(has_rpc_id(br#"[{"id":1,"method":"ping"}]"#));
        assert!(has_rpc_id(b"[]"));
        assert!(has_rpc_id(b"{not json\n"));
        assert!(has_rpc_id(b"5"));
        assert!(has_rpc_id(br#"{"method":"notifications/initialized"}"#));
        assert!(has_rpc_id(br#"{"method":"x","params":{"id":2}}"#));
        assert!(!has_rpc_id(
            br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        ));
        assert!(!has_rpc_id(
            br#"{"jsonrpc":"2.0","method":"x","params":{"id":2}}"#
        ));
    }

    #[test]
    fn relay_pipelines_large_requests_and_replies_without_deadlock() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let count = 24usize;
        let pad = "x".repeat(32 * 1024);

        let server = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut writer = sock;
            for expected_id in 1..=count {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(req["id"], expected_id);
                let reply = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": expected_id,
                    "result": { "payload": req["params"]["payload"] },
                });
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                writer.write_all(&bytes).unwrap();
                writer.flush().unwrap();
            }
        });

        let client = std::net::TcpStream::connect(addr).unwrap();
        let client_reader = client.try_clone().unwrap();
        let (send, events) = channel::<Event>();
        let gate: InputGate = Arc::new((Mutex::new(0), Condvar::new()));
        for id in 1..=count {
            let req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "echo",
                "params": { "payload": pad },
            });
            let mut bytes = serde_json::to_vec(&req).unwrap();
            bytes.push(b'\n');
            acquire_input_permit(&gate);
            send.send(Event::Input(Ok(Some(bytes)))).unwrap();
        }
        acquire_input_permit(&gate);
        send.send(Event::Input(Ok(None))).unwrap();

        let (done_tx, done_rx) = channel();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let res = relay_io(
                client_reader,
                client,
                &|| {},
                &mut out,
                &events,
                send,
                &gate,
                0,
                Vec::new(),
                DRAIN_LIMIT,
                &mut Link::default(),
            )
            .map(|r| (matches!(r, Relay::Done), out));
            let _ = done_tx.send(res);
        });

        let (is_done, out) = done_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("relay deadlocked on pipelined large frames")
            .unwrap();
        assert!(is_done);
        server.join().unwrap();
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), count);
        for (idx, line) in lines.iter().enumerate() {
            assert_eq!(line["id"], idx + 1);
            assert_eq!(line["result"]["payload"].as_str().unwrap().len(), pad.len());
        }
    }

    #[test]
    fn relay_drains_pipelined_reply_after_notification_missing_jsonrpc() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut writer = sock;

            let mut line1 = String::new();
            reader.read_line(&mut line1).unwrap();
            writer
                .write_all(
                    br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"invalid request"}}
"#,
                )
                .unwrap();
            writer.flush().unwrap();

            let mut line2 = String::new();
            reader.read_line(&mut line2).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            writer
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n")
                .unwrap();
            writer.flush().unwrap();
        });

        let client = std::net::TcpStream::connect(addr).unwrap();
        let client_reader = client.try_clone().unwrap();
        let (send, events) = channel::<Event>();
        let gate: InputGate = Arc::new((Mutex::new(0), Condvar::new()));
        for raw in [
            b"{\"method\":\"notifications/initialized\"}\n".as_slice(),
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n".as_slice(),
        ] {
            acquire_input_permit(&gate);
            send.send(Event::Input(Ok(Some(raw.to_vec())))).unwrap();
        }
        acquire_input_permit(&gate);
        send.send(Event::Input(Ok(None))).unwrap();

        let mut out = Vec::new();
        let res = relay_io(
            client_reader,
            client,
            &|| {},
            &mut out,
            &events,
            send,
            &gate,
            0,
            Vec::new(),
            DRAIN_LIMIT,
            &mut Link::default(),
        )
        .unwrap();
        assert!(matches!(res, Relay::Done));
        server.join().unwrap();

        let lines: Vec<serde_json::Value> = std::str::from_utf8(&out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0]["error"]["code"], -32600);
        assert!(lines[0]["id"].is_null());
        assert_eq!(lines[1]["id"], 1);
        assert_eq!(lines[1]["result"]["ok"], true);
    }

    /// Pipes `requests` pings into the relay, closes input, and runs it against a daemon. Returns the outcome (the
    /// error text on failure) and what the agent received. Panics if the relay is still running after 30 s.
    fn relay_closed_input<R, W>(
        daemon_reader: R,
        daemon_writer: W,
        requests: usize,
        limit: Duration,
    ) -> (std::result::Result<(), String>, String)
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        let (send, events) = channel::<Event>();
        let gate: InputGate = Arc::new((Mutex::new(0), Condvar::new()));
        for id in 1..=requests {
            let line = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"ping\"}}\n");
            acquire_input_permit(&gate);
            send.send(Event::Input(Ok(Some(line.into_bytes()))))
                .unwrap();
        }
        acquire_input_permit(&gate);
        send.send(Event::Input(Ok(None))).unwrap();
        let (done, result) = channel();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let end = relay_io(
                daemon_reader,
                daemon_writer,
                &|| {},
                &mut out,
                &events,
                send,
                &gate,
                0,
                Vec::new(),
                limit,
                &mut Link::default(),
            );
            let end = end.map(|_| ()).map_err(|e| e.to_string());
            let _ = done.send((end, String::from_utf8(out).unwrap()));
        });
        result
            .recv_timeout(Duration::from_secs(30))
            .expect("the relay outlived its drain limit")
    }

    /// A TCP daemon that runs `serve` on the accepted socket, and the relay's two halves of the connection.
    fn fake_daemon(
        serve: impl FnOnce(BufReader<std::net::TcpStream>, std::net::TcpStream) + Send + 'static,
    ) -> (std::net::TcpStream, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (sock, _) = listener.accept().unwrap();
        std::thread::spawn(move || serve(BufReader::new(sock.try_clone().unwrap()), sock));
        (client.try_clone().unwrap(), client)
    }

    /// Reads `count` request lines, so the fake daemon never answers before it was asked.
    fn take_requests(reader: &mut impl BufRead, count: usize) {
        for _ in 0..count {
            reader.read_line(&mut String::new()).unwrap();
        }
    }

    fn send_reply(writer: &mut impl Write, id: usize) {
        let line = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}\n");
        writer.write_all(line.as_bytes()).unwrap();
    }

    #[test]
    fn relay_waits_past_three_seconds_for_a_slow_reply() {
        let (reader, writer) = fake_daemon(|mut requests, mut sock| {
            take_requests(&mut requests, 1);
            std::thread::sleep(Duration::from_millis(3200));
            send_reply(&mut sock, 1);
        });
        let (end, out) = relay_closed_input(reader, writer, 1, DRAIN_LIMIT);
        assert_eq!(end, Ok(()));
        assert!(out.contains("\"id\":1"), "{out}");
    }

    #[test]
    fn relay_restarts_the_drain_limit_at_each_reply() {
        let (reader, writer) = fake_daemon(|mut requests, mut sock| {
            take_requests(&mut requests, 2);
            for id in 1..=2 {
                std::thread::sleep(Duration::from_millis(1200));
                send_reply(&mut sock, id);
            }
        });
        let (end, out) = relay_closed_input(reader, writer, 2, Duration::from_secs(2));
        assert_eq!(end, Ok(()));
        assert_eq!(out.lines().count(), 2, "{out}");
    }

    #[test]
    fn relay_reports_the_replies_dropped_at_the_drain_limit() {
        let (hold, held) = channel::<()>();
        let (reader, writer) = fake_daemon(move |mut requests, mut sock| {
            take_requests(&mut requests, 3);
            send_reply(&mut sock, 1);
            let _ = held.recv();
        });
        let (end, out) = relay_closed_input(reader, writer, 3, Duration::from_secs(1));
        drop(hold);
        let error = end.unwrap_err();
        assert!(error.contains("for 1s after input closed"), "{error}");
        assert!(error.contains("dropped replies: 2"), "{error}");
        assert_eq!(out.lines().count(), 1, "{out}");
    }

    #[test]
    fn relay_reports_the_replies_dropped_when_the_daemon_closes() {
        let (reader, writer) = fake_daemon(|mut requests, sock| {
            take_requests(&mut requests, 1);
            sock.shutdown(std::net::Shutdown::Both).unwrap();
        });
        let (end, _) = relay_closed_input(reader, writer, 1, DRAIN_LIMIT);
        let error = end.unwrap_err();
        assert!(error.contains("closed the connection"), "{error}");
        assert!(error.contains("dropped replies: 1"), "{error}");
    }

    #[test]
    fn relay_does_not_reconnect_when_a_write_fails_after_input_closed() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        /// A late line, so the failed write is seen first, then end of stream.
        struct Late(std::io::Cursor<&'static [u8]>);
        impl Read for Late {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0.position() == 0 {
                    std::thread::sleep(Duration::from_millis(200));
                }
                self.0.read(buf)
            }
        }
        let note: &[u8] = b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n";
        // One request: it and the EOF are queued before the writer starts, so the failure always follows the EOF.
        let late = Late(std::io::Cursor::new(note));
        let (end, out) = relay_closed_input(late, Broken, 1, DRAIN_LIMIT);
        let error = end.unwrap_err();
        assert!(error.contains("dropped replies: 1"), "{error}");
        assert_eq!(out.lines().count(), 1, "{out}");
    }

    #[test]
    fn relay_drain_limit_is_not_extended_by_notifications() {
        let (reader, writer) = fake_daemon(|mut requests, mut sock| {
            take_requests(&mut requests, 1);
            let note = b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n";
            while sock.write_all(note).is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let (end, _) = relay_closed_input(reader, writer, 1, Duration::from_millis(300));
        assert!(end.unwrap_err().contains("dropped replies: 1"));
    }

    #[test]
    fn relay_gives_up_on_a_daemon_that_stops_reading() {
        /// Blocks every call until the test drops the other end.
        struct Stuck(Receiver<()>);
        impl Read for Stuck {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                Ok(0)
            }
        }
        impl Write for Stuck {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (hold_reader, reader) = channel();
        let (hold_writer, writer) = channel();
        let limit = Duration::from_millis(300);
        let (end, _) = relay_closed_input(Stuck(reader), Stuck(writer), 1, limit);
        drop((hold_reader, hold_writer));
        assert!(end.unwrap_err().contains("dropped replies: 1"));
    }

    /// Runs the relay over a real local socket, then checks that none of its threads still holds the connection.
    fn relay_releases(
        client: Stream,
        out: &mut impl Write,
        input: Vec<Option<Vec<u8>>>,
        limit: Duration,
    ) -> Result<Relay> {
        let stream = Arc::new(RelayStream::new(client));
        let (send, events) = channel::<Event>();
        let gate: InputGate = Arc::new((Mutex::new(0), Condvar::new()));
        for line in input {
            acquire_input_permit(&gate);
            send.send(Event::Input(Ok(line))).unwrap();
        }
        let end = relay_io(
            ArcStream(Arc::clone(&stream)),
            ArcStream(Arc::clone(&stream)),
            &|| stream.close(),
            out,
            &events,
            send,
            &gate,
            0,
            Vec::new(),
            limit,
            &mut Link::default(),
        );
        assert_eq!(
            Arc::strong_count(&stream),
            1,
            "a relay thread outlived the relay"
        );
        end
    }

    /// A request larger than the socket buffers, so writing it blocks until the daemon reads.
    fn large_request() -> Option<Vec<u8>> {
        let pad = "x".repeat(900 * 1024);
        Some(format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"{pad}\"}}\n").into_bytes())
    }

    #[test]
    fn relay_ends_its_blocked_reader_when_the_agent_closes_its_output() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (client, server) = connected_pair("relay-output");
        send_reply(&mut &server, 1);
        // The daemon stays connected and silent: only the relay can end its reader.
        let end = relay_releases(client, &mut Closed, Vec::new(), DRAIN_LIMIT).unwrap();
        assert!(matches!(end, Relay::Done));
        assert!((&server).write_all(b"reply").is_err());
    }

    #[test]
    fn relay_ends_both_blocked_threads_at_the_drain_limit() {
        let (client, server) = connected_pair("relay-drain");
        let input = vec![large_request(), large_request(), None];
        let end = relay_releases(client, &mut Vec::new(), input, Duration::from_millis(300));
        let error = end.err().unwrap().to_string();
        assert!(error.contains("dropped replies: 2"), "{error}");
        // The daemon never read the request, yet the connection is closed.
        assert!((&server).write_all(b"reply").is_err());
    }

    #[test]
    fn relay_ends_its_blocked_writer_when_the_daemon_is_lost() {
        let (client, server) = connected_pair("relay-lost");
        // A reply over the size cap ends the reader while the daemon, still connected, reads nothing.
        let daemon = std::thread::spawn(move || {
            (&server)
                .write_all(&vec![b'x'; crate::mcp::MAX_LINE + 1])
                .unwrap();
            server
        });
        let input = vec![large_request(), large_request()];
        let end = relay_releases(client, &mut Vec::new(), input, DRAIN_LIMIT).unwrap();
        assert!(matches!(end, Relay::DaemonLost(_)));
        let server = daemon.join().unwrap();
        assert!((&server).write_all(b"reply").is_err());
    }

    #[test]
    fn relay_close_keeps_a_notification_the_daemon_has_not_read_yet() {
        let (client, server) = connected_pair("relay-note");
        let note = b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\"}\n".to_vec();
        let input = vec![Some(note.clone()), None];
        let end = relay_releases(client, &mut Vec::new(), input, DRAIN_LIMIT).unwrap();
        assert!(matches!(end, Relay::Done));
        let mut line = Vec::new();
        BufReader::new(&server)
            .read_until(b'\n', &mut line)
            .unwrap();
        assert_eq!(line, note);
    }

    /// What a fake daemon saw: a connection opened or closed, numbered in order.
    #[derive(Debug, PartialEq)]
    enum Seen {
        Open(u32),
        SlowStarted(u32),
        Closed(u32),
    }

    struct Replies(Sender<String>);
    impl Write for Replies {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.send(String::from_utf8_lossy(buf).into_owned());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A proxy session over real local sockets, each connection to its own fake daemon.
    struct Session {
        send: Sender<Event>,
        gate: InputGate,
        replies: Receiver<String>,
        seen: Receiver<Seen>,
        proxy: std::thread::JoinHandle<Option<Vec<u8>>>,
        exe: std::path::PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Session {
        /// `one_reply`: each daemon dies after its first answer.
        fn start(label: &'static str, one_reply: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("footnote.exe");
            std::fs::write(&exe, b"build").unwrap();
            let watch = EngineWatch::new(exe.clone());
            let token = crate::state::load_or_create_token().unwrap();
            let (seen_tx, seen) = channel();
            let mut generation = 0;
            let mut dial = move || {
                let n = generation;
                generation += 1;
                let (client, server) = connected_pair(&format!("{label}-{n}"));
                let (token, seen) = (token.clone(), seen_tx.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(&server);
                    server_handshake(&mut reader, &mut &server, &token, SN).unwrap();
                    seen.send(Seen::Open(n)).unwrap();
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
                        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                        line.clear();
                        // Slower than the proxy's binary check: a swap must wait for this reply.
                        if request["method"] == "slow" {
                            seen.send(Seen::SlowStarted(n)).unwrap();
                            std::thread::sleep(BINARY_CHECK * 2);
                        }
                        let reply = serde_json::json!(
                            {"jsonrpc": "2.0", "id": request["id"], "result": {"daemon": n}}
                        );
                        (&server)
                            .write_all(format!("{reply}\n").as_bytes())
                            .unwrap();
                        if one_reply {
                            break;
                        }
                    }
                    // Reported before the socket drops, so it precedes the reconnect that causes.
                    let _ = seen.send(Seen::Closed(n));
                });
                // A made-up process id per daemon: they all live in this test process.
                (client, Some(n))
            };
            let (send, events) = channel::<Event>();
            let gate: InputGate = Arc::new((Mutex::new(0), Condvar::new()));
            let (reply_tx, replies) = channel();
            let (proxy_send, proxy_gate) = (send.clone(), Arc::clone(&gate));
            let proxy = std::thread::spawn(move || {
                let first = dial();
                proxy_session(
                    first,
                    &events,
                    &proxy_send,
                    &proxy_gate,
                    &mut Replies(reply_tx),
                    watch,
                    |_, _| Some(dial()),
                )
                .unwrap()
            });
            Self {
                send,
                gate,
                replies,
                seen,
                proxy,
                exe,
                _dir: dir,
            }
        }

        fn input(&self, line: Option<String>) {
            acquire_input_permit(&self.gate);
            self.send
                .send(Event::Input(Ok(line.map(String::into_bytes))))
                .unwrap();
        }

        fn ask(&self, id: u32, method: &str) {
            self.input(Some(format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"{method}\"}}\n"
            )));
        }

        /// The daemon that answered request `id`.
        fn answer(&self, id: u32) -> u64 {
            let reply = self
                .replies
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|e| panic!("request {id} got no reply: {e}"));
            let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(reply["id"], id, "{reply}");
            reply["result"]["daemon"].as_u64().unwrap()
        }

        fn saw(&self, what: &Seen) {
            let got = self.seen.recv_timeout(Duration::from_secs(10));
            assert_eq!(got.as_ref(), Ok(what));
        }

        /// A new build of another size, after time for the last write to be accounted for.
        fn swap(&self, build: usize) {
            std::thread::sleep(Duration::from_millis(50));
            std::fs::write(&self.exe, vec![b'x'; 16 + build]).unwrap();
        }

        fn end(self) -> Option<Vec<u8>> {
            self.input(None);
            self.proxy.join().unwrap()
        }
    }

    #[test]
    fn five_binary_swaps_drop_no_request_and_never_fall_back_in_process() {
        let session = Session::start("swap", false);
        session.saw(&Seen::Open(0));
        session.ask(1, "ping");
        assert_eq!(session.answer(1), 0);
        for build in 1..=5 {
            session.swap(build);
            session.ask(build as u32 + 1, "ping");
            assert_eq!(session.answer(build as u32 + 1), build as u64);
            // The old connection closes and the new one opens in either order.
            let seen: Vec<_> = (0..2)
                .map(|_| session.seen.recv_timeout(Duration::from_secs(10)).unwrap())
                .collect();
            assert!(seen.contains(&Seen::Closed(build as u32 - 1)), "{seen:?}");
            assert!(seen.contains(&Seen::Open(build as u32)), "{seen:?}");
        }
        assert_eq!(session.end(), None);
    }

    #[test]
    fn an_idle_proxy_leaves_a_replaced_daemon_and_reconnects_on_the_next_request() {
        let session = Session::start("idle", false);
        session.saw(&Seen::Open(0));
        session.swap(1);
        session.saw(&Seen::Closed(0));
        assert!(
            session.seen.recv_timeout(BINARY_CHECK).is_err(),
            "an idle proxy must not hold a daemon"
        );
        session.ask(1, "ping");
        assert_eq!(session.answer(1), 1);
        assert_eq!(session.end(), None);
    }

    #[test]
    fn a_swap_during_a_request_waits_for_its_reply() {
        let session = Session::start("busy", false);
        session.saw(&Seen::Open(0));
        session.ask(1, "slow");
        session.saw(&Seen::SlowStarted(0));
        session.swap(1);
        assert_eq!(session.answer(1), 0);
        session.saw(&Seen::Closed(0));
        assert_eq!(session.end(), None);
    }

    #[test]
    fn healthy_replies_reset_the_reconnect_limit() {
        let session = Session::start("crash", true);
        for n in 0..=MAX_RECONNECTS as u32 + 1 {
            session.saw(&Seen::Open(n));
            session.ask(n, "ping");
            assert_eq!(session.answer(n), u64::from(n));
            session.saw(&Seen::Closed(n));
        }
        assert_eq!(session.end(), None);
    }

    #[test]
    fn oversize_stdin_line_is_skipped_to_the_next_frame() {
        let mut input = vec![b'a'; crate::mcp::MAX_LINE + 10];
        input.extend_from_slice(b"\n{\"id\":2}\n");
        let mut reader = BufReader::new(std::io::Cursor::new(input));
        let err = next_input(&mut reader).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(next_input(&mut reader).unwrap().unwrap(), b"{\"id\":2}\n");
        let reply: serde_json::Value = serde_json::from_slice(&oversize_reply()).unwrap();
        assert_eq!(reply["error"]["code"], -32700);
        assert!(reply["id"].is_null());
    }

    fn spawn_sleeper() -> std::process::Child {
        #[cfg(windows)]
        let mut c = std::process::Command::new("ping");
        #[cfg(windows)]
        c.args(["-n", "60", "127.0.0.1"]);
        #[cfg(not(windows))]
        let mut c = std::process::Command::new("sleep");
        #[cfg(not(windows))]
        c.arg("60");
        c.stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleeper")
    }

    #[test]
    fn a_second_daemon_keeps_a_live_daemons_discovery_files() {
        let t = tempfile::tempdir().unwrap();
        let mut primary = spawn_sleeper();
        let pid = primary.id();
        let start = footnote_core::jobs::process_start_identity(pid);
        std::fs::write(t.path().join("daemon.pid"), pid.to_string()).unwrap();
        std::fs::write(
            t.path().join("daemon.identity"),
            serde_json::json!({"pid": pid, "process_start": start}).to_string(),
        )
        .unwrap();
        std::fs::write(t.path().join(ENDPOINT_FILE), "footnote-primary").unwrap();
        write_startup_record(t.path(), "footnote-secondary").unwrap();
        let kept = |name: &str| std::fs::read_to_string(t.path().join(name)).unwrap();
        assert_eq!(kept("daemon.pid"), pid.to_string());
        assert_eq!(kept(ENDPOINT_FILE), "footnote-primary");
        // Its own cleanup never touches the primary's files either.
        remove_startup_record(t.path()).unwrap();
        assert_eq!(kept("daemon.pid"), pid.to_string());
        let _ = primary.kill();
        let _ = primary.wait();
        // Once the primary is gone, the next daemon publishes its own.
        write_startup_record(t.path(), "footnote-secondary").unwrap();
        assert_eq!(kept("daemon.pid"), std::process::id().to_string());
        assert_eq!(kept(ENDPOINT_FILE), "footnote-secondary");
    }

    #[test]
    fn removing_missing_startup_records_is_not_an_error() {
        let t = tempfile::tempdir().unwrap();
        remove_startup_record(t.path()).unwrap();
    }

    #[test]
    fn co_running_daemons_track_instance_records_and_clean_stale_entries() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let mut first = spawn_sleeper();
        let mut second = spawn_sleeper();
        let pid1 = first.id();
        let start1 = footnote_core::jobs::process_start_identity(pid1);
        let pid2 = second.id();
        let start2 = footnote_core::jobs::process_start_identity(pid2);

        write_startup_record_for(state, "footnote-first", pid1, start1).unwrap();
        write_startup_record_for(state, "footnote-second", pid2, start2).unwrap();

        assert_eq!(
            std::fs::read_to_string(state.join("daemon.pid")).unwrap(),
            pid1.to_string()
        );
        let live = live_instance_records(state);
        assert!(live.contains(&(pid1, start1)), "{live:?}");
        assert!(live.contains(&(pid2, start2)), "{live:?}");

        // First (published) daemon exits and removes `daemon.pid`, while second stays live.
        remove_startup_record_for(state, pid1, start1).unwrap();
        let _ = first.kill();
        let _ = first.wait();
        assert!(!state.join("daemon.pid").exists());
        assert!(!instance_record_path(state, pid1, start1).exists());
        assert_eq!(live_instance_records(state), vec![(pid2, start2)]);

        // Second daemon crashes without calling `remove_startup_record`: scan cleans its stale file.
        let _ = second.kill();
        let _ = second.wait();
        assert!(live_instance_records(state).is_empty());
        assert!(
            !instance_record_path(state, pid2, start2).exists(),
            "stale instance file must be cleaned up"
        );
    }

    #[test]
    fn daemon_instance_records_enforce_no_links() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let outside = state.join("outside-daemons");
        std::fs::create_dir(&outside).unwrap();
        let decoy = outside.join(format!("{}.json", std::process::id()));
        std::fs::write(
            &decoy,
            serde_json::json!({
                "pid": std::process::id(),
                "process_start": footnote_core::jobs::current_process_start(),
            })
            .to_string(),
        )
        .unwrap();

        let daemons = daemons_dir(state);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &daemons).unwrap();
        #[cfg(windows)]
        {
            let linked = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&daemons)
                .arg(&outside)
                .output()
                .unwrap();
            assert!(linked.status.success(), "mklink /J failed: {linked:?}");
        }

        assert!(
            write_startup_record(state, "footnote-linked").is_err(),
            "write must refuse a linked daemons dir"
        );
        assert!(
            live_instance_records(state).is_empty(),
            "scan must ignore a linked daemons dir"
        );
        assert!(decoy.exists(), "linked target must not be touched");
    }

    #[test]
    fn exit_waits_for_sessions_and_closes_the_door_behind_it() {
        use std::sync::atomic::AtomicBool;
        let (stopping, active, in_flight) = (
            AtomicBool::new(false),
            AtomicUsize::new(0),
            AtomicUsize::new(0),
        );
        assert!(acquire_slot(&active, &stopping));
        assert!(
            !begin_exit(&stopping, &active, &in_flight),
            "a session is open"
        );
        assert!(
            acquire_slot(&active, &stopping),
            "still accepting after a refused exit"
        );
        active.store(0, Ordering::SeqCst);
        in_flight.store(1, Ordering::SeqCst);
        assert!(
            !begin_exit(&stopping, &active, &in_flight),
            "a request is running"
        );
        in_flight.store(0, Ordering::SeqCst);
        assert!(begin_exit(&stopping, &active, &in_flight));
        assert!(
            !acquire_slot(&active, &stopping),
            "no new session once exiting"
        );
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "memory")]
    #[test]
    fn trim_idle_caches_clears_memory_candidate_cache() {
        let dir = tempfile::tempdir().unwrap();
        let db = footnote_search::store::open(&dir.path().join("idle-mem.db"), true).unwrap();
        footnote_memory::remember(
            &mut footnote_search::store::open(&dir.path().join("idle-mem.db"), true).unwrap(),
            &serde_json::json!([{
                "kind": "fact",
                "scope": "alpha",
                "text": "Idle cache eviction test fact.",
                "observed_at": "2026-12-22"
            }]),
            &[],
            "cli",
        )
        .unwrap();
        let _ = footnote_memory::candidate_pool(&db, Some("alpha"), &[]).unwrap();
        assert!(
            !footnote_memory::candidate_cache_conn_checks_for_test(&db, Some("alpha"), &[])
                .unwrap()
                .is_empty(),
            "expected fixture candidate cache entry before trim"
        );
        let mut unloaded = None;
        // Pass idle state directly so concurrent tests using `mcp::IN_FLIGHT` or
        // `async_embed::ACTIVE_DRAINS` cannot race with this check.
        trim_idle_caches_with_state(Some(Duration::from_secs(0)), 0, 0, &mut unloaded);
        assert!(unloaded.is_some());
        assert!(
            footnote_memory::candidate_cache_conn_checks_for_test(&db, Some("alpha"), &[])
                .unwrap()
                .is_empty(),
            "expected fixture candidate cache entry to be cleared by trim"
        );
    }

    #[cfg(feature = "mimalloc")]
    #[test]
    fn mimalloc_serves_rust_allocations_and_trims() {
        // SAFETY: `bool mi_is_in_heap_region(const void*)` is a C function of the linked mimalloc library.
        unsafe extern "C" {
            fn mi_is_in_heap_region(p: *const std::ffi::c_void) -> bool;
        }
        let block = vec![7u8; 1 << 20];
        // SAFETY: `mi_is_in_heap_region` only compares the address with mimalloc's own regions; it never reads the block.
        assert!(unsafe { mi_is_in_heap_region(block.as_ptr().cast()) });
        drop(vec![1u8; 32 << 20]);
        trim_rust_allocator();
        assert!(block.iter().all(|b| *b == 7), "live memory survives a trim");
    }

    #[test]
    fn deadline_writer_retries_would_block_and_times_out_at_deadline() {
        struct FlakyWriter {
            calls: usize,
            flushes: usize,
            out: Vec<u8>,
            always_block: bool,
        }
        impl Write for FlakyWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.calls += 1;
                if self.always_block {
                    return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
                }
                if self.calls == 2 {
                    return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
                }
                if self.calls == 4 {
                    return Ok(0);
                }
                let n = buf.len().min(3);
                self.out.extend_from_slice(&buf[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.flushes += 1;
                if self.always_block || self.flushes == 1 {
                    return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
                }
                Ok(())
            }
        }

        let mut writer = DeadlineWriter {
            inner: FlakyWriter {
                calls: 0,
                flushes: 0,
                out: Vec::new(),
                always_block: false,
            },
            deadline: Instant::now() + Duration::from_secs(2),
        };
        writer.write_all(b"abcdefgh").unwrap();
        writer.flush().unwrap();
        assert_eq!(writer.inner.out, b"abcdefgh");
        assert!(writer.inner.calls > 3);
        assert_eq!(writer.inner.flushes, 2);

        let mut stalled = DeadlineWriter {
            inner: FlakyWriter {
                calls: 0,
                flushes: 0,
                out: Vec::new(),
                always_block: true,
            },
            deadline: Instant::now() + Duration::from_millis(25),
        };
        let err = stalled.write_all(b"x").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn deadline_writer_handles_permanent_zero_broken_pipe_and_expired_deadline() {
        struct ScriptedWriter {
            calls: usize,
            mode: std::io::ErrorKind,
            always_zero: bool,
        }
        impl Write for ScriptedWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                self.calls += 1;
                if self.always_zero {
                    return Ok(0);
                }
                Err(std::io::Error::from(self.mode))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        // Permanent Ok(0) terminates with TimedOut at the deadline.
        let mut zero_writer = DeadlineWriter {
            inner: ScriptedWriter {
                calls: 0,
                mode: std::io::ErrorKind::Other,
                always_zero: true,
            },
            deadline: Instant::now() + Duration::from_millis(25),
        };
        let err = zero_writer.write(b"abc").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(zero_writer.inner.calls >= 1);

        // BrokenPipe propagates immediately on the first attempt.
        let mut broken = DeadlineWriter {
            inner: ScriptedWriter {
                calls: 0,
                mode: std::io::ErrorKind::BrokenPipe,
                always_zero: false,
            },
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let err = broken.write(b"abc").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(broken.inner.calls, 1);

        // Already-expired deadline returns TimedOut without calling inner write.
        let mut expired = DeadlineWriter {
            inner: ScriptedWriter {
                calls: 0,
                mode: std::io::ErrorKind::BrokenPipe,
                always_zero: false,
            },
            deadline: Instant::now(),
        };
        let err = expired.write(b"abc").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(expired.inner.calls, 0);
    }

    #[cfg(windows)]
    #[test]
    fn probe_many_with_token_sends_payload_larger_than_pipe_buffer() {
        let (client, server) = connected_pair("probe-large-payload");
        let token = "a".repeat(64);
        let secret = token.clone();
        let big = "x".repeat(260 * 1024);
        let expected_len = big.len();
        let worker = std::thread::spawn(move || {
            let mut reader = BufReader::new(&server);
            server_handshake(&mut reader, &mut &server, &secret, SN).unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            let got_len = req["params"]["arguments"]["blob"].as_str().unwrap().len();
            let reply = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": { "content": [{ "type": "text", "text": format!("{{\"len\":{got_len}}}") }] }
            });
            writeln!(&server, "{reply}").unwrap();
            (&server).flush().unwrap();
        });

        let args = serde_json::json!({ "blob": big });
        let mut got = None;
        probe_many_with_token(
            &client,
            &[("test", &args)],
            &token,
            Instant::now() + Duration::from_secs(5),
            &mut |_, r| got = Some(r),
        )
        .unwrap();
        worker.join().unwrap();
        assert_eq!(got.unwrap().unwrap()["len"], expected_len);
    }

    #[test]
    fn lock_files_and_is_running_reject_links() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let outside = t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let db = state.join("memory.db");
        let endpoint = endpoint_name(&db);

        let link_dir = |link: &Path, target: &Path| {
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, link).unwrap();
            #[cfg(windows)]
            {
                let out = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "mklink /J failed: {out:?}");
            }
        };

        // Linked state dir is rejected by lock_single_instance, records_lock, and is_running.
        link_dir(&state, &outside);
        let outside_lock = outside.join(format!("{endpoint}.lock"));
        let held = footnote_core::state::open_lock_file(&outside_lock).unwrap();
        held.try_lock().unwrap();
        let _guard = FileUnlockGuard(held);
        assert!(lock_single_instance(&state, &endpoint).is_err());
        assert!(records_lock(&state).is_err());
        assert!(!is_running(&state, &db));

        // Direct file symlink (when supported by OS privileges) is also rejected.
        let real_state = t.path().join("real-state");
        std::fs::create_dir_all(&real_state).unwrap();
        let sym_lock = real_state.join(format!("{endpoint}.lock"));
        let sym_records = real_state.join("daemon.records.lock");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside_lock, &sym_lock).is_ok()
            && std::os::unix::fs::symlink(outside.join("r.lock"), &sym_records).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside_lock, &sym_lock).is_ok()
            && std::os::windows::fs::symlink_file(outside.join("r.lock"), &sym_records).is_ok();
        if linked {
            assert!(lock_single_instance(&real_state, &endpoint).is_err());
            assert!(records_lock(&real_state).is_err());
            assert!(!is_running(&real_state, &db));
        }
    }
}
