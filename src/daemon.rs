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
#[cfg(not(windows))]
use interprocess::local_socket::GenericFilePath;
#[cfg(windows)]
use interprocess::local_socket::GenericNamespaced;
use interprocess::local_socket::{ListenerOptions, Name, Stream, prelude::*};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

fn write_startup_record(state: &Path) -> Result<()> {
    let pid = std::process::id();
    let identity = serde_json::json!({
        "pid": pid,
        "process_start": footnote_core::jobs::current_process_start(),
    });
    crate::atomic::write_bytes_atomic(&state.join("daemon.pid"), pid.to_string().as_bytes())?;
    crate::atomic::write_bytes_atomic(
        &state.join("daemon.identity"),
        &serde_json::to_vec(&identity)?,
    )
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
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// When the last session ended, in seconds since `STARTED` (idle exit).
static LAST_END: AtomicU64 = AtomicU64::new(0);
static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Bounds the initial pre-authentication handshake read so a silent client cannot stall an active session thread (#256).
/// Once a newline-terminated line arrives, reads pass straight through without extra timeout or polling overhead.
struct HandshakeTimeoutReader<'a> {
    stream: &'a Stream,
    deadline: Instant,
    handshake_done: bool,
}

impl<'a> HandshakeTimeoutReader<'a> {
    fn new(stream: &'a Stream, timeout: Duration) -> Self {
        Self {
            stream,
            deadline: Instant::now() + timeout,
            handshake_done: false,
        }
    }

    #[cfg(not(windows))]
    fn read_handshake(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(remaining) = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "daemon authentication timed out",
            ));
        };
        self.stream.set_recv_timeout(Some(remaining))?;
        let n = self.stream.read(buf)?;
        if n > 0 && buf[..n].contains(&b'\n') {
            self.handshake_done = true;
            let _ = self.stream.set_recv_timeout(None);
        }
        Ok(n)
    }

    #[cfg(windows)]
    fn read_handshake(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;
        const ERROR_BROKEN_PIPE: i32 = 109;
        const ERROR_PIPE_NOT_CONNECTED: i32 = 233;

        let Stream::NamedPipe(pipe) = self.stream;
        let handle = pipe.as_handle().as_raw_handle();
        loop {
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
                    let n = self.stream.read(buf)?;
                    if n > 0 && buf[..n].contains(&b'\n') {
                        self.handshake_done = true;
                    }
                    return Ok(n);
                }
                let Some(remaining) = self
                    .deadline
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
                else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "daemon authentication timed out",
                    ));
                };
                std::thread::sleep(Duration::from_millis(2).min(remaining));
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

impl Read for HandshakeTimeoutReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.handshake_done {
            return self.stream.read(buf);
        }
        self.read_handshake(buf)
    }
}

/// Endpoint name derived from the corpus path, so separate databases never share
/// a daemon and a moved corpus gets its own.
pub fn endpoint_name(db: &Path) -> String {
    let canonical = std::fs::canonicalize(db).unwrap_or_else(|_| db.to_path_buf());
    let digest = crate::app::hash(canonical.to_string_lossy().as_bytes());
    format!("footnote-{}", &digest[..16])
}

