//! Selectable GGUF runtime providers (#1256).

use super::*;
use crate::plugins::providers::{add, list, probe_runtime, remove, reset, select};

const ENGINE: &str = "0.17.0";

fn slot_spec() -> PluginSpec {
    PluginSpec {
        id: "gguf-runtime",
        ..multi_spec(ENGINE)
    }
}

fn loads(_: &[PathBuf], _: &str) -> Result<()> {
    Ok(())
}

fn idle(_: &Path) -> bool {
    false
}

/// What goes into a package; each file's bytes name the provider.
struct Package {
    id: &'static str,
    abi: u32,
    notice: &'static str,
    libraries: Option<Vec<(&'static str, Vec<u8>)>>,
}

fn package(id: &'static str) -> Package {
    Package {
        id,
        abi: ABI,
        notice: "license.txt",
        libraries: None,
    }
}

/// The runtime ABI the test slot declares.
const ABI: u32 = ABI_VERSION;

/// Write a signed package folder and return it.
fn write_package(f: &Fixture, pkcs8: &[u8], spec: &PluginSpec, p: Package) -> PathBuf {
    let dir = f
        .dir
        .path()
        .join(format!("pkg-{}", p.id.replace(['.', '/'], "_")));
    std::fs::create_dir_all(&dir).unwrap();
    let sign = |name: &str, bytes: &[u8]| {
        let sig = sign_detached(pkcs8, name, ENGINE, &footnote_core::hash(bytes)).unwrap();
        std::fs::write(dir.join(name), bytes).unwrap();
        std::fs::write(dir.join(format!("{name}.sig")), sig).unwrap();
    };
    let libraries = p.libraries.unwrap_or_else(|| {
        spec.files()
            .into_iter()
            .map(|n| (n, format!("{n} of {}", p.id).into_bytes()))
            .collect()
    });
    let entries: Vec<Value> = libraries
        .iter()
        .map(|(name, bytes)| {
            sign(name, bytes);
            json!({"id": spec.id, "platform": current_platform(), "asset": name, "version": ENGINE,
                "abi_version": p.abi, "size": bytes.len(), "sha256": footnote_core::hash(bytes)})
        })
        .collect();
    let notice = b"Vendor license";
    std::fs::write(dir.join("license.txt"), notice).unwrap();
    let manifest = json!({"format": 1, "version": ENGINE, "plugins": entries, "provider": {
        "id": p.id, "name": format!("Runtime {}", p.id),
        "license_notice": {"file": p.notice, "sha256": footnote_core::hash(notice)},
        "benchmark": {"texts_per_second": 42},
    }});
    sign(MANIFEST_NAME, manifest.to_string().as_bytes());
    dir
}

fn add_package(f: &Fixture, p: Package) -> Result<Value> {
    let spec = slot_spec();
    let dir = write_package(f, &f.pkcs8, &spec, p);
    add(&f.state(), &spec, &dir, None, true, &f.ctx())
}

fn install_default(f: &Fixture, spec: &PluginSpec) {
    let src = f.dir.path().join("default");
    std::fs::create_dir_all(&src).unwrap();
    for name in spec.files() {
        let bytes = format!("{name} default").into_bytes();
        std::fs::write(src.join(name), &bytes).unwrap();
        std::fs::write(src.join(format!("{name}.sig")), signed_as(f, name, &bytes)).unwrap();
    }
    install_file(&f.state(), spec, &src.join(spec.asset_name), None, &f.ctx()).unwrap();
}

fn signed_as(f: &Fixture, name: &str, bytes: &[u8]) -> String {
    sign_detached(&f.pkcs8, name, ENGINE, &footnote_core::hash(bytes)).unwrap()
}

/// Every file of the runtime folder holds the bytes of `who`, and the receipt verifies.
fn assert_slot(f: &Fixture, spec: &PluginSpec, who: &str) {
    for name in spec.files() {
        let want = if who == "default" {
            format!("{name} default")
        } else {
            format!("{name} of {who}")
        };
        assert_eq!(
            std::fs::read(spec.file_path(&f.state(), name)).unwrap(),
            want.into_bytes(),
            "{name}"
        );
    }
    let receipt = verify_readonly(&f.state(), spec, Some(f.policy())).unwrap();
    assert_eq!(
        receipt.provider.as_deref(),
        (who != "default").then_some(who)
    );
}

fn switch(f: &Fixture, id: &str) -> Result<Value> {
    select(&f.state(), &slot_spec(), id, &f.ctx(), &loads, idle)
}

#[test]
fn providers_coexist_and_are_switched_listed_and_reset() {
    let (f, spec) = (Fixture::new(), slot_spec());
    install_default(&f, &spec);
    assert_eq!(add_package(&f, package("acme")).unwrap()["added"], true);
    assert_eq!(add_package(&f, package("other")).unwrap()["added"], true);
    assert_slot(&f, &spec, "default");

    for id in ["acme", "other", "acme"] {
        assert_eq!(switch(&f, id).unwrap()["active"], id);
        assert_slot(&f, &spec, id);
    }

    let listed = list_in(&f.state(), std::slice::from_ref(&spec), &f.ctx());
    let gguf = &listed["gguf_providers"];
    assert_eq!(gguf["active"], "acme", "{listed}");
    let rows = gguf["providers"].as_array().unwrap();
    let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["gguf-runtime", "acme", "other"]);
    assert_eq!(rows[0]["installed"], true);
    assert_eq!(rows[1]["active"], true);
    assert_eq!(rows[1]["trust"], "release");
    assert_eq!(rows[1]["benchmark"]["texts_per_second"], 42);
    let notice = rows[1]["license_notice"].as_str().unwrap();
    assert_eq!(std::fs::read(notice).unwrap(), b"Vendor license");

