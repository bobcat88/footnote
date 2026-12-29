//! `footnote status`: what is installed, on, registered and running, and what memory did this week (the launcher's overview;
//! visibility principle: the user sees that memory is used).
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn status() -> Result<Value> {
    let state = crate::state::state_dir()?;
    status_in(&state)
}

pub(crate) fn status_in(state: &Path) -> Result<Value> {
    let policy = footnote_core::config::policy_path();
    let mut out = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "state_dir": state,
        "policy_file": policy.as_ref().filter(|p| p.exists()),
        "products": {
            "library": {"built": cfg!(feature = "library"), "enabled": enabled(state, "library"),
                        "corpora": crate::find::status_corpora(state, &crate::find::corpora(state))},
            "memory": memory(state)?,
            "code": code(state),
        },
        "models": crate::models::list(state).unwrap_or_else(|err| json!({
            "error": format!("{err:#}"),
            "models": [],
        })),
        "embedding_device": embedding_device(state),
        // Optional engine plugins that are installed (#388); `footnote plugins list` shows the available ones too.
        "plugins": crate::plugins::status_summary(state),
        // Steps that failed again and again in the last 24 hours (#517), from metrics.jsonl when `memory.metrics` is on.
        "failing": failing(state),
        // Every Footnote process running now with its role and RAM, so the several `footnote.exe` in Task Manager can be told
        // apart (#376).
        "running": crate::procs::running(),
    });
    // Inside WSL only (#353): which of claude, codex and agy start the Windows program, whose sessions Lean cannot see.
    if let Some(wsl) = crate::wsl::status_section() {
        out["wsl"] = wsl;
    }
    Ok(out)
}

/// Narrow `footnote status --memory`: only the `products.memory` block (same shape Mini reads), skipping hardware, GPU,
/// models, processes, corpora, and code indexers (#562).
pub fn status_memory() -> Result<Value> {
    let state = crate::state::state_dir()?;
    status_memory_in(&state)
}

pub(crate) fn status_memory_in(state: &Path) -> Result<Value> {
    Ok(json!({
        "products": {
            "memory": memory(state)?,
        },
    }))
}

const DEVICE_FILE: &str = "embed-device.txt";

/// A bulk embedding run (the docs worker, `rebuild-embeddings`) leaves what embedded its documents, so `status` can say it without
/// probing the machine (#657).
pub fn note_embed_device(state: &Path) {
    if let Some(used) = footnote_search::device::used()
        && let Err(err) =
            crate::atomic::write_bytes_atomic(&state.join(DEVICE_FILE), used.as_bytes())
    {
        eprintln!("warning: could not record embedding device: {err}");
    }
}

fn read_embed_device(state: &Path) -> Option<String> {
    let bytes = footnote_core::bounded_read(&state.join(DEVICE_FILE)).ok()?;
    String::from_utf8(bytes).ok()
}

/// Which device embeds documents: hardware readiness, installed module, setting, and what the last bulk run used.
fn embedding_device(state: &Path) -> Value {
    let hw = crate::hardware::detect();
    let gpu_name = hw["discrete_gpu"].as_str().map(str::to_string);
    let discrete_gpu = gpu_name.is_some();
    let vulkan_driver = hw["vulkan_driver"].as_bool().unwrap_or(false);
    let addon_installed = footnote_search::device::gpu_backend_in(state).is_some();
    let gpu_module_built = cfg!(feature = "gpu-module");
    let disabled_why = footnote_search::device::disabled_reason(state);
    let cpu_forced = disabled_why.is_some();
    let enabled = addon_installed && !cpu_forced;

    let (device, detail) = if discrete_gpu && !vulkan_driver {
        (
            "CPU",
            json!(
                "no Vulkan driver (vulkan-1.dll) found; install your GPU vendor's graphics driver (no Vulkan SDK needed)"
            ),
        )
    } else if let Some(why) = &disabled_why {
        ("CPU", json!(why))
    } else if !addon_installed {
        ("CPU", json!(footnote_search::device::NOT_INSTALLED))
    } else if !gpu_module_built {
        (
            "CPU",
            json!("this build does not load GPU backend modules; install a release build"),
        )
    } else {
        ("GPU when one is found, else CPU", Value::Null)
    };
    json!({
        "documents": device,
        "detail": detail,
        "discrete_gpu": discrete_gpu,
        "gpu_name": gpu_name,
        "vulkan_driver": vulkan_driver,
        "addon_installed": addon_installed,
        "gpu_module_built": gpu_module_built,
        "enabled": enabled,
        "workers_running": crate::gpu::workers_running(state),
        "cpu_forced": cpu_forced,
        "last_run": read_embed_device(state),
        "queries": "CPU",
    })
}

/// Repeated recent failures with a one-line verdict, so a silent breakage (#515: every embed failed for a day) shows up.
/// Caller validation / not-found rejections are reported separately in `client_errors` instead of `summary`/`steps` (#1169).
fn failing(state: &Path) -> Value {
    let (steps, client_errors) = footnote_core::metrics::recent_failures_split(state);
    let summary = match steps.as_slice() {
        [] => Value::Null,
        [one] => json!(format!(
            "{} failed {} of {} times in the last 24 hours",
            one["step"].as_str().unwrap_or("?"),
            one["failed"],
            one["runs"]
        )),
        many => json!(format!(
            "{} steps failed repeatedly in the last 24 hours, most often {}",
            many.len(),
            many[0]["step"].as_str().unwrap_or("?")
        )),
    };
    let mut out = json!({"summary": summary, "steps": steps});
    if !client_errors.is_empty() {
        out["client_errors"] = json!(client_errors);
    }
    out
}

