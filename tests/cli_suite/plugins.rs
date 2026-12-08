//! `footnote plugins` (#388): listing, the consent offer, company policy, and an offline install, check and removal of the
//! GPU add-on through the plugin manager.
use assert_cmd::Command;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

const GPU_ENV: [(&str, &str); 2] = [
    ("FOOTNOTE_DISCRETE_GPU", "AMD Radeon RX 6800"),
    ("FOOTNOTE_VULKAN_LOADER", "1"),
];

fn dll_name() -> String {
    format!(
        "{}ggml-vulkan{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

fn run(state: &Path, policy: &Path, envs: &[(&str, &str)], args: &[&str]) -> (bool, Value) {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    cmd.env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", policy);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd
        .args(args)
        .timeout(Duration::from_secs(60))
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON stdout ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.success(), v)
}

/// A throwaway release key: a `.sig` for `asset` at `version` over `sha256`, and the public key in hex.
fn sign(asset: &str, version: &str, sha256: &str) -> (String, String) {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let public = pair.public_key().as_ref();
    let kid = footnote_core::hex_lower(&footnote_core::Sha256::digest(public)[..8]);
    let payload = format!(
        "footnote-sig-v1\nkey_id={kid}\nasset={asset}\nversion={version}\nsha256={sha256}\n"
    );
    let sig = footnote_core::hex_lower(pair.sign(payload.as_bytes()).as_ref());
    (
        format!("{payload}sig={sig}\n"),
        footnote_core::hex_lower(public),
    )
}

#[test]
fn list_offer_and_policy_fetch_nothing() {
    let t = tempfile::tempdir().unwrap();
    let (state, policy) = (t.path().join("state"), t.path().join("policy.json"));
    // Any request to this address would show up as a pending connection.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let release = format!("http://{}/release", listener.local_addr().unwrap());
    let envs = [("FOOTNOTE_GPU_RELEASE_URL", release.as_str())];

    let (ok, listed) = run(&state, &policy, &envs, &["plugins"]);
    assert!(ok, "{listed}");
    let gpu = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "gpu-vulkan")
        .unwrap_or_else(|| panic!("no gpu-vulkan in {listed}"));
    assert_eq!(gpu["installed"], false);
    assert_eq!(gpu["required_abi_version"], 1);
    assert_eq!(gpu["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(gpu["policy"]["action"], "allow");
    assert_eq!(gpu["job_kind"], "gpu.download");

    let (ok, offer) = run(
        &state,
        &policy,
        &envs,
        &["plugins", "install", "gpu-vulkan"],
    );
    assert!(ok, "{offer}");
    assert_eq!(offer["needs_consent"], true);
    assert_eq!(offer["installed"], false);
    assert_eq!(offer["plugin"]["name"], "Vulkan GPU acceleration");
    assert_eq!(offer["plugin"]["size_bytes"], 44_000_000);
    assert!(
        offer["plugin"]["source"]
            .as_str()
            .unwrap()
            .starts_with("https://")
    );
    assert_eq!(
        offer["plugin"]["command"],
        "footnote plugins install gpu-vulkan --yes"
    );
    assert_eq!(offer["plugin"]["job_kind"], "gpu.download");
    assert!(listener.accept().is_err(), "the offer made a request");
    assert!(!state.join("gpu").exists());

    std::fs::write(
        &policy,
        r#"{"plugins": {"*": {"action": "forbid", "reason": "managed machines prohibit side downloads"}}}"#,
    )
    .unwrap();
    let (ok, refused) = run(
        &state,
        &policy,
        &[&envs[..], &GPU_ENV[..]].concat(),
        &["plugins", "install", "gpu-vulkan", "--yes"],
    );
    assert!(!ok);
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("managed machines"),
        "{refused}"
    );
    let (_, listed) = run(&state, &policy, &envs, &["plugins", "list"]);
    assert_eq!(listed["plugins"][0]["policy"]["action"], "forbid");
    assert!(
        listener.accept().is_err(),
        "a forbidden plugin made a request"
    );
}

#[test]
fn offline_install_verify_status_and_remove() {
    let t = tempfile::tempdir().unwrap();
    let (state, policy) = (t.path().join("state"), t.path().join("policy.json"));
    let version = env!("CARGO_PKG_VERSION");
    let bytes = b"offline vulkan module bytes";
    let file = t.path().join("download").join(dll_name());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, bytes).unwrap();
    let (sig, public) = sign(&dll_name(), version, &footnote_core::hash(bytes));
    let sig_path = t.path().join("module.sig");
    std::fs::write(&sig_path, sig).unwrap();
    // Debug builds trust a test key only beside a test release address; nothing listens there.
    let mut envs = vec![
        ("FOOTNOTE_GPU_RELEASE_URL", "http://127.0.0.1:1/never"),
        ("FOOTNOTE_TEST_RELEASE_PUBKEY", public.as_str()),
    ];
    envs.extend(GPU_ENV);
    let file_arg = file.to_str().unwrap();

    // Without a signature the file is refused.
    let (ok, refused) = run(
        &state,
        &policy,
        &envs,
        &[
            "plugins",
            "install",
            "gpu-vulkan",
            "--yes",
            "--from",
            file_arg,
        ],
    );
    assert!(!ok);
    assert!(
        refused["error"].as_str().unwrap().contains("signature"),
        "{refused}"
    );
    assert!(!state.join("gpu").join(dll_name()).exists());

    let (ok, out) = run(
        &state,
        &policy,
        &envs,
        &[
            "plugins",
            "install",
            "gpu-vulkan",
            "--yes",
            "--from",
            file_arg,
            "--sig",
            sig_path.to_str().unwrap(),
        ],
    );
    assert!(ok, "{out}");
    assert_eq!(out["installed"], true);
    assert_eq!(out["result"]["enabled"], true);
    assert_eq!(out["plugin"]["verified"], true);
    assert_eq!(
        std::fs::read(state.join("gpu").join(dll_name())).unwrap(),
        bytes
    );

    let (ok, verified) = run(&state, &policy, &envs, &["plugins", "verify", "gpu-vulkan"]);
    assert!(ok, "{verified}");
    assert_eq!(verified["verified"], true);

    let (ok, status) = run(&state, &policy, &envs, &["status"]);
    assert!(ok, "{status}");
    assert_eq!(status["plugins"][0]["id"], "gpu-vulkan");
    assert_eq!(status["plugins"][0]["verified"], true);

    // A file changed on disk no longer verifies.
    std::fs::write(state.join("gpu").join(dll_name()), b"swapped").unwrap();
    let (ok, bad) = run(&state, &policy, &envs, &["plugins", "verify", "gpu-vulkan"]);
    assert!(!ok);
    assert!(bad["error"].as_str().unwrap().contains("SHA-256"), "{bad}");

    let (ok, removed) = run(&state, &policy, &envs, &["plugins", "remove", "gpu-vulkan"]);
    assert!(ok, "{removed}");
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["enabled"], false);
    assert!(!state.join("gpu").join(dll_name()).exists());
    assert!(!state.join("plugins").join("gpu-vulkan").exists());
}
