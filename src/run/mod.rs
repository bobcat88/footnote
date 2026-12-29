//! Lean D (#243): preservation-first shell command runner (`footnote run`) and reversible local output store (`footnote output`).
//!
//! Core invariants:
//! - Never emit more bytes than the raw command output (including footer and code-graph links); if not smaller, pass raw through.
//! - On any filter error or panic, pass raw output and the exact child exit code through untouched.
//! - Output containing potential credentials is NEVER written to the local handle store (fail-closed).
//! - Preserve tracebacks, failing assertions, compiler spans, error lines, conflict markers, and byte-exact edit anchors.
//! - The one cut that may drop such lines: output over an explicit `--max-bytes` keeps its head and tail, and the handle
//!   keeps the rest.
//!
//! Split by job: each submodule reaches its siblings through `use super::*`, which reads as one namespace.
#![allow(clippy::wildcard_imports)]

use anyhow::{Context, Result, bail};
use regex::{Regex, RegexSet};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Default threshold above which generic (unrecognized) command output is summarized.
const GENERIC_THRESHOLD_BYTES: usize = 12 * 1024;
/// Test-runner output this small is shown as printed (#328).
const TEST_RUNNER_PASSTHROUGH_BYTES: usize = 200;
/// Minimum stdout size for uniform JSON-array compaction (#381).
const JSON_ARRAY_MIN_BYTES: usize = 1024;
/// Minimum object count for uniform JSON-array compaction (#381).
const JSON_ARRAY_MIN_ITEMS: usize = 8;
/// Maximum middle anomaly rows retained inline inside a compacted JSON array.
const JSON_ARRAY_MAX_ANOMALIES: usize = 15;
/// Maximum serialized byte size allowed for any non-candidate sibling field in a JSON envelope.
const JSON_ENVELOPE_MAX_SIBLING_BYTES: usize = 512;
/// Maximum number of uniform object arrays unwrapped in a single JSON envelope.
const JSON_ENVELOPE_MAX_ARRAYS: usize = 4;
/// Session window (seconds) during which identical consecutive failures collapse to a 3-line repeat delta (#381).
const REPEAT_WINDOW_SECS: u64 = 30 * 60;
/// Maximum number of `(cwd, command)` repeat-run entries retained on disk (#381).
const MAX_REPEAT_ENTRIES: usize = 64;

/// Read a JSON file into `T`, returning `T::default()` if it is missing, unreadable, or invalid JSON.
pub(super) fn load_json_or_default<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}
/// Expire stored raw output handles older than 24 hours.
const HANDLE_TTL_SECS: u64 = 24 * 3600;
/// Cap the local handle store to at most this many files (oldest evicted first).
const MAX_HANDLES: usize = 200;
/// Cap the raw output stored per handle (8 MiB) to bound disk usage.
pub(crate) const MAX_STORE_BYTES: usize = 8 * 1024 * 1024;
/// Cap a single spooled output file (64 MiB) to bound disk usage on runaway commands.
pub(crate) const MAX_SPOOL_FILE_BYTES: usize = 64 * 1024 * 1024;
/// Cap the total size of stored `.txt` handles in the outputs folder (512 MiB).
const MAX_STORE_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

mod cbuild;
mod classify;
mod config;
mod filter;
mod git;
mod hook;
mod json;
mod python;
mod repeat;
mod rewrite;
mod runner;
mod search;
mod store;
mod tabular;
mod wait;
use self::cbuild::*;
pub use self::classify::*;
pub use self::config::*;
pub use self::filter::*;
use self::git::*;
pub use self::hook::*;
pub use self::json::*;
use self::python::*;
use self::repeat::*;
pub use self::rewrite::*;
pub use self::runner::*;
use self::search::*;
pub use self::store::*;
pub use self::tabular::*;
use self::wait::*;
/// #328: the test-runner summary never states a number the raw output did not print.
#[cfg(test)]
mod test_count_tests;
#[cfg(test)]
mod test_python_tracebacks;
#[cfg(test)]
mod tests;
