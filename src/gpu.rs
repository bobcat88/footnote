//! Opt-in GPU embedding add-on (`ggml-vulkan.dll`, #677): readiness check, verified download from the matching GitLab
//! release, clean removal on toggle-off, and clean restart of background Footnote workers.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::path::Path;

const RELEASE_TAG_BASE: &str = "https://gitlab.com/api/v4/projects/johanproust%2Ffootnote/releases";

pub fn asset_name() -> String {
    format!(
        "{}ggml-vulkan{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

/// Record the module's verified SHA-256 beside it (`<module>.sha256`, #482); the engine refuses to load a module without it.
/// Written to a private temp file and renamed over the old sidecar, so a reader sees the old hash or the new one.
fn record_module_hash(module: &Path, sha256: &str) -> Result<()> {
    use std::io::Write as _;
    let sidecar = footnote_search::device::gpu_module_hash_path(module);
    let tmp = sidecar.with_extension("sha256.part");
    footnote_core::no_links(&sidecar)?;
    let _ = std::fs::remove_file(&tmp);
    let res = (|| -> Result<()> {
        let mut f = footnote_core::state::create_private_file_new(&tmp)?;
        f.write_all(format!("{sha256}\n").as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &sidecar)
            .with_context(|| format!("could not record {}", sidecar.display()))
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Remove the module's recorded hash and any half-written copy of it.
fn remove_module_hash(module: &Path) {
    let sidecar = footnote_search::device::gpu_module_hash_path(module);
    let _ = std::fs::remove_file(sidecar.with_extension("sha256.part"));
    let _ = std::fs::remove_file(sidecar);
}

fn release_url(version: &str) -> String {
    #[cfg(debug_assertions)]
    if let Some(override_url) = std::env::var("FOOTNOTE_GPU_RELEASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        return override_url;
    }
    format!("{RELEASE_TAG_BASE}/v{version}")
}

fn get_text(url: &str) -> Result<String> {
    ensure!(
        crate::signing::valid_download_url(url),
        "refused to read {url}: the GPU add-on comes over HTTPS only"
    );
    let mut r = crate::models::agent()
        .get(url)
        .header("User-Agent", "footnote-gpu")
        .call()
        .with_context(|| format!("read {url}"))?;
    Ok(r.body_mut().read_to_string()?)
}

fn check_policy() -> Result<()> {
    if let Some(forced) = footnote_core::config::policy()?.get("library.embed_gpu") {
        let reason = forced["reason"].as_str().unwrap_or("no reason given");
        bail!("library.embed_gpu is set by your company policy: {reason}");
    }
    Ok(())
}

#[derive(Debug)]
struct ChangeLock(std::fs::File);

impl Drop for ChangeLock {
    fn drop(&mut self) {
        // Explicitly unlock before closing so Linux `flock(2)` releases the shared open file
        // description immediately even if a concurrently forked child still holds a duplicated fd.
        let _ = self.0.unlock();
    }
}

fn lock_change(state: &Path) -> Result<ChangeLock> {
    crate::state::ensure_private_dir(state)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join("gpu-change.lock"))?;
    lock.try_lock()
        .context("another GPU add-on change is in progress")?;
    Ok(ChangeLock(lock))
}

/// Enable GPU bulk embedding: check discrete GPU + Vulkan driver readiness, download `ggml-vulkan.dll` with its `.sha256`
/// and `.sig` from the matching release, verify the checksum and the signature by a pinned release key (#560) before atomic
/// placement, and persist `library.embed_gpu = true`.
pub fn enable(state: &Path) -> Result<Value> {
    let hw = crate::hardware::detect();
    let discrete = hw["discrete_gpu"].is_string();
    let vulkan_driver = hw["vulkan_driver"].as_bool().unwrap_or(false);
    let version = env!("CARGO_PKG_VERSION");
    enable_with(
        state,
        &release_url(version),
        version,
        discrete,
        vulkan_driver,
    )
}

pub fn enable_with(
    state: &Path,
    release_api_url: &str,
    version: &str,
    discrete_gpu: bool,
    vulkan_driver: bool,
) -> Result<Value> {
    let keys = crate::signing::runtime_pinned_keys();
    let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    enable_with_keys(
        state,
        release_api_url,
        version,
        discrete_gpu,
        vulkan_driver,
        &key_refs,
        crate::signing::REVOKED_RELEASE_KEY_IDS,
    )
}

fn enable_with_keys(
    state: &Path,
    release_api_url: &str,
    version: &str,
    discrete_gpu: bool,
    vulkan_driver: bool,
    pinned_keys: &[&str],
    revoked_ids: &[&str],
) -> Result<Value> {
    use crate::signing::{fetch_small_text, valid_download_url, verify_detached};
    check_policy()?;
    ensure!(discrete_gpu, "no discrete GPU detected on this machine");
    ensure!(
        vulkan_driver,
        "no Vulkan driver (vulkan-1.dll) found; install your GPU vendor's graphics driver (no Vulkan SDK needed)"
    );

    let _lock = lock_change(state)?;
    let release_raw = get_text(release_api_url).with_context(|| {
        format!(
            "could not read release v{version} on GitLab (the release or its GPU add-on may not be published yet)"
        )
    })?;
    let release: Value =
        serde_json::from_str(&release_raw).context("GitLab release metadata is not valid JSON")?;
    let assets = crate::update::asset_links(&release)
        .with_context(|| format!("release v{version} has no published assets yet"))?;

    let dll_name = asset_name();
    let sha_name = format!("{dll_name}.sha256");
    let sig_name = format!("{dll_name}.sig");
    let find_asset = |wanted: &str| -> Option<&Value> {
        assets.iter().find(|a| a["name"].as_str() == Some(wanted))
    };
    let dll_asset = find_asset(&dll_name)
        .with_context(|| format!("release v{version} does not publish {dll_name} yet"))?;
    let sha_asset = find_asset(&sha_name)
        .with_context(|| format!("release v{version} publishes no checksum ({sha_name})"))?;
    let sig_asset = find_asset(&sig_name)
        .with_context(|| format!("release v{version} publishes no signature ({sig_name})"))?;

    let dll_url = crate::update::asset_url(dll_asset).context("GPU add-on download URL missing")?;
    let sha_url = crate::update::asset_url(sha_asset).context("GPU add-on checksum URL missing")?;
    let sig_url =
        crate::update::asset_url(sig_asset).context("GPU add-on signature URL missing")?;
    ensure!(
        [dll_url, sha_url, sig_url]
            .into_iter()
            .all(valid_download_url),
        "unexpected GPU add-on download URL scheme: the GPU add-on comes over HTTPS only"
    );

    let expected = fetch_small_text(sha_url, "footnote-gpu")?
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    ensure!(
        expected.len() == 64 && expected.chars().all(|c| c.is_ascii_hexdigit()),
        "unreadable SHA-256 checksum for {dll_name}"
    );
    let sig_text = fetch_small_text(sig_url, "footnote-gpu")?;
    // Refuse a release whose signature does not cover this checksum before downloading anything.
    verify_detached(
        &sig_text,
        &dll_name,
        version,
        &expected,
        pinned_keys,
        revoked_ids,
    )
    .with_context(|| format!("the signature of {dll_name} is not valid; nothing was downloaded"))?;
    let verify =
        |got: &str| verify_detached(&sig_text, &dll_name, version, got, pinned_keys, revoked_ids);

    let to = footnote_search::device::gpu_module_path(state);
    let dir = to.parent().context("GPU module directory")?;
    crate::state::ensure_private_dir(dir)?;

    if to.is_file() {
        let got = crate::models::sha256_file(&to)?;
        if got == expected
            && let Ok(verified) = verify(&got)
        {
            record_module_hash(&to, &got)?;
            footnote_core::config::set_value(state, "library", "embed_gpu", json!(true))?;
            return Ok(json!({
                "enabled": true,
                "path": to,
                "version": version,
                "sha256": got,
                "cached": true,
                "signature_key_id": verified.key_id,
            }));
        }
    }

    let part = dir.join(format!("{dll_name}.part"));
    let _ = std::fs::remove_file(&part);
    let mut job = footnote_core::jobs::Job::start(state, "gpu.download", &dll_name, "bytes")?;
    let max_bytes = dll_asset["size"]
        .as_u64()
        .filter(|&s| s > 0)
        .map(|s| s.saturating_add(s / 10 + 1024 * 1024))
        .unwrap_or(512 * 1024 * 1024);
    let res: Result<(String, crate::signing::VerifiedSignature)> = (|| {
        crate::models::download(dll_url, &part, max_bytes, &mut job)?;
        let got = crate::models::sha256_file(&part)?;
        if got != expected {
            bail!(
                "the GPU add-on's SHA-256 ({got}) does not match the release checksum ({expected}); nothing was kept"
            );
        }
        let verified = verify(&got).with_context(|| {
            format!("the signature of {dll_name} is not valid; nothing was kept")
        })?;
        std::fs::rename(&part, &to).with_context(|| {
            format!(
                "could not place {} (stop any running embedding worker and try again)",
                to.display()
            )
        })?;
        record_module_hash(&to, &got)?;
        Ok((got, verified))
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    job.finish(&res);
    let (got, verified) = res?;
    footnote_core::config::set_value(state, "library", "embed_gpu", json!(true))?;
    Ok(json!({
        "enabled": true,
        "path": to,
        "version": version,
        "sha256": got,
        "cached": false,
        "signature_key_id": verified.key_id,
    }))
}

/// Disable GPU bulk embedding: persist `library.embed_gpu = false` and remove `<state>/gpu/ggml-vulkan.dll` when unlocked.
pub fn disable(state: &Path) -> Result<Value> {
    check_policy()?;
    let _lock = lock_change(state)?;
    footnote_core::config::set_value(state, "library", "embed_gpu", json!(false))?;
    let to = footnote_search::device::gpu_module_path(state);
    let active_worker = workers_running(state);
    if !active_worker && let Some(dir) = to.parent() {
        let _ = std::fs::remove_file(dir.join(format!("{}.part", asset_name())));
    }
    let removed = if active_worker {
        false
    } else if to.exists() {
        match std::fs::remove_file(&to) {
            Ok(()) => {
                remove_module_hash(&to);
                if let Some(dir) = to.parent() {
                    let _ = std::fs::remove_dir(dir);
                }
                true
            }
            Err(_) => false,
        }
    } else {
        remove_module_hash(&to);
        true
    };
    Ok(json!({
        "enabled": false,
        "removed": removed,
        "restart_required": !removed,
        "live_worker_blocks_removal": active_worker,
    }))
}

/// Whether a Footnote resident daemon or background worker (`docs.embed`, `hook.embed`, `memory.clean`) is running in `state`.
pub fn workers_running(state: &Path) -> bool {
    if daemon_candidate(state).is_some_and(|(pid, _)| is_footnote_pid(pid)) {
        return true;
    }
    worker_pids(state)
        .into_iter()
        .any(|(_, pid, _)| is_footnote_pid(pid))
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
    daemon: Option<(u32, Option<u64>)>,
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
    if let Some((pid, start)) = daemon.filter(|(pid, _)| is_live(*pid)) {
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
    let _lock = lock_change(state)?;
    let workers = worker_pids(state);
    #[cfg(feature = "library")]
    let was_docs_embedding = workers
        .iter()
        .any(|(k, pid, _)| k == "docs.embed" && is_footnote_pid(*pid));
    let daemon = daemon_candidate(state);
    let (targets, initially_blocked) = restart_plan(
        &workers,
        daemon,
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
    let mut removed_pending = false;
    if !blocked && footnote_search::device::gpu_disabled_in(state) {
        let to = footnote_search::device::gpu_module_path(state);
        if to.is_file() && std::fs::remove_file(&to).is_ok() {
            remove_module_hash(&to);
            removed_pending = true;
            if let Some(dir) = to.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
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
        std::os::windows::fs::symlink_file(&target, &identity).unwrap();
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
            Some((104, None)),
            |pid| matches!(pid, 101..=104),
            |pid, start| (pid == 102 && start == 20) || (pid == 103 && start == 31),
        );
        assert_eq!(targets, vec![(102, 20)]);
        assert!(
            blocked,
            "unverified live PIDs must block restart side effects"
        );

        let (_, blocked) = restart_plan(&workers, None, |pid| pid == 101, |_, _| true);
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
            true,
            false,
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
            "tag_name": "v0.9.0",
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
        let sig_body = crate::signing::sign_detached(&pkcs8, &name, "0.9.0", &sum)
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
                "0.9.0",
                true,
                true,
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
            true,
            true,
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
        let err = enable_with(state, &format!("{base}/release"), "0.9.0", true, true)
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
            true,
            true,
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
            let err = enable_with_keys(t.path(), bad, "0.9.0", true, true, &[], &[]).unwrap_err();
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

    #[cfg(windows)]
    fn spawn_sleeper() -> std::process::Child {
        std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn ping")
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
        // The current-process pseudo-handle is a valid handle with query rights.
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
}
