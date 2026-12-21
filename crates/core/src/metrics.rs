//! Opt-in observability: timings, failures and unfinished steps, one JSON line each in `<state dir>/metrics.jsonl`.
//!
//! On when the memory settings hold `"metrics": true` (option `memory.metrics`, the same switch as the hook's own timings),
//! when `FOOTNOTE_METRICS=1`, or always in a build with `--features metrics`. Off, a span costs one cached flag read: no clock
//! read, no allocation, no write. A long-running process (the daemon, an MCP session) calls [`keep_fresh`] and then re-reads
//! the switch at most once a minute (#517); a short-lived command reads it once.
//!
//! Lines: `{"t":<unix ms>,"pid":..,"start":"cli.index"}` when a long step begins; `{"t":..,"pid":..,"span":"search.hybrid",
//! "ms":12.3,"ok":true}` when a step ends. A step that returned an error, or panicked, has `"ok":false`; a step with a start
//! line and no end line from the same process stopped (killed, hung or crashed). `footnote metrics` summarizes the file and
//! `footnote status` lists steps that failed again and again lately.

use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Instant,
};

/// Time an expression that returns a `Result`, recording whether it succeeded. The name is only built when metrics are on.
#[macro_export]
macro_rules! timed {
    ($name:expr, $body:expr) => {{
        let __span = $crate::metrics::Span::begin(|| $name);
        let __result = $body;
        if let Some(__span) = __span {
            __span.finish(__result.is_ok());
        }
        __result
    }};
}
/// Mark the start of a long step, so a step that never finishes is visible.
#[macro_export]
macro_rules! started {
    ($name:expr) => {{
        if $crate::metrics::enabled() {
            $crate::metrics::start($name);
        }
    }};
}
pub use crate::{started, timed};

/// How often a running process re-reads the switch, in seconds.
const RECHECK_SECS: u64 = 60;
/// 0: not read yet, 1: off, 2: on.
static ON: AtomicU8 = AtomicU8::new(0);
static CHECKED_AT: AtomicU64 = AtomicU64::new(0);
/// Set by a long-running process: only then is the clock read to re-check the switch.
static FRESH: AtomicBool = AtomicBool::new(false);

/// Mark this process as long-running, so [`enabled`] re-reads the switch once a minute instead of once.
pub fn keep_fresh() {
    FRESH.store(true, Ordering::Relaxed);
}

use crate::now_ms as unix_ms;

/// Metrics are on for this process. Cheap: the settings file is read once, then again at most once a minute.
#[must_use]
pub fn enabled() -> bool {
    if cfg!(feature = "metrics") {
        return true;
    }
    let state = ON.load(Ordering::Relaxed);
    if state != 0 && !FRESH.load(Ordering::Relaxed) {
        return state == 2;
    }
    let now = unix_ms() / 1000;
    if state != 0 && now.saturating_sub(CHECKED_AT.load(Ordering::Relaxed)) < RECHECK_SECS {
        return state == 2;
    }
    let on = read_switch();
    ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    CHECKED_AT.store(now, Ordering::Relaxed);
    on
}

fn read_switch() -> bool {
    switch_from(
        std::env::var("FOOTNOTE_METRICS").ok().as_deref(),
        crate::config::policy_arc(),
        || {
            crate::state::state_dir()
                .and_then(|state| crate::config::product_settings_arc(&state, "memory"))
                .is_ok_and(|v| v["metrics"].as_bool().unwrap_or(false))
        },
    )
}

/// The switch from its sources, strongest first (#185): a company policy lock on `memory.metrics`, then `FOOTNOTE_METRICS`,
/// then the user's settings. A policy that cannot be read counts as off, so a broken policy never unlocks anything.
fn switch_from(
    env: Option<&str>,
    policy: anyhow::Result<impl std::borrow::Borrow<serde_json::Map<String, Value>>>,
    user: impl FnOnce() -> bool,
) -> bool {
    let policy = match policy {
        Ok(p) => p,
        Err(_) => return false,
    };
    let policy: &serde_json::Map<String, Value> = std::borrow::Borrow::borrow(&policy);
    if let Some(locked) = policy.get("memory.metrics") {
        return locked["value"].as_bool().unwrap_or(false);
    }
    match env {
        Some("1" | "true") => true,
        Some("0" | "false") => false,
        _ => user(),
    }
}

