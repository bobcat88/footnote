// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: one-c43199c3ba00503b
// A pipe is quicker than a process, and it is already there.

//! The window's reads over the resident daemon's local socket (#258), instead of a `footnote` process per read (the
//! ~10 ms Windows process floor, ADR 0012). Only the engine's allowlisted reads go this way, and every failure (no daemon,
//! a busy or slow one, a daemon that cannot prove it holds the token, one that does not know the method) returns `None`,
//! so the caller spawns the engine as before.
//!
//! Protocol: the engine's (`src/daemon.rs`, `src/mcp.rs`). The daemon sends a nonce; the window answers with its own nonce
//! and an HMAC-SHA256 of both under the per-user token (never sent), asks for the `window` role, and only goes on if the
//! daemon proves the same in turn. The window reuses that authenticated connection for subsequent reads.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, mpsc};
use std::time::{Duration, Instant};

/// The reads the engine's daemon answers (`WINDOW_READS` in `src/app.rs`); an exact list, never a pattern.
const READS: &[&[&str]] = &[
    &["status", "--memory"],
    &["jobs"],
    &["projects"],
    &["projects", "--quick"],
    &["activity"],
    &["corpora"],
    &["docs", "list"],
    &["docs", "auto"],
    &["options"],
    &["memory", "health", "--last"],
    &["memory-review"],
    &["config", "get", "launcher.update_check"],
];
/// A whole exchange, handshake included. A daemon slower than this is as good as absent: the read is spawned instead.
const EXCHANGE_TIMEOUT: Duration = Duration::from_millis(2_000);
/// Release an idle pipe so an inactive Launcher cannot keep the daemon resident.
const PIPE_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
/// How long a busy pipe (all its instances taken) is retried before spawning instead.
#[cfg(windows)]
const BUSY_RETRY: Duration = Duration::from_millis(150);
/// After a daemon that answered wrongly or too slowly, spawn for this long instead of waiting on it again.
const BACKOFF: Duration = Duration::from_secs(30);
/// Cap on simultaneous daemon reader threads so a silent Windows pipe cannot accumulate detached readers.
const MAX_IN_FLIGHT_READS: usize = 4;
/// Replies are JSON of at most a few hundred KB; this only stops a runaway peer.
const MAX_REPLY: u64 = 16 << 20;
/// The endpoint and token files hold one short line each.
const MAX_STATE_FILE: u64 = 4096;

/// Read a small state file: never through a symlink or junction, never a non-file, at most `max` bytes.
fn read_small(path: &Path, max: u64) -> Option<String> {
    crate::ensure_no_symlinks(path).ok()?;
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    let mut text = String::new();
    file.take(max + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= max).then_some(text)
}

/// The endpoint name becomes a pipe or socket file name: `footnote-` plus letters, digits and `-`/`_` only (no path
/// separator, no `..`), so it cannot point anywhere else.
fn valid_endpoint(s: &str) -> bool {
    s.len() <= 128
        && s.starts_with("footnote-")
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Milliseconds since the first call, so a backoff deadline fits in an atomic.
static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static SKIP_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// Separate backoff for slow full `projects` scans so a slow git walk does not pause fast reads (#764).
static PROJECTS_SKIP_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// The same for `memory-review`, whose duplicate scan grows with the memory store.
static REVIEW_SKIP_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
/// Number of currently running daemon reader threads (released only when each thread exits).
static IN_FLIGHT_READS: AtomicUsize = AtomicUsize::new(0);

fn try_acquire_slot(counter: &AtomicUsize, limit: usize) -> bool {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < limit).then_some(n + 1)
        })
        .is_ok()
}

struct InFlightGuard(&'static AtomicUsize);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How often `PipeCancel::cancel` retries `CancelIoEx` while the worker still holds registered handles.
#[cfg(windows)]
const CANCEL_RETRY_INTERVAL: Duration = Duration::from_millis(5);
/// Upper bound on `PipeCancel::cancel` retries so a stalled worker cannot block timeout handling forever.
#[cfg(windows)]
const CANCEL_RETRY_TIMEOUT: Duration = Duration::from_millis(500);

/// Coordinates cancelling in-flight Windows pipe I/O when the caller times out.
///
/// The mutex ensures `CancelIoEx` never observes a closed or reused handle: the worker
/// clears both handles under the lock before dropping its pipes.
#[derive(Default)]
struct PipeCancel {
    cancelled: AtomicBool,
    #[cfg(windows)]
    handles: std::sync::Mutex<Option<(isize, isize)>>,
    #[cfg(windows)]
    cleared: Condvar,
}

impl PipeCancel {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn check(&self) -> std::io::Result<()> {
        if self.is_cancelled() {
            Err(std::io::ErrorKind::TimedOut.into())
        } else {
            Ok(())
        }
    }

    #[cfg(windows)]
    fn cancel(&self) {
        unsafe extern "system" {
            fn CancelIoEx(
                h_file: *mut std::ffi::c_void,
                lp_overlapped: *mut std::ffi::c_void,
            ) -> i32;
        }
        self.cancelled.store(true, Ordering::Release);
        let deadline = Instant::now() + CANCEL_RETRY_TIMEOUT;
        let mut guard = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        while let Some((reader, writer)) = *guard {
            for raw in [reader, writer] {
                // SAFETY: both handles remain open until the worker clears them under this
                // mutex. A null overlapped pointer cancels all pending I/O on the handle.
                let _ = unsafe { CancelIoEx(raw as *mut std::ffi::c_void, std::ptr::null_mut()) };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = remaining.min(CANCEL_RETRY_INTERVAL);
            guard = self
                .cleared
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    #[cfg(not(windows))]
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

struct PipeCancelGuard<'a>(&'a PipeCancel);

impl Drop for PipeCancelGuard<'_> {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let mut guard = self.0.handles.lock().unwrap_or_else(|e| e.into_inner());
            *guard = None;
            self.0.cleared.notify_all();
        }
        #[cfg(not(windows))]
        let _ = self.0;
    }
}

fn skip_slot(args: &[String]) -> &'static AtomicU64 {
    match args {
        [one] if one == "projects" => &PROJECTS_SKIP_UNTIL_MS,
        [one, quick] if one == "projects" && quick == "--quick" => &PROJECTS_SKIP_UNTIL_MS,
        [one] if one == "memory-review" => &REVIEW_SKIP_UNTIL_MS,
        _ => &SKIP_UNTIL_MS,
    }
}

fn now_ms() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// The engine's state folder (`footnote_core::state::state_dir`), which holds the endpoint name and the token.
pub(super) fn state_dir() -> Option<PathBuf> {
    state_dir_from(|k| std::env::var_os(k))
}

