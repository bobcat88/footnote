//! Long steps (model downloads, indexing) report their progress in `<state dir>/jobs/<id>.json`, so every window and command
//! can follow them, whoever started them: the launcher, the command line or an agent. A job whose process died before it
//! finished is reported as interrupted, so a progress bar never hangs.
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

const KEEP_FINISHED: u64 = 7 * 24 * 3600 * 1000;
/// Finished jobs shown by `footnote jobs` (all running ones are always shown).
const SHOW_FINISHED: usize = 50;
/// How long a progress write waits for a reader to release the job file (Windows only).
const BEST_EFFORT_WRITE: Duration = Duration::from_secs(1);
/// The same for the final write (done, failed, cancelled).
const TERMINAL_WRITE: Duration = Duration::from_secs(5);
const MAX_RECORD_BYTES: u64 = 1024 * 1024;
static NEXT_JOB: AtomicU64 = AtomicU64::new(0);

use crate::now_ms;

#[must_use]
pub struct Job {
    path: PathBuf,
    id: String,
    kind: String,
    label: String,
    unit: String,
    pid: u32,
    process_start: Option<u64>,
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
        let process_start = process_start(std::process::id());
        let sequence = NEXT_JOB.fetch_add(1, Ordering::Relaxed);
        let safe_label: String = label
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(24)
            .collect();
        let label_hash = crate::hash(label.as_bytes());
        let id = format!(
            "{started}-{}-{}-{sequence}-{}-{}",
            std::process::id(),
            process_start.unwrap_or(0),
            &label_hash[..12],
            safe_label
        );
        let mut job = Self {
            path: dir.join(format!("{id}.json")),
            id,
            kind: kind.to_string(),
            label: label.to_string(),
            unit: unit.to_string(),
            pid: std::process::id(),
            process_start,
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

    #[must_use]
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
        if let Some(process_start) = self.process_start {
            v["process_start"] = json!(process_start);
        }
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
        let Some(dir) = self.path.parent() else {
            return false;
        };
        if crate::no_links(&self.path).is_err() || crate::state::ensure_private_dir(dir).is_err() {
            return false;
        }
        let bytes = self.record().to_string();
        let Ok(tmp) = crate::state::write_unique_temp(dir, ".job.tmp", bytes.as_bytes(), false)
        else {
            return false;
        };
        let landed = crate::state::rename_retrying(&tmp, &self.path, budget).is_ok();
        if !landed {
            // `write_unique_temp` exclusively created this path, so cleanup cannot remove another writer's file.
            let _ = std::fs::remove_file(tmp);
        }
        landed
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
#[must_use]
pub fn cancel_path(state: &Path, id: &str) -> Option<PathBuf> {
    valid_id(id).then(|| state.join("jobs").join(format!("{id}.cancel")))
}

#[must_use]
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
    let mut jobs = Vec::new();
    for (path, mut v) in read_records(state) {
        let pid = v["pid"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
            .unwrap_or(0);
        let recorded_start = v["process_start"].as_u64();
        if v["state"] == "running" && !alive_identity(pid, recorded_start) {
            v["state"] = json!("interrupted");
        }
        if v["state"] != "running"
            && now_ms().saturating_sub(v["updated"].as_u64().unwrap_or(0)) > KEEP_FINISHED
        {
            let _ = std::fs::remove_file(&path);
            // The job is not running (finished, or its process is gone): a cancel marker left by a kill is litter (#628).
            if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
                clear_cancel(state, id);
            }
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

/// Recorded running jobs. Callers must verify OS process identity before acting.
pub fn running_records(state: &Path) -> impl Iterator<Item = Value> {
    read_records(state)
        .map(|(_, record)| record)
        .filter(|record| record["state"] == "running")
}

fn read_records(state: &Path) -> impl Iterator<Item = (PathBuf, Value)> {
    std::fs::read_dir(state.join("jobs"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                return None;
            }
            crate::no_links(&path).ok()?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let file = std::fs::File::open(&path).ok()?;
            let metadata = file.metadata().ok()?;
            if !metadata.is_file() || metadata.len() > MAX_RECORD_BYTES {
                return None;
            }
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            file.take(MAX_RECORD_BYTES + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() as u64 > MAX_RECORD_BYTES {
                return None;
            }
            Some((path, serde_json::from_slice(&bytes).ok()?))
        })
}

/// Test oracle for the production probes.
#[cfg(test)]
fn alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: `OpenProcess` takes plain integers. A non-null result is a handle this block owns: it is read
        // through the live out-pointer `&mut code` and closed exactly once before the block ends.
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
        unix_pid_exists(pid)
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

fn alive_identity(pid: u32, recorded_start: Option<u64>) -> bool {
    #[cfg(windows)]
    {
        windows_alive_identity(pid, recorded_start)
    }
    #[cfg(target_os = "linux")]
    {
        if !unix_pid_exists(pid) {
            return false;
        }
        let Some((state, start)) = linux_process_identity(pid) else {
            return false;
        };
        state != 'Z' && state != 'X' && recorded_start.is_none_or(|expected| expected == start)
    }
    #[cfg(target_os = "macos")]
    {
        if pid == 0 {
            return false;
        }
        let Some(start) = process_start(pid) else {
            return false;
        };
        recorded_start.is_none_or(|expected| expected == start)
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        if !unix_pid_exists(pid) {
            return false;
        }
        // Legacy PID-only records remain readable on Unix platforms without a start-time API.
        recorded_start.is_none()
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (pid, recorded_start);
        false
    }
}

/// Start identity for the current process, when the platform exposes one.
#[must_use]
pub fn current_process_start() -> Option<u64> {
    process_start(std::process::id())
}

/// Start identity for a live process (Windows creation time and Linux `/proc` start time).
/// Returns `None` on platforms without a supported identity source.
#[must_use]
pub fn process_start_identity(pid: u32) -> Option<u64> {
    process_start(pid)
}

/// Whether `pid` still names a live process with the persisted start identity.
#[must_use]
pub fn process_identity_matches(pid: u32, start: u64) -> bool {
    alive_identity(pid, Some(start))
}

/// Whether `pid` currently names a live process, including for legacy records without an identity.
#[must_use]
pub fn process_is_alive(pid: u32) -> bool {
    alive_identity(pid, None)
}

/// Creation time of the process behind `handle` as one number (100 ns ticks since 1601): the start identity stored
/// in job records. `None` when the query fails.
#[cfg(windows)]
fn creation_time(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading};
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the four out-pointers are distinct, live, writable `FILETIME`s for the whole call, and the call writes
    // nothing else. `handle` is only handed to the kernel, which validates it and fails the call for an invalid one.
    let ok = unsafe {
        Threading::GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user)
    } != 0;
    ok.then_some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

#[cfg(windows)]
fn windows_alive_identity(pid: u32, recorded_start: Option<u64>) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_TIMEOUT},
        System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            WaitForSingleObject,
        },
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: `OpenProcess` takes plain integers and returns null or a handle this function owns.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return false;
    }
    // SAFETY: `handle` is the live handle opened above with `PROCESS_SYNCHRONIZE`; a zero timeout only polls it.
    let alive = unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT;
    let ok = alive && recorded_start.is_none_or(|expected| creation_time(handle) == Some(expected));
    // SAFETY: `handle` was opened above, is closed exactly once here and is not used afterwards.
    unsafe { CloseHandle(handle) };
    ok
}