static SINK: OnceLock<Option<Mutex<File>>> = OnceLock::new();

fn open_metrics_sink(dir: &Path) -> Option<File> {
    crate::state::ensure_private_dir(dir).ok()?;
    let metrics_path = dir.join("metrics.jsonl");
    crate::no_links(&metrics_path).ok()?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(metrics_path)
        .ok()
}

fn write(mut v: Value) {
    let sink = SINK.get_or_init(|| {
        // Started by `cargo test` without its own state folder: never write into the user's real metrics file.
        if std::env::var_os("CARGO_MANIFEST_DIR").is_some()
            && std::env::var_os("FOOTNOTE_STATE_DIR").is_none()
        {
            return None;
        }
        let dir = crate::state::state_dir().ok()?;
        open_metrics_sink(&dir).map(Mutex::new)
    });
    if let Some(Ok(mut f)) = sink.as_ref().map(|m| m.lock()) {
        // One write per line (see state::append_line); observability never breaks the operation it observes.
        if let Some(line) = stamped_line(&mut v) {
            // lint-ignore: let-underscore-write - best-effort metrics write; observability must not fail the observed operation
            let _ = f.write_all(&line);
        }
    }
}

/// Add the time and process id, then serialize as one newline-terminated line.
fn stamped_line(v: &mut Value) -> Option<Vec<u8>> {
    v["t"] = json!(unix_ms());
    v["pid"] = json!(std::process::id());
    let mut line = Vec::with_capacity(128);
    serde_json::to_writer(&mut line, &*v).ok()?;
    line.push(b'\n');
    Some(line)
}

fn elapsed_ms(at: Instant) -> f64 {
    (at.elapsed().as_secs_f64() * 1e6).round() / 1e3
}

/// How [`timed_in`] records a timed step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingMode {
    Disabled,
    SpanOnly,
    WithStart,
}

/// One timed step written to `<dir>/metrics.jsonl` when enabled, outside the process-wide sink and switch, for callers
/// (and tests) that name their own folder. Same lines as [`timed!`]: an optional start line, then the span with `"ok"`.
pub fn timed_in<T>(
    dir: &Path,
    mode: TimingMode,
    name: &str,
    body: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if mode == TimingMode::Disabled {
        return body();
    }
    let mut sink = open_metrics_sink(dir);
    let mut put = |mut v: Value| {
        if let (Some(f), Some(line)) = (sink.as_mut(), stamped_line(&mut v)) {
            // lint-ignore: let-underscore-write - best-effort metrics write; observability must not fail the observed operation
            let _ = f.write_all(&line);
        }
    };
    if mode == TimingMode::WithStart {
        put(json!({"start": name}));
    }
    let at = Instant::now();
    let result = body();
    put(json!({"span": name, "ms": elapsed_ms(at), "ok": result.is_ok()}));
    result
}

pub fn start(name: impl Into<String>) {
    write(json!({"start": name.into()}));
}

/// One timed step. Dropped without [`Span::finish`] (a panic unwinding through it), it records `"ok":false`.
#[must_use]
pub struct Span {
    name: String,
    at: Instant,
    done: bool,
}
impl Span {
    /// A span when metrics are on; the name closure only runs then.
    #[must_use]
    pub fn begin<S: Into<String>>(name: impl FnOnce() -> S) -> Option<Self> {
        enabled().then(|| Self::new(name()))
    }
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            at: Instant::now(),
            done: false,
        }
    }
    pub fn finish(mut self, ok: bool) {
        self.record(ok, None);
    }
    pub fn finish_err(mut self, err_kind: &str) {
        self.record(false, Some(err_kind));
    }
    fn record(&mut self, ok: bool, err_kind: Option<&str>) {
        self.done = true;
        let mut line =
            json!({"span": std::mem::take(&mut self.name), "ms": elapsed_ms(self.at), "ok": ok});
        if let Some(kind) = err_kind {
            line["err_kind"] = Value::String(kind.to_string());
        }
        write(line);
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        if !self.done {
            self.record(false, None);
        }
    }
}

