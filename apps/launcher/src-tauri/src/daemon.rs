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
//! daemon proves the same in turn. Then one `footnote/read` request, one reply.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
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
];
/// A whole exchange, handshake included. A daemon slower than this is as good as absent: the read is spawned instead.
const EXCHANGE_TIMEOUT: Duration = Duration::from_millis(2_000);
/// How long a busy pipe (all its instances taken) is retried before spawning instead.
#[cfg(windows)]
const BUSY_RETRY: Duration = Duration::from_millis(150);
/// After a daemon that answered wrongly or too slowly, spawn for this long instead of waiting on it again.
const BACKOFF: Duration = Duration::from_secs(30);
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

fn skip_slot(args: &[String]) -> &'static AtomicU64 {
    if args.len() == 1 && args[0] == "projects" {
        &PROJECTS_SKIP_UNTIL_MS
    } else {
        &SKIP_UNTIL_MS
    }
}

fn now_ms() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// The engine's state folder (`footnote_core::state::state_dir`), which holds the endpoint name and the token.
pub(super) fn state_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("FOOTNOTE_STATE_DIR").filter(|v| !v.is_empty()) {
        return Some(dir.into());
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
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
    if !READS
        .iter()
        .any(|r| r.iter().copied().eq(args.iter().map(String::as_str)))
    {
        return None;
    }
    let skip_until = skip_slot(args);
    if now_ms() < skip_until.load(Ordering::Relaxed) {
        return None;
    }
    // No file, no daemon (or an old one): the common case when it is not running, and it costs one failed open.
    let endpoint = read_small(&state.join("daemon.endpoint"), MAX_STATE_FILE)?;
    let token = read_small(&state.join("daemon.token"), MAX_STATE_FILE)?;
    let (endpoint, token) = (endpoint.trim().to_string(), token.trim().to_string());
    if !valid_endpoint(&endpoint) || token.len() < 32 {
        return None;
    }
    let (state, args) = (state.to_path_buf(), args.to_vec());
    let (tx, rx) = mpsc::channel();
    // The pipe has no read timeout on Windows: a daemon that stops answering must not stall the window, so the exchange
    // runs on its own thread and is abandoned (it ends when the daemon answers or the pipe closes) once it is too slow.
    std::thread::spawn(move || {
        let _ = tx.send(exchange(&state, &endpoint, &token, &args));
    });
    settle(rx.recv_timeout(EXCHANGE_TIMEOUT), skip_until)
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

fn exchange(
    state: &Path,
    endpoint: &str,
    token: &str,
    args: &[String],
) -> Result<Option<Reply>, Failure> {
    let (mut reader, mut writer) = connect(state, endpoint).map_err(|_| Failure::Absent)?;
    let bad = |_| Failure::Unusable;
    let hello = line(&mut reader).map_err(bad)?;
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
    send(&mut writer, &json!({"footnote": {"auth": auth}})).map_err(bad)?;
    let ready = line(&mut reader).map_err(bad)?;
    let provided = ready["footnote"]["ready"]["proof"]
        .as_str()
        .unwrap_or_default();
    let expected = proof(token, "s", server_nonce, &client_nonce);
    if !ct_eq(provided.as_bytes(), expected.as_bytes()) {
        return Err(Failure::Unusable); // not this user's daemon: nothing more is sent to it
    }
    let request =
        json!({"jsonrpc": "2.0", "id": 1, "method": "footnote/read", "params": {"args": args}});
    send(&mut writer, &request).map_err(bad)?;
    let reply = line(&mut reader).map_err(bad)?;
    if let Some(output) = reply["result"]["output"].as_str() {
        return Ok(Some(Reply::Output(output.to_string())));
    }
    match (
        reply["error"]["code"].as_i64(),
        reply["error"]["message"].as_str(),
    ) {
        // The engine's own error for this read.
        (Some(-32000), Some(message)) => Ok(Some(Reply::Error(message.to_string()))),
        // A daemon of another version that does not know the read: spawn.
        _ => Ok(None),
    }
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
    if n == 0 || !buf.ends_with(b"\n") {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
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
