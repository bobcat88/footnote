//! Long steps (model downloads, indexing) report their progress in `<state dir>/jobs/<id>.json`, so every window and command
//! can follow them, whoever started them: the launcher, the command line or an agent. A job whose process died before it
//! finished is reported as interrupted, so a progress bar never hangs.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const KEEP_FINISHED: u64 = 7 * 24 * 3600 * 1000;
/// Finished jobs shown by `footnote jobs` (all running ones are always shown).
const SHOW_FINISHED: usize = 50;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

enum Outcome {
    Running,
    Done,
    Failed(String),
    Cancelled,
}

pub struct Job {
    path: PathBuf,
    id: String,
    kind: String,
    label: String,
    unit: String,
    started: u64,
    done: u64,
    total: Option<u64>,
    outcome: Outcome,
    last: Instant,
}

impl Job {
    /// `unit`: what `done` and `total` count ("bytes", "files").
    pub fn start(state: &Path, kind: &str, label: &str, unit: &str) -> Result<Self> {
        let dir = state.join("jobs");
        crate::state::ensure_private_dir(&dir)?;
        let started = now_ms();
        let id = format!(
            "{started}-{}-{}",
            std::process::id(),
            label.replace(|c: char| !c.is_ascii_alphanumeric(), "-")
        );
        let job = Self {
            path: dir.join(format!("{id}.json")),
            id,
            kind: kind.to_string(),
            label: label.to_string(),
            unit: unit.to_string(),
            started,
            done: 0,
            total: None,
            outcome: Outcome::Running,
            last: Instant::now(),
        };
        // Best effort, like every progress write: the next write replaces the whole record.
        let _ = job.write();
        Ok(job)
    }