    let err = remove(&f.state(), &spec, "acme").unwrap_err();
    assert!(err.to_string().contains("is active"), "{err:#}");
    remove(&f.state(), &spec, "other").unwrap();

    // Selecting the default id and `reset` are the same operation.
    assert_eq!(
        switch(&f, "gguf-runtime").unwrap()["default_installed"],
        true
    );
    assert_slot(&f, &spec, "default");
    let again = reset(&f.state(), &spec, &loads, idle).unwrap();
    assert_eq!(again["changed"], false);
}

#[test]
fn reset_without_a_kept_default_removes_the_provider_files() {
    let (f, spec) = (Fixture::new(), slot_spec());
    add_package(&f, package("acme")).unwrap();
    switch(&f, "acme").unwrap();
    let out = reset(&f.state(), &spec, &loads, idle).unwrap();
    assert_eq!(out["default_installed"], false, "{out}");
    assert!(!receipt_path(&f.state(), spec.id).exists());
    assert!(!spec.binary_path(&f.state()).exists());
    // The added package stays and can be selected again.
    switch(&f, "acme").unwrap();
    assert_slot(&f, &spec, "acme");
}

#[test]
fn a_failed_load_or_abi_check_changes_nothing() {
    let (f, spec) = (Fixture::new(), slot_spec());
    install_default(&f, &spec);
    add_package(&f, package("acme")).unwrap();
    let before = std::fs::read(receipt_path(&f.state(), spec.id)).unwrap();
    let refuses = |_: &[PathBuf], _: &str| -> Result<()> { anyhow::bail!("ABI 2") };
    let err = select(&f.state(), &spec, "acme", &f.ctx(), &refuses, idle).unwrap_err();
    assert!(format!("{err:#}").contains("ABI 2"), "{err:#}");
    // The real probe refuses files that are no library.
    let err = select(&f.state(), &spec, "acme", &f.ctx(), &probe_runtime, idle).unwrap_err();
    assert!(format!("{err:#}").contains("did not load"), "{err:#}");
    assert_eq!(
        std::fs::read(receipt_path(&f.state(), spec.id)).unwrap(),
        before
    );
    assert_slot(&f, &spec, "default");

    // A manifest declaring another ABI is refused when the package is added.
    let err = add_package(
        &f,
        Package {
            abi: ABI + 1,
            ..package("newer")
        },
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("needs ABI"), "{err:#}");
}

#[test]
fn a_running_worker_or_a_policy_rule_blocks_the_switch() {
    let (f, spec) = (Fixture::new(), slot_spec());
    install_default(&f, &spec);
    add_package(&f, package("acme")).unwrap();
    assert!(select(&f.state(), &spec, "acme", &f.ctx(), &loads, |_| true).is_err());
    std::fs::write(
        f.policy(),
        r#"{"plugins": {"acme": {"action": "forbid", "reason": "not reviewed"}}}"#,
    )
    .unwrap();
    let err = switch(&f, "acme").unwrap_err();
    assert!(format!("{err:#}").contains("not reviewed"), "{err:#}");
    assert_slot(&f, &spec, "default");
}