const PROBE_CACHE_FILE: &str = "code-indexers-cache.json";
const PROBE_CACHE_TTL_SECS: u64 = 300;
/// Bump when the way an indexer is probed changes: older cached answers, `false` ones above all, are probed again (#403).
const PROBE_VERSION: u64 = 2;
/// How long one `--version` probe may run. A slower indexer is reported as not responding instead of stalling `status` (#324).
const PROBE_LIMIT: Duration = Duration::from_secs(3);
const INDEXER_TOOLS: [(&str, &str); 3] = [
    ("rust_analyzer", "rust-analyzer"),
    ("scip_typescript", "scip-typescript"),
    ("scip_python", "scip-python"),
];

#[derive(Clone, PartialEq, Eq)]
struct ProbeFingerprint {
    path: String,
    len: u64,
    mtime_ns: u128,
}

#[derive(Clone)]
struct CachedProbe {
    fp: ProbeFingerprint,
    ok: bool,
    probed_at: u64,
}

#[derive(Clone)]
struct ProbeCache {
    path_key: String,
    entries: HashMap<String, CachedProbe>,
}

static MEMORY_PROBE_CACHE: OnceLock<Mutex<Option<ProbeCache>>> = OnceLock::new();

/// First runnable `bin` on `path_env`: delegates to `footnote_core::resolve_on_path`, so relative `PATH` entries are
/// ignored and only a validated `PATHEXT` (`.exe`/`.com`/`.bat`/`.cmd`) is probed on Windows (#766).
pub(crate) fn resolve_on_path(
    bin: &str,
    path_env: &OsStr,
    pathext_env: Option<&OsStr>,
) -> Option<PathBuf> {
    footnote_core::resolve_on_path(bin, path_env, pathext_env, &[])
}

fn fingerprint(path: &Path) -> Option<ProbeFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some(ProbeFingerprint {
        path: path.to_string_lossy().into_owned(),
        len: meta.len(),
        mtime_ns,
    })
}

fn cache_from_json(v: &Value) -> Option<ProbeCache> {
    let path_key = v["path_key"].as_str()?.to_string();
    let obj = v["entries"].as_object()?;
    let mut entries = HashMap::new();
    for (tool, entry) in obj {
        let Some(path) = entry["path"].as_str() else {
            continue;
        };
        let Some(len) = entry["len"].as_u64() else {
            continue;
        };
        let Some(mtime_str) = entry["mtime_ns"].as_str() else {
            continue;
        };
        let Ok(mtime_ns) = mtime_str.parse::<u128>() else {
            continue;
        };
        let Some(ok) = entry["ok"].as_bool() else {
            continue;
        };
        let Some(probed_at) = entry["probed_at"].as_u64() else {
            continue;
        };
        if entry["probe_version"].as_u64() != Some(PROBE_VERSION) {
            continue;
        }
        entries.insert(
            tool.clone(),
            CachedProbe {
                fp: ProbeFingerprint {
                    path: path.to_string(),
                    len,
                    mtime_ns,
                },
                ok,
                probed_at,
            },
        );
    }
    Some(ProbeCache { path_key, entries })
}

fn cache_to_json(cache: &ProbeCache) -> Value {
    let entries: serde_json::Map<String, Value> = cache
        .entries
        .iter()
        .map(|(tool, e)| {
            (
                tool.clone(),
                json!({
                    "path": e.fp.path,
                    "len": e.fp.len,
                    "mtime_ns": e.fp.mtime_ns.to_string(),
                    "ok": e.ok,
                    "probed_at": e.probed_at,
                    "probe_version": PROBE_VERSION,
                }),
            )
        })
        .collect();
    json!({
        "path_key": cache.path_key,
        "entries": entries,
    })
}

fn write_cache_file(state: &Path, cache: &ProbeCache) {
    if !state.is_dir() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(&cache_to_json(cache)) else {
        return;
    };
    let _ = crate::atomic::write_bytes_atomic(&state.join(PROBE_CACHE_FILE), &bytes);
}

fn read_cache_file(state: &Path) -> Option<ProbeCache> {
    let bytes = footnote_core::bounded_read(&state.join(PROBE_CACHE_FILE)).ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    cache_from_json(&v)
}

/// Whether the indexer `launcher` (found at `resolved`) starts. The code crate decides how it is launched, the same way indexing does.
#[cfg(feature = "code")]
fn version_command(launcher: &str, resolved: &Path) -> Option<std::process::Command> {
    footnote_code::version_probe(launcher, resolved)
}

#[cfg(not(feature = "code"))]
fn version_command(_launcher: &str, resolved: &Path) -> Option<std::process::Command> {
    let mut cmd = std::process::Command::new(resolved);
    cmd.arg("--version");
    Some(cmd)
}

/// What asking an indexer for its version told us.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    /// It started and answered.
    Up,
    /// It is missing, cannot be started, or exited with an error.
    Down,
    /// It did not answer within the limit: its state is unknown, so it is never cached as missing.
    Unresponsive,
}

impl From<bool> for Probe {
    fn from(up: bool) -> Self {
        if up { Self::Up } else { Self::Down }
    }
}

impl PartialEq<bool> for Probe {
    fn eq(&self, other: &bool) -> bool {
        (*self == Self::Up) == *other
    }
}

fn probe_command(launcher: &str, resolved: &Path) -> Probe {
    probe_command_within(launcher, resolved, PROBE_LIMIT)
}

