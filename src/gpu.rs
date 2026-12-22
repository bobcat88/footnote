//! Opt-in GPU embedding add-on (`ggml-vulkan.dll`, #677): readiness check, verified download from the matching GitLab
//! release, clean removal on toggle-off, and clean restart of background Footnote workers.
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::path::Path;

/// The GPU module's file name on this platform (the plugin manifest's `asset_name` for `gpu-vulkan`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn asset_name() -> String {
    format!(
        "{}ggml-vulkan{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

fn check_policy() -> Result<()> {
    if let Some(forced) = footnote_core::config::policy()?.get("library.embed_gpu") {
        let reason = forced["reason"].as_str().unwrap_or("no reason given");
        bail!("library.embed_gpu is set by your company policy: {reason}");
    }
    Ok(())
}

/// Returns `true` if `library.embed_gpu` should be written to user settings, `false` if company policy already
/// locks it to `false`, or an error if policy is unreadable or locks it to `true`.
fn check_disable_policy() -> Result<bool> {
    if let Some(forced) = footnote_core::config::policy()?.get("library.embed_gpu") {
        if forced["value"].as_bool() == Some(false) {
            return Ok(false);
        }
        let reason = forced["reason"].as_str().unwrap_or("no reason given");
        bail!("library.embed_gpu is set by your company policy: {reason}");
    }
    Ok(true)
}

fn check_enable_plugin_policy(policy_file: Option<std::path::PathBuf>) -> Result<()> {
    footnote_core::plugin_verify::check_plugin_policy_at(
        policy_file,
        footnote_search::device::GPU_PLUGIN_ID,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

/// The GPU add-on's own change lock, shared by enable, disable and restart.
pub(crate) fn lock_change(state: &Path) -> Result<crate::plugins::FileLock> {
    crate::plugins::lock_file(
        &state.join("gpu-change.lock"),
        "another GPU add-on change is in progress",
    )
}

#[derive(Clone, Copy)]
pub struct GpuReadiness {
    pub discrete_gpu: bool,
    pub vulkan_driver: bool,
}

fn ensure_ready(readiness: GpuReadiness) -> Result<()> {
    ensure!(
        readiness.discrete_gpu,
        "no discrete GPU detected on this machine"
    );
    ensure!(
        readiness.vulkan_driver,
        "no Vulkan driver (vulkan-1.dll) found; install your GPU vendor's graphics driver (no Vulkan SDK needed)"
    );
    Ok(())
}

/// Discrete GPU and Vulkan driver, as detected on this machine.
pub(crate) fn detect_readiness() -> GpuReadiness {
    let hw = crate::hardware::detect();
    GpuReadiness {
        discrete_gpu: hw["discrete_gpu"].is_string(),
        vulkan_driver: hw["vulkan_driver"].as_bool().unwrap_or(false),
    }
}

/// Turn GPU embedding on once the module is in place, and report it.
fn turn_on(state: &Path, done: &crate::plugins::Installed, version: &str) -> Result<Value> {
    footnote_core::config::set_value(state, "library", "embed_gpu", json!(true))?;
    Ok(json!({
        "enabled": true,
        "path": done.path,
        "version": version,
        "sha256": done.sha256,
        "cached": done.cached,
        "signature_key_id": done.signature_key_id,
        "manifest_verified": done.manifest_verified,
    }))
}

/// Enable GPU bulk embedding: check discrete GPU + Vulkan driver readiness, download `ggml-vulkan.dll` with its `.sha256`
/// and `.sig` from the matching release through the plugin manager (#388), which verifies the checksum and the signature by
/// a pinned release key (#560) before atomic placement, and persist `library.embed_gpu = true`.
pub fn enable(state: &Path) -> Result<Value> {
    let readiness = detect_readiness();
    let version = env!("CARGO_PKG_VERSION");
    enable_with(
        state,
        &crate::plugins::gpu_spec(version).release_api_url(),
        version,
        readiness,
    )
}

pub fn enable_with(
    state: &Path,
    release_api_url: &str,
    version: &str,
    readiness: GpuReadiness,
) -> Result<Value> {
    enable_with_ctx(
        state,
        release_api_url,
        version,
        readiness,
        &crate::plugins::Ctx::runtime(),
    )
}

pub(crate) fn enable_with_ctx(
    state: &Path,
    release_api_url: &str,
    version: &str,
    readiness: GpuReadiness,
    ctx: &crate::plugins::Ctx,
) -> Result<Value> {
    check_policy()?;
    check_enable_plugin_policy(ctx.policy_file.clone())?;
    ensure_ready(readiness)?;
    let spec = crate::plugins::gpu_spec(version);
    let done = crate::plugins::install_release(state, &spec, release_api_url, ctx)?;
    turn_on(state, &done, version)
}

/// `enable_with` trusting the given release keys instead of this build's.
#[cfg(test)]
fn enable_with_keys(
    state: &Path,
    release_api_url: &str,
    version: &str,
    readiness: GpuReadiness,
    pinned_keys: &[&str],
    revoked_ids: &[&str],
) -> Result<Value> {
    let ctx = crate::plugins::Ctx {
        policy_file: footnote_core::config::policy_path(),
        pinned: pinned_keys.iter().map(|s| (*s).to_string()).collect(),
        revoked: revoked_ids.iter().map(|s| (*s).to_string()).collect(),
    };
    enable_with_ctx(state, release_api_url, version, readiness, &ctx)
}

/// Enable GPU bulk embedding from a downloaded `ggml-vulkan.dll` on an offline machine: its signature (`sig`, or the `.sig`
/// beside it) must verify; no network request is made. `ctx` carries the caller's policy file and trusted keys.
pub(crate) fn enable_from_file_ctx(
    state: &Path,
    from: &Path,
    sig: Option<&Path>,
    ctx: &crate::plugins::Ctx,
) -> Result<Value> {
    check_policy()?;
    check_enable_plugin_policy(ctx.policy_file.clone())?;
    let readiness = detect_readiness();
    ensure_ready(readiness)?;
    let version = env!("CARGO_PKG_VERSION");
    let spec = crate::plugins::gpu_spec(version);
    let done = crate::plugins::install_file(state, &spec, from, sig, ctx)?;
    turn_on(state, &done, version)
}

/// Disable GPU bulk embedding: persist `library.embed_gpu = false` and remove `<state>/gpu/ggml-vulkan.dll`, its recorded
/// hash and its plugin receipt when no live worker holds it.
pub fn disable(state: &Path) -> Result<Value> {
    let write_setting = check_disable_policy()?;
    let spec = crate::plugins::gpu_spec(env!("CARGO_PKG_VERSION"));
    let _lock = crate::plugins::change_lock(state, &spec)?;
    if write_setting {
        footnote_core::config::set_value(state, "library", "embed_gpu", json!(false))?;
    }
    let active_worker = workers_running(state);
    let removed = crate::plugins::remove_files(state, &spec, active_worker);
    Ok(json!({
        "enabled": false,
        "removed": removed,
        "restart_required": !removed,
        "live_worker_blocks_removal": active_worker,
    }))
}

/// Whether a Footnote resident daemon or background worker (`docs.embed`, `hook.embed`, `memory.clean`) is running in `state`.
pub fn workers_running(state: &Path) -> bool {
    workers_running_with(
        state,
        is_footnote_pid,
        footnote_core::jobs::process_identity_matches,
    )
}

fn workers_running_with(
    state: &Path,
    mut is_footnote: impl FnMut(u32) -> bool,
    mut identity_matches: impl FnMut(u32, u64) -> bool,
) -> bool {
    if daemon_candidates(state)
        .into_iter()
        .any(|(pid, start)| is_footnote(pid) && start.is_none_or(|s| identity_matches(pid, s)))
    {
        return true;
    }
    worker_pids(state)
        .into_iter()
        .any(|(_, pid, start)| is_footnote(pid) && start.is_none_or(|s| identity_matches(pid, s)))
}

const MAX_IDENTITY_BYTES: u64 = 512;

fn read_bounded(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    footnote_core::no_links(path).ok()?;
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_IDENTITY_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_IDENTITY_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_IDENTITY_BYTES).then_some(bytes)
}

fn daemon_candidate(state: &Path) -> Option<(u32, Option<u64>)> {
    let pid = std::str::from_utf8(&read_bounded(&state.join("daemon.pid"))?)
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let Some(identity) = read_bounded(&state.join("daemon.identity"))
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return Some((pid, None));
    };
    if identity["pid"].as_u64() != Some(u64::from(pid)) {
        return Some((pid, None));
    }
    Some((pid, identity["process_start"].as_u64()))
}

fn merge_daemon_candidate(out: &mut Vec<(u32, Option<u64>)>, pid: u32, start: Option<u64>) {
    if let Some(existing) = out.iter_mut().find(|(p, _)| *p == pid) {
        if existing.1.is_none() {
            existing.1 = start;
        }
    } else {
        out.push((pid, start));
    }
}

/// Every daemon recorded in `state`: both live per-instance records in `<state>/daemons/`
/// and the legacy top-level `<state>/daemon.pid` / `daemon.identity` pair (#826).
fn daemon_candidates(state: &Path) -> Vec<(u32, Option<u64>)> {
    let mut out = Vec::new();
    for (pid, start) in crate::daemon::live_instance_records(state) {
        merge_daemon_candidate(&mut out, pid, start);
    }
    if let Some((pid, start)) = daemon_candidate(state) {
        merge_daemon_candidate(&mut out, pid, start);
    }
    out
}

fn worker_pids(state: &Path) -> Vec<(String, u32, Option<u64>)> {
    footnote_core::jobs::running_records(state)
        .filter_map(|job| {
            let kind = job["kind"].as_str()?;
            if !matches!(kind, "docs.embed" | "hook.embed") {
                return None;
            }
            let pid = u32::try_from(job["pid"].as_u64()?).ok()?;
            Some((kind.to_string(), pid, job["process_start"].as_u64()))
        })
        .collect()
}

fn restart_plan(
    workers: &[(String, u32, Option<u64>)],
    daemons: &[(u32, Option<u64>)],
    mut is_live: impl FnMut(u32) -> bool,
    mut identity_matches: impl FnMut(u32, u64) -> bool,
) -> (Vec<(u32, u64)>, bool) {
    let mut targets = Vec::new();
    let mut blocked = false;
    for (_, pid, start) in workers {
        if !is_live(*pid) {
            continue;
        }
        if let Some(start) = start.filter(|start| identity_matches(*pid, *start)) {
            targets.push((*pid, start));
        } else {
            blocked = true;
        }
    }
    for &(pid, start) in daemons {
        if !is_live(pid) {
            continue;
        }
        if let Some(start) = start.filter(|start| identity_matches(pid, *start)) {
            targets.push((pid, start));
        } else {
            blocked = true;
        }
    }
    targets.sort_unstable();
    targets.dedup_by_key(|(pid, _)| *pid);
    (targets, blocked)
}

/// Cleanly stop any Footnote daemon or background worker for `state`, finish any pending GPU add-on removal, and wake
/// interrupted `docs.embed` work on the newly configured device.
pub fn restart_workers(state: &Path) -> Result<Value> {
    let spec = crate::plugins::gpu_spec(env!("CARGO_PKG_VERSION"));
    let _lock = crate::plugins::change_lock(state, &spec)?;
    let workers = worker_pids(state);
    #[cfg(feature = "library")]
    let was_docs_embedding = workers
        .iter()
        .any(|(k, pid, _)| k == "docs.embed" && is_footnote_pid(*pid));
    let daemons = daemon_candidates(state);
    let (targets, initially_blocked) = restart_plan(
        &workers,
        &daemons,
        is_footnote_pid,
        footnote_core::jobs::process_identity_matches,
    );
    let me = std::process::id();
    let mut stopped = 0usize;
    for (pid, start) in targets {
        if pid != me && stop_footnote_pid(pid, start) {
            stopped += 1;
        }
    }
    let blocked = initially_blocked || workers_running(state);
    let had_file = spec.binary_path(state).is_file();
    let removed_pending =
        if !blocked && footnote_search::device::gpu_persistently_disabled_in(state) && had_file {
            crate::plugins::remove_files(state, &spec, false)
        } else {
            false
        };
    #[cfg(feature = "library")]
    let resumed_docs = !blocked
        && was_docs_embedding
        && !crate::docs::is_paused(state)
        && crate::docs::wake(state).is_ok();
    #[cfg(not(feature = "library"))]
    let resumed_docs = false;

    Ok(json!({
        "stopped": stopped,
        "removed_pending_addon": removed_pending,
        "resumed_docs": resumed_docs,
        "live_worker_blocks_restart": blocked,
    }))
}

/// Lower-cased file name of the executable behind an already open process handle (needs
/// `PROCESS_QUERY_LIMITED_INFORMATION`). Reading it from the handle keeps the answer tied to that process object.
#[cfg(windows)]
fn handle_image_name(h: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `h` is a valid process handle with `PROCESS_QUERY_LIMITED_INFORMATION`; `buf` is a 1024-element UTF-16 buffer and `len` is initialized to its capacity.
    if unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    std::path::Path::new(&path)
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
}

#[cfg(windows)]
fn process_image_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: `OpenProcess` returns either null or an owned process handle, which is checked before use and closed via `CloseHandle`.
    unsafe {
        let h = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if h.is_null() {
            return None;
        }
        let name = (WaitForSingleObject(h, 0) == WAIT_TIMEOUT)
            .then(|| handle_image_name(h))
            .flatten();
        CloseHandle(h);
        name
    }
}