#[test]
fn signatures_must_come_from_a_trusted_key_and_cover_every_file() {
    let (f, spec) = (Fixture::new(), slot_spec());
    let (vendor, vendor_key) = keypair();
    let dir = write_package(&f, &vendor, &spec, package("acme"));
    let err = add(&f.state(), &spec, &dir, None, true, &f.ctx()).unwrap_err();
    assert!(format!("{err:#}").contains("signature"), "{err:#}");

    // Naming the publisher's key trusts it, after consent.
    let key = Some(vendor_key.as_str());
    let offer = add(&f.state(), &spec, &dir, key, false, &f.ctx()).unwrap();
    assert_eq!(offer["needs_consent"], true);
    assert!(!f.state().join("plugins").join("gguf-providers").exists());
    add(&f.state(), &spec, &dir, key, true, &f.ctx()).unwrap();
    switch(&f, "acme").unwrap();
    assert_slot(&f, &spec, "acme");
    reset(&f.state(), &spec, &loads, idle).unwrap();

    // A file changed after it was added is refused at selection.
    let stored = f.state().join("plugins/gguf-providers/acme");
    std::fs::write(stored.join(spec.asset_name), b"tampered").unwrap();
    assert!(switch(&f, "acme").is_err());
    assert!(!spec.binary_path(&f.state()).exists());

    // So is a manifest changed after it was signed.
    let manifest = dir.join(MANIFEST_NAME);
    let mut raw = std::fs::read(&manifest).unwrap();
    raw.push(b' ');
    std::fs::write(&manifest, raw).unwrap();
    assert!(add(&f.state(), &spec, &dir, key, true, &f.ctx()).is_err());
}

#[test]
fn unsafe_ids_file_names_and_links_are_refused() {
    let (f, spec) = (Fixture::new(), slot_spec());
    for id in ["../escape", "gguf-runtime", "pdfium", ".hidden"] {
        assert!(add_package(&f, package(id)).is_err(), "{id}");
    }
    let err = add_package(
        &f,
        Package {
            notice: "../license.txt",
            ..package("acme")
        },
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("license notice"), "{err:#}");
    assert!(switch(&f, "../acme").is_err());

    #[cfg(unix)]
    {
        let dir = write_package(&f, &f.pkcs8, &spec, package("linked"));
        let file = dir.join(spec.asset_name);
        let outside = f.dir.path().join("outside");
        std::fs::rename(&file, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        assert!(add(&f.state(), &spec, &dir, None, true, &f.ctx()).is_err());
    }
    assert!(!f.state().join("plugins/gguf-providers/linked").exists());
    let _ = list(&f.state(), &spec, &f.ctx());
}

/// A package holding the runtime library alone.
fn standalone(spec: &PluginSpec, id: &'static str) -> Package {
    Package {
        libraries: Some(vec![(
            spec.asset_name,
            format!("{} of {id}", spec.asset_name).into_bytes(),
        )]),
        ..package(id)
    }
}

/// The runtime folder holds the library of `who` and no llama.cpp file, and the receipt verifies.
fn assert_standalone_slot(f: &Fixture, spec: &PluginSpec, who: &str) {
    assert_eq!(
        std::fs::read(spec.binary_path(&f.state())).unwrap(),
        format!("{} of {who}", spec.asset_name).into_bytes()
    );
    for name in spec.companions {
        let path = spec.file_path(&f.state(), name);
        assert!(!path.exists(), "{name} was left behind");
        assert!(!footnote_core::plugin_verify::hash_sidecar_path(&path).exists());
    }
    let receipt = verify_readonly(&f.state(), spec, Some(f.policy())).unwrap();
    assert_eq!(receipt.provider.as_deref(), Some(who));
    assert!(receipt.files.is_empty());
}

#[test]
fn a_standalone_provider_is_selected_listed_and_reset() {
    let (f, spec) = (Fixture::new(), slot_spec());
    install_default(&f, &spec);
    add_package(&f, standalone(&spec, "solo")).unwrap();
    add_package(&f, package("acme")).unwrap();

    // A failed load changes nothing.
    let refuses = |_: &[PathBuf], _: &str| -> Result<()> { anyhow::bail!("no") };
    assert!(select(&f.state(), &spec, "solo", &f.ctx(), &refuses, idle).is_err());
    assert_slot(&f, &spec, "default");

    let probed = std::cell::RefCell::new(Vec::new());
    let probe = |libs: &[PathBuf], _: &str| -> Result<()> {
        probed.borrow_mut().extend_from_slice(libs);
        Ok(())
    };
    select(&f.state(), &spec, "solo", &f.ctx(), &probe, idle).unwrap();
    assert_eq!(
        *probed.borrow(),
        [f.state()
            .join("plugins/gguf-providers/solo")
            .join(spec.asset_name)]
    );
    assert_standalone_slot(&f, &spec, "solo");

    let listed = list_in(&f.state(), std::slice::from_ref(&spec), &f.ctx());
    let rows = listed["gguf_providers"]["providers"].as_array().unwrap();
    let flags: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r["id"].as_str().unwrap(),
                r["standalone"] == true,
                r["standalone"].is_boolean(),
            )
        })
        .collect();
    assert_eq!(
        flags,
        [
            ("gguf-runtime", false, true),
            ("acme", false, true),
            ("solo", true, true)
        ],
        "{listed}"
    );
    assert_eq!(listed["plugins"][0]["verified"], true, "{listed}");

    // To a full provider and back: the kept default survives both.
    switch(&f, "acme").unwrap();
    assert_slot(&f, &spec, "acme");
    switch(&f, "solo").unwrap();
    assert_standalone_slot(&f, &spec, "solo");
    assert_eq!(
        reset(&f.state(), &spec, &loads, idle).unwrap()["default_installed"],
        true
    );
    assert_slot(&f, &spec, "default");
}