/// Run `<indexer> --version` for at most `limit`; past it the process (and its children) are killed.
fn probe_command_within(launcher: &str, resolved: &Path, limit: Duration) -> Probe {
    let Some(mut cmd) = version_command(launcher, resolved) else {
        return Probe::Down;
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let Ok(mut child) = cmd.spawn() else {
        return Probe::Down;
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Probe::from(status.success()),
            Ok(None) if started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                // The npm launchers are `.cmd` files that start node: end both.
                footnote_core::kill_process_tree(&mut child);
                return Probe::Unresponsive;
            }
            Err(_) => return Probe::Down,
        }
    }
}

fn path_cache_key(path_env: &OsStr, pathext_env: Option<&OsStr>) -> String {
    let ext = pathext_env.map(|s| s.to_string_lossy()).unwrap_or_default();
    format!("{}\0{ext}", path_env.to_string_lossy())
}

fn probe_indexers_with<F, R>(
    state: &Path,
    path_env: &OsStr,
    pathext_env: Option<&OsStr>,
    use_mem_cache: bool,
    now_secs: u64,
    probe_fn: F,
) -> [Probe; 3]
where
    R: Into<Probe> + Send,
    F: Fn(&str, &Path) -> R + Sync,
{
    let path_key = path_cache_key(path_env, pathext_env);
    let resolved: [Option<(PathBuf, ProbeFingerprint)>; 3] = std::array::from_fn(|i| {
        let bin = INDEXER_TOOLS[i].1;
        let path = resolve_on_path(bin, path_env, pathext_env)?;
        let fp = fingerprint(&path)?;
        Some((path, fp))
    });

    let mut cache = if use_mem_cache {
        MEMORY_PROBE_CACHE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    } else {
        None
    }
    .filter(|c| c.path_key == path_key)
    .or_else(|| read_cache_file(state).filter(|c| c.path_key == path_key))
    .unwrap_or_else(|| ProbeCache {
        path_key: path_key.clone(),
        entries: HashMap::new(),
    });

    let mut results: [Option<Probe>; 3] = [None; 3];
    let mut to_probe: Vec<(usize, &str, &Path)> = Vec::new();
    for (i, (key, _)) in INDEXER_TOOLS.iter().enumerate() {
        match &resolved[i] {
            None => {
                results[i] = Some(Probe::Down);
            }
            Some((path, fp)) => {
                if let Some(hit) = cache.entries.get(*key)
                    && hit.fp == *fp
                    && now_secs.saturating_sub(hit.probed_at) < PROBE_CACHE_TTL_SECS
                {
                    results[i] = Some(Probe::from(hit.ok));
                } else {
                    to_probe.push((i, INDEXER_TOOLS[i].1, path.as_path()));
                }
            }
        }
    }

    let mut dirty = false;
    if !to_probe.is_empty() {
        let probed: Vec<(usize, Probe)> = std::thread::scope(|s| {
            let handles: Vec<_> = to_probe
                .into_iter()
                .map(|(i, name, path)| {
                    let pfn = &probe_fn;
                    s.spawn(move || (i, pfn(name, path).into()))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or((usize::MAX, Probe::Down)))
                .collect()
        });
        for (i, probe) in probed {
            if let Some(Some((_, fp))) = resolved.get(i) {
                results[i] = Some(probe);
                // An indexer that did not answer in time is unknown, not missing: ask again next time.
                if probe == Probe::Unresponsive {
                    continue;
                }
                let ok = probe == Probe::Up;
                cache.entries.insert(
                    INDEXER_TOOLS[i].0.to_string(),
                    CachedProbe {
                        fp: fp.clone(),
                        ok,
                        probed_at: now_secs,
                    },
                );
                dirty = true;
            }
        }
    }

    for (i, (key, _)) in INDEXER_TOOLS.iter().enumerate() {
        if resolved[i].is_none() && cache.entries.remove(*key).is_some() {
            dirty = true;
        }
    }

    if dirty {
        if use_mem_cache {
            *MEMORY_PROBE_CACHE
                .get_or_init(|| Mutex::new(None))
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(cache.clone());
        }
        write_cache_file(state, &cache);
    }

    results.map(|r| r.unwrap_or(Probe::Down))
}

fn probe_indexers(state: &Path) -> [Probe; 3] {
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let pathext_env = std::env::var_os("PATHEXT");
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    probe_indexers_with(
        state,
        &path_env,
        pathext_env.as_deref(),
        true,
        now_secs,
        probe_command,
    )
}

#[cfg(feature = "code")]
fn lang_cpp_installed(state: &Path) -> bool {
    footnote_code::plugin_path_in(state).is_file()
}

#[cfg(not(feature = "code"))]
fn lang_cpp_installed(_state: &Path) -> bool {
    false
}

/// Footnote Code: built in or not, how many project graphs exist, and which precise indexers are on PATH (#345).
fn code(state: &Path) -> Value {
    if !cfg!(feature = "code") {
        return json!({"built": false});
    }
    let enabled = enabled(state, "code");
    let graphs = std::fs::read_dir(state.join("code")).map_or(0, |d| {
        d.flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "db"))
            .count()
    });
    let probes = probe_indexers(state);
    let [rust, ts, py] = probes.map(|p| p == Probe::Up);
    // Indexers that did not answer within PROBE_LIMIT: reported false above, but unknown rather than missing (#324).
    let not_responding: Vec<&str> = INDEXER_TOOLS
        .iter()
        .zip(probes)
        .filter(|(_, p)| *p == Probe::Unresponsive)
        .map(|((key, _), _)| *key)
        .collect();
    let lang_cpp = lang_cpp_installed(state);
    json!({
        "built": true,
        "enabled": enabled,
        "graphs": graphs,
        "rust_indexer": rust,
        "indexers": {
            "rust_analyzer": rust,
            "scip_typescript": ts,
            "scip_python": py,
        },
        "indexers_not_responding": not_responding,
        "language_modules": {
            "lang_cpp": lang_cpp,
        },
    })
}