#[cfg(windows)]
fn is_footnote_pid(pid: u32) -> bool {
    process_image_name(pid).is_some_and(|name| name == "footnote.exe")
}

#[cfg(windows)]
fn stop_footnote_pid(pid: u32, start: u64) -> bool {
    stop_pid_if(pid, start, |name| name == "footnote.exe")
}

/// Terminate `pid` only if `accept` approves the image name read from the same handle that is then terminated.
/// One `OpenProcess` pins the process object, so the PID cannot be recycled between the check and the kill (CWE-367, #202).
#[cfg(windows)]
fn stop_pid_if(pid: u32, expected_start: u64, accept: impl FnOnce(&str) -> bool) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };
    // SAFETY: `OpenProcess` returns either null or an owned process handle; `FILETIME` structs are valid zero-initialized out-params and `h` is closed on every exit path.
    unsafe {
        let h = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if h.is_null() {
            return false;
        }
        let (mut created, mut exit, mut kernel, mut user) = (
            std::mem::zeroed(),
            std::mem::zeroed(),
            std::mem::zeroed(),
            std::mem::zeroed(),
        );
        let identity_matches = GetProcessTimes(h, &mut created, &mut exit, &mut kernel, &mut user)
            != 0
            && (((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64)
                == expected_start;
        let killed = identity_matches
            && handle_image_name(h).is_some_and(|n| accept(&n))
            && TerminateProcess(h, 0) != 0;
        if killed {
            let _ = WaitForSingleObject(h, 2000);
        }
        CloseHandle(h);
        killed
    }
}

#[cfg(not(windows))]
fn is_footnote_pid(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    if !footnote_core::jobs::process_is_alive(pid) {
        return false;
    }
    #[cfg(not(target_os = "linux"))]
    if !std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return false;
    }
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|s| s.trim().starts_with("footnote"))
        .unwrap_or_else(|_| {
            std::process::Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "comm="])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .is_some_and(|s| s.trim().contains("footnote"))
        })
}

