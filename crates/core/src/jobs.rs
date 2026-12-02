//! Long steps (model downloads, indexing) report their progress in `<state dir>/jobs/<id>.json`, so every window and command
//! can follow them, whoever started them: the launcher, the command line or an agent. A job whose process died before it
//! finished is reported as interrupted, so a progress bar never hangs.
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const KEEP_FINISHED: u64 = 7 * 24 * 3600 * 1000;
/// Finished jobs shown by `footnote jobs` (all running ones are always shown).
const SHOW_FINISHED: usize = 50;
/// How long a progress write waits for a reader to release the job file (Windows only).
const BEST_EFFORT_WRITE: Duration = Duration::from_secs(1);
/// The same for the final write (done, failed, cancelled).
const TERMINAL_WRITE: Duration = Duration::from_secs(5);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub struct Job {
    path: PathBuf,
    id: String,
    kind: String,
    label: String,
    unit: String,
    pid: u32,
    state: &'static str,
    done: u64,
    total: Option<u64>,
    started: u64,
    error: Option<String>,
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
        let mut job = Self {
            path: dir.join(format!("{id}.json")),
            id,
            kind: kind.to_string(),
            label: label.to_string(),
            unit: unit.to_string(),
            pid: std::process::id(),
            state: "running",
            done: 0,
            total: None,
            started,
            error: None,
            last: Instant::now(),
        };
        job.write();
        Ok(job)
    }

    /// Record progress; written at most four times a second.
    pub fn progress(&mut self, done: u64, total: Option<u64>) {
        self.done = done;
        self.total = total;
        if self.last.elapsed() >= Duration::from_millis(250) {
            self.last = Instant::now();
            self.write();
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn finish<T>(mut self, result: &Result<T>) {
        match result {
            Ok(_) => self.state = "done",
            Err(e) => {
                self.state = "failed";
                self.error = Some(format!("{e:#}"));
            }
        }
        self.write_terminal();
    }

    pub fn cancel(mut self) {
        self.state = "cancelled";
        self.write_terminal();
    }

    /// The file's JSON: the launcher, the command line and agents read it, so its keys do not change.
    fn record(&self) -> Value {
        let mut v = json!({"id": self.id, "kind": self.kind, "label": self.label, "unit": self.unit, "pid": self.pid,
            "state": self.state, "done": self.done, "total": self.total, "started": self.started, "updated": now_ms()});
        if let Some(error) = &self.error {
            v["error"] = json!(error);
        }
        v
    }

    /// Progress is best effort: a missed write is repaired by the next one.
    fn write(&mut self) {
        self.write_within(BEST_EFFORT_WRITE);
    }

    /// The last write of a job: a reader that still sees "running" would report it interrupted, so wait longer for it.
    fn write_terminal(&mut self) {
        self.write_within(TERMINAL_WRITE);
    }

    /// Beside, then rename: a reader never sees half a file. Returns whether the file landed; a failed write never leaves
    /// its `.tmp` behind and never fails the job itself.
    fn write_within(&mut self, budget: Duration) -> bool {
        let tmp = self.path.with_extension("tmp");
        let landed = std::fs::write(&tmp, self.record().to_string()).is_ok()
            && rename_retrying(&tmp, &self.path, budget).is_ok();
        if !landed {
            let _ = std::fs::remove_file(&tmp);
        }
        landed
    }
}

/// On Windows a reader holding the destination open (`jobs::list`) makes the rename fail with access denied until it lets
/// go, so retry for up to `budget`: 5 ms, doubling to 100 ms.
#[cfg(windows)]
fn rename_retrying(from: &Path, to: &Path, budget: Duration) -> std::io::Result<()> {
    let mut delay = Duration::from_millis(5);
    let mut waited = Duration::ZERO;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && waited < budget => {
                let pause = delay.min(budget - waited);
                std::thread::sleep(pause);
                waited += pause;
                delay = (delay * 2).min(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

#[cfg(not(windows))]
fn rename_retrying(from: &Path, to: &Path, _budget: Duration) -> std::io::Result<()> {
    std::fs::rename(from, to)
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

/// `footnote jobs`: running and recent jobs, newest first; finished ones older than a week are removed.
pub fn list(state: &Path) -> Result<Value> {
    let dir = state.join("jobs");
    let mut jobs = Vec::new();
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let path = entry.path();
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
    // PID 0 on Unix makes `kill -0 0` signal the caller's own process group and succeed.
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
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: `pid` is a positive `pid_t` and signal `0` performs only an existence/permission check.
        let rc = unsafe { libc::kill(pid, 0) };
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        kill_result_is_alive(rc, errno)
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

#[cfg(unix)]
fn kill_result_is_alive(rc: i32, errno: i32) -> bool {
    rc == 0 || errno == libc::EPERM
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
        job.cancel();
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

    /// Opens `path` so that replacing it fails with access denied (no `FILE_SHARE_DELETE`), like a concurrent `jobs::list`.
    #[cfg(windows)]
    fn hold_open(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(path)
            .unwrap()
    }

    #[cfg(windows)]
    fn leftover_tmp(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir.join("jobs"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "tmp"))
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn finish_lands_after_a_reader_holds_the_job_file_for_200_ms() {
        let t = tempfile::tempdir().unwrap();
        let job = Job::start(t.path(), "docs.embed", "example.db", "chunks").unwrap();
        let held = hold_open(&job.path);
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
        });
        job.finish(&Ok(()));
        holder.join().unwrap();
        let listed = list(t.path()).unwrap();
        assert_eq!(listed["jobs"][0]["state"], "done", "{listed}");
        assert!(leftover_tmp(t.path()).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_write_that_cannot_land_leaves_no_tmp_and_the_old_file() {
        let t = tempfile::tempdir().unwrap();
        let mut job = Job::start(t.path(), "docs.embed", "example.db", "chunks").unwrap();
        let _held = hold_open(&job.path);
        job.state = "done";
        assert!(!job.write_within(Duration::from_millis(30)));
        assert!(leftover_tmp(t.path()).is_empty());
        let on_disk: Value = serde_json::from_slice(&std::fs::read(&job.path).unwrap()).unwrap();
        assert_eq!(on_disk["state"], "running");
    }

    /// The job file is a wire format read by the launcher, the CLI and agents: keys, types and layout must not drift.
    #[test]
    fn the_job_file_keeps_its_wire_format() {
        let t = tempfile::tempdir().unwrap();
        let mut job = Job::start(t.path(), "docs.embed", "my db/1", "chunks").unwrap();
        let read = |job: &Job| {
            let raw = std::fs::read_to_string(&job.path).unwrap();
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(raw, v.to_string(), "compact, keys sorted");
            v
        };
        let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        let base = [
            "done", "id", "kind", "label", "pid", "started", "state", "total", "unit", "updated",
        ];

        let v = read(&job);
        assert_eq!(keys(&v), base);
        assert_eq!(v["id"], job.id());
        assert!(v["id"].as_str().unwrap().ends_with("-my-db-1"));
        assert_eq!(
            (&v["kind"], &v["label"], &v["unit"], &v["state"]),
            (
                &json!("docs.embed"),
                &json!("my db/1"),
                &json!("chunks"),
                &json!("running")
            )
        );
        assert_eq!(v["pid"], std::process::id());
        assert_eq!((&v["done"], &v["total"]), (&json!(0), &Value::Null));
        assert!(v["started"].is_u64() && v["updated"].is_u64());

        job.progress(7, Some(9));
        job.last = Instant::now() - Duration::from_secs(1);
        job.progress(8, Some(9));
        let v = read(&job);
        assert_eq!(keys(&v), base);
        assert_eq!((&v["done"], &v["total"]), (&json!(8), &json!(9)));

        let path = job.path.clone();
        job.finish::<()>(&Err(anyhow::anyhow!("boom")));
        let raw = std::fs::read_to_string(path).unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        let mut with_error = base.map(String::from).to_vec();
        with_error.insert(1, "error".into());
        assert_eq!(keys(&v), with_error);
        assert_eq!(
            (&v["state"], &v["error"]),
            (&json!("failed"), &json!("boom"))
        );
    }

    #[test]
    fn alive_reports_current_process_as_live() {
        assert!(alive(std::process::id()));
    }

    #[test]
    fn alive_rejects_zero_and_pid_overflow() {
        assert!(!alive(0));
        assert!(!alive(u32::MAX));
    }

    #[test]
    fn alive_reports_exited_child_as_dead() {
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();

        let child_pid = child.id();
        let status = child.wait().unwrap();
        assert!(status.success());
        assert!(!alive(child_pid));
    }

    #[cfg(unix)]
    #[test]
    fn kill_result_is_alive_treats_zero_and_eperm_as_alive() {
        assert!(kill_result_is_alive(0, 0));
        assert!(kill_result_is_alive(-1, libc::EPERM));
        assert!(!kill_result_is_alive(-1, libc::ESRCH));
        // SAFETY: `geteuid` is always safe to call and has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert!(alive(1));
        }
    }
}