fn endpoint_of(db: &Path) -> String {
    endpoint_name(db)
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

/// Run the daemon: accept many concurrent agents, one thread each.
pub fn run(shared: Shared, idle: Option<Duration>) -> Result<()> {
    crate::metrics::keep_fresh();
    let endpoint = endpoint_of(&shared.db);
    // One daemon per corpus: several MCP servers may start one at the same moment. The loser leaves quietly (on Unix its
    // listener would otherwise replace the winner's socket file and strand the winner's models).
    let Some(_single_instance) = lock_single_instance(&endpoint)? else {
        eprintln!("footnote daemon: another daemon already serves this corpus; exiting");
        return Ok(());
    };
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
        let sddl = widestring::U16CString::from_str("D:P(A;;GA;;;SY)(A;;GA;;;OW)")?;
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
    // Record the pid so operators (and tests) can stop an owned daemon without
    // killing every other footnote process on the machine.
    if let Ok(state) = crate::state::state_dir() {
        let _ = crate::state::ensure_private_dir(&state);
        if let Err(e) = crate::state::fix_private_dir(&state) {
            eprintln!("footnote: the state folder may be readable by others: {e:#}");
        }
        if let Err(e) = write_startup_record(&state) {
            eprintln!("footnote: could not safely record daemon identity: {e:#}");
        }
        // Where the desktop window finds a daemon without knowing which corpus it serves (#258); it still has to prove it
        // holds the token, so a stale or squatted name gets nothing.
        let _ = std::fs::write(state.join(ENDPOINT_FILE), &endpoint);
        // Free what interrupted builds left (#286), off the startup path: the folders of hundreds of corpora are read.
        let sweep_state = state.clone();
        std::thread::spawn(move || {
            crate::find::sweep_orphan_indexes(&sweep_state, false);
        });
    }
    // Idle exit, when started on demand (the memory hook): leave once no session has been open for `idle`, so nothing
    // stays resident that nobody uses. Agents' MCP sessions stay open, so the daemon lives as long as one of them does.
    // Update exit (#515): leave between requests once `footnote update` (or anything else) replaces the binary, so a fix
    // reaches the recall path at once. The next hook call starts the new build; open agent sessions serve in-process.
    let started = *STARTED.get_or_init(Instant::now);
    let exe = std::env::current_exe().ok();
    let built = exe.as_deref().and_then(binary_stamp);
    // The memory health check (#312) rides on this watcher: once at start, then looked at once an hour (it runs once a day).
    #[cfg(feature = "memory")]
    let health_state = crate::state::state_dir().ok();
    std::thread::spawn(move || {
        #[cfg(feature = "memory")]
        let mut next_health = Instant::now();
        loop {
            #[cfg(feature = "memory")]
            if let Some(state) = &health_state
                && Instant::now() >= next_health
            {
                crate::memory_health::run_if_due(state);
                next_health = Instant::now() + Duration::from_secs(3600);
            }
            std::thread::sleep(
                idle.map_or(Duration::from_secs(5), |i| Duration::from_secs(5).min(i)),
            );
            if let (Some(exe), Some(built)) = (&exe, built)
                && replaced(exe, built)
                && crate::mcp::IN_FLIGHT.load(Ordering::SeqCst) == 0
            {
                eprintln!(
                    "footnote daemon: the binary was replaced; exiting so the new build serves"
                );
                std::process::exit(0);
            }
            let Some(idle) = idle else { continue };
            let active = ACTIVE.load(Ordering::SeqCst);
            let last_end = LAST_END.load(Ordering::SeqCst);
            let now_secs = started.elapsed().as_secs();
            if idle_elapsed(now_secs, active, last_end, idle) && ACTIVE.load(Ordering::SeqCst) == 0
            {
                std::process::exit(0);
            }
            // Agents keep sessions open all day, so idle is also counted on requests (#515): the models leave RAM
            // (`memory.idle_seconds`, the Models screen's "Keep in memory") and the next recall loads them again.
            let unused = footnote_core::now_secs()
                .saturating_sub(crate::mcp::LAST_REQUEST.load(Ordering::SeqCst));
            if unused >= idle.as_secs() && crate::mcp::IN_FLIGHT.load(Ordering::SeqCst) == 0 {
                footnote_search::semantic::unload();
                #[cfg(feature = "code")]
                crate::code_pool::global_pool().clear();
            }
        }
    });
    let shared = Arc::new(shared);
    for connection in listener.incoming() {
        let stream = match connection {
            Ok(stream) => stream,
            Err(e) => {
                eprintln!("footnote daemon: accept failed: {e}");
                continue;
            }
        };
        // Bound the number of concurrent sessions so a flood of connections
        // cannot exhaust threads or memory. Real use is a handful of agents.
        if ACTIVE.fetch_add(1, Ordering::SeqCst) >= MAX_SESSIONS {
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
            eprintln!("footnote daemon: refused a connection (limit {MAX_SESSIONS})");
            continue;
        }
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || {
            let mut reader =
                BufReader::new(HandshakeTimeoutReader::new(&stream, HANDSHAKE_TIMEOUT));
            let mut out = &stream;
            if let Err(e) = session_loop(&mut reader, &mut out, &shared, true) {
                // A rejected handshake or a dropped agent is routine, not fatal.
                eprintln!("footnote daemon: session ended: {e:#}");
            }
            if let Some(started) = STARTED.get() {
                LAST_END.store(started.elapsed().as_secs(), Ordering::SeqCst);
            }
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
        });
    }
    Ok(())
}

/// Hold the corpus's daemon lock for the life of the process: `None` when another daemon holds it. The OS drops the lock
/// when the process ends, however it ends.
fn lock_single_instance(endpoint: &str) -> Result<Option<std::fs::File>> {
    let state = crate::state::state_dir()?;
    crate::state::ensure_private_dir(&state)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join(format!("{endpoint}.lock")))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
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
    let lock_path = state.join(format!("{}.lock", endpoint_of(db)));
    let Ok(file) = std::fs::File::open(lock_path) else {
        return false;
    };
    matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