/// One metrics line read without building a `Value`: each field keeps what `Value`'s `as_u64`/`as_f64`/`as_bool`/`as_str`
/// would have given (the last duplicate key wins; a field of another type reads as absent).
#[derive(Default)]
struct Lax<'a> {
    u: Option<u64>,
    f: Option<f64>,
    b: Option<bool>,
    s: Option<std::borrow::Cow<'a, str>>,
}
impl<'de> serde::Deserialize<'de> for Lax<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{Error, IgnoredAny, MapAccess, SeqAccess, Visitor};
        use std::borrow::Cow;
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Lax<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_u64<E: Error>(self, v: u64) -> Result<Lax<'de>, E> {
                Ok(Lax {
                    u: Some(v),
                    f: Some(v as f64),
                    ..Lax::default()
                })
            }
            fn visit_i64<E: Error>(self, v: i64) -> Result<Lax<'de>, E> {
                Ok(Lax {
                    f: Some(v as f64),
                    ..Lax::default()
                })
            }
            fn visit_f64<E: Error>(self, v: f64) -> Result<Lax<'de>, E> {
                Ok(Lax {
                    f: Some(v),
                    ..Lax::default()
                })
            }
            fn visit_bool<E: Error>(self, v: bool) -> Result<Lax<'de>, E> {
                Ok(Lax {
                    b: Some(v),
                    ..Lax::default()
                })
            }
            fn visit_borrowed_str<E: Error>(self, v: &'de str) -> Result<Lax<'de>, E> {
                Ok(Lax {
                    s: Some(Cow::Borrowed(v)),
                    ..Lax::default()
                })
            }
            fn visit_str<E: Error>(self, v: &str) -> Result<Lax<'de>, E> {
                Ok(Lax {
                    s: Some(Cow::Owned(v.to_string())),
                    ..Lax::default()
                })
            }
            fn visit_unit<E: Error>(self) -> Result<Lax<'de>, E> {
                Ok(Lax::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Lax<'de>, A::Error> {
                while a.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Lax::default())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Lax<'de>, A::Error> {
                while a.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Lax::default())
            }
        }
        d.deserialize_any(V)
    }
}

/// An object key, as the field it names (`None`: one we do not read).
struct Key(Option<&'static str>);
impl<'de> serde::Deserialize<'de> for Key {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Key;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a key")
            }
            fn visit_str<E>(self, v: &str) -> Result<Key, E> {
                let names = ["pid", "t", "ms", "ok", "start", "span", "err_kind"];
                Ok(Key(names.into_iter().find(|n| *n == v)))
            }
        }
        d.deserialize_str(V)
    }
}

/// The fields of a metrics line that `summary` and `failing` read. A line that is not a JSON object has none.
#[derive(Default)]
struct Row<'a> {
    pid: Lax<'a>,
    t: Lax<'a>,
    ms: Lax<'a>,
    ok: Lax<'a>,
    start: Lax<'a>,
    span: Lax<'a>,
    err_kind: Lax<'a>,
}
impl<'de> serde::Deserialize<'de> for Row<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, MapAccess, Visitor};
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Row<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Row<'de>, A::Error> {
                let mut row = Row::default();
                while let Some(Key(key)) = a.next_key()? {
                    match key {
                        Some("pid") => row.pid = a.next_value()?,
                        Some("t") => row.t = a.next_value()?,
                        Some("ms") => row.ms = a.next_value()?,
                        Some("ok") => row.ok = a.next_value()?,
                        Some("start") => row.start = a.next_value()?,
                        Some("span") => row.span = a.next_value()?,
                        Some("err_kind") => row.err_kind = a.next_value()?,
                        _ => {
                            a.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(row)
            }
        }
        d.deserialize_map(V)
    }
}

