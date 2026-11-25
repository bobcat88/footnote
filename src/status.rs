//! `footnote status`: what is installed, on, registered and running, and what memory did this week (the launcher's overview;
//! visibility principle: the user sees that memory is used).
use anyhow::Result;
use serde_json::{Value, json};
use std::path::Path;

pub fn status() -> Result<Value> {
    let state = crate::state::state_dir()?;
    let policy = footnote_core::config::policy_path();
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "state_dir": state,
        "policy_file": policy.as_ref().filter(|p| p.exists()),
        "products": {
            "library": {"built": cfg!(feature = "library"), "enabled": enabled(&state, "library"),
                        "corpora": crate::find::corpora(&state).iter().map(|p| json!({"path": p, "exists": p.exists()})).collect::<Vec<_>>()},
            "memory": memory(&state)?,
            "code": code(&state),
        },
        "models": crate::models::list(&state)?,
        "embedding_device": embedding_device(&state),
        // Steps that failed again and again in the last 24 hours (#517), from metrics.jsonl when `memory.metrics` is on.
        "failing": failing(&state),
    }))
}

const DEVICE_FILE: &str = "embed-device.txt";

/// A bulk embedding run (the docs worker, `rebuild-embeddings`) leaves what embedded its documents, so `status` can say it without
/// probing the machine (#657).
pub fn note_embed_device(state: &Path) {
    if let Some(used) = footnote_search::device::used() {
        let _ = std::fs::write(state.join(DEVICE_FILE), used);
    }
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
        "last_run": std::fs::read_to_string(state.join(DEVICE_FILE)).ok(),
        "queries": "CPU",
    })
}

/// Repeated recent failures with a one-line verdict, so a silent breakage (#515: every embed failed for a day) shows up.
fn failing(state: &Path) -> Value {
    let steps = footnote_core::metrics::recent_failures(state);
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
    json!({"summary": summary, "steps": steps})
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
    let probe = |bin: &str| {
        std::process::Command::new(bin)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let rust = probe("rust-analyzer");
    let ts = probe("scip-typescript");
    let py = probe("scip-python");
    json!({
        "built": true,
        "enabled": enabled,
        "graphs": graphs,
        "rust_indexer": rust,
        "indexers": {
            "rust_analyzer": rust,
            "scip_typescript": ts,
            "scip_python": py,
        }
    })
}

/// A product's on/off switch as the user or company policy set it (on by default).
fn enabled(state: &Path, product: &str) -> bool {
    footnote_core::config::product_settings(state, product)
        .map_or(true, |v| v["enabled"].as_bool().unwrap_or(true))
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
    let settings = footnote_core::config::product_settings(state, "memory")?;
    let db = memory_db(state)?;
    let mut out = json!({
        "built": true,
        "enabled": settings["enabled"].as_bool().unwrap_or(true),
        "db": db,
        "encrypted": crate::app::personal_dir(&db).is_some(),
        "agents": crate::install::memory_registrations()?,
        "daemon_running": crate::daemon::connect(&db).is_ok(),
    });
    let models: Vec<std::path::PathBuf> =
        serde_json::from_value(settings["models"].clone()).unwrap_or_default();
    out["recall"] = match crate::hook::unloadable_model(&models) {
        Some(m) => json!(format!(
            "keyword only: model {} needs a build with llama",
            m.display()
        )),
        None if models.is_empty() => json!("keyword only: no model configured"),
        None => json!("by meaning"),
    };
    if db.exists() {
        let c = crate::app::open(&db, false)?;
        let live = "FROM memories m JOIN sources s ON s.id=m.source_id WHERE s.status='indexed'";
        out["bytes"] = json!(std::fs::metadata(&db)?.len());
        out["memories"] = json!(c.query_row(&format!("SELECT count(*) {live}"), [], |r| {
            r.get::<_, i64>(0)
        })?);
        out["saved_last_7_days"] = json!(c.query_row(
            &format!("SELECT count(*) {live} AND m.observed_at >= date('now','-7 days')"),
            [],
            |r| r.get::<_, i64>(0)
        )?);
    }
    out["recalls_last_7_days"] = recalls_last_week(state);
    out["clean"] = crate::clean::status(state);
    Ok(out)
}

/// Prompts that received memories this week, from the hook's activity log.
#[cfg(feature = "memory")]
fn recalls_last_week(state: &Path) -> Value {
    let Ok(text) = std::fs::read_to_string(state.join("memory-hook/activity.jsonl")) else {
        return json!(0);
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let since = now_ms.saturating_sub(7 * 24 * 3600 * 1000);
    let n = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["event"] == "recall" && v["t"].as_u64().is_some_and(|t| t >= since))
        .count();
    json!(n)
}
