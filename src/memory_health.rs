//! `footnote memory health` (#312): retire handoffs and session notes past their lifetime, on demand and from the daemon.
//!
//! The lifetimes are `memory.handoff_ttl_hours` and `memory.session_ttl_days` (`footnote_core::config::memory_ttl`, the one
//! definition `memory-clean` and the save path share). The daemon runs a check when it starts and then once a day from its
//! existing watcher loop; every real run (not `--dry-run`) leaves its time and counts in `<state>/memory-health.json`, which
//! the launcher shows. Retired memories are history: `footnote memory-restore <id>` brings one back.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;

const FILE: &str = "memory-health.json";
/// A daemon that keeps running checks once a day.
pub(crate) const INTERVAL_SECS: i64 = 86_400;

fn file(state: &Path) -> std::path::PathBuf {
    state.join(FILE)
}

/// The last recorded run, or `null`.
fn read_last(state: &Path) -> Value {
    footnote_core::bounded_read(&file(state))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .filter(Value::is_object)
        .unwrap_or(Value::Null)
}

fn record(state: &Path, report: &Value, now: i64, trigger: &str) -> Result<()> {
    let entry = json!({
        "ran_at": now,
        "trigger": trigger,
        "handoffs": report["handoffs"],
        "sessions": report["sessions"],
        "handoff_ttl_hours": report["handoff_ttl_hours"],
        "session_ttl_days": report["session_ttl_days"],
        "error": Value::Null,
    });
    crate::atomic::write_bytes_atomic(&file(state), &serde_json::to_vec_pretty(&entry)?)
}

fn record_error(state: &Path, now: i64, trigger: &str, err: &anyhow::Error) {
    let entry = json!({"ran_at": now, "trigger": trigger, "error": format!("{err:#}")});
    if let Ok(bytes) = serde_json::to_vec_pretty(&entry) {
        let _ = crate::atomic::write_bytes_atomic(&file(state), &bytes);
    }
}

/// The run itself: open the memory database (read-only for a dry run) and retire what is past its lifetime.
fn check(
    state: &Path,
    db: Option<&Path>,
    handoff_ttl: Option<u64>,
    dry_run: bool,
) -> Result<Value> {
    let mut ttl = footnote_core::config::memory_ttl(state);
    if let Some(hours) = handoff_ttl {
        ttl.handoff_hours = hours;
    }
    let db = match db {
        Some(p) => p.to_path_buf(),
        None => crate::status::memory_db(state)?,
    };
    if !db.exists() {
        return Ok(json!({
            "dry_run": dry_run,
            "handoff_ttl_hours": ttl.handoff_hours,
            "session_ttl_days": ttl.session_days,
            "handoffs": 0,
            "sessions": 0,
            if dry_run { "would_retire" } else { "retired" }: [],
        }));
    }
    let mut c = crate::app::open(&db, !dry_run)
        .with_context(|| format!("open the memory database {}", db.display()))?;
    footnote_memory::memory_health(&mut c, &ttl, footnote_memory::now_secs(), dry_run)
}

/// `footnote memory health`.
pub(crate) fn run(
    db: Option<&Path>,
    handoff_ttl: Option<u64>,
    dry_run: bool,
    last: bool,
) -> Result<Value> {
    let state = crate::state::state_dir()?;
    if last {
        let ttl = footnote_core::config::memory_ttl(&state);
        return Ok(json!({
            "last": read_last(&state),
            "handoff_ttl_hours": ttl.handoff_hours,
            "session_ttl_days": ttl.session_days,
        }));
    }
    let now = footnote_memory::now_secs();
    let report = check(&state, db, handoff_ttl, dry_run);
    let persist = !dry_run
        && db.is_none_or(|p| crate::activity::is_state_db(&state, p))
        && handoff_ttl.is_none();
    if persist {
        match &report {
            Ok(r) => record(&state, r, now, "cli")?,
            Err(e) => record_error(&state, now, "cli", e),
        }
    }
    report
}

/// Whether a check is due: none recorded yet, or the last one is a day old. A failed run counts as a run, so a broken
/// database is retried the next day, not on every pass of the watcher.
fn due(last: &Value, now: i64) -> bool {
    last["ran_at"]
        .as_i64()
        .is_none_or(|t| now.saturating_sub(t) >= INTERVAL_SECS)
}

/// The daemon's check: at start and once a day. Never panics and never stops the daemon; a failure is recorded for the launcher.
pub(crate) fn run_if_due(state: &Path) {
    let now = footnote_memory::now_secs();
    if !due(&read_last(state), now) || !crate::status::memory_db(state).is_ok_and(|db| db.exists())
    {
        return;
    }
    match check(state, None, None, false) {
        Ok(report) => {
            if let Err(e) = record(state, &report, now, "daemon") {
                eprintln!("footnote daemon: memory health result not recorded: {e:#}");
            }
        }
        Err(e) => {
            eprintln!("footnote daemon: memory health check failed: {e:#}");
            record_error(state, now, "daemon", &e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_is_due_when_none_ran_or_the_last_is_a_day_old() {
        assert!(due(&Value::Null, 1_000));
        assert!(due(&json!({"error": "x"}), 1_000));
        assert!(!due(&json!({"ran_at": 1_000}), 1_000 + INTERVAL_SECS - 1));
        assert!(due(&json!({"ran_at": 1_000}), 1_000 + INTERVAL_SECS));
    }

    #[test]
    fn a_missing_database_is_an_empty_report_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let r = check(dir.path(), Some(&dir.path().join("none.db")), None, false).unwrap();
        assert_eq!(
            (r["handoffs"].as_i64(), r["sessions"].as_i64()),
            (Some(0), Some(0))
        );
        assert_eq!(r["retired"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn the_record_keeps_time_counts_and_lifetimes_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let report =
            json!({"handoffs": 2, "sessions": 1, "handoff_ttl_hours": 48, "session_ttl_days": 14});
        record(dir.path(), &report, 1_700_000_000, "daemon").unwrap();
        let last = read_last(dir.path());
        assert_eq!(last["ran_at"], 1_700_000_000);
        assert_eq!(last["handoffs"], 2);
        assert_eq!(last["trigger"], "daemon");
        record_error(dir.path(), 5, "cli", &anyhow::anyhow!("locked"));
        assert_eq!(read_last(dir.path())["error"], "locked");
    }

    #[test]
    fn read_last_refuses_links_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-state");
        std::fs::create_dir_all(&real).unwrap();
        let report =
            json!({"handoffs": 1, "sessions": 0, "handoff_ttl_hours": 48, "session_ttl_days": 14});
        record(&real, &report, 1_700_000_000, "cli").unwrap();
        assert_eq!(read_last(&real)["ran_at"], 1_700_000_000);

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
        assert_eq!(read_last(&linked), Value::Null);

        let f = std::fs::File::create(file(&real)).unwrap();
        f.set_len(footnote_core::MAX_FILE + 1).unwrap();
        drop(f);
        assert_eq!(read_last(&real), Value::Null);
    }
}
