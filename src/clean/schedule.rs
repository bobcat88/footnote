//! Clean state file, locking, scheduling backoff, and status reporting.
use anyhow::Result;
use serde_json::{Value, json};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::process::Command;

use super::MAX_FAILURES;

pub(super) fn file(state: &Path) -> std::path::PathBuf {
    state.join("memory-clean.json")
}

pub(super) fn lock_clean_state(state: &Path) -> Result<crate::session_context::FileLock> {
    footnote_core::state::ensure_private_dir(state)?;
    crate::session_context::lock_file_exclusive(&state.join("memory-clean.lock"))
}

pub(super) struct CleanRunLock(File);

impl Drop for CleanRunLock {
    fn drop(&mut self) {
        // Release the lock even if a subprocess inherited the file descriptor.
        let _ = self.0.unlock();
    }
}

/// Exclude other clean runs while leaving the short-lived scheduler state lock available.
pub(super) fn try_lock_clean_run(state: &Path) -> Result<Option<CleanRunLock>> {
    let path = state.join("memory-clean-run.lock");
    footnote_core::no_links(&path)?;
    footnote_core::state::ensure_private_dir(state)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(CleanRunLock(file))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

pub(super) fn read_state(state: &Path) -> Value {
    std::fs::read(file(state))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({}))
}

pub(super) fn write_state(state: &Path, v: &Value) -> Result<()> {
    crate::atomic::write_bytes_atomic(&file(state), &serde_json::to_vec_pretty(v)?)
}

pub(super) fn today() -> time::Date {
    time::OffsetDateTime::now_utc().date()
}

pub(super) fn days_after(d: time::Date, n: u64) -> String {
    (d + time::Duration::days(i64::try_from(n).unwrap_or(i64::MAX / 86_400 / 2))).to_string()
}

/// Called at SessionStart: claim a due run (so parallel sessions start one) and start it in the background. The first
/// session that sees this feature only schedules the first run, an interval later: nobody pays tokens on upgrade day.
/// Skipped when `FOOTNOTE_NO_LIVE_FETCH` is set (such as the offline Docker daemon, which has no network or agent CLI).
pub(crate) fn start_if_due(state: &Path, interval_days: u64) -> Result<()> {
    if interval_days == 0 || std::env::var_os("FOOTNOTE_NO_LIVE_FETCH").is_some() {
        return Ok(());
    }
    let lock = lock_clean_state(state)?;
    let mut st = read_state(state);
    let now = today();
    match st["next_due"].as_str() {
        None => {
            st["next_due"] = json!(days_after(now, interval_days));
            return write_state(state, &st);
        }
        Some(d) if d > now.to_string().as_str() => return Ok(()),
        Some(_) => {}
    }
    let Some(run_lock) = try_lock_clean_run(state)? else {
        return Ok(());
    };
    st["next_due"] = json!(days_after(now, 1)); // claimed; the run moves it on
    write_state(state, &st)?;
    drop(lock);
    drop(run_lock);
    crate::hook::spawn_background(
        Command::new(std::env::current_exe()?).args(["memory-clean", "--scheduled"]),
    )
}

/// The schedule after a run: success waits one interval; a failure retries tomorrow, and the 7th failure in a row waits
/// one interval with a warning. A run over the cap counts as done but warns, since it waits for the user.
pub(super) fn next_state(
    mut st: Value,
    outcome: &Result<Value>,
    now: time::Date,
    interval: u64,
) -> Value {
    let interval = interval.max(1);
    st["last_attempt"] = json!(now.to_string());
    match outcome {
        Ok(report) => {
            st["failures"] = json!(0);
            st["next_due"] = json!(days_after(now, interval));
            st["last_success"] = json!(now.to_string());
            if let Some(rc) = report["review_cursor"].as_i64() {
                st["review_cursor"] = json!(rc);
            }
            if let Some(mc) = report["merge_cursor"].as_i64() {
                st["merge_cursor"] = json!(mc);
            }
            st["warning"] = if report["over_cap"] == true {
                json!(
                    "memory cleaning hit the 15% per-run cap and applied a bounded batch; run `footnote memory-clean --dry-run` (and `--merge --dry-run`) to inspect remaining candidates"
                )
            } else {
                Value::Null
            };
            st["report"] = report.clone();
        }
        Err(e) => {
            let failures = st["failures"].as_u64().unwrap_or(0) + 1;
            // The outer stage only (`{e}`), never the chain: it may quote memory text.
            st["last_error"] = json!(e.to_string());
            if failures >= MAX_FAILURES {
                st["failures"] = json!(0);
                st["next_due"] = json!(days_after(now, interval));
                st["warning"] = json!(format!(
                    "memory cleaning failed {MAX_FAILURES} days in a row ({e}); next try in {interval} days"
                ));
            } else {
                st["failures"] = json!(failures);
                st["next_due"] = json!(days_after(now, 1));
            }
        }
    }
    st
}

/// What `footnote status` shows about the schedule.
pub(crate) fn status(state: &Path) -> Value {
    let st = read_state(state);
    json!({"next_due": st["next_due"], "last_success": st["last_success"], "failures": st["failures"], "warning": st["warning"],
        "retired_last_run": st["report"]["retired"].as_array().map(Vec::len),
        "stale_anchors_last_run": st["report"]["stale_anchors"]["counts"]["stale_memories"],
        "merge_approval_pending": crate::clean::merge::proposal_file(state).is_file()})
}