    /// Record progress; written at most four times a second, best effort (never fails the job itself).
    pub fn progress(&mut self, done: u64, total: Option<u64>) {
        self.done = done;
        self.total = total;
        if self.last.elapsed() >= Duration::from_millis(250) {
            self.last = Instant::now();
            let _ = self.write();
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Record how the job ended. Nothing replaces this write: an error means the record still says running, until this
    /// process ends (then interrupted). Warn about it, and keep the operation's own result.
    #[must_use = "a final state that was not recorded leaves the job shown as running: warn about it"]
    pub fn finish<T>(mut self, result: &Result<T>) -> Result<()> {
        self.outcome = match result {
            Ok(_) => Outcome::Done,
            Err(e) => Outcome::Failed(format!("{e:#}")),
        };
        self.write_final()
    }

    /// Record that the job was cancelled; the same as [`Job::finish`].
    #[must_use = "a final state that was not recorded leaves the job shown as running: warn about it"]
    pub fn cancel(mut self) -> Result<()> {
        self.outcome = Outcome::Cancelled;
        self.write_final()
    }

    fn write_final(&self) -> Result<()> {
        self.write().with_context(|| {
            format!(
                "could not record job {} as {}",
                self.id,
                self.outcome.state()
            )
        })
    }

    /// The whole record, replaced beside then renamed so a reader never sees half a file. A failed write removes its
    /// temporary file (best effort; `list` reclaims one left by a crash).
    fn write(&self) -> std::io::Result<()> {
        // The same keys, in the same order, as the launcher, the CLI and older builds read them (`error` last).
        let mut v = json!({"id": self.id, "kind": self.kind, "label": self.label, "unit": self.unit, "pid": std::process::id(),
            "state": self.outcome.state(), "done": self.done, "total": self.total, "started": self.started, "updated": now_ms()});
        if let Outcome::Failed(e) = &self.outcome {
            v["error"] = json!(e);
        }
        let tmp = self.path.with_extension("tmp");
        let written = std::fs::write(&tmp, v.to_string())
            .and_then(|()| crate::state::rename_replace(&tmp, &self.path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }
}

impl Outcome {
    fn state(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Marker file written when a user cancels a running job (`footnote jobs cancel <id>`).
pub fn cancel_path(state: &Path, id: &str) -> Option<PathBuf> {
    valid_id(id).then(|| state.join("jobs").join(format!("{id}.cancel")))
}

pub fn is_cancelled(state: &Path, id: &str) -> bool {
    cancel_path(state, id).is_some_and(|p| p.is_file())
}

pub fn clear_cancel(state: &Path, id: &str) {
    if let Some(p) = cancel_path(state, id) {
        let _ = std::fs::remove_file(p);
    }
}

/// `footnote jobs`: running and recent jobs, newest first; finished ones older than a week are removed, and so are
/// temporary record files a crash left behind.
pub fn list(state: &Path) -> Result<Value> {
    let dir = state.join("jobs");
    let mut jobs = Vec::new();
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "tmp") {
            let age = entry
                .metadata()
                .and_then(|m| m.modified())
                .map(|t| SystemTime::now().duration_since(t).unwrap_or_default());
            if age.is_ok_and(|age| age > Duration::from_millis(KEEP_FINISHED)) {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Ok(mut v) = std::fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(serde_json::from_slice::<Value>(&b)?))
        else {
            continue;
        };
        let pid = v["pid"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
            .unwrap_or(0);
        if v["state"] == "running" && !alive(pid) {
            v["state"] = json!("interrupted");
        }
        if v["state"] != "running"
            && now_ms().saturating_sub(v["updated"].as_u64().unwrap_or(0)) > KEEP_FINISHED
        {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        jobs.push(v);
    }
    jobs.sort_by_key(|v| std::cmp::Reverse(v["started"].as_u64().unwrap_or(0)));
    // Every running job, then the newest finished ones: a busy week must not make the answer too large to read.
    let total = jobs.len();
    let mut finished = 0;
    jobs.retain(|v| {
        v["state"] == "running" || {
            finished += 1;
            finished <= SHOW_FINISHED
        }
    });
    Ok(json!({"jobs": jobs, "total": total, "hidden": total - jobs.len()}))
}

fn alive(pid: u32) -> bool {
    // PID 0 means the caller's own process group to kill(2): never a job's process.
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            ok && code == STILL_ACTIVE as u32
        }
    }
    #[cfg(unix)]
    {
        // Above i32::MAX the pid_t would be negative: a process group, or every process for -1.
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // Only success counts, as with the `kill -0` program before. A job runs as the owner of the private jobs folder,
        // so EPERM means its pid now belongs to another user's process: the job is gone.
        // SAFETY: signal 0 is never delivered; kill(2) only checks that the process exists and may be signalled.
        unsafe { libc::kill(pid, 0) == 0 }
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_jobs_always_show_and_finished_ones_are_capped() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("jobs");
        std::fs::create_dir(&dir).unwrap();
        let now = now_ms();
        for i in 0..60u64 {
            let v = json!({"state": "done", "started": now - 1000 - i, "updated": now});
            std::fs::write(dir.join(format!("{i}.json")), v.to_string()).unwrap();
        }
        let running = json!({"state": "running", "pid": std::process::id(), "started": now - 9_999_999, "updated": now});
        std::fs::write(dir.join("run.json"), running.to_string()).unwrap();
        let v = list(t.path()).unwrap();
        let jobs = v["jobs"].as_array().unwrap();
        assert_eq!(
            (jobs.len(), v["total"].as_u64(), v["hidden"].as_u64()),
            (51, Some(61), Some(10))
        );
        assert!(
            jobs.iter().any(|j| j["state"] == "running"),
            "the oldest job still shows while it runs"
        );
    }

    #[test]
    fn cancel_marker_and_job_cancel_state() {
        let t = tempfile::tempdir().unwrap();
        let job = Job::start(t.path(), "docs.embed", "example.db", "chunks").unwrap();
        let id = job.id().to_string();
        assert!(cancel_path(t.path(), "../escape").is_none());
        assert!(!is_cancelled(t.path(), &id));
        std::fs::write(cancel_path(t.path(), &id).unwrap(), b"1").unwrap();
        assert!(is_cancelled(t.path(), &id));
        job.cancel().unwrap();
        clear_cancel(t.path(), &id);
        assert!(!is_cancelled(t.path(), &id));
        let listed = list(t.path()).unwrap();
        let jobs = listed["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["state"], "cancelled");
    }

    #[test]
    fn zero_or_missing_pid_is_not_alive_and_lists_as_interrupted() {
        assert!(!alive(0));
        assert!(alive(std::process::id()));

        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("jobs");
        std::fs::create_dir(&dir).unwrap();
        let now = now_ms();
        std::fs::write(
            dir.join("zero.json"),
            json!({"id": "zero", "state": "running", "pid": 0, "started": now, "updated": now})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("missing.json"),
            json!({"id": "missing", "state": "running", "started": now - 1, "updated": now})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("overflow.json"),
            json!({"id": "overflow", "state": "running", "pid": (1_u64 << 32) + u64::from(std::process::id()), "started": now - 2, "updated": now})
                .to_string(),
        )
        .unwrap();

        let listed = list(t.path()).unwrap();
        let jobs = listed["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 3);
        assert!(
            jobs.iter().all(|j| j["state"] == "interrupted"),
            "jobs with pid 0, missing pid, or out-of-range pid must be marked interrupted: {listed}"
        );
    }

    #[test]
    fn alive_follows_kill_semantics() {
        assert!(alive(std::process::id()));
        assert!(!alive(0));
        // Above i32::MAX a Unix pid_t is negative, which kill(2) reads as a process group (or every process).
        assert!(!alive(1 << 31));
        assert!(!alive(u32::MAX));
        let mut child = if cfg!(windows) {
            std::process::Command::new("cmd")
                .args(["/C", "exit"])
                .spawn()
        } else {
            std::process::Command::new("true").spawn()
        }
        .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!alive(pid), "a child that exited and was waited for");
        // pid 1 (init, launchd) is root's: for any other user kill(1, 0) fails with EPERM, which counts as gone (a job's
        // pid reused by another user's process).
        #[cfg(unix)]
        // SAFETY: geteuid has no preconditions and cannot fail.
        assert_eq!(alive(1), unsafe { libc::geteuid() } == 0);
    }

    #[test]
    fn list_reclaims_temporary_files_a_crash_left_behind() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("jobs");
        std::fs::create_dir(&dir).unwrap();
        let (old, recent) = (dir.join("old.tmp"), dir.join("recent.tmp"));
        std::fs::write(&old, "{").unwrap();
        std::fs::write(&recent, "{").unwrap();
        let older = SystemTime::now() - Duration::from_millis(KEEP_FINISHED + 60_000);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(older)
            .unwrap();
        assert_eq!(list(t.path()).unwrap()["total"], 0);
        assert!(!old.exists(), "an orphan older than a week is removed");
        assert!(recent.exists(), "a recent one may still be in use");
    }

    fn job_file(state: &Path, id: &str) -> String {
        std::fs::read_to_string(state.join("jobs").join(format!("{id}.json"))).unwrap()
    }

    /// A record as the `Value`-backed `Job` wrote it before #327: the start literal, the fields it then changed in place,
    /// and the file's own `id`, `started` and `updated` (time-dependent).
    fn old_record(file: &str, kind_label_unit: [&str; 3], changes: &[(&str, Value)]) -> String {
        let disk: Value = serde_json::from_str(file).unwrap();
        let [kind, label, unit] = kind_label_unit;
        let mut v = json!({"id": disk["id"], "kind": kind, "label": label, "unit": unit, "pid": std::process::id(), "state": "running",
            "done": 0, "total": null, "started": disk["started"], "updated": 0});
        for (key, value) in changes {
            v[*key] = value.clone();
        }
        v["updated"] = disk["updated"].clone();
        v.to_string()
    }

    /// The launcher, the CLI and the tests read these files: same keys, same order, same types, byte for byte.
    #[test]
    fn job_files_keep_their_exact_json() {
        let t = tempfile::tempdir().unwrap();
        let kind_label_unit = ["models.install", "jina v5/nano.gguf", "bytes"];
        let [kind, label, unit] = kind_label_unit;
        let mut job = Job::start(t.path(), kind, label, unit).unwrap();
        let id = job.id().to_string();
        let suffix = format!("-{}-jina-v5-nano-gguf", std::process::id());
        assert!(id.ends_with(&suffix), "{id}");
        let file = job_file(t.path(), &id);
        assert_eq!(file, old_record(&file, kind_label_unit, &[]));
        job.progress(5, Some(9));
        let failed = Err::<(), _>(anyhow::anyhow!("disk full").context("write model"));
        job.finish(&failed).unwrap();
        let file = job_file(t.path(), &id);
        let changes = [
            ("done", json!(5)),
            ("total", json!(9)),
            ("state", json!("failed")),
            ("error", json!("write model: disk full")),
        ];
        assert_eq!(file, old_record(&file, kind_label_unit, &changes));

        let kind_label_unit = ["library.index", "corpus", "files"];
        let [kind, label, unit] = kind_label_unit;
        let mut job = Job::start(t.path(), kind, label, unit).unwrap();
        let id = job.id().to_string();
        job.progress(3, None);
        job.finish(&Ok(())).unwrap();
        let file = job_file(t.path(), &id);
        let changes = [("done", json!(3)), ("state", json!("done"))];
        assert_eq!(file, old_record(&file, kind_label_unit, &changes));

        let kind_label_unit = ["docs.embed", "docs.db", "chunks"];
        let [kind, label, unit] = kind_label_unit;
        let job = Job::start(t.path(), kind, label, unit).unwrap();
        let id = job.id().to_string();
        job.cancel().unwrap();
        let file = job_file(t.path(), &id);
        let changes = [("state", json!("cancelled"))];
        assert_eq!(file, old_record(&file, kind_label_unit, &changes));
    }

    #[test]
    fn a_failed_record_write_leaves_no_temp_file() {
        let t = tempfile::tempdir().unwrap();
        let job = Job::start(t.path(), "library.index", "corpus", "files").unwrap();
        let dir = t.path().join("jobs");
        let path = dir.join(format!("{}.json", job.id()));
        // A directory at the record's path: the rename onto it fails on every platform.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(job.write().is_err());
        let err = job.finish(&Ok(())).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.starts_with("could not record job ") && msg.ends_with(" as done"),
            "{err:#}"
        );
        let left: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(left, [path]);
    }
}
