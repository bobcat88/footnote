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
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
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
    let env = match env {
        Some("1" | "true") => Some(true),
        Some("0" | "false") => Some(false),
        _ => None,
    };
    crate::config::policy_env_user_switch(policy, "memory.metrics", env, user)
}

/// Size past which `metrics.jsonl` rotates to `metrics.jsonl.old`.
pub const MAX_METRICS_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum bytes read from the end of `metrics.jsonl` when building a summary.
const MAX_SUMMARY_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum duration samples retained per span name (reservoir-sampled past this cap).
const MAX_SPAN_SAMPLES: usize = 4096;
/// Maximum distinct span names tracked in `summarize()`.
const MAX_SPAN_NAMES: usize = 4096;
/// Maximum unclosed `start` records retained in `summarize()`.
const MAX_OPEN_ENTRIES: usize = 1024;

static SINK: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Started by `cargo test` without its own state folder: the user's real metrics files are off limits.
fn test_without_state_dir() -> bool {
    std::env::var_os("CARGO_MANIFEST_DIR").is_some()
        && std::env::var_os("FOOTNOTE_STATE_DIR").is_none()
}

/// Apply the retention period to the rotated `metrics.jsonl.old` (#1071). Best effort: it runs even with metrics off,
/// from the commands that read them.
fn prune_archive(dir: &Path) {
    // lint-ignore: let-underscore-write - best-effort cleanup; observability must not fail the observed operation
    let _ = crate::state::prune_rotated_log(
        &dir.join("metrics.jsonl"),
        unix_ms(),
        crate::state::retention_ms(),
    );
}

fn write_line_capped(dir: &Path, v: &mut Value, cap: u64) {
    if crate::state::ensure_private_dir(dir).is_err() {
        return;
    }
    let Some(line) = stamped_line(v) else {
        return;
    };
    let Ok(line) = std::str::from_utf8(&line) else {
        return;
    };
    let metrics_path = dir.join("metrics.jsonl");
    // lint-ignore: let-underscore-write - best-effort metrics write; observability must not fail the observed operation
    let _ = crate::state::append_line_capped(&metrics_path, line, cap);
}

