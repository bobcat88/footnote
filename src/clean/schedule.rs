//! Clean state file, locking, scheduling backoff, and status reporting.
use anyhow::Result;
use serde_json::{Value, json};
use std::fs::{File, TryLockError};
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
    footnote_core::state::ensure_private_dir(state)?;
    let file = footnote_core::state::open_lock_file(&state.join("memory-clean-run.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(CleanRunLock(file))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

pub(super) fn read_state(state: &Path) -> Value {
    footnote_core::bounded_read(&file(state))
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

/// The date n days after d; an interval too large for the calendar yields "9999-12-31", which never comes due (#1136).
pub(super) fn days_after(d: time::Date, n: u64) -> String {
    i64::try_from(n)
        .ok()
        .filter(|days| *days <= 4_000_000) // past year 9999, and keeps Duration::days from overflowing
        .map(time::Duration::days)
        .and_then(|span| d.checked_add(span))
        .unwrap_or(time::Date::MAX)
        .to_string()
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

/// With an encrypted store active, remove merge proposals and plaintext fields from `memory-clean.json` while
/// keeping IDs and counts (#1143, #1177).
pub(crate) fn scrub_sealed_state(state: &Path) -> Result<()> {
    let proposal = super::merge::proposal_file(state);
    if !file(state).exists() && !proposal.exists() {
        return Ok(());
    }
    let _lock = lock_clean_state(state)?;
    match std::fs::remove_file(&proposal) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let mut st = read_state(state);
    let mut changed = false;
    if let Some(sa) = st["report"]["stale_anchors"].as_object_mut()
        && sa.get("stale").is_some_and(|v| v != &json!([]))
    {
        sa.insert("stale".to_string(), json!([]));
        changed = true;
    }
    for key in ["retired", "would_retire"] {
        if let Some(items) = st["report"][key].as_array_mut() {
            for entry in items {
                changed |= entry
                    .as_object_mut()
                    .is_some_and(|o| o.remove("reason").is_some());
            }
        }
    }
    if changed {
        write_state(state, &st)?;
    }
    Ok(())
}

/// What `footnote status` shows about the schedule.
pub(crate) fn status(state: &Path) -> Value {
    let st = read_state(state);
    json!({"next_due": st["next_due"], "last_success": st["last_success"], "failures": st["failures"], "warning": st["warning"],
        "retired_last_run": st["report"]["retired"].as_array().map(Vec::len),
        "stale_anchors_last_run": st["report"]["stale_anchors"]["counts"]["stale_memories"],
        "merge_approval_pending": crate::clean::merge::proposal_file(state).is_file()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_after_never_panics_on_oversized_intervals() {
        let today = time::Date::from_calendar_date(2026, time::Month::December, 27).unwrap();
        assert_eq!(days_after(today, 0), "2026-12-27");
        assert_eq!(days_after(today, 7), "2027-01-03");
        for n in [100_000_000, u64::try_from(i64::MAX).unwrap(), u64::MAX] {
            assert_eq!(days_after(today, n), time::Date::MAX.to_string());
        }
    }
    #[test]
    fn read_state_and_try_lock_clean_run_refuse_links_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-state");
        std::fs::create_dir_all(&real).unwrap();
        write_state(&real, &json!({"next_due": "2026-12-30"})).unwrap();
        assert_eq!(read_state(&real)["next_due"], "2026-12-30");

        let linked = dir.path().join("linked-state");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&linked)
                .arg(&real)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real, &linked).unwrap();
        }
        assert_eq!(read_state(&linked), json!({}));
        assert!(try_lock_clean_run(&linked).is_err());

        let f = std::fs::File::create(file(&real)).unwrap();
        f.set_len(footnote_core::MAX_FILE + 1).unwrap();
        drop(f);
        assert_eq!(read_state(&real), json!({}));
    }

    #[test]
    fn scrub_sealed_state_removes_the_proposal_and_plaintext_fields_but_keeps_counts() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        std::fs::write(
            super::super::merge::proposal_file(state),
            r#"{"groups":[{"text":"x"}]}"#,
        )
        .unwrap();
        write_state(
            state,
            &json!({
                "next_due": "2026-12-30",
                "report": {
                    "retired": [{"id": 10, "kind": "fact", "scope": "alpha", "reason": "duplicate reason", "by": "rule"}],
                    "would_retire": [{"id": 11, "kind": "fact", "scope": "alpha", "reason": "stale reason", "by": "model"}],
                    "stale_anchors": {
                        "counts": {"stale_memories": 2},
                        "stale": [
                            {"id": 1, "tags": ["t1"], "text": "secret", "live_anchors": ["a.rs"], "actions": ["fix"]},
                            {"id": 2, "tags": ["t2"], "text": "secret too", "live_anchors": ["b.rs"], "actions": ["fix"]}
                        ]
                    }
                }
            }),
        )
        .unwrap();
        scrub_sealed_state(state).unwrap();
        assert!(!super::super::merge::proposal_file(state).exists());
        let st = read_state(state);
        assert_eq!(st["next_due"], "2026-12-30");
        assert_eq!(st["report"]["stale_anchors"]["counts"]["stale_memories"], 2);
        assert_eq!(st["report"]["stale_anchors"]["stale"], json!([]));
        assert_eq!(
            st["report"]["retired"],
            json!([{"id": 10, "kind": "fact", "scope": "alpha", "by": "rule"}])
        );
        assert_eq!(
            st["report"]["would_retire"],
            json!([{"id": 11, "kind": "fact", "scope": "alpha", "by": "model"}])
        );
        let raw = std::fs::read_to_string(file(state)).unwrap();
        for gone in [
            "secret",
            "t1",
            "a.rs",
            "fix",
            "duplicate reason",
            "stale reason",
        ] {
            assert!(!raw.contains(gone), "{gone} remained in {raw}");
        }
        // Nothing to scrub is not an error, and creates nothing.
        let empty = dir.path().join("none");
        scrub_sealed_state(&empty).unwrap();
        assert!(!empty.exists());
    }
}