/// A product's on/off switch as the user or company policy set it (on by default; fails closed on error).
fn enabled(state: &Path, product: &str) -> bool {
    footnote_core::config::policy_bool_switch(state, &format!("{product}.enabled"), true)
}

#[cfg(feature = "memory")]
fn recall_description(
    models: &[PathBuf],
    resident: bool,
    gguf_ready: bool,
    onnx_ready: bool,
) -> String {
    if models.is_empty() {
        return "keyword only: no model configured".to_string();
    }
    if let Some(missing) = models.iter().find(|m| !m.is_dir()) {
        return format!(
            "keyword only: model folder {} is missing",
            missing.display()
        );
    }
    if let Some(gguf) = models.iter().find(|m| m.join("model.gguf").exists())
        && !gguf_ready
    {
        return format!(
            "keyword only: model {} needs the GGUF runtime (`footnote plugins install gguf-runtime --yes`)",
            gguf.display()
        );
    }
    if let Some(onnx) = models.iter().find(|m| m.join("model.onnx").exists())
        && !onnx_ready
    {
        return format!(
            "keyword only: model {} needs the ONNX runtime (`footnote plugins install onnxruntime --yes`)",
            onnx.display()
        );
    }
    if !resident {
        return "keyword only: memory.resident is false".to_string();
    }
    "by meaning".to_string()
}

#[cfg(feature = "memory")]
fn recall_state(state: &Path, models: &[PathBuf]) -> Value {
    let resident = footnote_core::config::policy_bool_switch(state, "memory.resident", true);
    let gguf_ready = crate::hook::unloadable_model(state, models).is_none();
    let onnx_ready = footnote_search::onnx_runtime_ready_in(state);
    json!(recall_description(models, resident, gguf_ready, onnx_ready))
}

#[cfg(not(feature = "memory"))]
fn memory(_: &Path) -> Result<Value> {
    Ok(json!({"built": false}))
}

/// Footnote Memory's database: the one its settings name, else `<state>/memory.db`.
#[cfg(feature = "memory")]
pub(crate) fn memory_db(state: &Path) -> Result<std::path::PathBuf> {
    let settings = footnote_core::config::product_settings(state, "memory")?;
    Ok(settings["db"]
        .as_str()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| state.join("memory.db")))
}