/// Connect to this corpus's daemon. Never spawns anything itself; `proxy` and the memory hook start one when none
/// answers, through `hook::spawn_background`, which keeps the agent's stdout pipe out of the child (a daemon that
/// inherited it on Windows would hold the pipe open after this process exits and hang the agent).
pub fn connect(db: &Path) -> Result<Stream> {
    connect_endpoint(&endpoint_of(db))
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
    let mut reader = BufReader::new(stream);
    let mut writer = stream;
    call_many_over_rw(
        &mut reader,
        &mut writer,
        &crate::state::load_or_create_token()?,
        &crate::state::random_hex(32)?,
        calls,
    )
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

pub(crate) fn call_many_over_rw<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    token: &str,
    client_nonce: &str,
    calls: &[(&str, &serde_json::Value)],
) -> Result<Vec<Result<serde_json::Value>>> {
    if calls.is_empty() {
        return Ok(Vec::new());
    }
    crate::mcp::client_handshake(reader, writer, token, client_nonce)?;
    let init = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "footnote-cli", "version": env!("CARGO_PKG_VERSION")}
        }
    });
    let initialized = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let mut payload = format!("{init}\n{initialized}\n");
    for (idx, (tool, arguments)) in calls.iter().enumerate() {
        let req_id = idx + 2;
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

    let mut results: Vec<Option<Result<serde_json::Value>>> =
        (0..calls.len()).map(|_| None).collect();
    let mut remaining = calls.len();
    let mut line = String::new();
    while remaining > 0 {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            anyhow::bail!("daemon closed the connection");
        }
        let reply: serde_json::Value =
            serde_json::from_str(&line).context("daemon reply: not JSON")?;
        let Some(id_num) = reply["id"].as_u64() else {
            continue; // notification
        };
        if id_num == 1 {
            if !reply["error"].is_null() {
                anyhow::bail!("daemon initialize: {}", reply["error"]);
            }
            continue;
        }
        if let Some(slot_idx) = usize::try_from(id_num)
            .ok()
            .and_then(|n| n.checked_sub(2))
            .filter(|&i| i < results.len())
            && results[slot_idx].is_none()
        {
            results[slot_idx] = Some(parse_tool_reply(&reply));
            remaining -= 1;
        }
    }
    Ok(results
        .into_iter()
        .map(|slot| slot.unwrap_or_else(|| Err(anyhow::anyhow!("missing daemon reply"))))
        .collect())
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
    match connect_or_start(
        || connect(db),
        || start_resident_daemon(db, true),
        START_WAIT,
        START_POLL,
    ) {
        Some(stream) => proxy_over_stream(stream, shared),
        None => {
            // The daemon is switched off or did not come up: stay functional, just not shared.
            eprintln!(
                "footnote: no shared daemon for this corpus; serving in-process (`memory.resident` \
                 is off, or the daemon did not start; see `footnote options`)"
            );
            let stdin = std::io::stdin();
            let mut reader = BufReader::new(stdin.lock());
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            session_loop(&mut reader, &mut out, shared, false)
        }
    }
}

/// Times one session re-connects to a daemon that went away before it serves in-process for good.
const MAX_RECONNECTS: usize = 3;

fn proxy_over_stream(stream: Stream, shared: &Shared) -> Result<()> {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let (mut stream, mut pending, mut reconnects) = (stream, Vec::new(), 0);
    loop {
        let lost = match relay(stream, &mut reader, std::mem::take(&mut pending))? {
            Relay::Done => return Ok(()),
            Relay::DaemonLost(line) => line,
        };
        // The daemon went away (stopped, crashed, or replaced by an install): start it again for this corpus (#391),
        // or keep this agent's tools working in-process rather than closing its MCP connection. Either way the request
        // that just failed is sent first.
        // shortcut: a request already forwarded when the daemon died gets no answer (the agent sees a timeout for
        // that one call); replaying unanswered requests would need per-id tracking, worth it only if this shows up.
        let db = &shared.db;
        let again = (reconnects < MAX_RECONNECTS)
            .then(|| {
                connect_or_start(
                    || connect(db),
                    || start_resident_daemon(db, false),
                    START_WAIT,
                    START_POLL,
                )
            })
            .flatten();
        reconnects += 1;
        match again {
            Some(next) => (stream, pending) = (next, lost),
            None => {
                eprintln!(
                    "footnote: the shared daemon closed; serving in-process for the rest of this session"
                );
                let mut rest = std::io::Cursor::new(lost).chain(reader);
                return session_loop(&mut rest, &mut std::io::stdout().lock(), shared, false);
            }
        }
    }
}

enum Relay {
    /// The agent closed its input.
    Done,
    /// A write to the daemon failed; holds the request that did not go through.
    DaemonLost(Vec<u8>),
}