fn write(mut v: Value) {
    let dir = SINK.get_or_init(|| {
        if test_without_state_dir() {
            return None;
        }
        let dir = crate::state::state_dir().ok()?;
        crate::state::ensure_private_dir(&dir).ok()?;
        crate::no_links(&dir.join("metrics.jsonl")).ok()?;
        prune_archive(&dir);
        Some(dir)
    });
    if let Some(dir) = dir.as_ref() {
        write_line_capped(dir, &mut v, MAX_METRICS_BYTES);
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
    let put = |mut v: Value| {
        write_line_capped(dir, &mut v, MAX_METRICS_BYTES);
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
    let dir = crate::state::state_dir()?;
    if !test_without_state_dir() {
        prune_archive(&dir);
    }
    let path = dir.join("metrics.jsonl");
    Ok(summarize(&path, top, unix_ms()))
}

#[derive(Clone, Copy)]
struct SummaryLimits {
    max_bytes: u64,
    max_span_samples: usize,
    max_span_names: usize,
    max_open_entries: usize,
}

const DEFAULT_SUMMARY_LIMITS: SummaryLimits = SummaryLimits {
    max_bytes: MAX_SUMMARY_BYTES,
    max_span_samples: MAX_SPAN_SAMPLES,
    max_span_names: MAX_SPAN_NAMES,
    max_open_entries: MAX_OPEN_ENTRIES,
};

struct SpanStats {
    samples: Vec<f64>,
    count: u64,
    valid_ms_count: usize,
    failed: usize,
    total_ms: f64,
    max_ms: f64,
    rng: u64,
}

impl Default for SpanStats {
    fn default() -> Self {
        Self {
            samples: Vec::new(),
            count: 0,
            valid_ms_count: 0,
            failed: 0,
            total_ms: 0.0,
            max_ms: f64::NEG_INFINITY,
            rng: 0x9e37_79b9_7f4a_7c15,
        }
    }
}

impl SpanStats {
    fn push(&mut self, ms: f64, ok: bool, max_samples: usize) {
        self.count += 1;
        self.failed += usize::from(!ok);
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        self.valid_ms_count += 1;
        if ms.total_cmp(&self.max_ms).is_gt() {
            self.max_ms = ms;
        }
        self.total_ms += ms;
        if max_samples == 0 {
            return;
        }
        if self.samples.len() < max_samples {
            self.samples.push(ms);
        } else {
            // Algorithm R reservoir sampling with deterministic splitmix64 step.
            self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            let j = z % (self.valid_ms_count as u64);
            if j < max_samples as u64 {
                self.samples[j as usize] = ms;
            }
        }
    }
}

fn summarize(path: &Path, top: usize, now: u64) -> Value {
    summarize_with_limits(path, top, now, DEFAULT_SUMMARY_LIMITS)
}

fn summarize_with_limits(path: &Path, top: usize, now: u64, limits: SummaryLimits) -> Value {
    use std::collections::{BTreeMap, HashMap};
    use std::io::BufReader;
    let mut spans: BTreeMap<String, SpanStats> = BTreeMap::new();
    let mut open: HashMap<u64, HashMap<String, Vec<u64>>> = HashMap::new();
    let mut open_count = 0usize;
    let mut recent = Failing::new(now, FAILING_WINDOW_MS);
    if let Some(mut file) = open_metrics_file(path) {
        // One pass: the step table reads at most the last `limits.max_bytes`, the failure report only the last TAIL_BYTES
        // (lines that start after it). Reading stops at the length seen on the opened handle.
        let len = file.metadata().map_or(0, |m| m.len());
        let tail_from = len.saturating_sub(TAIL_BYTES);
        let read_from = len.saturating_sub(limits.max_bytes);
        let seek_ok = read_from == 0 || file.seek(SeekFrom::Start(read_from)).is_ok();
        if seek_ok {
            let read_len = len.saturating_sub(read_from);
            const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
            let mut reader = BufReader::with_capacity(1 << 16, file.take(read_len));
            let (mut line, mut offset, mut valid) = (Vec::new(), read_from, true);
            if read_from > 0 {
                if let Ok(skipped) = crate::state::discard_until_newline(&mut reader) {
                    offset += skipped;
                } else {
                    offset = len;
                }
            }
            while offset < len
                && let Ok(Some(consumed)) =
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
                    if open_count < limits.max_open_entries {
                        let by_name = open.entry(pid).or_default();
                        if let Some(ts) = by_name.get_mut(name) {
                            ts.push(row.t.u.unwrap_or(0));
                        } else {
                            by_name.insert(name.to_string(), vec![row.t.u.unwrap_or(0)]);
                        }
                        open_count += 1;
                    }
                } else if let Some(name) = row.span.s.as_deref() {
                    if let Some(e) = spans.get_mut(name) {
                        e.push(
                            row.ms.f.unwrap_or(0.0),
                            row.ok.b.unwrap_or(true),
                            limits.max_span_samples,
                        );
                    } else if spans.len() < limits.max_span_names {
                        spans.entry(name.to_string()).or_default().push(
                            row.ms.f.unwrap_or(0.0),
                            row.ok.b.unwrap_or(true),
                            limits.max_span_samples,
                        );
                    }
                    if let Some(by_name) = open.get_mut(&pid) {
                        if let Some(starts) = by_name.get_mut(name) {
                            if starts.pop().is_some() {
                                open_count = open_count.saturating_sub(1);
                            }
                            if starts.is_empty() {
                                by_name.remove(name);
                            }
                        }
                        if by_name.is_empty() {
                            open.remove(&pid);
                        }
                    }
                }
            }
            if !valid {
                spans.clear();
                open.clear();
            }
        }
    }
    let pct = |s: &[f64], p: f64| s[((s.len() - 1) as f64 * p).round() as usize];
    let mut rows: Vec<Value> = spans
        .into_iter()
        .map(|(name, mut st)| {
            st.samples.sort_by(f64::total_cmp);
            let (p50, p95) = if st.samples.is_empty() {
                (0.0, 0.0)
            } else {
                (pct(&st.samples, 0.5), pct(&st.samples, 0.95))
            };
            let max_ms = if st.max_ms.is_finite() {
                st.max_ms
            } else {
                0.0
            };
            let total_s = if st.total_ms.is_finite() {
                (st.total_ms / 10.0).round() / 100.0
            } else {
                0.0
            };
            json!({"step": name, "count": st.count, "failed": st.failed, "p50_ms": p50,
                "p95_ms": p95, "max_ms": max_ms, "total_s": total_s})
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

/// Per-step run, internal failure, and client-error counts since a cutoff, filled one line at a time.
struct Failing {
    since: u64,
    // name -> (runs, failed, last failure, client_errors)
    steps: std::collections::BTreeMap<String, (usize, usize, u64, usize)>,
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
        if row.ok.b == Some(false) {
            if is_client_error(row.err_kind.s.as_deref()) {
                e.3 += 1;
            } else {
                e.1 += 1;
                e.2 = e.2.max(t);
            }
        }
    }
    fn finish_split(self, min: usize) -> (Vec<Value>, Vec<Value>) {
        let mut failures: Vec<Value> = Vec::new();
        let mut client_errors: Vec<Value> = Vec::new();
        for (name, (runs, failed, last, client)) in self.steps {
            if failed >= min {
                failures.push(
                    json!({"step": name, "failed": failed, "runs": runs, "last_failure": last}),
                );
            }
            if client > 0 {
                client_errors.push(json!({"step": name, "count": client, "runs": runs}));
            }
        }
        failures.sort_by_key(|v| std::cmp::Reverse(v["failed"].as_u64().unwrap_or(0)));
        client_errors.sort_by_key(|v| std::cmp::Reverse(v["count"].as_u64().unwrap_or(0)));
        (failures, client_errors)
    }
    fn finish(self, min: usize) -> Vec<Value> {
        self.finish_split(min).0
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
    failing_split(text, now_ms, window_ms, min).0
}

/// Same scan as [`failing`], returning `(internal_failures, client_errors)` separately.
#[must_use]
pub fn failing_split(
    text: &str,
    now_ms: u64,
    window_ms: u64,
    min: usize,
) -> (Vec<Value>, Vec<Value>) {
    let mut steps = Failing::new(now_ms, window_ms);
    for line in text.lines().filter(|l| l.contains("\"span\"")) {
        if let Ok(row) = serde_json::from_str::<Row>(line) {
            steps.add(&row);
        }
    }
    steps.finish_split(min)
}

/// Steps failing again and again in the last 24 hours, from `<state>/metrics.jsonl` (`footnote status`).
#[must_use]
pub fn recent_failures(state: &Path) -> Vec<Value> {
    recent_failures_split(state).0
}

/// Recent internal failures (`>= FAILING_MIN`) and caller validation/not-found errors separately.
#[must_use]
pub fn recent_failures_split(state: &Path) -> (Vec<Value>, Vec<Value>) {
    prune_archive(state);
    failing_split(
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
        let (out, client) = failing_split(&lines.join("\n"), now, FAILING_WINDOW_MS, FAILING_MIN);
        let steps: Vec<&str> = out.iter().filter_map(|v| v["step"].as_str()).collect();
        assert!(steps.contains(&"mcp.footnote_code"), "{out:?}");
        assert!(steps.contains(&"hook.embed"), "{out:?}");
        assert!(!steps.contains(&"mcp.footnote_get"), "{out:?}");
        assert!(!steps.contains(&"mcp.footnote_remember"), "{out:?}");
        assert_eq!(
            client,
            vec![
                json!({"step": "mcp.footnote_get", "count": 4, "runs": 4}),
                json!({"step": "mcp.footnote_remember", "count": 4, "runs": 4}),
            ]
        );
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
    fn write_line_capped_refuses_links() {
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
        let mut via_link = json!({"span": "bad", "ms": 1.0, "ok": true});
        write_line_capped(&link_dir, &mut via_link, MAX_METRICS_BYTES);
        assert!(!target_dir.join("metrics.jsonl").exists());

        let mut direct = json!({"span": "ok", "ms": 1.0, "ok": true});
        write_line_capped(&target_dir, &mut direct, MAX_METRICS_BYTES);
        assert!(target_dir.join("metrics.jsonl").exists());
    }

    #[test]
    fn write_line_capped_rotates_past_cap_and_replaces_old() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metrics.jsonl");
        let old = dir.path().join("metrics.jsonl.old");
        let cap = 100;
        let pad = "p".repeat(80);
        // Each line is ~145 bytes (> cap 100), so every write after s1 rotates the prior file into .old.
        for i in 1..=4 {
            let mut v = json!({"span": format!("s{i}"), "ms": i as f64, "ok": true, "pad": pad});
            write_line_capped(dir.path(), &mut v, cap);
        }
        let active = std::fs::read_to_string(&path).unwrap();
        let rotated = std::fs::read_to_string(&old).unwrap();
        assert!(active.contains("\"s4\""), "active={active}");
        assert!(!active.contains("\"s1\""), "active={active}");
        assert!(rotated.contains("\"s3\""), "rotated={rotated}");
        assert!(
            !rotated.contains("\"s1\""),
            "second rotation must replace previous .old: {rotated}"
        );
    }

    #[test]
    fn summarize_with_limits_bounds_samples_names_open_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metrics.jsonl");
        let mut lines = Vec::new();
        // 100 samples of "hot" with max_ms 999.0 and 50 failures.
        for i in 0..100u64 {
            let ms = if i == 99 { 999.0 } else { (i + 1) as f64 };
            let ok = i % 2 == 0;
            lines.push(
                json!({"span": "hot", "ms": ms, "ok": ok, "t": 1000 + i, "pid": 1}).to_string(),
            );
        }
        // 10 distinct extra span names (only a subset should fit under max_span_names = 4).
        for i in 0..10u64 {
            lines.push(
                json!({"span": format!("extra_{i}"), "ms": 1.0, "ok": true, "t": 2000 + i, "pid": 1})
                    .to_string(),
            );
        }
        // One matched start+span should release its open slot.
        lines.push(json!({"start": "pair", "t": 3000, "pid": 9}).to_string());
        lines.push(json!({"span": "pair", "ms": 2.0, "ok": true, "t": 3001, "pid": 9}).to_string());
        // 10 unclosed starts (only max_open_entries = 3 should be retained).
        for i in 0..10u64 {
            lines.push(
                json!({"start": format!("open_{i}"), "t": 4000 + i, "pid": 10 + i}).to_string(),
            );
        }
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let limits = SummaryLimits {
            max_bytes: 1024 * 1024,
            max_span_samples: 16,
            max_span_names: 4,
            max_open_entries: 3,
        };
        let out = summarize_with_limits(&path, 20, 5000, limits);
        let steps = out["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4, "steps must be capped at max_span_names");
        let hot = steps.iter().find(|s| s["step"] == "hot").unwrap();
        assert_eq!(hot["count"].as_u64(), Some(100));
        assert_eq!(hot["failed"].as_u64(), Some(50));
        assert_eq!(hot["max_ms"].as_f64(), Some(999.0));
        let expected_total_s = (((1..=99).sum::<u64>() as f64 + 999.0) / 10.0).round() / 100.0;
        assert_eq!(hot["total_s"].as_f64(), Some(expected_total_s));
        let unfinished = out["unfinished"].as_array().unwrap();
        assert_eq!(
            unfinished.len(),
            3,
            "unfinished must be capped at max_open_entries: {unfinished:?}"
        );
        assert!(
            unfinished.iter().all(|u| u["step"] != "pair"),
            "matched start+span must release its open slot: {unfinished:?}"
        );

        // Direct check that SpanStats caps its retained sample buffer.
        let mut st = SpanStats::default();
        for i in 0..500u64 {
            st.push(i as f64, i % 5 != 0, 16);
        }
        assert_eq!(st.samples.len(), 16);
        assert_eq!(st.count, 500);
        assert_eq!(st.failed, 100);
        assert_eq!(st.max_ms, 499.0);

        // Tail byte cap skips early lines cleanly on a line boundary.
        let tail_path = dir.path().join("tail.jsonl");
        let mut tail_lines = vec![row("too_old", 100, true)];
        tail_lines.extend((0..20).map(|i| row("recent", 200 + i, true)));
        std::fs::write(&tail_path, tail_lines.join("\n") + "\n").unwrap();
        let tail_limits = SummaryLimits {
            max_bytes: 300,
            max_span_samples: 16,
            max_span_names: 16,
            max_open_entries: 16,
        };
        let tail_out = summarize_with_limits(&tail_path, 10, 500, tail_limits);
        let tail_steps = tail_out["steps"].as_array().unwrap();
        assert!(
            tail_steps.iter().all(|s| s["step"] == "recent"),
            "expected only recent steps under max_bytes: {tail_out}"
        );
        assert!(
            tail_steps
                .iter()
                .find(|s| s["step"] == "recent")
                .is_some_and(|s| s["count"].as_u64().unwrap_or(0) > 0)
        );
    }

    #[test]
    fn reading_failures_prunes_an_expired_archive() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("metrics.jsonl.old");
        std::fs::write(&old, "{\"t\":1,\"span\":\"a\",\"ms\":1.0,\"ok\":true}\n").unwrap();
        let _ = recent_failures(dir.path());
        assert!(!old.exists());
    }

    #[test]
    fn summarize_guards_overflowing_and_non_finite_ms() {
        let now = 10 * FAILING_WINDOW_MS;
        let lines = [
            format!(r#"{{"span":"huge","t":{now},"ok":true,"ms":1e308,"pid":1}}"#),
            format!(r#"{{"span":"huge","t":{now},"ok":true,"ms":1e308,"pid":1}}"#),
            format!(r#"{{"span":"neg","t":{now},"ok":false,"ms":-5.0,"pid":1}}"#),
        ];
        let out = summarize_text(lines.join("\n").as_bytes(), now);
        let steps = out["steps"].as_array().unwrap();
        let huge = steps.iter().find(|s| s["step"] == "huge").unwrap();
        assert_eq!(huge["count"].as_u64(), Some(2));
        assert_eq!(huge["max_ms"].as_f64(), Some(1e308));
        assert!(
            huge["total_s"].as_f64().is_some_and(f64::is_finite),
            "total_s must stay a finite JSON number: {huge}"
        );
        let neg = steps.iter().find(|s| s["step"] == "neg").unwrap();
        assert_eq!(neg["count"].as_u64(), Some(1));
        assert_eq!(neg["failed"].as_u64(), Some(1));
        assert_eq!(neg["max_ms"].as_f64(), Some(0.0));
        assert_eq!(neg["total_s"].as_f64(), Some(0.0));

        let mut st = SpanStats::default();
        st.push(f64::NAN, true, 4);
        st.push(f64::INFINITY, true, 4);
        st.push(-1.0, false, 4);
        assert_eq!(st.count, 3);
        assert_eq!(st.valid_ms_count, 0);
        assert_eq!(st.failed, 1);
        assert_eq!(st.total_ms, 0.0);
        assert!(st.samples.is_empty());
    }

    #[test]
    fn invalid_durations_do_not_bias_reservoir_sampling() {
        let mut clean = SpanStats::default();
        let mut with_invalid = SpanStats::default();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -5.0, -0.1] {
            with_invalid.push(bad, false, 4);
        }
        for i in 1..=100 {
            clean.push(i as f64, true, 4);
            with_invalid.push(i as f64, true, 4);
        }
        assert_eq!(clean.valid_ms_count, 100);
        assert_eq!(with_invalid.valid_ms_count, 100);
        assert_eq!(with_invalid.count, 105);
        assert_eq!(with_invalid.failed, 5);
        assert_eq!(with_invalid.samples, clean.samples);
    }
}