#[cfg(windows)]
fn process_start(pid: u32) -> Option<u64> {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    if pid == 0 {
        return None;
    }
    // SAFETY: `OpenProcess` takes plain integers and returns null or a handle this function owns.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let created = creation_time(handle);
    // SAFETY: `handle` was opened above, is closed exactly once here and is not used afterwards.
    unsafe { CloseHandle(handle) };
    created
}

#[cfg(target_os = "linux")]
fn linux_process_identity(pid: u32) -> Option<(char, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat.rsplit_once(')')?.1.split_whitespace();
    let mut fields = fields;
    let state = fields.next()?.chars().next()?;
    let start = fields.nth(18)?.parse().ok()?;
    Some((state, start))
}

#[cfg(target_os = "linux")]
fn process_start(pid: u32) -> Option<u64> {
    linux_process_identity(pid).map(|(_, start)| start)
}

#[cfg(target_os = "macos")]
fn process_start(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    let pid = libc::c_int::try_from(pid).ok()?;
    // SAFETY: `proc_bsdinfo` is a plain C struct of integers and byte arrays; all-zero bytes are a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: proc_pidinfo writes one proc_bsdinfo into this correctly sized buffer for the positive PID.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if read != size || info.pbi_pid != pid as u32 || info.pbi_status == 5 {
        return None;
    }
    (info.pbi_start_tvsec > 0).then_some(
        info.pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec),
    )
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn process_start(_pid: u32) -> Option<u64> {
    None
}

/// Whether signal 0 reaches `pid`: the process exists and this user may signal it. The one PID probe on Unix.
#[cfg(all(unix, any(test, not(target_os = "macos"))))]
fn unix_pid_exists(pid: u32) -> bool {
    // PID 0 would probe the caller's own process group and succeed; a PID above `pid_t::MAX` would wrap negative
    // and name a group.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: the call takes two plain integers and touches no memory of this process. `pid` is a positive `pid_t`,
    // so it names one process, never a group; signal 0 delivers nothing and only checks existence and permission.
    let rc = unsafe { libc::kill(pid, 0) };
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    kill_result_is_alive(rc, errno)
}

