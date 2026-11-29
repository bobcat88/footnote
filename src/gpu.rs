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
    let mut r = crate::models::agent()
        .get(url)
        .header("User-Agent", "footnote-gpu")
        .call()
        .with_context(|| format!("read {url}"))?;
    Ok(r.body_mut().read_to_string()?)
}

fn valid_download_url(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    #[cfg(debug_assertions)]
    if url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:") {
        return true;
    }
    false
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

/// Enable GPU bulk embedding: check discrete GPU + Vulkan driver readiness, download `ggml-vulkan.dll` and its
/// `.sha256` from the matching release, verify SHA-256 before atomic placement, and persist `library.embed_gpu = true`.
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
    let find_asset = |wanted: &str| -> Option<&Value> {
        assets.iter().find(|a| a["name"].as_str() == Some(wanted))
    };
    let dll_asset = find_asset(&dll_name)
        .with_context(|| format!("release v{version} does not publish {dll_name} yet"))?;
    let sha_asset = find_asset(&sha_name)
        .with_context(|| format!("release v{version} publishes no checksum ({sha_name})"))?;

    let dll_url = crate::update::asset_url(dll_asset).context("GPU add-on download URL missing")?;
    let sha_url = crate::update::asset_url(sha_asset).context("GPU add-on checksum URL missing")?;
    ensure!(
        valid_download_url(dll_url) && valid_download_url(sha_url),
        "unexpected GPU add-on download URL scheme"
    );

    let expected = get_text(sha_url)?
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    ensure!(
        expected.len() == 64 && expected.chars().all(|c| c.is_ascii_hexdigit()),
        "unreadable SHA-256 checksum for {dll_name}"
    );

    let to = footnote_search::device::gpu_module_path(state);
    let dir = to.parent().context("GPU module directory")?;
    crate::state::ensure_private_dir(dir)?;

    if to.is_file() && crate::models::sha256_file(&to).is_ok_and(|got| got == expected) {
        footnote_core::config::set_value(state, "library", "embed_gpu", json!(true))?;
        return Ok(json!({
            "enabled": true,
            "path": to,
            "version": version,
            "sha256": expected,
            "cached": true,
        }));
    }

    let part = dir.join(format!("{dll_name}.part"));
    let _ = std::fs::remove_file(&part);
    let mut job = footnote_core::jobs::Job::start(state, "gpu.download", &dll_name, "bytes")?;
    let res: Result<String> = (|| {
        crate::models::download(dll_url, &part, &mut job)?;
        let got = crate::models::sha256_file(&part)?;
        if got != expected {
            bail!(
                "the GPU add-on's SHA-256 ({got}) does not match the release checksum ({expected}); nothing was kept"
            );
        }
        std::fs::rename(&part, &to).with_context(|| {
            format!(
                "could not place {} (stop any running embedding worker and try again)",
                to.display()
            )
        })?;
        Ok(got)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    job.finish(&res);
    let got = res?;
    footnote_core::config::set_value(state, "library", "embed_gpu", json!(true))?;
    Ok(json!({
        "enabled": true,
        "path": to,
        "version": version,
        "sha256": got,
        "cached": false,
    }))
}

/// Disable GPU bulk embedding: persist `library.embed_gpu = false` and remove `<state>/gpu/ggml-vulkan.dll` when unlocked.
pub fn disable(state: &Path) -> Result<Value> {
    check_policy()?;
    let _lock = lock_change(state)?;
    footnote_core::config::set_value(state, "library", "embed_gpu", json!(false))?;
    let to = footnote_search::device::gpu_module_path(state);
    if let Some(dir) = to.parent() {
        let _ = std::fs::remove_file(dir.join(format!("{}.part", asset_name())));
    }
    let removed = if to.exists() {
        match std::fs::remove_file(&to) {
            Ok(()) => {
                if let Some(dir) = to.parent() {
                    let _ = std::fs::remove_dir(dir);
                }
                true
            }
            Err(_) => false,
        }
    } else {
        true
    };
    Ok(json!({
        "enabled": false,
        "removed": removed,
        "restart_required": !removed,
    }))
}

/// Whether a Footnote resident daemon or background worker (`docs.embed`, `hook.embed`, `memory.clean`) is running in `state`.
pub fn workers_running(state: &Path) -> bool {
    if daemon_pid(state).is_some_and(is_footnote_pid) {
        return true;
    }
    worker_pids(state)
        .into_iter()
        .any(|(_, pid)| is_footnote_pid(pid))
}

fn daemon_pid(state: &Path) -> Option<u32> {
    std::fs::read_to_string(state.join("daemon.pid"))
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

fn worker_pids(state: &Path) -> Vec<(String, u32)> {
    let Ok(list) = footnote_core::jobs::list(state) else {
        return Vec::new();
    };
    list["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|j| j["state"] == "running")
        .filter_map(|j| {
            let kind = j["kind"].as_str()?;
            if matches!(kind, "docs.embed" | "hook.embed") {
                Some((kind.to_string(), j["pid"].as_u64()? as u32))
            } else {
                None
            }
        })
        .collect()
}

/// Cleanly stop any Footnote daemon or background worker for `state`, finish any pending GPU add-on removal, and wake
/// interrupted `docs.embed` work on the newly configured device.
pub fn restart_workers(state: &Path) -> Result<Value> {
    let _lock = lock_change(state)?;
    let workers = worker_pids(state);
    #[cfg(feature = "library")]
    let was_docs_embedding = workers.iter().any(|(k, _)| k == "docs.embed");
    let mut pids: Vec<u32> = workers.into_iter().map(|(_, p)| p).collect();
    if let Some(dpid) = daemon_pid(state)
        && !pids.contains(&dpid)
    {
        pids.push(dpid);
    }
    let me = std::process::id();
    let mut stopped = 0usize;
    for pid in pids {
        if pid != me && stop_footnote_pid(pid) {
            stopped += 1;
        }
    }
    if daemon_pid(state).is_some_and(|p| !is_footnote_pid(p)) {
        let _ = std::fs::remove_file(state.join("daemon.pid"));
    }
    let mut removed_pending = false;
    if footnote_search::device::gpu_disabled_in(state) {
        let to = footnote_search::device::gpu_module_path(state);
        if to.is_file() && std::fs::remove_file(&to).is_ok() {
            removed_pending = true;
            if let Some(dir) = to.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
    #[cfg(feature = "library")]
    let resumed_docs =
        was_docs_embedding && !crate::docs::is_paused(state) && crate::docs::wake(state).is_ok();
    #[cfg(not(feature = "library"))]
    let resumed_docs = false;

    Ok(json!({
        "stopped": stopped,
        "removed_pending_addon": removed_pending,
        "resumed_docs": resumed_docs,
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
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let name = handle_image_name(h);
        CloseHandle(h);
        name
    }
}

#[cfg(windows)]
fn is_footnote_pid(pid: u32) -> bool {
    process_image_name(pid).is_some_and(|name| name == "footnote.exe")
}

#[cfg(windows)]
fn stop_footnote_pid(pid: u32) -> bool {
    stop_pid_if(pid, |name| name == "footnote.exe")
}

/// Terminate `pid` only if `accept` approves the image name read from the same handle that is then terminated.
/// One `OpenProcess` pins the process object, so the PID cannot be recycled between the check and the kill (CWE-367, #202).
#[cfg(windows)]
fn stop_pid_if(pid: u32, accept: impl FnOnce(&str) -> bool) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess,
        WaitForSingleObject,
    };
    const SYNCHRONIZE: u32 = 0x0010_0000;
    unsafe {
        let h = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | SYNCHRONIZE,
            0,
            pid,
        );
        if h.is_null() {
            return false;
        }
        let killed =
            handle_image_name(h).is_some_and(|n| accept(&n)) && TerminateProcess(h, 0) != 0;
        if killed {
            let _ = WaitForSingleObject(h, 2000);
        }
        CloseHandle(h);
        killed
    }
}

#[cfg(not(windows))]
fn is_footnote_pid(pid: u32) -> bool {
    let ok = std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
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

#[cfg(not(windows))]
fn stop_footnote_pid(pid: u32) -> bool {
    if !is_footnote_pid(pid) {
        return false;
    }
    let sent = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if sent {
        for _ in 0..20 {
            if !is_footnote_pid(pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn sha256_hex(bytes: &[u8]) -> String {
        footnote_core::hash(bytes)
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
            ]}
        })
        .to_string()
        .into_bytes();
        let sha_body = format!("{sum}  {name}\n").into_bytes();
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

        let out = enable_with(state, &format!("{base}/release"), "0.9.0", true, true).unwrap();
        assert_eq!(out["enabled"], true);
        assert_eq!(out["sha256"], sum);
        assert_eq!(out["cached"], false);
        let mod_path = footnote_search::device::gpu_module_path(state);
        assert!(mod_path.is_file());
        assert_eq!(std::fs::read(&mod_path).unwrap(), payload);
        assert!(!mod_path.with_extension("dll.part").exists());

        // Job was recorded as done.
        let jobs = footnote_core::jobs::list(state).unwrap();
        assert!(
            jobs["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["kind"] == "gpu.download" && j["state"] == "done")
        );

        // Second call reuses the verified module without re-downloading.
        let cached = enable_with(state, &format!("{base}/release"), "0.9.0", true, true).unwrap();
        assert_eq!(cached["cached"], true);

        stop_server(&base, srv);

        // Toggle off disables setting and removes the module.
        let off = disable(state).unwrap();
        assert_eq!(off["enabled"], false);
        assert_eq!(off["removed"], true);
        assert!(!mod_path.exists());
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
            ]}
        })
        .to_string()
        .into_bytes();
        let bad_sum = "0".repeat(64);
        let sha_body = format!("{bad_sum}  {name}\n").into_bytes();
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

        let err = enable_with(state, &format!("{base}/release"), "0.9.0", true, true)
            .unwrap_err()
            .to_string();
        stop_server(&base, srv);

        assert!(err.contains("SHA-256"), "{err}");
        let mod_path = footnote_search::device::gpu_module_path(state);
        assert!(!mod_path.exists());
        let part = mod_path.parent().unwrap().join(format!("{name}.part"));
        assert!(!part.exists(), "temp file must be deleted on mismatch");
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
        assert!(!stop_footnote_pid(child.id()));
        assert!(!stop_pid_if(child.id(), |name| name == "footnote.exe"));
        assert!(child.try_wait().unwrap().is_none(), "child must survive");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(windows)]
    #[test]
    fn stop_terminates_only_after_the_held_handle_passes_the_check() {
        let mut child = spawn_sleeper();
        let mut seen = None;
        assert!(stop_pid_if(child.id(), |name| {
            seen = Some(name.to_string());
            name == "ping.exe"
        }));
        assert_eq!(seen.as_deref(), Some("ping.exe"));
        assert!(child.try_wait().unwrap().is_some(), "child must be gone");
    }
}