/// As the engine, an empty variable counts as unset.
fn state_dir_from(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let get = |k: &str| get(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = get("FOOTNOTE_STATE_DIR") {
        return Some(dir);
    }
    let base = if cfg!(windows) {
        get("LOCALAPPDATA")
    } else {
        get("XDG_STATE_HOME").or_else(|| get("HOME").map(|h| h.join(".local/state")))
    };
    Some(base?.join("footnote"))
}

/// What a read over the daemon came to.
#[derive(Debug, PartialEq)]
pub enum Reply {
    /// The text the spawned command would have printed on stdout.
    Output(String),
    /// The engine's own error for this read (what a spawned command prints as `{"error": ...}`).
    Error(String),
}

/// Run one read over the resident daemon. `None`: spawn the engine instead.
pub fn read(args: &[String]) -> Option<Reply> {
    read_in(&state_dir()?, args)
}

fn read_in(state: &Path, args: &[String]) -> Option<Reply> {
    read_in_with_pool(state, args, &WINDOW_PIPE, skip_slot(args), &IN_FLIGHT_READS)
}

fn read_in_with_pool(
    state: &Path,
    args: &[String],
    pool: &'static PipePool,
    skip_until: &AtomicU64,
    in_flight: &'static AtomicUsize,
) -> Option<Reply> {
    if !READS
        .iter()
        .any(|r| r.iter().copied().eq(args.iter().map(String::as_str)))
    {
        return None;
    }
    if now_ms() < skip_until.load(Ordering::Relaxed) {
        return None;
    }
    let Some(stamp) = DiscoveryStamp::read(state) else {
        pool.clear();
        return None;
    };
    if std::ptr::eq(pool, &WINDOW_PIPE) && !start_pipe_reaper() {
        return None;
    }
    if !try_acquire_slot(in_flight, MAX_IN_FLIGHT_READS) {
        return None;
    }
    let (state, args) = (state.to_path_buf(), args.to_vec());
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(PipeCancel::default());
    let worker_cancel = Arc::clone(&cancel);
    // The pipe has no read timeout on Windows: a daemon that stops answering must not stall the window, so the exchange
    // runs on a bounded worker thread; on timeout we cancel pending pipe I/O and keep the slot until the thread exits.
    if std::thread::Builder::new()
        .name("daemon-read".into())
        .spawn(move || {
            let _guard = InFlightGuard(in_flight);
            let _ = tx.send(pooled_exchange(pool, &state, stamp, &args, &worker_cancel));
        })
        .is_err()
    {
        in_flight.fetch_sub(1, Ordering::AcqRel);
        return None;
    }
    let outcome = rx.recv_timeout(EXCHANGE_TIMEOUT);
    if matches!(outcome, Err(mpsc::RecvTimeoutError::Timeout)) {
        cancel.cancel();
    }
    settle(outcome, skip_until)
}

/// Turn the outcome of one exchange into the read's result, and start the backoff when the daemon was unusable.
fn settle(
    outcome: Result<Result<Option<Reply>, Failure>, mpsc::RecvTimeoutError>,
    skip_until: &AtomicU64,
) -> Option<Reply> {
    match outcome {
        Ok(Ok(reply)) => reply,
        Ok(Err(Failure::Absent)) => None,
        Ok(Err(Failure::Unusable)) | Err(_) => {
            skip_until.store(now_ms() + BACKOFF.as_millis() as u64, Ordering::Relaxed);
            None
        }
    }
}

/// Why an exchange gave no answer.
enum Failure {
    /// Nothing listens (a stale endpoint name): spawn, and try again next time.
    Absent,
    /// Something answered, wrongly: do not try again for a while.
    Unusable,
}

#[derive(PartialEq, Eq)]
struct DiscoveryStamp {
    endpoint: FileStamp,
    token: FileStamp,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: std::time::SystemTime,
    created: Option<std::time::SystemTime>,
    #[cfg(unix)]
    identity: (u64, i64, i64),
}

impl FileStamp {
    fn read(path: &Path) -> Option<Self> {
        crate::ensure_no_symlinks(path).ok()?;
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_STATE_FILE {
            return None;
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok()?,
            created: meta.created().ok(),
            #[cfg(unix)]
            identity: (meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

impl DiscoveryStamp {
    fn read(state: &Path) -> Option<Self> {
        Some(Self {
            endpoint: FileStamp::read(&state.join("daemon.endpoint"))?,
            token: FileStamp::read(&state.join("daemon.token"))?,
        })
    }
}

struct WindowPipe {
    reader: BufReader<Pipe>,
    writer: Pipe,
}

struct PooledPipe {
    state: PathBuf,
    stamp: DiscoveryStamp,
    pipe: WindowPipe,
    last_used: Instant,
}

/// How many authenticated pipes are kept: the window reads up to three at once (`MAX_CONCURRENT_READS` in `data.js`).
const POOL_SLOTS: usize = 3;

/// The warm pipes. One lock each, so a slow read holds only its own.
struct PipePool {
    slots: [Mutex<Option<PooledPipe>>; POOL_SLOTS],
    /// Held by the reaper from its sweep to its wait, so a pipe stored in between cannot be missed.
    gate: Mutex<()>,
    stored: Condvar,
}

impl PipePool {
    const fn new() -> Self {
        Self {
            slots: [const { Mutex::new(None) }; POOL_SLOTS],
            gate: Mutex::new(()),
            stored: Condvar::new(),
        }
    }

    /// A free slot, preferring one that holds a pipe to this daemon. `None`: all are in use.
    fn free_slot(
        &self,
        state: &Path,
        stamp: &DiscoveryStamp,
    ) -> Option<MutexGuard<'_, Option<PooledPipe>>> {
        let mut free = None;
        for slot in &self.slots {
            let Ok(guard) = slot.try_lock() else {
                continue;
            };
            if guard
                .as_ref()
                .is_some_and(|p| p.state == state && p.stamp == *stamp)
            {
                return Some(guard);
            }
            free.get_or_insert(guard);
        }
        free
    }

    fn clear(&self) {
        for slot in &self.slots {
            if let Ok(mut slot) = slot.try_lock() {
                slot.take();
            }
        }
    }

    /// Drop the pipes idle at `now`; the time until the next one expires, or `None` when no idle pipe is left.
    fn sweep(&self, now: Instant) -> Option<Duration> {
        let mut next: Option<Duration> = None;
        for slot in &self.slots {
            // A busy slot needs no timer: `wake` follows when its pipe is stored again.
            let Ok(mut slot) = slot.try_lock() else {
                continue;
            };
            let Some(pipe) = slot.as_ref() else {
                continue;
            };
            let left =
                PIPE_IDLE_TIMEOUT.saturating_sub(now.saturating_duration_since(pipe.last_used));
            if left.is_zero() {
                slot.take();
            } else {
                next = Some(next.map_or(left, |n| n.min(left)));
            }
        }
        next
    }

    /// Tell a parked reaper that a slot was filled. Call with no slot held.
    fn wake(&self) {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        self.stored.notify_all();
    }

    /// The reaper's loop: asleep until the next pipe expires, and with no timer at all while there is none.
    fn reap(&self) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            gate = match self.sweep(Instant::now()) {
                Some(left) => {
                    self.stored
                        .wait_timeout(gate, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.stored.wait(gate).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }
}

static WINDOW_PIPE: PipePool = PipePool::new();

fn start_pipe_reaper() -> bool {
    static REAPER: OnceLock<bool> = OnceLock::new();
    *REAPER.get_or_init(|| {
        std::thread::Builder::new()
            .name("daemon-pipe-reaper".into())
            .spawn(|| WINDOW_PIPE.reap())
            .is_ok()
    })
}

fn pooled_exchange(
    pool: &PipePool,
    state: &Path,
    stamp: DiscoveryStamp,
    args: &[String],
    cancel: &PipeCancel,
) -> Result<Option<Reply>, Failure> {
    // A concurrent slow read must not hold fast reads behind it.
    let mut slot = pool.free_slot(state, &stamp).ok_or(Failure::Absent)?;
    let reply = exchange_in(&mut slot, state, stamp, args, cancel);
    let warm = slot.is_some();
    drop(slot);
    if warm {
        pool.wake();
    }
    reply
}

/// One read over the slot's pipe, connecting anew when it has none for this daemon or the old one hung up.
fn exchange_in(
    slot: &mut Option<PooledPipe>,
    state: &Path,
    stamp: DiscoveryStamp,
    args: &[String],
    cancel: &PipeCancel,
) -> Result<Option<Reply>, Failure> {
    if let Some(mut cached) = slot.take()
        && cached.state == state
        && cached.stamp == stamp
    {
        match cached.pipe.request(args, cancel) {
            Ok(reply @ Some(_)) => {
                cached.last_used = Instant::now();
                *slot = Some(cached);
                return Ok(reply);
            }
            Ok(None) => return Ok(None),
            Err(err) if disconnected(&err) => {}
            Err(_) => return Err(Failure::Unusable),
        }
    }

    let endpoint =
        read_small(&state.join("daemon.endpoint"), MAX_STATE_FILE).ok_or(Failure::Absent)?;
    let token = read_small(&state.join("daemon.token"), MAX_STATE_FILE).ok_or(Failure::Absent)?;
    let (endpoint, token) = (endpoint.trim(), token.trim());
    if !valid_endpoint(endpoint) || token.len() < 32 {
        return Err(Failure::Absent);
    }
    cancel.check().map_err(|_| Failure::Unusable)?;
    let mut pipe = WindowPipe::connect(state, endpoint, token, cancel)?;
    let reply = pipe.request(args, cancel).map_err(|_| Failure::Unusable)?;
    if reply.is_some() && DiscoveryStamp::read(state).as_ref() == Some(&stamp) {
        *slot = Some(PooledPipe {
            state: state.to_path_buf(),
            stamp,
            pipe,
            last_used: Instant::now(),
        });
    }
    Ok(reply)
}

fn disconnected(err: &std::io::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionReset, UnexpectedEof};
    matches!(err.kind(), BrokenPipe | ConnectionReset | UnexpectedEof)
        || (cfg!(windows) && matches!(err.raw_os_error(), Some(109 | 232 | 233)))
}

impl WindowPipe {
    fn register<'a>(&self, cancel: &'a PipeCancel) -> std::io::Result<PipeCancelGuard<'a>> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            let mut handles = cancel.handles.lock().unwrap_or_else(|e| e.into_inner());
            cancel.check()?;
            *handles = Some((
                self.reader.get_ref().as_raw_handle() as isize,
                self.writer.as_raw_handle() as isize,
            ));
        }
        #[cfg(not(windows))]
        cancel.check()?;
        Ok(PipeCancelGuard(cancel))
    }

    fn connect(
        state: &Path,
        endpoint: &str,
        token: &str,
        cancel: &PipeCancel,
    ) -> Result<Self, Failure> {
        let (reader, writer) = connect(state, endpoint).map_err(|_| Failure::Absent)?;
        let mut pipe = Self { reader, writer };
        {
            let _guard = pipe.register(cancel).map_err(|_| Failure::Unusable)?;
            authenticate(&mut pipe.reader, &mut pipe.writer, token, cancel)?;
        }
        Ok(pipe)
    }

    fn request(&mut self, args: &[String], cancel: &PipeCancel) -> std::io::Result<Option<Reply>> {
        let _guard = self.register(cancel)?;
        let request =
            json!({"jsonrpc": "2.0", "id": 1, "method": "footnote/read", "params": {"args": args}});
        cancel.check()?;
        send(&mut self.writer, &request)?;
        cancel.check()?;
        let reply = line(&mut self.reader)?;
        if reply["id"] != 1 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        if let Some(output) = reply["result"]["output"].as_str() {
            return Ok(Some(Reply::Output(output.to_string())));
        }
        match (
            reply["error"]["code"].as_i64(),
            reply["error"]["message"].as_str(),
        ) {
            (Some(-32000), Some(message)) => Ok(Some(Reply::Error(message.to_string()))),
            // A daemon of another version that does not know the read: spawn.
            _ => Ok(None),
        }
    }
}

fn authenticate(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    token: &str,
    cancel: &PipeCancel,
) -> Result<(), Failure> {
    let bad = |_| Failure::Unusable;
    cancel.check().map_err(bad)?;
    let hello = line(reader).map_err(bad)?;
    let server_nonce = hello["footnote"]["hello"]["nonce"]
        .as_str()
        .unwrap_or_default();
    if !is_nonce(server_nonce) {
        return Err(Failure::Unusable);
    }
    let client_nonce = nonce().ok_or(Failure::Unusable)?;
    let auth = json!({
        "nonce": client_nonce,
        "proof": proof(token, "c", server_nonce, &client_nonce),
        "role": "window",
    });
    cancel.check().map_err(bad)?;
    send(writer, &json!({"footnote": {"auth": auth}})).map_err(bad)?;
    cancel.check().map_err(bad)?;
    let ready = line(reader).map_err(bad)?;
    let provided = ready["footnote"]["ready"]["proof"]
        .as_str()
        .unwrap_or_default();
    let expected = proof(token, "s", server_nonce, &client_nonce);
    if !ct_eq(provided.as_bytes(), expected.as_bytes()) {
        return Err(Failure::Unusable); // not this user's daemon: nothing more is sent to it
    }
    Ok(())
}

fn is_nonce(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn nonce() -> Option<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    Some(hex(&bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// The engine's handshake proof: HMAC-SHA256 under the token over `side|server_nonce|client_nonce`, lowercase hex.
fn proof(token: &str, side: &str, server_nonce: &str, client_nonce: &str) -> String {
    hex(&hmac_sha256(
        token.as_bytes(),
        format!("{side}|{server_nonce}|{client_nonce}").as_bytes(),
    ))
}

/// HMAC-SHA256 (RFC 2104): a key longer than the 64-byte block is hashed first.
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|b| b ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(data)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

fn line(reader: &mut impl BufRead) -> std::io::Result<Value> {
    let mut buf = Vec::new();
    let n = reader.take(MAX_REPLY).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    if !buf.ends_with(b"\n") {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&buf).map_err(std::io::Error::other)
}

fn send(writer: &mut impl Write, message: &Value) -> std::io::Result<()> {
    writeln!(writer, "{message}")?;
    writer.flush()
}

#[cfg(windows)]
type Pipe = std::fs::File;
#[cfg(unix)]
type Pipe = std::os::unix::net::UnixStream;

/// The engine's Windows pipe is `\\.\pipe\<endpoint>` (owner and SYSTEM only); elsewhere `<state>/<endpoint>.sock` (0700).
/// Returns the reading and the writing half of one connection.
#[cfg(windows)]
fn connect(_state: &Path, endpoint: &str) -> std::io::Result<(BufReader<Pipe>, Pipe)> {
    const ERROR_PIPE_BUSY: i32 = 231;
    use std::os::windows::fs::OpenOptionsExt;
    // The daemon may only identify this process, never impersonate it (a squatting pipe server learns nothing to act with).
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    let path = format!(r"\\.\pipe\{endpoint}");
    let deadline = Instant::now() + BUSY_RETRY;
    let pipe = loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
            .open(&path)
        {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline => {
                // The daemon makes a new pipe instance right after each accept: a moment later it is free.
                std::thread::sleep(Duration::from_millis(1));
            }
            other => break other?,
        }
    };
    // `try_clone` duplicates the handle: reads and writes go to the same pipe instance.
    let writer = pipe.try_clone()?;
    Ok((BufReader::new(pipe), writer))
}

#[cfg(unix)]
fn connect(state: &Path, endpoint: &str) -> std::io::Result<(BufReader<Pipe>, Pipe)> {
    let socket = Pipe::connect(state.join(format!("{endpoint}.sock")))?;
    socket.set_read_timeout(Some(EXCHANGE_TIMEOUT))?;
    socket.set_write_timeout(Some(EXCHANGE_TIMEOUT))?;
    let writer = socket.try_clone()?;
    Ok((BufReader::new(socket), writer))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 4231 test cases 1, 2 and 6 (a key longer than the block): the engine's `ring` HMAC gives the same.
    #[test]
    fn hmac_matches_rfc_4231() {
        assert_eq!(
            hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn only_the_engines_exact_reads_are_attempted() {
        let s = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // Not on the list: never reaches the state folder or a pipe.
        for args in [
            s(&["status"]),
            s(&["projects", "add", "x"]),
            s(&["jobs", "cancel", "1"]),
            s(&["memory-list"]),
            s(&["memory-review", "--limit", "200"]),
            s(&["config", "get", "memory.enabled"]),
            s(&["config", "set", "launcher.update_check", "false"]),
            s(&[]),
        ] {
            assert_eq!(read(&args), None, "{args:?}");
        }
    }

    #[test]
    fn reads_match_engine_window_reads() {
        let engine_src = include_str!("../../../../src/app.rs");
        let marker = "const WINDOW_READS: &[&[&str]] = &[";
        let start = engine_src.find(marker).expect("missing WINDOW_READS");
        let body = &engine_src[start + marker.len()..];
        let end = body.find("];").expect("unterminated WINDOW_READS");
        let engine_reads: Vec<Vec<String>> = body[..end]
            .lines()
            .filter_map(|line| {
                let inner = line.trim().strip_prefix("&[")?.strip_suffix("],")?;
                Some(
                    inner
                        .split(',')
                        .map(|part| part.trim().trim_matches('"').to_string())
                        .collect(),
                )
            })
            .collect();
        let launcher_reads: Vec<Vec<String>> = READS
            .iter()
            .map(|r| r.iter().map(|s| (*s).to_string()).collect())
            .collect();
        assert_eq!(launcher_reads, engine_reads);
    }

    #[test]
    fn every_daemon_read_is_allowed_by_the_window_allowlist() {
        for args in READS {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            assert!(
                crate::allowlist::allowed(&owned),
                "READS entry {args:?} missing from allowlist::allowed"
            );
        }
    }

    /// A stale endpoint name (the daemon is gone) is not an error: the read is spawned, and the next one tries again.
    #[cfg(windows)]
    fn test_server_pipe(endpoint: &str) -> Pipe {
        use std::os::windows::io::FromRawHandle;
        unsafe extern "system" {
            fn CreateNamedPipeW(
                name: *const u16,
                open: u32,
                mode: u32,
                instances: u32,
                out_size: u32,
                in_size: u32,
                timeout: u32,
                security: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
        }
        let name: Vec<u16> = format!(r"\\.\pipe\{endpoint}")
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: name is NUL-terminated, and the remaining arguments select a blocking duplex pipe.
        let raw = unsafe {
            CreateNamedPipeW(name.as_ptr(), 3, 0, 4, 4096, 4096, 0, std::ptr::null_mut())
        };
        assert_ne!(raw as isize, -1);
        // SAFETY: the successful call returned a new handle owned by this test.
        unsafe { Pipe::from_raw_handle(raw) }
    }

    fn serve_test_reads(mut pipe: Pipe, token: &str, count: usize) {
        let nonce = "a".repeat(64);
        send(&mut pipe, &json!({"footnote": {"hello": {"nonce": nonce}}})).unwrap();
        let mut reader = BufReader::new(pipe.try_clone().unwrap());
        let auth = line(&mut reader).unwrap();
        let client_nonce = auth["footnote"]["auth"]["nonce"].as_str().unwrap();
        assert_eq!(auth["footnote"]["auth"]["role"], "window");
        assert_eq!(
            auth["footnote"]["auth"]["proof"],
            proof(token, "c", &nonce, client_nonce)
        );
        let server_proof = proof(token, "s", &nonce, client_nonce);
        send(
            &mut pipe,
            &json!({"footnote": {"ready": {"proof": server_proof}}}),
        )
        .unwrap();
        for index in 0..count {
            let request = line(&mut reader).unwrap();
            assert_eq!(request["method"], "footnote/read");
            send(
                &mut pipe,
                &json!({"jsonrpc":"2.0", "id": request["id"],
                "result":{"output":index.to_string()}}),
            )
            .unwrap();
            #[cfg(windows)]
            pipe.sync_all().unwrap();
        }
    }

    #[test]
    fn reuses_authenticated_pipe_and_reconnects_after_disconnect() {
        let state = std::env::temp_dir().join(format!("fn-launcher-reuse-{}", std::process::id()));
        std::fs::create_dir_all(&state).unwrap();
        let endpoint = format!("footnote-launcher-reuse-{}", std::process::id());
        let token = "b".repeat(64);
        std::fs::write(state.join("daemon.endpoint"), &endpoint).unwrap();
        std::fs::write(state.join("daemon.token"), &token).unwrap();
        #[cfg(windows)]
        let accept = {
            use std::os::windows::io::AsRawHandle;
            unsafe extern "system" {
                fn ConnectNamedPipe(
                    pipe: *mut std::ffi::c_void,
                    overlapped: *mut std::ffi::c_void,
                ) -> i32;
            }
            let mut pipes = (0..2)
                .map(|_| test_server_pipe(&endpoint))
                .collect::<Vec<_>>()
                .into_iter();
            move || {
                let pipe = pipes.next().unwrap();
                // SAFETY: the pipe stays live through the synchronous connect.
                let ok = unsafe { ConnectNamedPipe(pipe.as_raw_handle(), std::ptr::null_mut()) };
                if ok == 0 {
                    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(535));
                }
                pipe
            }
        };
        #[cfg(unix)]
        let accept = {
            let listener =
                std::os::unix::net::UnixListener::bind(state.join(format!("{endpoint}.sock")))
                    .unwrap();
            move || listener.accept().unwrap().0
        };
        let (closed_tx, closed_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            #[cfg_attr(not(windows), allow(unused_mut))]
            let mut accept = accept;
            serve_test_reads(accept(), &token, 2);
            closed_tx.send(()).unwrap();
            serve_test_reads(accept(), &token, 1);
        });
        let pool = PipePool::new();
        let args = ["jobs".to_string()];
        let request = || {
            pooled_exchange(
                &pool,
                &state,
                DiscoveryStamp::read(&state).unwrap(),
                &args,
                &PipeCancel::default(),
            )
            .ok()
            .flatten()
        };
        assert_eq!(request(), Some(Reply::Output("0".into())));
        assert_eq!(request(), Some(Reply::Output("1".into())));
        closed_rx.recv_timeout(EXCHANGE_TIMEOUT).unwrap();
        assert_eq!(request(), Some(Reply::Output("0".into())));
        server.join().unwrap();
        drop(pool);
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn empty_state_variables_are_ignored() {
        let dir = |vars: &[(&str, &str)]| {
            state_dir_from(|k| {
                vars.iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| v.into())
            })
        };
        assert_eq!(
            dir(&[
                ("FOOTNOTE_STATE_DIR", ""),
                ("LOCALAPPDATA", ""),
                ("HOME", "")
            ]),
            None
        );
        #[cfg(windows)]
        assert_eq!(dir(&[("LOCALAPPDATA", "")]), None);
        #[cfg(unix)]
        assert_eq!(
            dir(&[("XDG_STATE_HOME", ""), ("HOME", "/h")]),
            Some("/h/.local/state/footnote".into())
        );
    }

    /// Three slots: a slow read in one or two does not send the next one to a spawned process, and the reaper empties all.
    #[test]
    fn a_busy_slot_leaves_two_more_and_the_sweep_empties_all_three() {
        let state = std::env::temp_dir().join(format!("fn-launcher-pool-{}", std::process::id()));
        std::fs::create_dir_all(&state).unwrap();
        let endpoint = format!("footnote-launcher-pool-{}", std::process::id());
        let token = "b".repeat(64);
        std::fs::write(state.join("daemon.endpoint"), &endpoint).unwrap();
        std::fs::write(state.join("daemon.token"), &token).unwrap();
        #[cfg(windows)]
        let accept = {
            use std::os::windows::io::AsRawHandle;
            unsafe extern "system" {
                fn ConnectNamedPipe(
                    pipe: *mut std::ffi::c_void,
                    overlapped: *mut std::ffi::c_void,
                ) -> i32;
            }
            let mut pipes = (0..3)
                .map(|_| test_server_pipe(&endpoint))
                .collect::<Vec<_>>()
                .into_iter();
            move || {
                let pipe = pipes.next().unwrap();
                // SAFETY: the pipe stays live through the synchronous connect.
                let ok = unsafe { ConnectNamedPipe(pipe.as_raw_handle(), std::ptr::null_mut()) };
                if ok == 0 {
                    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(535));
                }
                pipe
            }
        };
        #[cfg(unix)]
        let accept = {
            let listener =
                std::os::unix::net::UnixListener::bind(state.join(format!("{endpoint}.sock")))
                    .unwrap();
            move || listener.accept().unwrap().0
        };
        let server = std::thread::spawn(move || {
            #[cfg_attr(not(windows), allow(unused_mut))]
            let mut accept = accept;
            for _ in 0..3 {
                serve_test_reads(accept(), &token, 1);
            }
        });
        let pool = PipePool::new();
        let args = ["jobs".to_string()];
        let request = || {
            pooled_exchange(
                &pool,
                &state,
                DiscoveryStamp::read(&state).unwrap(),
                &args,
                &PipeCancel::default(),
            )
        };
        let answered = |r| matches!(r, Ok(Some(Reply::Output(_))));
        assert_eq!(pool.sweep(Instant::now()), None, "empty: the reaper parks");
        assert!(answered(request()));
        {
            let _first = pool.slots[0].lock().unwrap();
            assert!(answered(request()));
            let _second = pool.slots[1].lock().unwrap();
            assert!(answered(request()));
            let _third = pool.slots[2].lock().unwrap();
            assert!(matches!(request(), Err(Failure::Absent)), "all three busy");
        }
        server.join().unwrap();
        let next = pool.sweep(Instant::now()).expect("three pipes are warm");
        assert!(next <= PIPE_IDLE_TIMEOUT);
        assert_eq!(pool.sweep(Instant::now() + PIPE_IDLE_TIMEOUT), None);
        assert!(pool.slots.iter().all(|s| s.lock().unwrap().is_none()));
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn no_daemon_means_spawn() {
        let dir = std::env::temp_dir().join(format!("fn-launcher-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let args = vec!["jobs".to_string()];
        assert_eq!(read_in(&dir, &args), None, "no endpoint file");
        std::fs::write(dir.join("daemon.endpoint"), "footnote-0123456789abcdef").unwrap();
        std::fs::write(dir.join("daemon.token"), "a".repeat(64)).unwrap();
        assert_eq!(read_in(&dir, &args), None, "nothing listens");
        assert_eq!(read_in(&dir, &args), None, "and again");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The backoff rule, on a local deadline: no wall-clock wait, and no state shared with other tests. (Through
    /// `read_in` an absent pipe can outlast `EXCHANGE_TIMEOUT` on a loaded machine and legitimately start the backoff.)
    #[test]
    fn only_an_unusable_or_slow_daemon_starts_the_backoff() {
        let backoff = BACKOFF.as_millis() as u64;
        let skip = AtomicU64::new(0);
        assert_eq!(settle(Ok(Err(Failure::Absent)), &skip), None);
        assert_eq!(skip.load(Ordering::Relaxed), 0, "absent: no backoff");
        assert_eq!(settle(Ok(Ok(None)), &skip), None);
        assert_eq!(skip.load(Ordering::Relaxed), 0, "no reply: no backoff");
        let reply = Reply::Output("x".into());
        assert_eq!(
            settle(Ok(Ok(Some(reply))), &skip),
            Some(Reply::Output("x".into()))
        );
        assert_eq!(skip.load(Ordering::Relaxed), 0, "answered: no backoff");

        assert_eq!(settle(Ok(Err(Failure::Unusable)), &skip), None);
        assert!(skip.swap(0, Ordering::Relaxed) >= backoff, "unusable");
        assert_eq!(settle(Err(mpsc::RecvTimeoutError::Timeout), &skip), None);
        assert!(skip.load(Ordering::Relaxed) >= backoff, "too slow");
    }

    #[test]
    fn endpoint_names_are_plain_footnote_names() {
        assert!(valid_endpoint("footnote-0123456789abcdef"));
        for bad in [
            "",
            "other-1",
            "footnote-a/b",
            "footnote-a\\b",
            "footnote-..",
            "footnote-a..b",
            "footnote-a b",
            "footnote-a:b",
        ] {
            assert!(!valid_endpoint(bad), "{bad:?}");
        }
    }

    #[test]
    fn state_files_are_bounded_and_plain() {
        let dir = std::env::temp_dir().join(format!("fn-launcher-small-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x");
        std::fs::write(&f, "ok\n").unwrap();
        assert_eq!(read_small(&f, 16).as_deref(), Some("ok\n"));
        std::fs::write(&f, "x".repeat(17)).unwrap();
        assert_eq!(read_small(&f, 16), None, "too big");
        assert_eq!(read_small(&dir, 16), None, "a folder is not a file");
        assert_eq!(read_small(&dir.join("missing"), 16), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nonces_are_64_hex_and_fresh() {
        let (a, b) = (nonce().unwrap(), nonce().unwrap());
        assert!(is_nonce(&a) && is_nonce(&b) && a != b);
    }

    #[test]
    fn in_flight_slot_bound_is_enforced() {
        let counter = AtomicUsize::new(0);
        assert!(try_acquire_slot(&counter, 2));
        assert!(try_acquire_slot(&counter, 2));
        assert!(!try_acquire_slot(&counter, 2));
        counter.fetch_sub(1, Ordering::AcqRel);
        assert!(try_acquire_slot(&counter, 2));
    }

    #[cfg(windows)]
    #[test]
    fn silent_windows_pipe_times_out_and_releases_reader_slot() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
        const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
        const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
        const PIPE_WAIT: u32 = 0x0000_0000;
        const INVALID_HANDLE_VALUE: isize = -1;

        unsafe extern "system" {
            fn CreateNamedPipeW(
                lp_name: *const u16,
                dw_open_mode: u32,
                dw_pipe_mode: u32,
                n_max_instances: u32,
                n_out_buffer_size: u32,
                n_in_buffer_size: u32,
                n_default_time_out: u32,
                lp_security_attributes: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
            fn ConnectNamedPipe(
                h_named_pipe: *mut std::ffi::c_void,
                lp_overlapped: *mut std::ffi::c_void,
            ) -> i32;
            fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
        }

        let endpoint = format!("footnote-silent-test-{}", std::process::id());
        let pipe_path = format!(r"\\.\pipe\{endpoint}");
        let wide: Vec<u16> = OsStr::new(&pipe_path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 pipe name, and all remaining
        // parameters are plain integers or a null security-attributes pointer.
        let raw_pipe = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(raw_pipe as isize, INVALID_HANDLE_VALUE);
        let server_addr = raw_pipe as usize;
        let (done_tx, done_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let h = server_addr as *mut std::ffi::c_void;
            // SAFETY: `h` is the live named-pipe handle created above and owned by this thread.
            let _ = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) };
            // Stay silent until the test finishes.
            let _ = done_rx.recv_timeout(Duration::from_secs(10));
            // SAFETY: `h` is closed once after the client test completes.
            let _ = unsafe { CloseHandle(h) };
        });

        let dir = std::env::temp_dir().join(format!("fn-launcher-silent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("daemon.endpoint"), &endpoint).unwrap();
        std::fs::write(dir.join("daemon.token"), "b".repeat(64)).unwrap();

        let args = vec!["jobs".to_string()];
        static POOL: PipePool = PipePool::new();
        static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
        let skip = AtomicU64::new(0);
        let before = IN_FLIGHT.load(Ordering::Acquire);
        let start = Instant::now();
        let reply = read_in_with_pool(&dir, &args, &POOL, &skip, &IN_FLIGHT);
        let elapsed = start.elapsed();

        assert_eq!(reply, None, "silent pipe must fall back to spawn");
        assert!(
            elapsed < EXCHANGE_TIMEOUT + Duration::from_secs(2),
            "silent pipe exceeded deadline: {elapsed:?}"
        );

        // Give the cancelled reader thread a moment to unwind and release its slot.
        let settle_deadline = Instant::now() + Duration::from_secs(2);
        while IN_FLIGHT.load(Ordering::Acquire) > before && Instant::now() < settle_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            IN_FLIGHT.load(Ordering::Acquire),
            before,
            "cancelled reader thread should release its in-flight slot"
        );

        let _ = done_tx.send(());
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn stalled_windows_pipe_writer_releases_slot_on_timeout() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::FromRawHandle;

        unsafe extern "system" {
            fn CreateNamedPipeW(
                name: *const u16,
                open: u32,
                mode: u32,
                instances: u32,
                out_size: u32,
                in_size: u32,
                timeout: u32,
                security: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
            fn ConnectNamedPipe(
                pipe: *mut std::ffi::c_void,
                overlapped: *mut std::ffi::c_void,
            ) -> i32;
        }
        static SLOTS: AtomicUsize = AtomicUsize::new(0);
        let endpoint = format!("footnote-stalled-writer-{}", std::process::id());
        let name: Vec<u16> = OsStr::new(&format!(r"\\.\pipe\{endpoint}"))
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: name is NUL-terminated and the remaining arguments are valid pipe parameters.
        let raw = unsafe {
            CreateNamedPipeW(name.as_ptr(), 3, 0, 1, 4096, 4096, 0, std::ptr::null_mut())
        };
        assert_ne!(raw as isize, -1);
        let raw = raw as usize;
        let (ready_tx, ready_rx) = mpsc::channel();
        let (close_tx, close_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let raw = raw as *mut std::ffi::c_void;
            // SAFETY: raw is the live server pipe, owned by this thread.
            unsafe { ConnectNamedPipe(raw, std::ptr::null_mut()) };
            // SAFETY: ownership of the server pipe transfers to File exactly once.
            let mut pipe = unsafe { std::fs::File::from_raw_handle(raw) };
            let nonce = "a".repeat(64);
            let token = "b".repeat(64);
            send(&mut pipe, &json!({"footnote": {"hello": {"nonce": nonce}}})).unwrap();
            let mut reader = BufReader::new(pipe.try_clone().unwrap());
            let auth = line(&mut reader).unwrap();
            let client_nonce = auth["footnote"]["auth"]["nonce"].as_str().unwrap();
            let server_proof = proof(&token, "s", &nonce, client_nonce);
            send(
                &mut pipe,
                &json!({"footnote": {"ready": {"proof": server_proof}}}),
            )
            .unwrap();
            ready_tx.send(()).unwrap();
            let _ = close_rx.recv_timeout(Duration::from_secs(15));
        });
        assert!(try_acquire_slot(&SLOTS, 1));
        let cancel = Arc::new(PipeCancel::default());
        let worker_cancel = Arc::clone(&cancel);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let guard = InFlightGuard(&SLOTS);
            if let Ok(mut pipe) =
                WindowPipe::connect(Path::new(""), &endpoint, &"b".repeat(64), &worker_cancel)
            {
                let _ = pipe.request(&["x".repeat(1024 * 1024)], &worker_cancel);
            }
            drop(guard);
            let _ = done_tx.send(());
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "write should stall"
        );
        cancel.cancel();
        let finished = done_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let slots = SLOTS.load(Ordering::Acquire);
        let _ = close_tx.send(());
        server.join().unwrap();
        worker.join().unwrap();
        assert!(
            finished,
            "cancelled writer did not exit before server closed"
        );
        assert_eq!(slots, 0, "cancelled writer did not release its slot");
    }

    #[cfg(windows)]
    #[test]
    fn silent_server_after_write_times_out_and_releases_in_flight_reads() {
        use std::os::windows::io::AsRawHandle;

        unsafe extern "system" {
            fn ConnectNamedPipe(
                pipe: *mut std::ffi::c_void,
                overlapped: *mut std::ffi::c_void,
            ) -> i32;
        }

        let endpoint = format!("footnote-silent-after-write-{}", std::process::id());
        let token = "b".repeat(64);
        let mut pipe = test_server_pipe(&endpoint);
        let (done_tx, done_rx) = mpsc::channel();
        let server_token = token.clone();
        let server = std::thread::spawn(move || {
            // SAFETY: `pipe` stays live through the synchronous ConnectNamedPipe call.
            let ok = unsafe { ConnectNamedPipe(pipe.as_raw_handle(), std::ptr::null_mut()) };
            if ok == 0 {
                assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(535));
            }
            let nonce = "a".repeat(64);
            send(&mut pipe, &json!({"footnote": {"hello": {"nonce": nonce}}})).unwrap();
            let mut reader = BufReader::new(pipe.try_clone().unwrap());
            let auth = line(&mut reader).unwrap();
            let client_nonce = auth["footnote"]["auth"]["nonce"].as_str().unwrap();
            let server_proof = proof(&server_token, "s", &nonce, client_nonce);
            send(
                &mut pipe,
                &json!({"footnote": {"ready": {"proof": server_proof}}}),
            )
            .unwrap();
            // Consume the request, then stay silent past EXCHANGE_TIMEOUT.
            let request = line(&mut reader).unwrap();
            assert_eq!(request["method"], "footnote/read");
            let _ = done_rx.recv_timeout(Duration::from_secs(10));
        });

        let dir =
            std::env::temp_dir().join(format!("fn-launcher-silent-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("daemon.endpoint"), &endpoint).unwrap();
        std::fs::write(dir.join("daemon.token"), &token).unwrap();

        let args = vec!["jobs".to_string()];
        static POOL: PipePool = PipePool::new();
        let skip = AtomicU64::new(0);
        let start = Instant::now();
        let reply = read_in_with_pool(&dir, &args, &POOL, &skip, &IN_FLIGHT_READS);
        let elapsed = start.elapsed();

        assert_eq!(reply, None, "silent server must fall back to spawn");
        assert!(
            elapsed < EXCHANGE_TIMEOUT + Duration::from_secs(2),
            "silent server exceeded deadline: {elapsed:?}"
        );

        let settle_deadline = Instant::now() + Duration::from_secs(2);
        while IN_FLIGHT_READS.load(Ordering::Acquire) != 0 && Instant::now() < settle_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            IN_FLIGHT_READS.load(Ordering::Acquire),
            0,
            "cancelled reader thread must release its IN_FLIGHT_READS slot"
        );

        let _ = done_tx.send(());
        server.join().unwrap();
        POOL.clear();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn cancel_retries_cancel_io_ex_when_read_starts_after_cancel() {
        use std::os::windows::io::AsRawHandle;

        unsafe extern "system" {
            fn ConnectNamedPipe(
                pipe: *mut std::ffi::c_void,
                overlapped: *mut std::ffi::c_void,
            ) -> i32;
        }

        static SLOTS: AtomicUsize = AtomicUsize::new(0);
        let endpoint = format!("footnote-cancel-toctou-{}", std::process::id());
        let token = "b".repeat(64);
        let mut pipe = test_server_pipe(&endpoint);
        let (close_tx, close_rx) = mpsc::channel();
        let server_token = token.clone();
        let server = std::thread::spawn(move || {
            // SAFETY: `pipe` stays live through the synchronous ConnectNamedPipe call.
            let ok = unsafe { ConnectNamedPipe(pipe.as_raw_handle(), std::ptr::null_mut()) };
            if ok == 0 {
                assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(535));
            }
            let nonce = "a".repeat(64);
            send(&mut pipe, &json!({"footnote": {"hello": {"nonce": nonce}}})).unwrap();
            let mut reader = BufReader::new(pipe.try_clone().unwrap());
            let auth = line(&mut reader).unwrap();
            let client_nonce = auth["footnote"]["auth"]["nonce"].as_str().unwrap();
            let server_proof = proof(&server_token, "s", &nonce, client_nonce);
            send(
                &mut pipe,
                &json!({"footnote": {"ready": {"proof": server_proof}}}),
            )
            .unwrap();
            let _ = line(&mut reader).unwrap();
            let _ = close_rx.recv_timeout(Duration::from_secs(10));
        });

        assert!(try_acquire_slot(&SLOTS, 1));
        let cancel = Arc::new(PipeCancel::default());
        let worker_cancel = Arc::clone(&cancel);
        let (wrote_tx, wrote_rx) = mpsc::channel();
        let (cancel_started_tx, cancel_started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _guard = InFlightGuard(&SLOTS);
            let Ok(mut pipe) =
                WindowPipe::connect(Path::new(""), &endpoint, &token, &worker_cancel)
            else {
                panic!("connect failed");
            };
            let _cancel_guard = pipe.register(&worker_cancel).unwrap();
            let request = json!({"jsonrpc": "2.0", "id": 1, "method": "footnote/read", "params": {"args": ["jobs"]}});
            send(&mut pipe.writer, &request).unwrap();
            wrote_tx.send(()).unwrap();
            cancel_started_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            // Let cancel() issue its initial CancelIoEx before ReadFile starts (mimics preemption
            // right after cancel.check() returned Ok).
            std::thread::sleep(Duration::from_millis(20));
            let res = line(&mut pipe.reader);
            assert!(res.is_err(), "late ReadFile should be cancelled");
            drop(_cancel_guard);
            drop(_guard);
            let _ = done_tx.send(());
        });

        wrote_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        cancel_started_tx.send(()).unwrap();
        cancel.cancel();
        assert!(cancel.check().is_err());
        let finished = done_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let slots = SLOTS.load(Ordering::Acquire);
        let _ = close_tx.send(());
        server.join().unwrap();
        worker.join().unwrap();
        assert!(
            finished,
            "worker blocked in late ReadFile despite cancel retry"
        );
        assert_eq!(slots, 0, "worker leaked its slot after TOCTOU cancel");
    }

    #[test]
    fn both_projects_reads_share_the_projects_backoff() {
        let slot = |a: &[&str]| skip_slot(&a.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert!(std::ptr::eq(slot(&["projects"]), &PROJECTS_SKIP_UNTIL_MS));
        assert!(std::ptr::eq(
            slot(&["projects", "--quick"]),
            &PROJECTS_SKIP_UNTIL_MS
        ));
        assert!(std::ptr::eq(slot(&["jobs"]), &SKIP_UNTIL_MS));
    }

    /// A server that does not hold the token: `authenticate` rejects it and sends nothing after its own proof.
    #[test]
    fn a_server_with_a_wrong_proof_is_refused() {
        let token = "b".repeat(64);
        let server_nonce = "a".repeat(64);
        let mut replies = Vec::new();
        send(
            &mut replies,
            &json!({"footnote": {"hello": {"nonce": server_nonce}}}),
        )
        .unwrap();
        send(
            &mut replies,
            &json!({"footnote": {"ready": {"proof": proof("another token", "s", &server_nonce, &server_nonce)}}}),
        )
        .unwrap();
        let mut sent = Vec::new();
        let outcome = authenticate(
            &mut replies.as_slice(),
            &mut sent,
            &token,
            &PipeCancel::default(),
        );
        assert!(matches!(outcome, Err(Failure::Unusable)));
        assert_eq!(sent.iter().filter(|b| **b == 10).count(), 1);
    }

    #[test]
    fn a_wrong_proof_does_not_compare_equal() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    /// Manual check against a running engine daemon (needs `FOOTNOTE_BIN` and `FOOTNOTE_STATE_DIR` of that daemon):
    /// every read gives the bytes a spawned command prints, and the timings of both are printed.
    #[test]
    #[ignore = "needs a running daemon: FOOTNOTE_BIN=... FOOTNOTE_STATE_DIR=... cargo test -- --ignored --nocapture"]
    fn the_pipe_gives_a_spawned_commands_bytes() {
        let engine = std::env::var("FOOTNOTE_BIN").expect("FOOTNOTE_BIN");
        let median = |mut v: Vec<f64>| {
            v.sort_by(|a, b| a.total_cmp(b));
            v[v.len() / 2]
        };
        for args in READS {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let (mut pipe, mut spawn) = (vec![], vec![]);
            for _ in 0..21 {
                let t = Instant::now();
                let over = read(&args).expect("a daemon answers");
                pipe.push(t.elapsed().as_secs_f64() * 1e3);
                let t = Instant::now();
                let out = std::process::Command::new(&engine)
                    .args(&args)
                    .output()
                    .unwrap();
                spawn.push(t.elapsed().as_secs_f64() * 1e3);
                let spawned = String::from_utf8(out.stdout).unwrap();
                assert_eq!(
                    over,
                    Reply::Output(spawned.trim_end_matches('\n').into()),
                    "{args:?}"
                );
            }
            println!(
                "{:<16} pipe p50 {:6.2} ms   spawn p50 {:6.2} ms",
                args.join(" "),
                median(pipe),
                median(spawn)
            );
        }
    }

    /// Manual: wall time of a start-up burst of the allowlisted reads at the window's concurrency of 3
    /// (`MAX_CONCURRENT_READS`), over the pipe and spawned. Same environment as the test above.
    #[test]
    #[ignore = "needs a running daemon: FOOTNOTE_BIN=... FOOTNOTE_STATE_DIR=... cargo test -- --ignored --nocapture"]
    fn a_startup_burst_over_the_pipe_and_spawned() {
        use std::sync::atomic::AtomicUsize;
        let engine = std::env::var("FOOTNOTE_BIN").expect("FOOTNOTE_BIN");
        let burst: Vec<Vec<String>> = READS
            .iter()
            .map(|r| r.iter().map(|a| a.to_string()).collect())
            .collect();
        let run = |pipe: bool| {
            let next = AtomicUsize::new(0);
            let t = Instant::now();
            std::thread::scope(|scope| {
                for _ in 0..3 {
                    scope.spawn(|| {
                        while let Some(args) = burst.get(next.fetch_add(1, Ordering::SeqCst)) {
                            if pipe {
                                assert!(read(args).is_some());
                            } else {
                                std::process::Command::new(&engine)
                                    .args(args)
                                    .output()
                                    .unwrap();
                            }
                        }
                    });
                }
            });
            t.elapsed().as_secs_f64() * 1e3
        };
        let median = |mut v: Vec<f64>| {
            v.sort_by(|a, b| a.total_cmp(b));
            v[v.len() / 2]
        };
        let pipe = median((0..15).map(|_| run(true)).collect());
        let spawned = median((0..15).map(|_| run(false)).collect());
        println!(
            "burst of {} reads, 3 at a time: pipe p50 {pipe:.1} ms, spawn p50 {spawned:.1} ms",
            burst.len()
        );
    }
}