#[cfg(feature = "memory")]
fn memory(state: &Path) -> Result<Value> {
    let enabled = enabled(state, "memory");
    let settings = match footnote_core::config::product_settings(state, "memory") {
        Ok(settings) => settings,
        Err(err) => {
            return Ok(json!({
                "built": true,
                "enabled": enabled,
                "config_error": format!("{err:#}"),
                "agents": crate::install::memory_registrations().unwrap_or_default(),
                "recalls_last_7_days": recalls_last_week(state),
                "clean": crate::clean::status(state),
            }));
        }
    };
    let db = settings["db"]
        .as_str()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| state.join("memory.db"));
    let mut out = json!({
        "built": true,
        "enabled": enabled,
        "db": db,
        "encrypted": crate::app::personal_dir(&db).is_some(),
        "agents": crate::install::memory_registrations()?,
        "daemon_running": crate::daemon::is_running(state, &db),
    });
    let models: Vec<std::path::PathBuf> =
        serde_json::from_value(settings["models"].clone()).unwrap_or_default();
    out["recall"] = recall_state(state, &models);
    if db.exists() {
        let read_db = || -> Result<(u64, i64, i64)> {
            let bytes = std::fs::metadata(&db)?.len();
            let c = crate::app::open(&db, false)?;
            let live =
                "FROM memories m JOIN sources s ON s.id=m.source_id WHERE s.status='indexed'";
            let (total, saved_7d): (i64, i64) = c.query_row(
                &format!(
                    "SELECT count(*), count(CASE WHEN m.observed_at >= date('now','-7 days') THEN 1 END) {live}"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((bytes, total, saved_7d))
        };
        match read_db() {
            Ok((bytes, total, saved_7d)) => {
                out["bytes"] = json!(bytes);
                out["memories"] = json!(total);
                out["saved_last_7_days"] = json!(saved_7d);
            }
            Err(err) => {
                out["error"] = json!(format!("{err:#}"));
            }
        }
    }
    out["recalls_last_7_days"] = recalls_last_week(state);
    out["clean"] = crate::clean::status(state);
    Ok(out)
}

/// Prompts that received memories this week, from the hook's activity log.
#[cfg(feature = "memory")]
fn recalls_last_week(state: &Path) -> Value {
    #[derive(serde::Deserialize)]
    struct ActivityRecallRow<'a> {
        #[serde(borrow)]
        event: Option<std::borrow::Cow<'a, str>>,
        t: Option<u64>,
    }

    let path = state.join("memory-hook/activity.jsonl");
    let Ok(bytes) =
        footnote_core::no_links(&path).and_then(|()| footnote_core::bounded_read(&path))
    else {
        return json!(0);
    };
    let now_ms = footnote_core::now_ms();
    let since = now_ms.saturating_sub(7 * 24 * 3600 * 1000);
    let mut n = 0usize;
    for line in String::from_utf8_lossy(&bytes).lines() {
        if line.contains("\"recall\"")
            && let Ok(row) = serde_json::from_str::<ActivityRecallRow<'_>>(line)
            && row.event.as_deref() == Some("recall")
            && row.t.is_some_and(|t| t >= since)
        {
            n += 1;
        }
    }
    json!(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[cfg(feature = "memory")]
    #[test]
    fn recalls_last_week_reads_past_an_invalid_utf8_byte() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("memory-hook");
        std::fs::create_dir_all(&dir).unwrap();
        let row = format!(
            "{{\"event\":\"recall\",\"t\":{}}}\n",
            footnote_core::now_ms()
        );
        let mut log = row.clone().into_bytes();
        log.extend_from_slice(b"\xff\n");
        log.extend_from_slice(row.as_bytes());
        std::fs::write(dir.join("activity.jsonl"), log).unwrap();
        assert_eq!(recalls_last_week(state.path()), json!(2));
    }

    fn create_dummy_exec(dir: &Path, base: &str, bytes: &[u8]) -> PathBuf {
        #[cfg(windows)]
        let path = dir.join(format!("{base}.cmd"));
        #[cfg(not(windows))]
        let path = dir.join(base);
        std::fs::write(&path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        path
    }

    #[test]
    fn path_resolution_skips_missing_and_probes_found_indexers_in_parallel() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&bin).unwrap();

        create_dummy_exec(&bin, "rust-analyzer", b"@echo off\n");
        create_dummy_exec(&bin, "scip-typescript", b"@echo off\n");
        // Leave `scip-python` absent from PATH so it is never probed.

        let path_env: OsString = std::env::join_paths([&bin]).unwrap();
        let pathext = OsStr::new(".CMD;.EXE");
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let calls = AtomicUsize::new(0);

        let res = probe_indexers_with(&state, &path_env, Some(pathext), false, 1_000, |_, p| {
            calls.fetch_add(1, Ordering::Relaxed);
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(60));
            active.fetch_sub(1, Ordering::SeqCst);
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rust-analyzer"))
        });

        assert_eq!(res, [true, false, false]);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(
            peak.load(Ordering::SeqCst) >= 2,
            "expected concurrent probes, got peak={}",
            peak.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn indexer_probe_cache_hits_on_unchanged_path_and_invalidates_on_mtime_change_or_ttl() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let bin = t.path().join("bin");
        let alt_bin = t.path().join("alt-bin");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&alt_bin).unwrap();

        let ra = create_dummy_exec(&bin, "rust-analyzer", b"@echo v1\n");
        let path_env: OsString = std::env::join_paths([&bin]).unwrap();
        let pathext = OsStr::new(".CMD;.EXE");

        let calls = AtomicUsize::new(0);
        let first = probe_indexers_with(&state, &path_env, Some(pathext), false, 1_000, |_, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            true
        });
        assert_eq!(first, [true, false, false]);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(state.join(PROBE_CACHE_FILE).is_file());

        // Second call within TTL reuses disk cache with zero subprocess probes.
        let second = probe_indexers_with(&state, &path_env, Some(pathext), false, 1_050, |_, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            true
        });
        assert_eq!(second, [true, false, false]);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Changing executable bytes/mtime invalidates cache immediately even within TTL.
        std::fs::write(&ra, b"@echo upgraded-binary-content\n").unwrap();
        let third = probe_indexers_with(&state, &path_env, Some(pathext), false, 1_055, |_, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            false
        });
        assert_eq!(third, [false, false, false]);
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // Exceeding TTL forces a fresh probe.
        let fourth = probe_indexers_with(
            &state,
            &path_env,
            Some(pathext),
            false,
            1_055 + PROBE_CACHE_TTL_SECS,
            |_, _| {
                calls.fetch_add(1, Ordering::Relaxed);
                true
            },
        );
        assert_eq!(fourth, [true, false, false]);
        assert_eq!(calls.load(Ordering::Relaxed), 3);

        // Changing PATH key invalidates cache immediately.
        let other_env: OsString = std::env::join_paths([&alt_bin]).unwrap();
        let fifth = probe_indexers_with(&state, &other_env, Some(pathext), false, 1_060, |_, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            true
        });
        assert_eq!(fifth, [false, false, false]);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_cached_answer_from_an_older_probe_is_probed_again() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        create_dummy_exec(
            &bin,
            "scip-python",
            b"@echo off
",
        );
        let path_env: OsString = std::env::join_paths([&bin]).unwrap();
        let pathext = OsStr::new(".CMD;.EXE");

        let first =
            probe_indexers_with(&state, &path_env, Some(pathext), false, 1_000, |_, _| false);
        assert_eq!(first, [false, false, false]);
        // Same launcher, inside the TTL: the false answer is served from the file.
        let cached =
            probe_indexers_with(&state, &path_env, Some(pathext), false, 1_010, |_, _| true);
        assert_eq!(cached, [false, false, false]);

        // An entry written before probe versions existed is dropped, so the launcher is asked again.
        let file = state.join(PROBE_CACHE_FILE);
        let mut v: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        v["entries"]["scip_python"]
            .as_object_mut()
            .unwrap()
            .remove("probe_version");
        std::fs::write(&file, serde_json::to_vec(&v).unwrap()).unwrap();
        let again =
            probe_indexers_with(&state, &path_env, Some(pathext), false, 1_020, |_, _| true);
        assert_eq!(again, [false, false, true]);
    }

    /// The probe asks the code crate how to launch the indexer: a scip-python whose bare `--version` fails is still usable
    /// through the loader shim indexing uses (#403).
    #[cfg(all(windows, feature = "code"))]
    #[test]
    fn scip_python_that_only_runs_through_the_shim_is_reported_usable() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("Node not installed: skipped");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        let pkg = bin.join("node_modules/@sourcegraph/scip-python");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("index.js"),
            "process.exit(process.argv.includes('--version') ? 0 : 2);
