//! Integration tests for `footnote gpu` and `footnote status` / `footnote options` readiness (#677).
use assert_cmd::Command;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::time::Duration;

fn sha256_hex(bytes: &[u8]) -> String {
    footnote_core::hash(bytes)
}

fn generate_test_key() -> (Vec<u8>, String) {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
        .unwrap()
        .as_ref()
        .to_vec();
    let pub_hex = footnote_core::hex_lower(
        Ed25519KeyPair::from_pkcs8(&pkcs8)
            .unwrap()
            .public_key()
            .as_ref(),
    );
    (pkcs8, pub_hex)
}

fn sign_release_sig(pkcs8: &[u8], asset: &str, version: &str, sha256: &str) -> String {
    let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8).unwrap();
    let kid =
        footnote_core::hex_lower(&footnote_core::Sha256::digest(pair.public_key().as_ref())[..8]);
    let v = version.trim().strip_prefix('v').unwrap_or(version.trim());
    let payload =
        format!("footnote-sig-v1\nkey_id={kid}\nasset={asset}\nversion={v}\nsha256={sha256}\n");
    let sig = pair.sign(payload.as_bytes());
    format!("{payload}sig={}\n", footnote_core::hex_lower(sig.as_ref()))
}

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
        .timeout(Duration::from_secs(30))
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