#[test]
fn a_single_file_needs_a_provider_id_of_its_own() {
    let (f, spec) = (Fixture::new(), slot_spec());
    let err = add_package(&f, standalone(&spec, "gguf-runtime")).unwrap_err();
    assert!(format!("{err:#}").contains("reserved"), "{err:#}");

    let dir = write_package(&f, &f.pkcs8, &spec, standalone(&spec, "solo"));
    let path = dir.join(MANIFEST_NAME);
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest.as_object_mut().unwrap().remove("provider");
    let raw = manifest.to_string();
    std::fs::write(&path, &raw).unwrap();
    std::fs::write(
        dir.join(format!("{MANIFEST_NAME}.sig")),
        signed_as(&f, MANIFEST_NAME, raw.as_bytes()),
    )
    .unwrap();
    let err = add(&f.state(), &spec, &dir, None, true, &f.ctx()).unwrap_err();
    assert!(
        format!("{err:#}").contains("no `provider` block"),
        "{err:#}"
    );

    // Some companions but not all is neither standalone nor complete.
    let partial = [spec.asset_name, spec.companions[0]]
        .map(|n| (n, n.as_bytes().to_vec()))
        .to_vec();
    assert!(
        add_package(
            &f,
            Package {
                libraries: Some(partial),
                ..package("partial")
            }
        )
        .is_err()
    );
}

#[test]
fn only_a_provider_receipt_may_record_the_library_alone() {
    let (f, spec) = (Fixture::new(), slot_spec());
    install_default(&f, &spec);
    let mut receipt = read_receipt(&f.state(), spec.id).unwrap().unwrap();
    receipt.files.clear();
    for provider in [None, Some("gguf-runtime".to_string())] {
        receipt.provider = provider;
        write_receipt(&f.state(), &receipt).unwrap();
        let err = verify_readonly(&f.state(), &spec, Some(f.policy())).unwrap_err();
        assert!(format!("{err:#}").contains("this engine needs"), "{err:#}");
    }
    receipt.provider = Some("solo".to_string());
    receipt.size_bytes += 1;
    write_receipt(&f.state(), &receipt).unwrap();
    let err = verify_readonly(&f.state(), &spec, Some(f.policy())).unwrap_err();
    assert!(format!("{err:#}").contains("size mismatch"), "{err:#}");
}

/// A stand-in runtime compiled with the C compiler, to check the real ABI probe.
#[cfg(unix)]
#[test]
fn the_probe_checks_symbols_abi_and_engine_version() {
    let dir = tempfile::tempdir().unwrap();
    let build = |name: &str, abi: u32, extra: &str| -> Vec<PathBuf> {
        let source = dir.path().join(format!("{name}.c"));
        let out = dir
            .path()
            .join(format!("{name}{}", std::env::consts::DLL_SUFFIX));
        let stubs: String = [
            "string_free",
            "init",
            "devices",
            "inspect",
            "load",
            "embed_f32",
            "free",
        ]
        .iter()
        .map(|n| format!("void footnote_gguf_{n}(void) {{}}\n"))
        .collect();
        std::fs::write(
            &source,
            format!(
                "#include <stdint.h>\nuint32_t footnote_gguf_abi_version(void) {{ return {abi}; }}\n\
                 const char *footnote_gguf_engine_version(void) {{ return \"{ENGINE}\"; }}\n{stubs}{extra}"
            ),
        )
        .unwrap();
        let status = std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&out)
            .arg(&source)
            .status()
            .unwrap();
        assert!(status.success());
        vec![out]
    };
    let rank = "void footnote_gguf_rank_f32(void) {}\n";
    let abi = crate::plugins::providers::RUNTIME_ABI;
    probe_runtime(&build("good", abi, rank), ENGINE).unwrap();
    let why = |libs: Vec<PathBuf>, engine: &str| {
        format!("{:#}", probe_runtime(&libs, engine).unwrap_err())
    };
    assert!(why(build("old", abi - 1, rank), ENGINE).contains("has ABI"));
    assert!(why(build("short", abi, ""), ENGINE).contains("footnote_gguf_rank_f32"));
    assert!(why(build("stale", abi, rank), "9.9.9").contains("built for engine"));
}