",
        )
        .unwrap();
        let launcher = create_dummy_exec(
            &bin,
            "scip-python",
            b"@exit /b 1
",
        );
        assert!(
            !std::process::Command::new(&launcher)
                .arg("--version")
                .status()
                .unwrap()
                .success()
        );
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let path_env: OsString = std::env::join_paths([&bin]).unwrap();
        let res = probe_indexers_with(
            &state,
            &path_env,
            Some(OsStr::new(".CMD;.EXE")),
            false,
            1_000,
            probe_command,
        );
        assert_eq!(res, [false, false, true]);
    }

    /// A fake indexer that sleeps far longer than the limit, written as the platform's script type.
    fn slow_indexer(dir: &Path, base: &str) -> PathBuf {
        #[cfg(windows)]
        let body: &[u8] = b"@echo off
ping -n 60 127.0.0.1 >nul
";
        #[cfg(not(windows))]
        let body: &[u8] = b"#!/bin/sh
sleep 60
";
        create_dummy_exec(dir, base, body)
    }

    /// A hung indexer cannot stall `status` (#324): the probe returns within its limit and says it did not answer.
    #[test]
    fn a_probe_that_outlasts_its_limit_returns_not_responding() {
        let t = tempfile::tempdir().unwrap();
        let ra = slow_indexer(t.path(), "rust-analyzer");
        let started = Instant::now();
        let probe = probe_command_within("rust-analyzer", &ra, Duration::from_millis(300));
        assert_eq!(probe, Probe::Unresponsive);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the probe took {:?}",
            started.elapsed()
        );
    }

    /// A responsive indexer is still reported as before, a failing one as down.
    #[test]
    fn a_probe_within_its_limit_reports_up_or_down() {
        let t = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let (ok, bad): (&[u8], &[u8]) = (
            b"@exit /b 0
",
            b"@exit /b 1
",
        );
        #[cfg(not(windows))]
        let (ok, bad): (&[u8], &[u8]) = (
            b"#!/bin/sh
exit 0
",
            b"#!/bin/sh
exit 1
",
        );
        let up = create_dummy_exec(t.path(), "rust-analyzer", ok);
        let down = create_dummy_exec(t.path(), "scip-typescript", bad);
        let limit = Duration::from_secs(30);
        assert_eq!(probe_command_within("rust-analyzer", &up, limit), Probe::Up);
        assert_eq!(
            probe_command_within("scip-typescript", &down, limit),
            Probe::Down
        );
    }

    /// One hung indexer does not delay the others, and is not cached as missing, so the next status asks it again.
    #[test]
    fn a_hung_indexer_is_not_cached_as_missing_and_does_not_delay_the_others() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        let bin = t.path().join("bin");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        slow_indexer(&bin, "rust-analyzer");
        create_dummy_exec(
            &bin,
            "scip-typescript",
            b"@echo off
",
        );
        let path_env: OsString = std::env::join_paths([&bin]).unwrap();
        let pathext = OsStr::new(".CMD;.EXE");
        let limit = Duration::from_millis(300);
        let started = Instant::now();
        let res = probe_indexers_with(&state, &path_env, Some(pathext), false, 1_000, |name, p| {
            if name == "rust-analyzer" {
                probe_command_within(name, p, limit)
            } else {
                Probe::Up
            }
        });
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(res, [Probe::Unresponsive, Probe::Up, Probe::Down]);

        // Inside the TTL the answered indexer is served from the cache, the unanswered one is probed again.
        let calls = AtomicUsize::new(0);
        let again = probe_indexers_with(&state, &path_env, Some(pathext), false, 1_010, |_, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            Probe::Up
        });
        assert_eq!(again, [Probe::Up, Probe::Up, Probe::Down]);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn code_status_preserves_json_schema() {
        let t = tempfile::tempdir().unwrap();
        let v = code(t.path());
        if cfg!(feature = "code") {
            assert_eq!(v["built"], true);
            assert!(v["enabled"].is_boolean());
            assert_eq!(v["graphs"], 0);
            assert!(v["rust_indexer"].is_boolean());
            assert!(v["indexers"]["rust_analyzer"].is_boolean());
            assert!(v["indexers"]["scip_typescript"].is_boolean());
            assert!(v["indexers"]["scip_python"].is_boolean());
            assert!(v["indexers_not_responding"].is_array());
            assert!(v["language_modules"]["lang_cpp"].is_boolean());
        } else {
            assert_eq!(v["built"], false);
        }
    }

    #[cfg(feature = "code")]
    #[test]
    fn code_status_reports_lang_cpp_module_when_installed() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        assert_eq!(code(state)["language_modules"]["lang_cpp"], false);

        let plugin = footnote_code::plugin_path_in(state);
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(&plugin, b"fake-lang-cpp").unwrap();
        assert_eq!(code(state)["language_modules"]["lang_cpp"], true);
    }

    #[test]
    fn status_memory_returns_only_products_memory_and_matches_full_status_memory_block() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        #[cfg(feature = "memory")]
        {
            let db = state.join("memory.db");
            let c = crate::app::open(&db, true).unwrap();
            c.execute(
                "INSERT INTO sources(root, path, sha256, revision, status, extractor) VALUES ('r', 'p.md', 's', 1, 'indexed', 'md')",
                [],
            )
            .unwrap();
            let src_id = c.last_insert_rowid();
            c.execute(
                "INSERT INTO memories (source_id, kind, scope, observed_at) VALUES (?1, 'fact', 'global', date('now'))",
                rusqlite::params![src_id],
            )
            .unwrap();
        }

        let narrow = status_memory_in(state).unwrap();
        let full = status_in(state).unwrap();

        let top = narrow.as_object().unwrap();
        assert_eq!(top.len(), 1);
        assert!(top.contains_key("products"));
        let products = narrow["products"].as_object().unwrap();
        assert_eq!(products.len(), 1);
        assert!(products.contains_key("memory"));
        assert_eq!(narrow["products"]["memory"], full["products"]["memory"]);
    }

    #[cfg(feature = "memory")]
    #[test]
    fn status_poll_does_not_open_daemon_session() {
        #[cfg(not(windows))]
        use interprocess::local_socket::GenericFilePath;
        #[cfg(windows)]
        use interprocess::local_socket::GenericNamespaced;
        use interprocess::local_socket::{ListenerOptions, Stream, prelude::*};
        use std::sync::Arc;

        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let db = state.join("memory.db");
        crate::app::open(&db, true).unwrap();
        let endpoint = crate::daemon::endpoint_name(&db);

        let name = {
            #[cfg(windows)]
            {
                endpoint.clone().to_ns_name::<GenericNamespaced>().unwrap()
            }
            #[cfg(not(windows))]
            {
                state
                    .join(format!("{endpoint}.sock"))
                    .to_fs_name::<GenericFilePath>()
                    .unwrap()
            }
        };
        let listener = ListenerOptions::new()
            .name(name.clone())
            .create_sync()
            .unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let server = std::thread::spawn(move || {
            let _stream = listener.accept().unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
        });

        let lock_path = state.join(format!("{endpoint}.lock"));
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock.try_lock().unwrap();

        let narrow = status_memory_in(state).unwrap();
        assert_eq!(narrow["products"]["memory"]["daemon_running"], true);
        let full = status_in(state).unwrap();
        assert_eq!(full["products"]["memory"]["daemon_running"], true);
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            0,
            "status must not connect to the daemon listener"
        );

        drop(lock);
        let after_drop = status_memory_in(state).unwrap();
        assert_eq!(after_drop["products"]["memory"]["daemon_running"], false);

        // Unblock the listener thread cleanly without having opened any session during `status`.
        let _unblock = Stream::connect(name).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn embed_device_and_probe_cache_refuse_links_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-state");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join(DEVICE_FILE), "Vulkan").unwrap();
        write_cache_file(
            &real,
            &ProbeCache {
                path_key: "k".into(),
                entries: HashMap::new(),
            },
        );
        assert_eq!(read_embed_device(&real).as_deref(), Some("Vulkan"));
        assert!(read_cache_file(&real).is_some());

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
        assert!(read_embed_device(&linked).is_none());
        assert!(read_cache_file(&linked).is_none());

        for name in [DEVICE_FILE, PROBE_CACHE_FILE] {
            let f = std::fs::File::create(real.join(name)).unwrap();
            f.set_len(footnote_core::MAX_FILE + 1).unwrap();
        }
        assert!(read_embed_device(&real).is_none());
        assert!(read_cache_file(&real).is_none());
    }

    fn link_dir(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
    }

    #[test]
    fn enabled_fails_closed_for_all_products() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();

        for product in ["memory", "library", "code"] {
            assert!(enabled(state, product), "{product} default should be true");
            let file = state.join(format!("{product}.json"));

            std::fs::write(&file, r#"{"enabled": true}"#).unwrap();
            assert!(enabled(state, product), "{product} explicit true");

            std::fs::write(&file, r#"{"enabled": false}"#).unwrap();
            assert!(!enabled(state, product), "{product} explicit false");

            std::fs::write(&file, r#"{"enabled": "false"}"#).unwrap();
            assert!(
                !enabled(state, product),
                "{product} non-bool enabled must fail closed"
            );

            std::fs::write(&file, r#"{"enabled": 1}"#).unwrap();
            assert!(
                !enabled(state, product),
                "{product} numeric enabled must fail closed"
            );

            std::fs::write(&file, "{not-json").unwrap();
            assert!(
                !enabled(state, product),
                "{product} malformed json must fail closed"
            );
        }

        // Symlinked/junctioned state directory must fail closed for all three products.
        let real = dir.path().join("real-state");
        std::fs::create_dir_all(&real).unwrap();
        for product in ["memory", "library", "code"] {
            std::fs::write(real.join(format!("{product}.json")), r#"{"enabled": true}"#).unwrap();
        }
        let linked = dir.path().join("linked-state");
        link_dir(&real, &linked);
        for product in ["memory", "library", "code"] {
            assert!(
                !enabled(&linked, product),
                "{product} linked config must fail closed"
            );
        }
    }

    #[cfg(feature = "memory")]
    #[test]
    fn status_reports_broken_memory_config_in_memory_block() {
        let dir = tempfile::tempdir().unwrap();
        let malformed = dir.path().join("malformed");
        std::fs::create_dir_all(&malformed).unwrap();
        std::fs::write(malformed.join("memory.json"), "{bad json").unwrap();

        let full = status_in(&malformed).unwrap();
        let narrow = status_memory_in(&malformed).unwrap();
        for view in [&full, &narrow] {
            let mem = &view["products"]["memory"];
            assert_eq!(mem["built"], true);
            assert_eq!(mem["enabled"], false);
            assert!(
                mem["config_error"].as_str().is_some_and(|s| !s.is_empty()),
                "expected config_error in {mem}"
            );
        }

        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("memory.json"), r#"{"enabled": true}"#).unwrap();
        let linked = dir.path().join("linked");
        link_dir(&real, &linked);
        let linked_full = status_in(&linked).unwrap();
        assert_eq!(linked_full["products"]["memory"]["built"], true);
        assert_eq!(linked_full["products"]["memory"]["enabled"], false);
        assert!(
            linked_full["products"]["memory"]["config_error"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }

    #[cfg(feature = "memory")]
    #[test]
    fn recall_description_covers_every_keyword_only_reason() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let gguf = dir.path().join("gguf-model");
        let onnx = dir.path().join("onnx-model");
        std::fs::create_dir_all(&gguf).unwrap();
        std::fs::create_dir_all(&onnx).unwrap();
        std::fs::write(gguf.join("model.gguf"), b"stub").unwrap();
        std::fs::write(onnx.join("model.onnx"), b"stub").unwrap();

        assert_eq!(
            recall_description(&[], true, true, true),
            "keyword only: no model configured"
        );
        assert_eq!(
            recall_description(std::slice::from_ref(&onnx), false, true, true),
            "keyword only: memory.resident is false"
        );
        assert_eq!(
            recall_description(std::slice::from_ref(&missing), true, true, true),
            format!(
                "keyword only: model folder {} is missing",
                missing.display()
            )
        );
        assert_eq!(
            recall_description(std::slice::from_ref(&gguf), true, false, true),
            format!(
                "keyword only: model {} needs the GGUF runtime (`footnote plugins install gguf-runtime --yes`)",
                gguf.display()
            )
        );
        assert_eq!(
            recall_description(std::slice::from_ref(&onnx), true, true, false),
            format!(
                "keyword only: model {} needs the ONNX runtime (`footnote plugins install onnxruntime --yes`)",
                onnx.display()
            )
        );
        assert_eq!(
            recall_description(std::slice::from_ref(&gguf), true, true, false),
            "by meaning"
        );
        assert_eq!(
            recall_description(std::slice::from_ref(&onnx), true, false, true),
            "by meaning"
        );
    }

    #[cfg(feature = "memory")]
    #[test]
    fn status_memory_reports_resident_off_and_missing_model_folder() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let present = dir.path().join("present-model");
        std::fs::create_dir_all(&present).unwrap();
        let model = dir.path().join("missing-model");
        std::fs::write(
            state.join("memory.json"),
            json!({
                "enabled": true,
                "resident": false,
                "models": [present],
            })
            .to_string(),
        )
        .unwrap();
        let res = status_memory_in(state).unwrap();
        assert_eq!(
            res["products"]["memory"]["recall"],
            "keyword only: memory.resident is false"
        );

        std::fs::write(
            state.join("memory.json"),
            json!({
                "enabled": true,
                "resident": true,
                "models": [model],
            })
            .to_string(),
        )
        .unwrap();
        let res = status_memory_in(state).unwrap();
        assert_eq!(
            res["products"]["memory"]["recall"],
            format!("keyword only: model folder {} is missing", model.display())
        );
    }

    #[cfg(feature = "memory")]
    #[test]
    fn corrupt_memory_db_reports_error_without_failing_status() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        std::fs::write(state.join("memory.db"), b"not a sqlite database").unwrap();
        let res = status_memory_in(state).unwrap();
        assert!(
            res["products"]["memory"]["error"]
                .as_str()
                .is_some_and(|e| !e.is_empty()),
            "{res}"
        );
    }

    #[test]
    fn failing_separates_client_errors_from_server_failures() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let now = footnote_core::now_ms();
        let row = |span: &str, t: u64, ok: bool, kind: Option<&str>| {
            let mut v = json!({"span": span, "t": t, "pid": 1, "ms": 1.0, "ok": ok});
            if let Some(k) = kind {
                v["err_kind"] = json!(k);
            }
            v.to_string()
        };
        let mut lines: Vec<String> = (0..5)
            .map(|i| row("mcp.footnote_code", now - i, false, Some("invalid_input")))
            .collect();
        lines.extend(
            (0..2).map(|i| row("mcp.footnote_code", now - 10 - i, false, Some("not_found"))),
        );
        lines.extend((0..29).map(|i| row("mcp.footnote_code", now - 20 - i, true, None)));
        std::fs::write(state.join("metrics.jsonl"), lines.join("\n") + "\n").unwrap();

        let only_client = failing(state);
        assert!(only_client["summary"].is_null(), "{only_client}");
        assert_eq!(only_client["steps"], json!([]), "{only_client}");
        assert_eq!(
            only_client["client_errors"],
            json!([{"step": "mcp.footnote_code", "count": 7, "runs": 36}]),
            "{only_client}"
        );

        // Once 3 real internal failures occur, only those appear in `summary`/`steps`.
        lines.extend(
            (0..3).map(|i| row("mcp.footnote_code", now - 100 - i, false, Some("internal"))),
        );
        std::fs::write(state.join("metrics.jsonl"), lines.join("\n") + "\n").unwrap();
        let mixed = failing(state);
        assert_eq!(
            mixed["summary"], "mcp.footnote_code failed 3 of 39 times in the last 24 hours",
            "{mixed}"
        );
        assert_eq!(mixed["steps"][0]["failed"], 3, "{mixed}");
        assert_eq!(mixed["client_errors"][0]["count"], 7, "{mixed}");
    }
}