fn spawn_release_server(
    dll_bytes: Vec<u8>,
    checksum: String,
    sig_text: Option<String>,
    include_assets: bool,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let name = dll_name();
    let sha_name = format!("{name}.sha256");
    let sig_name = format!("{name}.sig");
    let assets = if include_assets {
        let mut links = vec![
            json!({"name": name, "direct_asset_url": format!("{base}/dll")}),
            json!({"name": sha_name, "direct_asset_url": format!("{base}/sha")}),
        ];
        if sig_text.is_some() {
            links.push(json!({"name": sig_name, "direct_asset_url": format!("{base}/sig")}));
        }
        json!({"links": links})
    } else {
        json!({"links": []})
    };
    let release_json =
        json!({"tag_name": format!("v{}", env!("CARGO_PKG_VERSION")), "assets": assets})
            .to_string()
            .into_bytes();
    let sha_body = format!("{checksum}  {name}\n").into_bytes();
    let sig_body = sig_text.unwrap_or_default().into_bytes();

    let handle = std::thread::spawn(move || {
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
            let (status, body): (&str, &[u8]) = match path {
                "/release" => ("200 OK", &release_json),
                "/sha" => ("200 OK", &sha_body),
                "/sig" => ("200 OK", &sig_body),
                "/dll" => ("200 OK", &dll_bytes),
                _ => ("404 Not Found", b"not found"),
            };
            let hdr = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    (base, handle)
}

fn stop_server(base: &str, handle: std::thread::JoinHandle<()>) {
    let _ = std::net::TcpStream::connect(base.trim_start_matches("http://")).map(|mut s| {
        let _ = s.write_all(b"GET /__stop HTTP/1.1\r\nHost: localhost\r\n\r\n");
    });
    let _ = handle.join();
}

#[test]
fn gpu_readiness_missing_driver_download_verify_mismatch_and_toggle_off() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let policy = t.path().join("policy.json");
    std::fs::create_dir_all(&state).unwrap();
    let (pkcs8, pub_hex) = generate_test_key();
    let (other_pkcs8, _) = generate_test_key();
    let version = env!("CARGO_PKG_VERSION");

    // 1. Missing driver despite discrete GPU: status explains why, gpu enable downloads nothing.
    let (ok, status) = run(
        &state,
        &policy,
        &[
            ("FOOTNOTE_DISCRETE_GPU", "AMD Radeon RX 6800"),
            ("FOOTNOTE_VULKAN_LOADER", "0"),
        ],
        &["status"],
    );
    assert!(ok, "{status}");
    assert_eq!(status["embedding_device"]["discrete_gpu"], true);
    assert_eq!(status["embedding_device"]["gpu_name"], "AMD Radeon RX 6800");
    assert_eq!(status["embedding_device"]["vulkan_driver"], false);
    assert_eq!(status["embedding_device"]["addon_installed"], false);
    assert_eq!(status["embedding_device"]["enabled"], false);
    assert!(
        status["embedding_device"]["detail"]
            .as_str()
            .unwrap()
            .contains("vulkan-1.dll"),
        "{status}"
    );

    let (ok, err_v) = run(
        &state,
        &policy,
        &[
            ("FOOTNOTE_DISCRETE_GPU", "AMD Radeon RX 6800"),
            ("FOOTNOTE_VULKAN_LOADER", "0"),
            ("FOOTNOTE_GPU_RELEASE_URL", "http://127.0.0.1:1/never"),
        ],
        &["gpu", "enable"],
    );
    assert!(!ok);
    assert!(
        err_v["error"].as_str().unwrap().contains("driver"),
        "{err_v}"
    );
    assert!(!state.join("gpu").join(dll_name()).exists());

    // 2. Options exposes library.embed_gpu (default false).
    let (ok, opts) = run(&state, &policy, &[], &["options"]);
    assert!(ok);
    let gpu_opt = opts["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "library.embed_gpu")
        .unwrap();
    assert_eq!(gpu_opt["value"], false);

    // 3. SHA-256 mismatch (even with a signed checksum) cleans up .part and fails.
    let bad_sum = "f".repeat(64);
    let bad_sig = sign_release_sig(&pkcs8, &dll_name(), version, &bad_sum);
    let (bad_base, bad_srv) =
        spawn_release_server(b"corrupt-dll".to_vec(), bad_sum, Some(bad_sig), true);
    let release_url = format!("{bad_base}/release");
    let (ok, bad_out) = run(
        &state,
        &policy,
        &[
            ("FOOTNOTE_DISCRETE_GPU", "AMD Radeon RX 6800"),
            ("FOOTNOTE_VULKAN_LOADER", "1"),
            ("FOOTNOTE_GPU_RELEASE_URL", &release_url),
            ("FOOTNOTE_TEST_RELEASE_PUBKEY", &pub_hex),
        ],
        &["gpu", "enable"],
    );
    stop_server(&bad_base, bad_srv);
    assert!(!ok);
    assert!(
        bad_out["error"].as_str().unwrap().contains("SHA-256"),
        "{bad_out}"
    );
    assert!(!state.join("gpu").join(dll_name()).exists());
    assert!(
        !state
            .join("gpu")
            .join(format!("{}.part", dll_name()))
            .exists()
    );

    // 3b. Tampered DLL with matching .sha256 but missing or untrusted .sig is refused before keeping anything.
    let tampered = b"tampered-vulkan-backend-dll".to_vec();
    let tampered_sum = sha256_hex(&tampered);
    let untrusted_sig = sign_release_sig(&other_pkcs8, &dll_name(), version, &tampered_sum);
    for (case, sig) in [("missing", None), ("untrusted", Some(untrusted_sig))] {
        let (srv_base, srv) =
            spawn_release_server(tampered.clone(), tampered_sum.clone(), sig, true);
        let url = format!("{srv_base}/release");
        let (ok, err_sig) = run(
            &state,
            &policy,
            &[
                ("FOOTNOTE_DISCRETE_GPU", "AMD Radeon RX 6800"),
                ("FOOTNOTE_VULKAN_LOADER", "1"),
                ("FOOTNOTE_GPU_RELEASE_URL", &url),
                ("FOOTNOTE_TEST_RELEASE_PUBKEY", &pub_hex),
            ],
            &["gpu", "enable"],
        );
        stop_server(&srv_base, srv);
        assert!(!ok, "{case} should fail");
        assert!(
            err_sig["error"].as_str().unwrap().contains("signature"),
            "{case}: {err_sig}"
        );
        assert!(!state.join("gpu").join(dll_name()).exists());
    }

    // 4. Valid SHA-256 and valid signature downloads, verifies, places module, enables setting, and status reflects it.
    let payload = b"valid-vulkan-backend-dll".to_vec();
    let sum = sha256_hex(&payload);
    let good_sig = sign_release_sig(&pkcs8, &dll_name(), version, &sum);
    let (good_base, good_srv) =
        spawn_release_server(payload.clone(), sum.clone(), Some(good_sig), true);
    let release_url = format!("{good_base}/release");
    let (ok, good_out) = run(
        &state,
        &policy,
        &[
            ("FOOTNOTE_DISCRETE_GPU", "AMD Radeon RX 6800"),
            ("FOOTNOTE_VULKAN_LOADER", "1"),
            ("FOOTNOTE_GPU_RELEASE_URL", &release_url),
            ("FOOTNOTE_TEST_RELEASE_PUBKEY", &pub_hex),
        ],
        &["gpu", "enable"],
    );
    stop_server(&good_base, good_srv);
    assert!(ok, "{good_out}");
    assert_eq!(good_out["enabled"], true);
    assert_eq!(good_out["sha256"], sum);
    assert!(good_out["signature_key_id"].as_str().is_some());
    assert_eq!(
        std::fs::read(state.join("gpu").join(dll_name())).unwrap(),
        payload
    );

    let (ok, status_on) = run(
        &state,
        &policy,
        &[
            ("FOOTNOTE_DISCRETE_GPU", "AMD Radeon RX 6800"),
            ("FOOTNOTE_VULKAN_LOADER", "1"),
        ],
        &["status"],
    );
    assert!(ok, "{status_on}");
    assert_eq!(status_on["embedding_device"]["addon_installed"], true);
    assert_eq!(status_on["embedding_device"]["enabled"], true);

    // 5. Toggle off removes the module and disables the setting; restart succeeds cleanly.
    let (ok, off_out) = run(&state, &policy, &[], &["gpu", "disable"]);
    assert!(ok, "{off_out}");
    assert_eq!(off_out["enabled"], false);
    assert_eq!(off_out["removed"], true);
    assert!(!state.join("gpu").join(dll_name()).exists());

    let (ok, restart_out) = run(&state, &policy, &[], &["gpu", "restart"]);
    assert!(ok, "{restart_out}");
    assert_eq!(restart_out["stopped"], 0);

    // 6. Company policy forcing library.embed_gpu = false blocks enable.
    std::fs::write(
        &policy,
        r#"{"options": {"library.embed_gpu": {"value": false, "reason": "managed laptops keep GPU free"}}}"#,
    )
    .unwrap();
    let (ok, locked_out) = run(
        &state,
        &policy,
        &[
            ("FOOTNOTE_DISCRETE_GPU", "AMD Radeon RX 6800"),
            ("FOOTNOTE_VULKAN_LOADER", "1"),
            ("FOOTNOTE_GPU_RELEASE_URL", "http://127.0.0.1:1/never"),
        ],
        &["gpu", "enable"],
    );
    assert!(!ok);
    assert!(
        locked_out["error"]
            .as_str()
            .unwrap()
            .contains("managed laptops"),
        "{locked_out}"
    );
}