#[cfg(all(unix, any(test, not(target_os = "macos"))))]
fn kill_result_is_alive(rc: i32, _errno: i32) -> bool {
    rc == 0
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
    fn list_skips_records_larger_than_the_read_bound() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("jobs");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("oversized.json"),
            vec![b' '; (MAX_RECORD_BYTES + 1) as usize],
        )
        .unwrap();
        std::fs::write(
            dir.join("valid.json"),
            json!({"state":"done", "started":1, "updated":now_ms()}).to_string(),
        )
        .unwrap();
        let listed = list(t.path()).unwrap();
        assert_eq!(listed["total"], 1);
        assert_eq!(listed["jobs"].as_array().unwrap().len(), 1);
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
    fn expired_job_records_take_their_cancel_marker_along() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("jobs");
        std::fs::create_dir(&dir).unwrap();
        let now = now_ms();
        let old = now - KEEP_FINISHED - 1;
        // A job killed after its cancel was requested, past the keep time; a recent one that is still running.
        std::fs::write(
            dir.join("dead.json"),
            json!({"state":"running","pid":0,"started":old,"updated":old}).to_string(),
        )
        .unwrap();
        std::fs::write(dir.join("dead.cancel"), b"1").unwrap();
        std::fs::write(
            dir.join("live.json"),
            json!({"state":"running","pid":std::process::id(),"started":now,"updated":now})
                .to_string(),
        )
        .unwrap();
        std::fs::write(dir.join("live.cancel"), b"1").unwrap();
        list(t.path()).unwrap();
        assert!(!dir.join("dead.json").exists());
        assert!(!dir.join("dead.cancel").exists(), "marker of a removed job");
        assert!(
            dir.join("live.cancel").exists(),
            "running job keeps its marker"
        );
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
    fn stale_process_identity_is_interrupted_but_legacy_pid_records_still_work() {
        let pid = std::process::id();
        assert!(
            alive_identity(pid, None),
            "legacy PID-only records remain compatible"
        );
        assert!(!alive_identity(
            pid,
            Some(process_start(pid).unwrap_or(1).wrapping_add(1))
        ));
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("jobs");
        std::fs::create_dir(&dir).unwrap();
        let now = now_ms();
        std::fs::write(dir.join("stale.json"), json!({"state":"running","pid":pid,"process_start":process_start(pid).unwrap_or(1).wrapping_add(1),"started":now,"updated":now}).to_string()).unwrap();
        std::fs::write(
            dir.join("legacy.json"),
            json!({"state":"running","pid":pid,"started":now,"updated":now}).to_string(),
        )
        .unwrap();
        let jobs = list(t.path()).unwrap()["jobs"].as_array().unwrap().clone();
        assert!(jobs.iter().any(|j| j["state"] == "interrupted"));
        assert!(jobs.iter().any(|j| j["state"] == "running"));
    }

    #[test]
    fn same_label_jobs_get_distinct_bounded_filenames() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().to_path_buf();
        let label = "same label / ".repeat(500);
        let start = std::sync::Arc::new(std::sync::Barrier::new(3));
        let a_state = state.clone();
        let a_label = label.clone();
        let a_start = start.clone();
        let a = std::thread::spawn(move || {
            a_start.wait();
            Job::start(&a_state, "test", &a_label, "items").unwrap()
        });
        let b_start = start.clone();
        let b = std::thread::spawn(move || {
            b_start.wait();
            Job::start(&state, "test", &label, "items").unwrap()
        });
        start.wait();
        let (a, b) = (a.join().unwrap(), b.join().unwrap());
        assert_ne!(a.id(), b.id());
        assert!(a.path.file_name().unwrap().len() <= 100);
        assert!(b.path.file_name().unwrap().len() <= 100);
        assert!(a.path.is_file() && b.path.is_file());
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
        let mut base = vec![
            "done", "id", "kind", "label", "pid", "started", "state", "total", "unit", "updated",
        ];
        if job.process_start.is_some() {
            base.push("process_start");
            base.sort_unstable();
        }

        let v = read(&job);
        assert_eq!(keys(&v), base);
        assert_eq!(v["id"], job.id());
        assert!(v["id"].as_str().unwrap().ends_with("-mydb1"));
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
        let mut with_error = base
            .iter()
            .map(|key| (*key).to_string())
            .collect::<Vec<_>>();
        with_error.insert(1, "error".into());
        assert_eq!(keys(&v), with_error);
        assert_eq!(
            (&v["state"], &v["error"]),
            (&json!("failed"), &json!("boom"))
        );
    }

    #[test]
    fn alive_reports_current_process_as_live() {
        let pid = std::process::id();
        assert!(alive(pid));
        assert!(process_is_alive(pid));
    }

    #[test]
    fn alive_rejects_zero_and_pid_overflow() {
        assert!(!alive(0));
        assert!(!alive(u32::MAX));
        assert!(!process_is_alive(0));
        assert!(!process_is_alive(u32::MAX));
        assert!(process_start_identity(0).is_none());
        assert!(process_start_identity(u32::MAX).is_none());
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
        assert!(!process_is_alive(child_pid));
    }

    #[cfg(unix)]
    #[test]
    fn kill_result_is_alive_rejects_failed_probes_including_eperm() {
        assert!(kill_result_is_alive(0, 0));
        assert!(!kill_result_is_alive(-1, libc::EPERM));
        assert!(!kill_result_is_alive(-1, libc::ESRCH));
    }
}