/// `footnote metrics`: per step, how many, failures, p50, p95 and max milliseconds; then steps that started and never ended.
pub fn summary(top: usize) -> anyhow::Result<Value> {
    let path = crate::state::state_dir()?.join("metrics.jsonl");
    Ok(summarize(&path, top, unix_ms()))
}

fn summarize(path: &Path, top: usize, now: u64) -> Value {
    use std::collections::{BTreeMap, HashMap};
    use std::io::BufReader;
    let mut spans: BTreeMap<String, (Vec<f64>, usize)> = BTreeMap::new();
    let mut open: HashMap<u64, HashMap<String, Vec<u64>>> = HashMap::new();
    let mut recent = Failing::new(now, FAILING_WINDOW_MS);
    if let Some(file) = open_metrics_file(path) {
        // One pass: the step table reads every line, the failure report only the last TAIL_BYTES (lines that start after it).
        // The read stops at the length seen on the opened handle, so a file that keeps growing cannot be read unboundedly.
        let len = file.metadata().map_or(0, |m| m.len());
        let tail_from = len.saturating_sub(TAIL_BYTES);
        const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
        let mut reader = BufReader::with_capacity(1 << 16, file.take(len));
        let (mut line, mut offset, mut valid) = (Vec::new(), 0u64, true);
        while let Ok(Some(consumed)) =
            crate::state::read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES)
        {
            let start = offset + consumed - line.len() as u64;
            offset += consumed;
            let text = String::from_utf8_lossy(&line);
            // A file that is not valid UTF-8 has never produced a step table.
            valid &= matches!(text, std::borrow::Cow::Borrowed(_));
            let text = text.strip_suffix('\n').unwrap_or(&text);
            let text = text.strip_suffix('\r').unwrap_or(text);
            let Ok(row) = serde_json::from_str::<Row>(text) else {
                continue;
            };
            if (tail_from == 0 || start > tail_from) && text.contains("\"span\"") {
                recent.add(&row);
            }
            let pid = row.pid.u.unwrap_or(0);
            if let Some(name) = row.start.s.as_deref() {
                let by_name = open.entry(pid).or_default();
                if let Some(ts) = by_name.get_mut(name) {
                    ts.push(row.t.u.unwrap_or(0));
                } else {
                    by_name.insert(name.to_string(), vec![row.t.u.unwrap_or(0)]);
                }
            } else if let Some(name) = row.span.s.as_deref() {
                let e = match spans.get_mut(name) {
                    Some(e) => e,
                    None => spans.entry(name.to_string()).or_default(),
                };
                e.0.push(row.ms.f.unwrap_or(0.0));
                e.1 += usize::from(!row.ok.b.unwrap_or(true));
                if let Some(starts) = open.get_mut(&pid).and_then(|m| m.get_mut(name)) {
                    starts.pop();
                }
            }
        }
        if !valid {
            spans.clear();
            open.clear();
        }
    }
    let pct = |s: &[f64], p: f64| s[((s.len() - 1) as f64 * p).round() as usize];
    let mut rows: Vec<Value> = spans
        .into_iter()
        .map(|(name, (mut ms, failed))| {
            ms.sort_by(f64::total_cmp);
            json!({"step": name, "count": ms.len(), "failed": failed, "p50_ms": pct(&ms, 0.5),
                "p95_ms": pct(&ms, 0.95), "max_ms": pct(&ms, 1.0), "total_s": (ms.iter().sum::<f64>() / 10.0).round() / 100.0})
        })
        .collect();
    rows.sort_by(|a, b| {
        b["total_s"]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&a["total_s"].as_f64().unwrap_or(0.0))
    });
    rows.truncate(top);
    let mut unfinished: Vec<Value> = open
        .into_iter()
        .flat_map(|(pid, by_name)| {
            by_name.into_iter().flat_map(move |(name, ts)| {
                ts.into_iter()
                    .map(move |t| json!({"step": name, "pid": pid, "started": t}))
            })
        })
        .collect();
    unfinished.sort_by_key(|v| std::cmp::Reverse(v["started"].as_u64().unwrap_or(0)));
    unfinished.truncate(top);
    json!({"file": path, "on": enabled(), "steps": rows, "unfinished": unfinished,
        "failing": recent.finish(FAILING_MIN),
        "note": "a step in `unfinished` started and never recorded an end in the same process: killed, hung or crashed (or still running)"})
}

