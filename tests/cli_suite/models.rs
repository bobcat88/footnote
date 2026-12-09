use assert_cmd::Command;
use serde_json::Value;
use std::{fs, path::Path, time::Duration};

fn models(state: &Path, args: &[&str]) -> Value {
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .arg("models")
        .args(args)
        .timeout(Duration::from_secs(30))
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

/// Offline: an installed model is a folder with a manifest; downloads are checked by hand (`footnote models install`).
#[test]
fn use_and_remove_protect_the_models_memory_relies_on() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();

    let list = models(state, &["list"]);
    let names: Vec<&str> = list["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"bekko-a8m") && names.contains(&"gte-small"),
        "{list}"
    );
    assert!(
        models(state, &["install", "nope"])["error"]
            .as_str()
            .unwrap()
            .contains("unknown model")
    );

    // The French model shows its licence; without llama.cpp compiled in, installing it is refused before any download.
    assert!(
        list["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "jina-v5-nano"
                && m["license"] == "CC-BY-NC-4.0 (no commercial use)"),
        "{list}"
    );
    // Footnote One is free for companies too: every model states its licence (checked on Hugging Face, 17 Nov 2026).
    assert!(
        list["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["license"].is_string()),
        "{list}"
    );
    if !cfg!(feature = "llama") {
        assert!(
            models(state, &["install", "jina-v5-nano"])["error"]
                .as_str()
                .unwrap()
                .contains("does not include")
        );
        assert!(!state.join("models/jina-v5-nano").exists());
    } else {
        // #458: a GGUF model first offers the GGUF runtime (version, size, files); without --yes nothing is downloaded.
        let offer = models(state, &["install", "jina-v5-nano"]);
        assert_eq!(offer["needs_consent"], true, "{offer}");
        assert_eq!(offer["runtime"]["id"], "gguf-runtime", "{offer}");
        assert_eq!(
            offer["runtime"]["version"],
            env!("CARGO_PKG_VERSION"),
            "{offer}"
        );
        assert!(
            offer["runtime"]["size_bytes"].as_u64().unwrap() > 0,
            "{offer}"
        );
        assert_eq!(
            offer["command"],
            "footnote models install jina-v5-nano --yes"
        );
        assert!(!state.join("models/jina-v5-nano").exists());
        assert!(!state.join("plugins/gguf-runtime").exists());
        assert_eq!(list["gguf_runtime"]["ready"], false, "{list}");
    }
    // The default ONNX models never need the GGUF runtime.
    assert_eq!(list["gguf_runtime"]["ready"], false, "{list}");

    // Not installed: refused, nothing written.
    assert!(
        models(state, &["use", "gte-small"])["error"]
            .as_str()
            .unwrap()
            .contains("not installed")
    );
    assert!(!state.join("memory.json").exists());

    let installed = state.join("models/gte-small");
    fs::create_dir_all(&installed).unwrap();
    fs::write(installed.join("manifest.json"), "{}").unwrap();
    fs::write(state.join("memory.json"), r#"{"every_turns": 5}"#).unwrap();
    let used = models(state, &["use", "gte-small"]);
    assert_eq!(used["memory_models"].as_array().unwrap().len(), 1, "{used}");
    let settings: Value =
        serde_json::from_slice(&fs::read(state.join("memory.json")).unwrap()).unwrap();
    assert_eq!(settings["every_turns"], 5, "other settings must survive");
    assert!(
        models(state, &["list"])["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "gte-small"
                && m["installed"] == true
                && m["used_by_memory"] == true)
    );

    // In use: refused; once memory uses something else, removed.
    assert!(
        models(state, &["remove", "gte-small"])["error"]
            .as_str()
            .unwrap()
            .contains("used by Footnote Memory")
    );
    let other = state.join("models/minilm");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("manifest.json"), "{}").unwrap();
    models(state, &["use", "minilm"]);
    assert_eq!(models(state, &["remove", "gte-small"])["removed"], true);
    assert!(!installed.exists());

    let rec = models(state, &["recommend"]);
    assert!(
        rec["hardware"]["cpu_threads"].as_u64().unwrap() > 0,
        "{rec}"
    );
    assert_eq!(rec["recommended"][0], "bekko-a8m");

    let rec_fr = models(state, &["recommend", "--language", "fr"]);
    assert_eq!(rec_fr["language"], "fr", "{rec_fr}");
    assert_eq!(rec_fr["commercial_only"], false, "{rec_fr}");
    assert!(
        rec_fr["consider"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "jina-v5-nano"),
        "{rec_fr}"
    );

    let rec_comm = models(state, &["recommend", "--language", "fr", "--commercial"]);
    assert_eq!(rec_comm["commercial_only"], true, "{rec_comm}");
    assert!(
        rec_comm["consider"].as_array().unwrap().is_empty(),
        "{rec_comm}"
    );
    assert_eq!(rec_comm["recommended"][0], "bekko-a8m");
    assert_eq!(rec_comm["playbook"], "docs/MODELS.md");
    assert!(
        rec_comm["matrix"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "minilm" && m["commercial_ok"] == true),
        "{rec_comm}"
    );
}

/// #657: `models list` and `status` say which device embeds documents, and the probe never starts a GPU the setting forbids.
#[test]
fn the_device_that_embeds_documents_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();

    let list = models(state, &["list"]);
    let device = &list["embedding_device"];
    assert_eq!(device["queries"], "cpu", "{list}");
    // a fresh state folder has no Vulkan module (#677), whatever the build
    assert_eq!(device["documents"], "cpu", "{device}");
    assert!(
        device["detail"].as_str().unwrap().contains("not installed"),
        "{device}"
    );

    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("FOOTNOTE_EMBED_DEVICE", "cpu")
        .arg("status")
        .timeout(Duration::from_secs(30))
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["embedding_device"]["cpu_forced"], true, "{status}");
    assert_eq!(status["embedding_device"]["queries"], "CPU", "{status}");
    assert!(status["embedding_device"]["last_run"].is_null(), "{status}");
}