#[cfg(target_os = "linux")]
fn stop_footnote_pid(pid: u32, expected_start: u64) -> bool {
    if !stop_linux_pid_if(pid, expected_start, is_footnote_pid) {
        return false;
    }
    true
}

#[cfg(target_os = "linux")]
fn stop_linux_pid_if(pid: u32, expected_start: u64, accept: impl FnOnce(u32) -> bool) -> bool {
    use std::os::fd::{AsRawFd, FromRawFd};
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: pidfd_open only observes a positive PID; the descriptor pins that process object.
    let raw_fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    let Ok(fd) = i32::try_from(raw_fd) else {
        return false;
    };
    if fd < 0 {
        return false;
    }
    // SAFETY: pidfd_open returned a new owned descriptor.
    let pidfd = unsafe { std::fs::File::from_raw_fd(fd) };
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    if !footnote_core::jobs::process_identity_matches(pid, expected_start) || !accept(pid) {
        return false;
    }
    // SAFETY: pidfd pins the validated process, so PID reuse cannot redirect this signal.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        ) == 0
    };
    if sent {
        let mut pollfd = libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll reads this initialized descriptor record and waits at most two seconds.
        let _ = unsafe { libc::poll(&mut pollfd, 1, 2000) };
    }
    sent
}

#[cfg(all(unix, not(target_os = "linux")))]
fn stop_footnote_pid(_pid: u32, _expected_start: u64) -> bool {
    // No stable process identity or pidfd is available here; restart fails closed.
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn sha256_hex(bytes: &[u8]) -> String {
        footnote_core::hash(bytes)
    }

    #[test]
    fn restart_targets_require_a_matching_process_identity() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let pid = std::process::id();
        let start = footnote_core::jobs::current_process_start();
        std::fs::create_dir(state.join("jobs")).unwrap();
        let now = 1_800_000_000_000_u64;
        let record = |id: &str, process_start: Option<u64>| {
            let mut value = json!({
                "id": id, "kind": "docs.embed", "label": "db", "unit": "files",
                "pid": pid, "state": "running", "done": 0, "total": null,
                "started": now, "updated": now
            });
            if let Some(start) = process_start {
                value["process_start"] = json!(start);
            }
            std::fs::write(
                state.join("jobs").join(format!("{id}.json")),
                value.to_string(),
            )
            .unwrap();
        };
        record("legacy", None);
        record("stale", start.map(|s| s.wrapping_add(1)));
        record("current", start);

        let targets = worker_pids(state);
        assert_eq!(
            targets.len(),
            3,
            "legacy and stale running records stay visible"
        );
        assert!(targets.iter().any(|(kind, target, recorded)| {
            kind == "docs.embed" && *target == pid && *recorded == start
        }));
        assert!(
            targets
                .iter()
                .any(|(_, target, recorded)| *target == pid && recorded.is_none())
        );
        assert!(targets.iter().any(|(_, target, recorded)| {
            *target == pid && recorded == &start.map(|value| value.wrapping_add(1))
        }));
        let listed = footnote_core::jobs::list(state).unwrap();
        assert!(
            listed["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|job| { job["id"] == "legacy" && job["state"] == "running" })
        );

        std::fs::write(state.join("daemon.pid"), pid.to_string()).unwrap();
        assert!(
            daemon_candidate(state).is_some_and(|(target, start)| target == pid && start.is_none()),
            "legacy PID-only daemon state remains readable"
        );
        if let Some(start) = start {
            std::fs::write(
                state.join("daemon.identity"),
                json!({"pid": pid, "process_start": start}).to_string(),
            )
            .unwrap();
            assert_eq!(daemon_candidate(state), Some((pid, Some(start))));
            std::fs::write(
                state.join("daemon.identity"),
                json!({"pid": pid.wrapping_add(1), "process_start": start}).to_string(),
            )
            .unwrap();
            assert_eq!(
                daemon_candidate(state),
                Some((pid, None)),
                "an identity never authorizes a different PID"
            );
        }
    }

    #[test]
    fn daemon_identity_reads_are_bounded_and_reject_links() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let identity = state.join("daemon.identity");
        std::fs::write(&identity, vec![b'x'; MAX_IDENTITY_BYTES as usize + 1]).unwrap();
        assert!(read_bounded(&identity).is_none());
        std::fs::remove_file(&identity).unwrap();
        let target = state.join("outside");
        std::fs::write(&target, b"1234").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &identity).unwrap();
        #[cfg(windows)]
        match std::os::windows::fs::symlink_file(&target, &identity) {
            Ok(()) => {}
            // Without Developer Mode or elevation Windows refuses file symlinks (1314): a junction is a link too.
            Err(e) if e.raw_os_error() == Some(1314) => {
                eprintln!("file symlink denied ({e}): checking a junction instead");
                let dir = state.join("outside-dir");
                std::fs::create_dir(&dir).unwrap();
                let linked = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&identity)
                    .arg(&dir)
                    .output()
                    .unwrap();
                assert!(linked.status.success(), "mklink /J failed: {linked:?}");
                // A junction names a directory, so also prove the link check itself refuses it.
                assert!(footnote_core::no_links(&identity).is_err());
            }
            Err(e) => panic!("create symlink: {e}"),
        }
        assert!(read_bounded(&identity).is_none());
    }

    #[test]
    fn restart_plan_fails_closed_for_live_legacy_or_mismatched_workers() {
        let workers = vec![
            ("docs.embed".to_string(), 101, None),
            ("hook.embed".to_string(), 102, Some(20)),
            ("docs.embed".to_string(), 103, Some(30)),
        ];
        let (targets, blocked) = restart_plan(
            &workers,
            &[(104, None)],
            |pid| matches!(pid, 101..=104),
            |pid, start| (pid == 102 && start == 20) || (pid == 103 && start == 31),
        );
        assert_eq!(targets, vec![(102, 20)]);
        assert!(
            blocked,
            "unverified live PIDs must block restart side effects"
        );

        let (_, blocked) = restart_plan(&workers, &[], |pid| pid == 101, |_, _| true);
        assert!(
            blocked,
            "a live PID-only worker is visible but cannot be stopped"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finished_footnote_worker_no_longer_blocks_a_restart() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let t = tempfile::tempdir().unwrap();
        let executable = t.path().join("footnote-test");
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &executable).unwrap();
        let mut child = Command::new(executable)
            .arg("--list")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let stat_path = format!("/proc/{pid}/stat");
        let is_exited = || {
            std::fs::read_to_string(&stat_path)
                .ok()
                .is_some_and(|stat| {
                    stat.rsplit_once(')')
                        .is_some_and(|(_, fields)| fields.starts_with(" Z "))
                })
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !is_exited() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            is_exited(),
            "expected the exited child to remain until wait"
        );
        assert!(!is_footnote_pid(pid));
        child.wait().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn process_image_name_ignores_an_exited_child_with_a_held_handle() {
        let mut child = spawn_sleeper();
        let pid = child.id();
        assert_eq!(process_image_name(pid).as_deref(), Some("ping.exe"));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(process_image_name(pid), None);
    }

    #[test]
    fn restart_refuses_a_pid_with_a_stale_start_identity() {
        let pid = std::process::id();
        let Some(start) = footnote_core::jobs::current_process_start() else {
            assert!(!stop_footnote_pid(pid, 1));
            return;
        };
        assert!(!stop_footnote_pid(pid, start.wrapping_add(1)));
        assert!(footnote_core::jobs::process_identity_matches(pid, start));
    }

    fn spawn_mock_release_server(
        routes: Vec<(String, u16, Vec<u8>)>,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let handle = std::thread::spawn(move || {
            // Serve requests until all expected calls complete or a short timeout.
            for _ in 0..10 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/__stop" {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    break;
                }
                let (status, body) = routes
                    .iter()
                    .find(|(p, _, _)| p == path)
                    .map(|(_, s, b)| (*s, b.as_slice()))
                    .unwrap_or((404, b"not found"));
                let reason = if status == 200 { "OK" } else { "Not Found" };
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        (base, handle)
    }

    fn stop_server(base: &str, handle: std::thread::JoinHandle<()>) {
        let _ = crate::models::agent().get(&format!("{base}/__stop")).call();
        let _ = handle.join();
    }

    #[test]
    fn missing_driver_refuses_and_downloads_nothing() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let err = enable_with(
            state,
            "http://127.0.0.1:1/never-called",
            "0.9.0",
            GpuReadiness {
                discrete_gpu: true,
                vulkan_driver: false,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("vulkan-1.dll") && err.contains("driver"),
            "{err}"
        );
        assert!(!footnote_search::device::gpu_module_path(state).exists());
        assert!(!state.join("library.json").exists());
    }

    #[test]
    fn download_verifies_sha256_places_module_and_toggles_off_cleanly() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let payload = b"fake-ggml-vulkan-module-bytes-for-test";
        let sum = sha256_hex(payload);
        let name = asset_name();
        let sha_name = format!("{name}.sha256");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let release_json = json!({
            "tag_name": concat!("v", env!("CARGO_PKG_VERSION")),
            "assets": {"links": [
                {"name": name, "direct_asset_url": format!("{base}/dll")},
                {"name": sha_name, "direct_asset_url": format!("{base}/sha")},
                {"name": format!("{name}.sig"), "direct_asset_url": format!("{base}/sig")},
            ]}
        })
        .to_string()
        .into_bytes();
        let sha_body = format!("{sum}  {name}\n").into_bytes();
        let (pkcs8, public) = crate::signing::testkit::keypair();
        let sig_body =
            crate::signing::sign_detached(&pkcs8, &name, env!("CARGO_PKG_VERSION"), &sum)
                .unwrap()
                .into_bytes();
        let dll_body = payload.to_vec();
        let srv = std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/__stop" {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    break;
                }
                let body: &[u8] = match path {
                    "/release" => &release_json,
                    "/sha" => &sha_body,
                    "/sig" => &sig_body,
                    "/dll" => &dll_body,
                    _ => b"",
                };
                let status = if body.is_empty() {
                    "404 Not Found"
                } else {
                    "200 OK"
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
            }
        });

        let enable = || {
            enable_with_keys(
                state,
                &format!("{base}/release"),
                env!("CARGO_PKG_VERSION"),
                GpuReadiness {
                    discrete_gpu: true,
                    vulkan_driver: true,
                },
                &[&public],
                &[],
            )
        };
        let out = enable().unwrap();
        assert_eq!(out["enabled"], true);
        assert_eq!(out["sha256"], sum);
        assert_eq!(out["cached"], false);
        assert_eq!(
            out["signature_key_id"],
            crate::signing::testkit::id_of(&public)
        );
        let mod_path = footnote_search::device::gpu_module_path(state);
        assert!(mod_path.is_file());
        assert_eq!(std::fs::read(&mod_path).unwrap(), payload);
        assert!(!mod_path.with_extension("dll.part").exists());
        // The verified hash is recorded beside the module, and the engine accepts the module against it (#482).
        let sidecar = footnote_search::device::gpu_module_hash_path(&mod_path);
        assert_eq!(
            footnote_search::device::recorded_gpu_module_hash(&mod_path).as_deref(),
            Some(sum.as_str())
        );
        assert!(!sidecar.with_extension("sha256.part").exists());
        assert!(footnote_search::device::gpu_backend_in(state).is_some());
        // The plugin manager recorded the install (#388).
        let receipt = crate::plugins::read_receipt(state, crate::plugins::GPU_VULKAN)
            .unwrap()
            .unwrap();
        assert_eq!(
            (receipt.version.as_str(), receipt.sha256.as_str()),
            (env!("CARGO_PKG_VERSION"), sum.as_str())
        );

        // Job was recorded as done.
        let jobs = footnote_core::jobs::list(state).unwrap();
        assert!(
            jobs["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["kind"] == "gpu.download" && j["state"] == "done")
        );

        // Second call reuses the verified module without re-downloading, and records a hash an older install lacks.
        std::fs::remove_file(&sidecar).unwrap();
        assert!(footnote_search::device::gpu_backend_in(state).is_none());
        let cached = enable().unwrap();
        assert_eq!(cached["signature_key_id"], out["signature_key_id"]);
        assert_eq!(cached["cached"], true);
        assert_eq!(
            footnote_search::device::recorded_gpu_module_hash(&mod_path).as_deref(),
            Some(sum.as_str())
        );

        stop_server(&base, srv);

        // Toggle off disables setting and removes the module.
        let off = disable(state).unwrap();
        assert_eq!(off["enabled"], false);
        assert_eq!(off["removed"], true);
        assert!(!mod_path.exists());
        assert!(!sidecar.exists());
        assert!(!mod_path.parent().unwrap().exists());
        assert!(footnote_search::device::gpu_disabled_in(state));
        assert!(
            crate::plugins::read_receipt(state, crate::plugins::GPU_VULKAN)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn sha256_mismatch_cleans_up_temp_file_and_fails() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let name = asset_name();
        let sha_name = format!("{name}.sha256");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let release_json = json!({
            "tag_name": "v0.9.0",
            "assets": {"links": [
                {"name": name, "direct_asset_url": format!("{base}/dll")},
                {"name": sha_name, "direct_asset_url": format!("{base}/sha")},
                {"name": format!("{name}.sig"), "direct_asset_url": format!("{base}/sig")},
            ]}
        })
        .to_string()
        .into_bytes();
        let bad_sum = "0".repeat(64);
        let sha_body = format!("{bad_sum}  {name}\n").into_bytes();
        let (pkcs8, public) = crate::signing::testkit::keypair();
        let sig_body = crate::signing::sign_detached(&pkcs8, &name, "0.9.0", &bad_sum)
            .unwrap()
            .into_bytes();
        let dll_body = b"tampered-bytes".to_vec();
        let srv = std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/__stop" {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
                    break;
                }
                let body: &[u8] = match path {
                    "/release" => &release_json,
                    "/sha" => &sha_body,
                    "/sig" => &sig_body,
                    "/dll" => &dll_body,
                    _ => b"",
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(body);
            }
        });

        let err = enable_with_keys(
            state,
            &format!("{base}/release"),
            "0.9.0",
            GpuReadiness {
                discrete_gpu: true,
                vulkan_driver: true,
            },
            &[&public],
            &[],
        )
        .unwrap_err()
        .to_string();
        stop_server(&base, srv);

        assert!(err.contains("SHA-256"), "{err}");
        let mod_path = footnote_search::device::gpu_module_path(state);
        assert!(!mod_path.exists());
        let part = mod_path.parent().unwrap().join(format!("{name}.part"));
        assert!(!part.exists(), "temp file must be deleted on mismatch");
        assert!(!footnote_search::device::gpu_module_hash_path(&mod_path).exists());
        assert!(!state.join("library.json").exists());
        let jobs = footnote_core::jobs::list(state).unwrap();
        assert!(
            jobs["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["kind"] == "gpu.download" && j["state"] == "failed")
        );
    }

    #[test]
    fn missing_release_asset_fails_gracefully() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let release_json = json!({"tag_name": "v0.9.0", "assets": {"links": []}})
            .to_string()
            .into_bytes();
        let (base, srv) = spawn_mock_release_server(vec![("/release".into(), 200, release_json)]);
        let err = enable_with(
            state,
            &format!("{base}/release"),
            "0.9.0",
            GpuReadiness {
                discrete_gpu: true,
                vulkan_driver: true,
            },
        )
        .unwrap_err()
        .to_string();
        stop_server(&base, srv);
        assert!(err.contains("does not publish"), "{err}");
        assert!(!footnote_search::device::gpu_module_path(state).exists());
    }

    /// A release of the GPU add-on at 0.9.0 serving `dll` with a matching `.sha256` and the given `.sig`; asset links point
    /// at `link_base`, or at the server itself.
    fn gpu_release(
        dll: &[u8],
        sig: Option<String>,
        link_base: Option<&str>,
    ) -> crate::signing::testkit::Server {
        let name = asset_name();
        let sum = sha256_hex(dll);
        let dll = dll.to_vec();
        crate::signing::testkit::Server::start(move |own: &str| {
            let base = link_base.unwrap_or(own);
            let mut links = vec![
                json!({"name": name, "direct_asset_url": format!("{base}/dll")}),
                json!({"name": format!("{name}.sha256"), "direct_asset_url": format!("{base}/sha")}),
            ];
            if sig.is_some() {
                links.push(json!({"name": format!("{name}.sig"), "direct_asset_url": format!("{base}/sig")}));
            }
            let rel = json!({"tag_name": "v0.9.0", "assets": {"links": links}});
            vec![
                ("/release".to_string(), rel.to_string().into_bytes()),
                ("/sha".to_string(), format!("{sum}  {name}\n").into_bytes()),
                ("/sig".to_string(), sig.unwrap_or_default().into_bytes()),
                ("/dll".to_string(), dll),
            ]
        })
    }

    /// Nothing placed, nothing half-written, no recorded hash, and `embed_gpu` never set.
    fn untouched(state: &Path) -> bool {
        let module = footnote_search::device::gpu_module_path(state);
        let part = module
            .parent()
            .unwrap()
            .join(format!("{}.part", asset_name()));
        !module.exists()
            && !part.exists()
            && !footnote_search::device::gpu_module_hash_path(&module).exists()
            && !state.join("library.json").exists()
    }

    fn enable_test(
        state: &Path,
        server: &crate::signing::testkit::Server,
        public: &str,
        revoked: &[&str],
    ) -> Result<Value> {
        enable_with_keys(
            state,
            &format!("{}/release", server.base),
            "0.9.0",
            GpuReadiness {
                discrete_gpu: true,
                vulkan_driver: true,
            },
            &[public],
            revoked,
        )
    }

    #[test]
    fn a_tampered_module_with_a_matching_checksum_is_refused() {
        use crate::signing::sign_detached;
        let (pkcs8, public) = crate::signing::testkit::keypair();
        let (other, _) = crate::signing::testkit::keypair();
        let genuine = b"genuine ggml-vulkan bytes";
        let tampered = b"tampered ggml-vulkan bytes";
        let name = asset_name();
        let sig = |key: &[u8], bytes: &[u8], asset: &str, version: &str| {
            Some(sign_detached(key, asset, version, &sha256_hex(bytes)).unwrap())
        };
        let cases = [
            ("no signature", None),
            (
                "signature of the genuine file",
                sig(&pkcs8, genuine, &name, "0.9.0"),
            ),
            ("unpinned key", sig(&other, tampered, &name, "0.9.0")),
            ("other version", sig(&pkcs8, tampered, &name, "0.8.0")),
            (
                "other file",
                sig(&pkcs8, tampered, "Footnote-Setup-0.9.0-x64.exe", "0.9.0"),
            ),
        ];
        for (case, sig) in cases {
            let t = tempfile::tempdir().unwrap();
            let server = gpu_release(tampered, sig, None);
            let err = enable_test(t.path(), &server, &public, &[]).unwrap_err();
            assert!(format!("{err:#}").contains("signature"), "{case}: {err:#}");
            assert!(untouched(t.path()), "{case}: something was kept");
            assert!(
                !server.hits().contains(&"/dll".to_string()),
                "{case}: the module was downloaded"
            );
        }
        // A revoked key is refused too.
        let t = tempfile::tempdir().unwrap();
        let server = gpu_release(genuine, sig(&pkcs8, genuine, &name, "0.9.0"), None);
        let kid = crate::signing::testkit::id_of(&public);
        let err = enable_test(t.path(), &server, &public, &[&kid]).unwrap_err();
        assert!(format!("{err:#}").contains("revoked"), "{err:#}");
        assert!(untouched(t.path()));
    }

    #[test]
    fn a_cached_module_that_no_longer_matches_is_not_trusted() {
        let (pkcs8, public) = crate::signing::testkit::keypair();
        let genuine = b"genuine ggml-vulkan bytes";
        let t = tempfile::tempdir().unwrap();
        let module = footnote_search::device::gpu_module_path(t.path());
        std::fs::create_dir_all(module.parent().unwrap()).unwrap();
        std::fs::write(&module, b"swapped on disk").unwrap();
        let sig =
            crate::signing::sign_detached(&pkcs8, &asset_name(), "0.9.0", &sha256_hex(genuine))
                .unwrap();
        let server = gpu_release(genuine, Some(sig), None);
        let out = enable_test(t.path(), &server, &public, &[]).unwrap();
        assert_eq!(out["cached"], false);
        assert_eq!(std::fs::read(&module).unwrap(), genuine);
    }

    #[test]
    fn non_https_addresses_are_refused_before_any_request() {
        let t = tempfile::tempdir().unwrap();
        for bad in ["http://example.com/release", "file:///C:/release.json"] {
            let err = enable_with_keys(
                t.path(),
                bad,
                "0.9.0",
                GpuReadiness {
                    discrete_gpu: true,
                    vulkan_driver: true,
                },
                &[],
                &[],
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains("HTTPS"), "{err:#}");
        }
        let (pkcs8, public) = crate::signing::testkit::keypair();
        let genuine = b"genuine ggml-vulkan bytes";
        let sig =
            crate::signing::sign_detached(&pkcs8, &asset_name(), "0.9.0", &sha256_hex(genuine))
                .unwrap();
        for base in ["http://example.com", "file:///C:"] {
            let server = gpu_release(genuine, Some(sig.clone()), Some(base));
            let err = enable_test(t.path(), &server, &public, &[]).unwrap_err();
            assert!(format!("{err:#}").contains("HTTPS"), "{err:#}");
            assert_eq!(server.hits(), vec!["/release".to_string()]);
        }
        assert!(untouched(t.path()));
    }

    #[test]
    fn change_lock_rejects_concurrent_acquisition_while_held() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let guard = lock_change(state).unwrap();
        let err = lock_change(state).unwrap_err().to_string();
        assert!(
            err.contains("another GPU add-on change is in progress"),
            "{err}"
        );
        drop(guard);
    }

    #[test]
    fn change_lock_drop_releases_lock_for_reacquisition() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let first = lock_change(state).unwrap();
        drop(first);
        let second = lock_change(state).expect("lock should be acquirable after drop");
        drop(second);
    }

    #[test]
    fn change_lock_drop_unlocks_while_cloned_handle_stays_open() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let guard = lock_change(state).unwrap();
        let cloned = guard.0.try_clone().unwrap();
        drop(guard);
        let second = lock_change(state).expect(
            "explicit unlock on Drop must release lock even while a cloned handle stays open",
        );
        drop(second);
        drop(cloned);
    }

    fn spawn_sleeper() -> std::process::Child {
        #[cfg(windows)]
        let mut c = std::process::Command::new("ping");
        #[cfg(windows)]
        c.args(["-n", "60", "127.0.0.1"]);
        #[cfg(not(windows))]
        let mut c = std::process::Command::new("sleep");
        #[cfg(not(windows))]
        c.arg("60");
        c.stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleeper")
    }

    #[test]
    fn workers_running_detects_co_running_daemon_after_published_daemon_exits() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let mut first = spawn_sleeper();
        let mut second = spawn_sleeper();
        let pid1 = first.id();
        let start1 = footnote_core::jobs::process_start_identity(pid1);
        let pid2 = second.id();
        let start2 = footnote_core::jobs::process_start_identity(pid2);

        crate::daemon::write_startup_record_for(state, "footnote-first", pid1, start1).unwrap();
        crate::daemon::write_startup_record_for(state, "footnote-second", pid2, start2).unwrap();
        assert_eq!(
            std::fs::read_to_string(state.join("daemon.pid")).unwrap(),
            pid1.to_string(),
            "first daemon stays published in daemon.pid"
        );

        // Published daemon exits cleanly and removes `daemon.pid` / `daemon.identity` / `daemon.endpoint`.
        crate::daemon::remove_startup_record_for(state, pid1, start1).unwrap();
        let _ = first.kill();
        let _ = first.wait();
        assert!(!state.join("daemon.pid").exists());
        assert!(!state.join("daemon.identity").exists());
        assert!(!state.join("daemon.endpoint").exists());

        // `workers_running` still detects the second live daemon via its per-instance record.
        let is_test_daemon = |pid: u32| pid == pid1 || pid == pid2;
        assert!(
            workers_running_with(
                state,
                is_test_daemon,
                footnote_core::jobs::process_identity_matches,
            ),
            "second live co-running daemon must still be detected after daemon.pid removal"
        );
        assert_eq!(daemon_candidates(state), vec![(pid2, start2)]);
        // Non-footnote binaries (`ping.exe`/`sleep`) are still rejected by `is_footnote_pid`.
        assert!(!workers_running(state));

        // Once the second daemon dies (even without clean shutdown), detection clears and cleans stale files.
        let _ = second.kill();
        let _ = second.wait();
        assert!(
            !workers_running_with(
                state,
                is_test_daemon,
                footnote_core::jobs::process_identity_matches,
            ),
            "dead second daemon must not report as running"
        );
        let remaining_json: Vec<_> = std::fs::read_dir(state.join("daemons"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
            .collect();
        assert!(
            remaining_json.is_empty(),
            "stale daemon instance files should be cleaned up: {remaining_json:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn handle_image_name_reads_the_held_handle() {
        let me = std::env::current_exe().unwrap();
        let want = me
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase();
        // SAFETY: The current-process pseudo-handle is a valid handle with query rights.
        let h = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
        assert_eq!(handle_image_name(h).as_deref(), Some(want.as_str()));
    }

    #[cfg(windows)]
    #[test]
    fn stop_refuses_a_non_footnote_process_and_leaves_it_running() {
        let mut child = spawn_sleeper();
        let start = footnote_core::jobs::process_start_identity(child.id()).unwrap();
        assert!(!stop_footnote_pid(child.id(), start));
        assert!(!stop_pid_if(child.id(), start, |name| name == "footnote.exe"));
        assert!(child.try_wait().unwrap().is_none(), "child must survive");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(windows)]
    #[test]
    fn stop_terminates_only_after_the_held_handle_passes_the_check() {
        let mut child = spawn_sleeper();
        let start = footnote_core::jobs::process_start_identity(child.id()).unwrap();
        let mut seen = None;
        assert!(stop_pid_if(child.id(), start, |name| {
            seen = Some(name.to_string());
            name == "ping.exe"
        }));
        assert_eq!(seen.as_deref(), Some("ping.exe"));
        assert!(child.try_wait().unwrap().is_some(), "child must be gone");
    }

    #[test]
    fn disable_and_remove_succeed_under_embed_gpu_false_policy() {
        const CHILD: &str = "FOOTNOTE_GPU_TEST_DISABLE_POLICY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let t = tempfile::tempdir().unwrap();
            let state = t.path().join("state");
            let policy = t.path().join("policy.json");
            let mod_path = footnote_search::device::gpu_module_path(&state);
            std::fs::create_dir_all(mod_path.parent().unwrap()).unwrap();
            std::fs::write(&mod_path, b"fake-vulkan").unwrap();
            let sum = sha256_hex(b"fake-vulkan");
            std::fs::write(
                footnote_search::device::gpu_module_hash_path(&mod_path),
                format!("{sum}\n"),
            )
            .unwrap();
            let receipt_path = footnote_search::device::gpu_plugin_receipt_path(&state);
            std::fs::create_dir_all(receipt_path.parent().unwrap()).unwrap();
            std::fs::write(
                &receipt_path,
                json!({
                    "id": crate::plugins::GPU_VULKAN,
                    "name": "Vulkan GPU acceleration",
                    "platform": crate::plugins::current_platform(),
                    "version": env!("CARGO_PKG_VERSION"),
                    "abi_version": crate::plugins::ABI_VERSION,
                    "sha256": sum,
                    "size_bytes": 11,
                    "source": "test",
                    "path": mod_path,
                    "installed_at": 1,
                    "verified_at": 1,
                    "signature_key_id": null
                })
                .to_string(),
            )
            .unwrap();

            // Policy locks embed_gpu = false: disable and plugins remove must still succeed.
            std::fs::write(
                &policy,
                r#"{"options": {"library.embed_gpu": {"value": false, "reason": "managed"}}}"#,
            )
            .unwrap();
            // SAFETY: child process runs this single test with no concurrent env readers.
            unsafe { std::env::set_var("FOOTNOTE_POLICY_FILE", &policy) };
            let out = disable(&state).unwrap_or_else(|e| {
                panic!("disable must succeed when policy sets embed_gpu=false: {e:#}")
            });
            assert_eq!(out["enabled"], json!(false));
            assert_eq!(out["removed"], json!(true));
            assert!(!mod_path.exists());
            assert!(!receipt_path.exists());

            // Re-create module + receipt and test `plugins::remove(..., GPU_VULKAN)` too.
            std::fs::create_dir_all(mod_path.parent().unwrap()).unwrap();
            std::fs::write(&mod_path, b"fake-vulkan").unwrap();
            std::fs::create_dir_all(receipt_path.parent().unwrap()).unwrap();
            std::fs::write(&receipt_path, "{}").unwrap();
            let rem = crate::plugins::remove(&state, crate::plugins::GPU_VULKAN)
                .expect("plugins remove must succeed when policy sets embed_gpu=false");
            assert_eq!(rem["removed"], json!(true));
            assert!(!mod_path.exists());

            // Policy locking embed_gpu = true must still refuse disable.
            std::fs::write(
                &policy,
                r#"{"options": {"library.embed_gpu": {"value": true, "reason": "required"}}}"#,
            )
            .unwrap();
            assert!(disable(&state).is_err());
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "gpu::tests::disable_and_remove_succeed_under_embed_gpu_false_policy",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn restart_workers_preserves_gpu_addon_under_transient_cpu_env() {
        const CHILD: &str = "FOOTNOTE_GPU_TEST_TRANSIENT_CPU_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let t = tempfile::tempdir().unwrap();
            let state = t.path().join("state");
            std::fs::create_dir_all(&state).unwrap();
            footnote_core::config::set_value(&state, "library", "embed_gpu", json!(true)).unwrap();
            let mod_path = footnote_search::device::gpu_module_path(&state);
            std::fs::create_dir_all(mod_path.parent().unwrap()).unwrap();
            std::fs::write(&mod_path, b"fake-vulkan").unwrap();
            let receipt_path = footnote_search::device::gpu_plugin_receipt_path(&state);
            std::fs::create_dir_all(receipt_path.parent().unwrap()).unwrap();
            std::fs::write(&receipt_path, "{}").unwrap();

            let out = restart_workers(&state).unwrap();
            assert_eq!(out["removed_pending_addon"], json!(false), "{out}");
            assert!(
                mod_path.is_file(),
                "ggml-vulkan must not be deleted under transient FOOTNOTE_EMBED_DEVICE=cpu"
            );
            assert!(receipt_path.is_file());
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "gpu::tests::restart_workers_preserves_gpu_addon_under_transient_cpu_env",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("FOOTNOTE_EMBED_DEVICE", "cpu")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