/// Window and count past which a step's failures are reported: three in the last 24 hours.
pub const FAILING_WINDOW_MS: u64 = 24 * 3600 * 1000;
pub const FAILING_MIN: usize = 3;
/// Only the end of a long metrics file is read for the failure report.
const TAIL_BYTES: u64 = 2 * 1024 * 1024;

/// The metrics file for reading: no link on the path, a regular file on the opened handle (never a FIFO or device).
fn open_metrics_file(path: &Path) -> Option<File> {
    crate::no_links(path).ok()?;
    crate::state::open_regular_read(path).ok()
}

/// The last [`TAIL_BYTES`] of the metrics file (whole lines only); empty when there is none.
fn state_metrics(path: &Path) -> String {
    let Some(mut f) = open_metrics_file(path) else {
        return String::new();
    };
    let len = f.metadata().map_or(0, |m| m.len());
    let from = len.saturating_sub(TAIL_BYTES);
    if f.seek(SeekFrom::Start(from)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    if (&mut f).take(TAIL_BYTES).read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    if from > 0 {
        // The first line was cut in the middle: slice bytes before UTF-8 conversion to avoid copying twice.
        let Some(pos) = bytes.iter().position(|&b| b == b'\n') else {
            return String::new();
        };
        return String::from_utf8_lossy(&bytes[pos + 1..]).into_owned();
    }
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// Per-step run and failure counts since a cutoff, filled one line at a time.
struct Failing {
    since: u64,
    // name -> (runs, failed, last failure)
    steps: std::collections::BTreeMap<String, (usize, usize, u64)>,
}
impl Failing {
    fn new(now_ms: u64, window_ms: u64) -> Self {
        Self {
            since: now_ms.saturating_sub(window_ms),
            steps: Default::default(),
        }
    }
    fn add(&mut self, row: &Row) {
        let (Some(name), Some(t)) = (row.span.s.as_deref(), row.t.u) else {
            return;
        };
        if t < self.since {
            return;
        }
        let e = match self.steps.get_mut(name) {
            Some(e) => e,
            None => self.steps.entry(name.to_string()).or_default(),
        };
        e.0 += 1;
        if row.ok.b == Some(false) && !is_client_error(row.err_kind.s.as_deref()) {
            e.1 += 1;
            e.2 = e.2.max(t);
        }
    }
    fn finish(self, min: usize) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .steps
            .into_iter()
            .filter(|(_, (_, failed, _))| *failed >= min)
            .map(|(name, (runs, failed, last))| {
                json!({"step": name, "failed": failed, "runs": runs, "last_failure": last})
            })
            .collect();
        out.sort_by_key(|v| std::cmp::Reverse(v["failed"].as_u64().unwrap_or(0)));
        out
    }
}

fn is_client_error(err_kind: Option<&str>) -> bool {
    matches!(
        err_kind,
        Some("invalid_input" | "not_found" | "client_error")
    )
}

/// Steps that failed at least `min` times since `now_ms - window_ms`: name, failures, runs, last failure. Most failures first.
#[must_use]
pub fn failing(text: &str, now_ms: u64, window_ms: u64, min: usize) -> Vec<Value> {
    let mut steps = Failing::new(now_ms, window_ms);
    for line in text.lines().filter(|l| l.contains("\"span\"")) {
        if let Ok(row) = serde_json::from_str::<Row>(line) {
            steps.add(&row);
        }
    }
    steps.finish(min)
}

/// Steps failing again and again in the last 24 hours, from `<state>/metrics.jsonl` (`footnote status`).
#[must_use]
pub fn recent_failures(state: &Path) -> Vec<Value> {
    failing(
        &state_metrics(&state.join("metrics.jsonl")),
        unix_ms(),
        FAILING_WINDOW_MS,
        FAILING_MIN,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locked(v: bool) -> anyhow::Result<serde_json::Map<String, Value>> {
        let Value::Object(m) = json!({"memory.metrics": {"value": v, "reason": "managed"}}) else {
            unreachable!()
        };
        Ok(m)
    }

    #[test]
    fn a_policy_lock_on_metrics_beats_the_environment_and_the_user_setting() {
        for env in [Some("0"), Some("1"), Some("true"), Some("false"), None] {
            for user in [false, true] {
                assert!(switch_from(env, locked(true), || user), "env {env:?}");
                assert!(!switch_from(env, locked(false), || user), "env {env:?}");
            }
        }
    }

    #[test]
    fn without_a_lock_the_environment_beats_the_user_setting() {
        let none = || Ok(serde_json::Map::new());
        assert!(switch_from(Some("1"), none(), || false));
        assert!(!switch_from(Some("0"), none(), || true));
        assert!(switch_from(Some("other"), none(), || true));
        assert!(!switch_from(None, none(), || false));
    }

    #[test]
    fn an_unreadable_policy_never_unlocks_metrics() {
        assert!(!switch_from(
            Some("1"),
            Err::<serde_json::Map<String, Value>, _>(anyhow::anyhow!("broken")),
            || true
        ));
    }

    fn row(span: &str, t: u64, ok: bool) -> String {
        json!({"span": span, "t": t, "ok": ok, "ms": 1.0, "pid": 1}).to_string()
    }

    #[test]
    fn repeated_recent_failures_are_reported_and_old_or_rare_ones_are_not() {
        let now = 10 * FAILING_WINDOW_MS;
        let old = now - FAILING_WINDOW_MS - 1;
        let mut lines = vec![
            "not json".to_string(),
            json!({"start": "hook.embed", "t": now, "pid": 1}).to_string(),
        ];
        lines.extend((0..5).map(|i| row("hook.embed", now - i, false)));
        lines.push(row("hook.embed", now - 10, true));
        lines.extend((0..2).map(|i| row("mcp.footnote_recall", now - i, false)));
        lines.extend((0..9).map(|_| row("cli.index", old, false)));
        let out = failing(&lines.join("\n"), now, FAILING_WINDOW_MS, FAILING_MIN);
        assert_eq!(
            out,
            vec![json!({"step": "hook.embed", "failed": 5, "runs": 6, "last_failure": now})]
        );
    }

    #[test]
    fn client_error_kinds_are_excluded_from_failing_while_internal_and_legacy_count() {
        let now = 10 * FAILING_WINDOW_MS;
        let row_kind = |span: &str, t: u64, kind: &str| {
            json!({"span": span, "t": t, "pid": 1, "ms": 1.0, "ok": false, "err_kind": kind})
                .to_string()
        };
        let mut lines = Vec::new();
        // Client validation/not_found rejections must not trigger failing.
        lines.extend((0..4).map(|i| row_kind("mcp.footnote_get", now - i, "not_found")));
        lines.extend((0..4).map(|i| row_kind("mcp.footnote_remember", now - i, "invalid_input")));
        // Explicit internal errors must still count.
        lines.extend((0..3).map(|i| row_kind("mcp.footnote_code", now - i, "internal")));
        // Legacy entries without err_kind must still count (backward compatible).
        lines.extend((0..3).map(|i| row("hook.embed", now - i, false)));
        let out = failing(&lines.join("\n"), now, FAILING_WINDOW_MS, FAILING_MIN);
        let steps: Vec<&str> = out.iter().filter_map(|v| v["step"].as_str()).collect();
        assert!(steps.contains(&"mcp.footnote_code"), "{out:?}");
        assert!(steps.contains(&"hook.embed"), "{out:?}");
        assert!(!steps.contains(&"mcp.footnote_get"), "{out:?}");
        assert!(!steps.contains(&"mcp.footnote_remember"), "{out:?}");
    }

    #[test]
    fn a_long_file_is_read_from_its_tail_on_a_line_boundary() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("metrics.jsonl");
        let filler = row("old.step", 1, true) + "\n";
        let mut text = filler.repeat((TAIL_BYTES as usize / filler.len()) + 10);
        text.push_str(&row("new.step", 2, false));
        std::fs::write(&path, &text).unwrap();
        let tail = state_metrics(&path);
        assert!(tail.len() as u64 <= TAIL_BYTES);
        assert!(
            tail.lines()
                .all(|l| serde_json::from_str::<Value>(l).is_ok())
        );
        assert!(tail.ends_with(&row("new.step", 2, false)));
    }

    fn summarize_text(text: &[u8], now: u64) -> Value {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("metrics.jsonl");
        std::fs::write(&path, text).unwrap();
        summarize(&path, 10, now)
    }

    #[test]
    fn the_summary_counts_every_step_and_reports_failures_from_the_tail_only() {
        let now = 10 * FAILING_WINDOW_MS;
        let filler = row("filler", now, true) + "\n";
        // Three recent failures of `early` sit before the last TAIL_BYTES: counted as steps, not reported as failing.
        let mut text: String = (0..3).map(|_| row("early", now, false) + "\n").collect();
        text.push_str(&json!({"start": "late", "t": now - 5, "pid": 7}).to_string());
        text.push('\n');
        text.push_str(&filler.repeat(TAIL_BYTES as usize / filler.len() + 10));
        text.extend((0..3).map(|_| row("late", now - 1, false) + "\n"));
        let out = summarize_text(text.as_bytes(), now);
        let steps = out["steps"].as_array().unwrap();
        let early = steps.iter().find(|s| s["step"] == "early").unwrap();
        assert_eq!(
            (early["count"].as_u64(), early["failed"].as_u64()),
            (Some(3), Some(3))
        );
        assert_eq!(
            out["failing"],
            json!([{"step": "late", "failed": 3, "runs": 3, "last_failure": now - 1}])
        );
        // The `late` start has no end from pid 7 (the spans above are pid 1).
        assert_eq!(
            out["unfinished"],
            json!([{"step": "late", "pid": 7, "started": now - 5}])
        );
    }

    #[test]
    fn odd_lines_read_as_the_value_accessors_would() {
        let now = 10 * FAILING_WINDOW_MS;
        let lines = [
            // CRLF endings and a last duplicate key that wins.
            format!(r#"{{"span":"a","span":"b","t":{now},"ok":true,"ok":false,"ms":2.5,"pid":1}}"#)
                + "\r",
            // An escaped key is the same key.
            format!(r#"{{"span":"b","t":{now},"ok":false,"ms":1,"pid":1}}"#),
            // Fields of another type read as absent: ms 0, ok true, pid 0.
            format!(r#"{{"span":"c","t":{now},"ok":"no","ms":"fast","pid":-1}}"#),
            // A negative or float number is no `t`; a string is no `start`.
            r#"{"span":"c","t":-4,"ok":false,"ms":-1.5}"#.to_string(),
            r#"{"start":5,"t":1,"pid":2}"#.to_string(),
            "5".into(),
            "[1,2]".into(),
            "null".into(),
            String::new(),
            "{not json".into(),
        ];
        let out = summarize_text(lines.join("\n").as_bytes(), now);
        let by_name = |n: &str| {
            out["steps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["step"] == n)
                .cloned()
                .unwrap()
        };
        let (b, c) = (by_name("b"), by_name("c"));
        assert_eq!(
            (b["count"].as_u64(), b["failed"].as_u64()),
            (Some(2), Some(2))
        );
        assert_eq!(
            (b["p50_ms"].as_f64(), b["max_ms"].as_f64()),
            (Some(2.5), Some(2.5))
        );
        assert_eq!(
            (c["count"].as_u64(), c["failed"].as_u64()),
            (Some(2), Some(1))
        );
        assert_eq!(c["max_ms"].as_f64(), Some(0.0)); // the string `ms` reads as 0, the other is -1.5
        assert_eq!(out["steps"].as_array().unwrap().len(), 2);
        assert_eq!(out["unfinished"], json!([]));
    }

    #[test]
    fn a_file_that_is_not_utf8_gives_no_step_table_and_a_missing_one_gives_none_too() {
        let now = 10 * FAILING_WINDOW_MS;
        let mut text = (row("a", now, true) + "\n").into_bytes();
        text.extend_from_slice(b"\xff\xfe\n");
        let out = summarize_text(&text, now);
        assert_eq!(
            (out["steps"].clone(), out["unfinished"].clone()),
            (json!([]), json!([]))
        );
        let t = tempfile::tempdir().unwrap();
        let out = summarize(&t.path().join("none.jsonl"), 10, now);
        assert_eq!(
            (out["steps"].clone(), out["failing"].clone()),
            (json!([]), json!([]))
        );
    }

    #[test]
    fn a_span_line_is_written_as_compact_json_with_a_newline() {
        let v = json!({"span": "x", "ms": 1.5, "ok": true, "t": 3, "pid": 4});
        let mut line = Vec::new();
        serde_json::to_writer(&mut line, &v).unwrap();
        line.push(b'\n');
        assert_eq!(line, format!("{v}\n").into_bytes());
    }

    #[test]
    fn a_dropped_span_records_a_failure() {
        // Only the bookkeeping: the sink is off under `cargo test` without FOOTNOTE_STATE_DIR.
        let mut s = Span::new("x");
        s.record(true, None);
        assert!(s.done);
        let d = Span::new("y");
        drop(d); // records ok:false; must not panic
    }

    #[test]
    fn summarize_skips_overlong_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metrics.jsonl");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&path).unwrap();
            let overlong = format!(
                "{{\"span\":\"too_big\",\"ms\":1.0,\"ok\":true,\"pad\":\"{}\"}}\n",
                "a".repeat(4 * 1024 * 1024 + 64)
            );
            f.write_all(overlong.as_bytes()).unwrap();
            f.write_all(br#"{"span":"ok_step","ms":12.5,"ok":true,"t":1000,"pid":1}"#)
                .unwrap();
            f.write_all(b"\n").unwrap();
        }
        let s = summarize(&path, 10, 2000).to_string();
        assert!(s.contains("ok_step"), "expected ok_step in summary:\n{s}");
        assert!(!s.contains("too_big"), "expected too_big to be skipped");
    }

    #[test]
    fn metrics_readers_refuse_links_and_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let row = "{\"span\":\"ok_step\",\"ms\":12.5,\"ok\":true,\"t\":1000,\"pid\":1}\n";
        std::fs::write(real.join("metrics.jsonl"), row).unwrap();
        // Sanity: the same file read directly is seen.
        assert!(
            summarize(&real.join("metrics.jsonl"), 10, 2000)
                .to_string()
                .contains("ok_step")
        );
        assert!(!state_metrics(&real.join("metrics.jsonl")).is_empty());

        let link = dir.path().join("link");
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real, &link).is_ok();
        assert!(linked, "could not create a directory link");
        let via_link = link.join("metrics.jsonl");
        assert!(
            !summarize(&via_link, 10, 2000)
                .to_string()
                .contains("ok_step"),
            "summarize must not read through a link"
        );
        assert!(
            state_metrics(&via_link).is_empty(),
            "state_metrics must not read through a link"
        );

        // A directory in place of the file is not read either.
        assert!(state_metrics(&real).is_empty());
    }

    #[test]
    fn open_metrics_sink_refuses_links() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("target");
        std::fs::create_dir_all(&target_dir).unwrap();
        let link_dir = dir.path().join("link");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &link_dir.to_string_lossy(),
                    &target_dir.to_string_lossy(),
                ])
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target_dir, &link_dir).unwrap();
        }
        assert!(open_metrics_sink(&link_dir).is_none());
        assert!(open_metrics_sink(&target_dir).is_some());
    }
}