/// Pump one authenticated daemon connection to and from the agent's stdio until the agent closes its input or the daemon
/// goes away. `first` is a request to send before reading more from the agent.
fn relay(stream: Stream, reader: &mut impl BufRead, first: Vec<u8>) -> Result<Relay> {
    let token = crate::state::load_or_create_token()?;
    {
        // Mutual challenge-response: the token is never sent, and nothing is
        // forwarded to a peer that cannot prove it holds the token.
        let mut reader = BufReader::new(&stream);
        let mut writer = &stream;
        let meta = crate::mcp::local_session_meta();
        crate::mcp::client_handshake_with_meta(
            &mut reader,
            &mut writer,
            &token,
            &crate::state::random_hex(32)?,
            &meta,
        )?;
    }
    let stream = Arc::new(stream);
    let requests = Arc::new(AtomicUsize::new(0));
    let responses = Arc::new(AtomicUsize::new(0));

    // Daemon -> agent.
    let reader_stream = Arc::clone(&stream);
    let sent_responses = Arc::clone(&responses);
    let pump_out = std::thread::spawn(move || -> Result<()> {
        let mut reader = BufReader::new(&*reader_stream);
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            out.write_all(&line)?;
            out.flush()?;
            sent_responses.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    });

    // Agent -> daemon.
    let mut writer = &*stream;
    let mut line = first;
    let mut have_line = !line.is_empty();
    loop {
        if !have_line {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                break;
            }
        }
        have_line = false;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        // Count requests (messages carrying an id) so we know when the last
        // response has been delivered before exiting on stdin EOF.
        if String::from_utf8_lossy(&line).contains("\"id\"") {
            requests.fetch_add(1, Ordering::Relaxed);
        }
        if writer
            .write_all(&line)
            .and_then(|()| writer.flush())
            .is_err()
        {
            let _ = pump_out.join(); // it ends on the closed socket and releases stdout
            return Ok(Relay::DaemonLost(line));
        }
    }

    // Drain the last reply(s) so a closing agent does not lose its answer. The
    // daemon keeps the socket open until we go away, so this thread is not
    // joined: process exit ends it, which is also what releases the connection.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline
        && responses.load(Ordering::Relaxed) < requests.load(Ordering::Relaxed)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(Relay::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_identity_is_atomic_bounded_and_pid_bound() {
        let t = tempfile::tempdir().unwrap();
        write_startup_record(t.path()).unwrap();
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
        assert!(t.elapsed() < Duration::from_secs(2), "the wait is bounded");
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
    fn pipelined_call_over_completes_initialize_and_tool_call_with_session_loop() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("corpus.db");
        crate::app::open(&db, true).unwrap();
        let token = "a".repeat(64);
        let shared = Shared::new(&db, None, Some(token.clone()));
        let endpoint = format!("footnote-pipe-test-{}-{}", std::process::id(), 1);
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
        let result = call_over_rw(
            &mut reader,
            &mut writer,
            &token,
            CN,
            "footnote_info",
            &serde_json::json!({"op": "health"}),
        )
        .unwrap();
        assert_eq!(result["access"], "read_only");
        drop(client);
        server.join().unwrap();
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
        let init_ok = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
        let notif = "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n";
        let r3 = "{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"call\\\":3}\"}],\"isError\":false}}\n";
        let r4 = "{\"jsonrpc\":\"2.0\",\"id\":4,\"error\":{\"code\":-32602,\"message\":\"bad\"}}\n";
        let r2 = "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"call\\\":2}\"}],\"isError\":false}}\n";
        let input = format!("{hello}{ready}{init_ok}{notif}{r3}{r4}{r2}");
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
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].as_ref().unwrap()["call"], 2);
        assert_eq!(results[1].as_ref().unwrap()["call"], 3);
        assert!(results[2].is_err());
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
            let mut reader = BufReader::new(HandshakeTimeoutReader::new(
                &stream,
                Duration::from_millis(150),
            ));
            let mut out = &stream;
            let res = session_loop(&mut reader, &mut out, &shared, true);
            let _ = tx.send(res);
        });

        let started = Instant::now();
        let _silent_client = Stream::connect(test_name(dir.path(), &endpoint)).unwrap();
        let res = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("server must not hang on silent client");
        let elapsed = started.elapsed();
        assert!(res.is_err(), "expected handshake timeout error");
        assert!(
            elapsed < Duration::from_secs(1),
            "handshake timeout took too long: {elapsed:?}"
        );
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
                        BufReader::new(HandshakeTimeoutReader::new(&stream, HANDSHAKE_TIMEOUT));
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
    fn duplicate_listener_on_same_endpoint_fails_closed() {
        use interprocess::os::windows::{
            local_socket::ListenerOptionsExt, security_descriptor::SecurityDescriptor,
        };

        let endpoint = format!("footnote-dup-listener-test-{}", std::process::id());
        let sddl = widestring::U16CString::from_str("D:P(A;;GA;;;SY)(A;;GA;;;OW)").unwrap();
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
        assert!(is_running(state, &db), "held lock means running");

        drop(lock);
        assert!(
            !is_running(state, &db),
            "stale lock file after daemon exit must report not running"
        );
    }
}
