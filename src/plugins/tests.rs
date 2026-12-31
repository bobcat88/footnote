use super::*;
use crate::signing::sign_detached;
use crate::signing::testkit::{Server, id_of, keypair};

#[test]
fn place_all_rolls_back_earlier_files_when_a_later_one_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join("a.dll"), "old a").unwrap();
    std::fs::write(d.join("b.dll"), "old b").unwrap();
    std::fs::write(d.join("a.dll.staged"), "new a").unwrap();
    std::fs::write(d.join("c.dll.staged"), "new c").unwrap();
    // `b.dll.staged` is missing, so the second rename fails.
    let swaps = vec![
        (d.join("a.dll.staged"), d.join("a.dll")),
        (d.join("b.dll.staged"), d.join("b.dll")),
        (d.join("c.dll.staged"), d.join("c.dll")),
    ];
    assert!(place_all(&swaps).is_err());
    assert_eq!(std::fs::read_to_string(d.join("a.dll")).unwrap(), "old a");
    assert_eq!(std::fs::read_to_string(d.join("b.dll")).unwrap(), "old b");
    assert!(!d.join("c.dll").exists());
    for gone in ["a.dll.staged", "c.dll.staged", "a.dll.bak", "b.dll.bak"] {
        assert!(!d.join(gone).exists(), "{gone} was left behind");
    }
}

#[test]
fn place_all_replaces_every_file_and_drops_the_backups() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join("a.dll"), "old").unwrap();
    std::fs::write(d.join("a.dll.staged"), "new a").unwrap();
    std::fs::write(d.join("b.dll.staged"), "new b").unwrap();
    let swaps = vec![
        (d.join("a.dll.staged"), d.join("a.dll")),
        (d.join("b.dll.staged"), d.join("b.dll")),
    ];
    place_all(&swaps).unwrap();
    assert_eq!(std::fs::read_to_string(d.join("a.dll")).unwrap(), "new a");
    assert_eq!(std::fs::read_to_string(d.join("b.dll")).unwrap(), "new b");
    assert!(!d.join("a.dll.bak").exists());
}

#[test]
fn policy_rule_reads_the_embed_gpu_lock_from_the_callers_policy_file() {
    let tmp = tempfile::tempdir().unwrap();
    let policy = tmp.path().join("policy.json");
    std::fs::write(
        &policy,
        r#"{"options": {"library.embed_gpu": {"value": false, "reason": "managed"}}}"#,
    )
    .unwrap();
    let spec = gpu_spec(env!("CARGO_PKG_VERSION"));
    let rule = policy_rule(&spec, Some(policy)).unwrap().unwrap();
    assert_eq!(rule.action, PluginPolicyAction::Forbid);
    assert_eq!(rule.reason.as_deref(), Some("managed"));
}

const ZEROS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn test_spec(version: &str) -> PluginSpec {
    PluginSpec {
        id: "test-plugin",
        name: "Test plugin",
        purpose: "Exercise the plugin manager",
        trigger: "Always, in tests",
        platform: current_platform(),
        asset_name: "test-plugin.bin",
        companions: &[],
        version: version.to_string(),
        abi_version: ABI_VERSION,
        estimated_bytes: 64,
        pinned_sha256: None,
        install_kind: InstallKind::PluginDir,
        release_base_url: "https://example.invalid/releases",
        job_kind: "plugin.download",
    }
}

fn signed(pkcs8: &[u8], bytes: &[u8], version: &str) -> String {
    sign_detached(
        pkcs8,
        "test-plugin.bin",
        version,
        &footnote_core::hash(bytes),
    )
    .unwrap()
}

/// A release serving `bytes`, a `.sha256` of `sha` (the bytes' own by default) and `sig`.
fn release(bytes: &[u8], sha: Option<&str>, sig: String) -> Server {
    release_named("test-plugin.bin", bytes, sha, sig)
}

/// `release` for the release file `name`.
fn release_named(name: &'static str, bytes: &[u8], sha: Option<&str>, sig: String) -> Server {
    let sum = sha.map_or_else(|| footnote_core::hash(bytes), str::to_string);
    let bytes = bytes.to_vec();
    Server::start(move |base: &str| {
        let rel = json!({"tag_name": "v0", "assets": {"links": [
            {"name": name, "direct_asset_url": format!("{base}/bin")},
            {"name": format!("{name}.sha256"), "direct_asset_url": format!("{base}/sha")},
            {"name": format!("{name}.sig"), "direct_asset_url": format!("{base}/sig")},
        ]}});
        vec![
            ("/release".to_string(), rel.to_string().into_bytes()),
            ("/sha".to_string(), format!("{sum}  {name}\n").into_bytes()),
            ("/sig".to_string(), sig.into_bytes()),
            ("/bin".to_string(), bytes),
        ]
    })
}

struct Fixture {
    dir: tempfile::TempDir,
    pkcs8: Vec<u8>,
    public: String,
}

impl Fixture {
    fn new() -> Self {
        let (pkcs8, public) = keypair();
        Self {
            dir: tempfile::tempdir().unwrap(),
            pkcs8,
            public,
        }
    }
    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }
    fn policy(&self) -> PathBuf {
        self.dir.path().join("policy.json")
    }
    fn ctx(&self) -> Ctx {
        Ctx {
            policy_file: Some(self.policy()),
            pinned: vec![self.public.clone()],
            revoked: vec![],
        }
    }
    fn install(&self, spec: &PluginSpec, server: &Server, yes: bool) -> Result<Value> {
        install_with(
            &self.state(),
            spec,
            yes,
            None,
            None,
            &format!("{}/release", server.base),
            &self.ctx(),
        )
    }
}

fn nothing_placed(state: &Path, spec: &PluginSpec) -> bool {
    let bin = spec.binary_path(state);
    !bin.exists()
        && !bin.with_extension("bin.part").exists()
        && !footnote_search::device::gpu_module_hash_path(&bin).exists()
        && !receipt_path(state, spec.id).exists()
}

#[test]
fn the_gpu_entry_describes_the_add_on_and_names_are_safe() {
    let spec = gpu_spec(env!("CARGO_PKG_VERSION"));
    assert_eq!(spec.asset_name, crate::gpu::asset_name());
    assert_eq!(spec.job_kind, "gpu.download");
    assert_eq!(spec.abi_version, 1);
    assert_eq!(spec.estimated_bytes, 44_000_000);
    assert!(spec.validate().is_ok());
    let t = tempfile::tempdir().unwrap();
    assert_eq!(
        spec.binary_path(t.path()),
        footnote_search::device::gpu_module_path(t.path())
    );
    assert_eq!(
        test_spec("1.0.0").binary_path(t.path()),
        t.path()
            .join("plugins")
            .join("test-plugin")
            .join("test-plugin.bin")
    );
    for bad in ["", "../x", "a/b", "a\\b", "A", ".hidden", "a..b", "a b"] {
        assert!(!safe_name(bad), "{bad:?}");
    }
    assert!(find("../gpu").is_err());
    assert!(find("nope").is_err());
    assert!(find(GPU_VULKAN).is_ok());
}

#[test]
fn without_consent_only_the_offer_is_returned_and_nothing_is_fetched() {
    let f = Fixture::new();
    let spec = test_spec("0.17.0");
    let server = release(b"bytes", None, signed(&f.pkcs8, b"bytes", "0.17.0"));
    let out = f.install(&spec, &server, false).unwrap();
    assert_eq!(out["needs_consent"], true);
    assert_eq!(out["installed"], false);
    for key in [
        "id",
        "name",
        "purpose",
        "reason",
        "size_bytes",
        "source",
        "verification",
        "version",
        "abi_version",
    ] {
        assert!(!out["plugin"][key].is_null(), "offer lacks {key}: {out}");
    }
    assert_eq!(
        out["plugin"]["command"],
        "footnote plugins install test-plugin --yes"
    );
    assert!(server.hits().is_empty(), "{:?}", server.hits());
    assert!(nothing_placed(&f.state(), &spec));
}

#[test]
fn policy_forbids_pre_approves_and_fails_closed() {
    let f = Fixture::new();
    let spec = test_spec("0.17.0");
    let server = release(b"bytes", None, signed(&f.pkcs8, b"bytes", "0.17.0"));
    let write = |text: &str| std::fs::write(f.policy(), text).unwrap();

    write(
        r#"{"plugins": {"*": {"action": "forbid", "reason": "managed machines prohibit side downloads"}}}"#,
    );
    let err = f.install(&spec, &server, true).unwrap_err();
    assert!(format!("{err:#}").contains("managed machines"), "{err:#}");
    assert!(server.hits().is_empty());

    // An exact rule wins over the wildcard: pre-approved installs without --yes.
    write(
        r#"{"plugins": {"*": {"action": "forbid"}, "test-plugin": {"action": "pre_approve", "reason": "approved"}}}"#,
    );
    let out = f.install(&spec, &server, false).unwrap();
    assert_eq!(out["installed"], true, "{out}");
    assert_eq!(out["pre_approved"], true);
    assert!(verify_readonly(&f.state(), &spec, Some(f.policy())).is_ok());

    // Forbidden afterwards: verify and load refuse.
    write(r#"{"plugins": {"test-plugin": {"action": "forbid", "reason": "revoked by IT"}}}"#);
    let err = verify_spec(&f.state(), &spec, Some(f.policy())).unwrap_err();
    assert!(format!("{err:#}").contains("revoked by IT"), "{err:#}");
    assert!(verify_readonly(&f.state(), &spec, Some(f.policy())).is_err());

    // A malformed policy refuses everything.
    for bad in [
        "{broken",
        r#"{"plugins": {"test-plugin": {"action": "maybe"}}}"#,
    ] {
        write(bad);
        assert!(f.install(&spec, &server, true).is_err(), "{bad}");
        assert!(
            verify_spec(&f.state(), &spec, Some(f.policy())).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_plugin_installs_verifies_loads_upgrades_and_uninstalls() {
    let f = Fixture::new();
    let state = f.state();
    let v17 = test_spec("0.17.0");
    let old = b"plugin bytes for 0.17.0";
    let server = release(old, None, signed(&f.pkcs8, old, "0.17.0"));
    let out = f.install(&v17, &server, true).unwrap();
    assert_eq!(out["result"]["signature_key_id"], id_of(&f.public));
    assert_eq!(out["plugin"]["verified"], true);
    let bin = v17.binary_path(&state);
    assert_eq!(std::fs::read(&bin).unwrap(), old);
    assert_eq!(
        footnote_search::device::recorded_gpu_module_hash(&bin).as_deref(),
        Some(footnote_core::hash(old).as_str())
    );
    assert!(!bin.with_extension("bin.part").exists());
    let receipt = read_receipt(&state, "test-plugin").unwrap().unwrap();
    assert_eq!(
        (receipt.version.as_str(), receipt.abi_version),
        ("0.17.0", ABI_VERSION)
    );
    assert_eq!(receipt.size_bytes, old.len() as u64);
    assert!(receipt.source.ends_with("/bin"), "{}", receipt.source);
    let jobs = footnote_core::jobs::list(&state).unwrap();
    assert!(
        jobs["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["kind"] == "plugin.download" && j["state"] == "done")
    );

    // Verify refreshes the time of the last check; load returns the path.
    let mut stale = receipt.clone();
    stale.verified_at = 0;
    write_receipt(&state, &stale).unwrap();
    assert!(
        verify_spec(&state, &v17, Some(f.policy()))
            .unwrap()
            .verified_at
            > 0
    );
    // The read-only check returns the receipt and writes nothing.
    let before = std::fs::read(receipt_path(&state, v17.id)).unwrap();
    assert_eq!(
        verify_readonly(&state, &v17, Some(f.policy()))
            .unwrap()
            .path,
        bin
    );
    assert_eq!(std::fs::read(receipt_path(&state, v17.id)).unwrap(), before);

    // The engine moves to 0.18.0: the installed plugin no longer loads, and upgrade brings it along.
    let v18 = test_spec("0.18.0");
    let err = verify_readonly(&state, &v18, Some(f.policy())).unwrap_err();
    assert!(format!("{err:#}").contains("engine version"), "{err:#}");
    let new = b"plugin bytes for 0.18.0";
    let server18 = release(new, None, signed(&f.pkcs8, new, "0.18.0"));
    let ctx = f.ctx();
    let url18 = format!("{}/release", server18.base);
    let pending = upgrade_installed_with(
        &state,
        std::slice::from_ref(&v18),
        false,
        Some(f.policy()),
        |_| unreachable!(),
    );
    assert_eq!(pending["pending"][0]["id"], "test-plugin", "{pending}");
    assert!(server18.hits().is_empty());
    let up = upgrade_installed_with(
        &state,
        std::slice::from_ref(&v18),
        true,
        Some(f.policy()),
        |s| install_spec(&state, s, None, None, &url18, &ctx),
    );
    assert_eq!(up["upgraded"][0]["id"], "test-plugin", "{up}");
    assert_eq!(std::fs::read(&bin).unwrap(), new);
    assert!(verify_readonly(&state, &v18, Some(f.policy())).is_ok());

    // A failed upgrade (bad signature) keeps the installed plugin working.
    let v19 = test_spec("0.19.0");
    let server19 = release(b"0.19 bytes", None, signed(&f.pkcs8, b"other", "0.19.0"));
    let url19 = format!("{}/release", server19.base);
    let failed = upgrade_installed_with(&state, &[v19], true, Some(f.policy()), |s| {
        install_spec(&state, s, None, None, &url19, &ctx)
    });
    assert!(
        failed["failed"][0]["error"]
            .as_str()
            .unwrap()
            .contains("signature"),
        "{failed}"
    );
    assert_eq!(std::fs::read(&bin).unwrap(), new);
    assert!(verify_readonly(&state, &v18, Some(f.policy())).is_ok());

    // A plugin that is not installed is never installed by an upgrade.
    let other = PluginSpec {
        id: "other-plugin",
        ..test_spec("0.18.0")
    };
    let none = upgrade_installed_with(
        &state,
        std::slice::from_ref(&other),
        true,
        Some(f.policy()),
        |_| unreachable!(),
    );
    assert_eq!(
        none,
        json!({"upgraded": [], "pending": [], "failed": [], "up_to_date": []})
    );

    let out = remove_spec(&state, &v18).unwrap();
    assert_eq!(out["removed"], true);
    assert!(nothing_placed(&state, &v18));
    assert!(!plugin_dir(&state, "test-plugin").exists());
}

#[test]
fn offline_install_needs_a_valid_signature_and_makes_no_request() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec(env!("CARGO_PKG_VERSION"));
    let bytes = b"offline plugin bytes";
    let file = f.dir.path().join("download").join("test-plugin.bin");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, bytes).unwrap();
    let ctx = f.ctx();
    let offline = |sig: Option<&Path>| install_file(&state, &spec, &file, sig, &ctx);

    let err = offline(None).unwrap_err();
    assert!(format!("{err:#}").contains("no signature"), "{err:#}");
    let elsewhere = f.dir.path().join("elsewhere.sig");
    assert!(
        offline(Some(&elsewhere)).is_err(),
        "a named signature must exist"
    );
    let (other, _) = keypair();
    std::fs::write(&elsewhere, signed(&other, bytes, &spec.version)).unwrap();
    let err = offline(Some(&elsewhere)).unwrap_err();
    assert!(format!("{err:#}").contains("signature"), "{err:#}");
    assert!(nothing_placed(&state, &spec));

    std::fs::write(&elsewhere, signed(&f.pkcs8, bytes, &spec.version)).unwrap();
    let done = offline(Some(&elsewhere)).unwrap();
    assert_eq!(
        done.signature_key_id.as_deref(),
        Some(id_of(&f.public).as_str())
    );
    assert!(done.source.starts_with("file:"));
    assert!(verify_spec(&state, &spec, Some(f.policy())).is_ok());
    assert!(remove_files(&state, &spec, false));

    // The signature beside the file is found on its own.
    std::fs::write(sibling_sig(&file), signed(&f.pkcs8, bytes, &spec.version)).unwrap();
    assert!(offline(None).is_ok());
    assert!(verify_readonly(&state, &spec, Some(f.policy())).is_ok());
}

#[test]
fn a_pinned_sha256_wins_over_the_release() {
    let f = Fixture::new();
    let bytes = b"pinned plugin bytes";
    let mut spec = test_spec("0.17.0");
    spec.pinned_sha256 = Some(ZEROS);
    // The release's checksum and signature agree with each other, but not with the engine.
    let server = release(bytes, None, signed(&f.pkcs8, bytes, "0.17.0"));
    let err = f.install(&spec, &server, true).unwrap_err();
    assert!(format!("{err:#}").contains("pinned"), "{err:#}");
    assert!(
        !server.hits().contains(&"/bin".to_string()),
        "the file was downloaded"
    );
    assert!(nothing_placed(&f.state(), &spec));

    // Offline, a wrong pinned hash is refused even with a valid signature, and a right one needs none.
    let file = f.dir.path().join("test-plugin.bin");
    std::fs::write(&file, bytes).unwrap();
    std::fs::write(sibling_sig(&file), signed(&f.pkcs8, bytes, "0.17.0")).unwrap();
    let err = install_file(&f.state(), &spec, &file, None, &f.ctx()).unwrap_err();
    assert!(format!("{err:#}").contains("pinned"), "{err:#}");
    std::fs::remove_file(sibling_sig(&file)).unwrap();
    let sum: &'static str = footnote_core::hash(bytes).leak();
    spec.pinned_sha256 = Some(sum);
    let done = install_file(&f.state(), &spec, &file, None, &f.ctx()).unwrap();
    assert_eq!(done.signature_key_id, None);
    assert!(verify_spec(&f.state(), &spec, Some(f.policy())).is_ok());
}

#[test]
fn tampering_wrong_abi_and_a_held_lock_are_refused() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("0.17.0");
    let bytes = b"genuine plugin bytes";
    // A wrong signature is refused before the file is fetched.
    let bad = release(bytes, None, signed(&f.pkcs8, b"something else", "0.17.0"));
    let err = f.install(&spec, &bad, true).unwrap_err();
    assert!(format!("{err:#}").contains("signature"), "{err:#}");
    assert!(!bad.hits().contains(&"/bin".to_string()));
    // A file that does not match the signed checksum is not kept.
    let swapped = release(
        b"swapped bytes",
        Some(&footnote_core::hash(bytes)),
        signed(&f.pkcs8, bytes, "0.17.0"),
    );
    let err = f.install(&spec, &swapped, true).unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");
    assert!(nothing_placed(&state, &spec));

    let good = release(bytes, None, signed(&f.pkcs8, bytes, "0.17.0"));
    f.install(&spec, &good, true).unwrap();
    let pol = || Some(f.policy());

    // Another ABI in the receipt.
    let mut receipt = read_receipt(&state, spec.id).unwrap().unwrap();
    receipt.abi_version = ABI_VERSION + 1;
    write_receipt(&state, &receipt).unwrap();
    for err in [
        verify_spec(&state, &spec, pol()).unwrap_err(),
        verify_readonly(&state, &spec, pol()).unwrap_err(),
    ] {
        assert!(format!("{err:#}").contains("ABI version"), "{err:#}");
    }
    let listed = list_with(&state, std::slice::from_ref(&spec), pol());
    assert_eq!(listed["plugins"][0]["abi_mismatch"], true);
    assert_eq!(listed["plugins"][0]["needs_upgrade"], true);
    assert_eq!(listed["plugins"][0]["verified"], false);
    receipt.abi_version = ABI_VERSION;
    write_receipt(&state, &receipt).unwrap();

    // A file changed on disk.
    std::fs::write(spec.binary_path(&state), b"corrupted").unwrap();
    let err = verify_readonly(&state, &spec, pol()).unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");

    // A change while another holds the lock.
    let held = change_lock(&state, &spec).unwrap();
    let err = f.install(&spec, &good, true).unwrap_err();
    assert!(format!("{err:#}").contains("in progress"), "{err:#}");
    drop(held);
    // The retry replaces the corrupted file.
    f.install(&spec, &good, true).unwrap();
    assert!(verify_readonly(&state, &spec, pol()).is_ok());
}

#[test]
fn listing_shows_available_and_installed_plugins() {
    let f = Fixture::new();
    let spec = test_spec("0.17.0");
    let listed = list_with(&f.state(), std::slice::from_ref(&spec), Some(f.policy()));
    let row = &listed["plugins"][0];
    assert_eq!(row["installed"], false);
    assert_eq!(row["policy"]["action"], "allow");
    assert_eq!(row["source"], spec.release_page());
    assert_eq!(row["job_kind"], "plugin.download");
    assert_eq!(offer(&spec)["plugin"]["job_kind"], "plugin.download");
    assert_eq!(listed["abi_version"], ABI_VERSION);
    assert_eq!(status_summary(&f.state()), json!([]));
    assert!(refresh_note(&f.state(), "99.0.0").is_null());
}

/// `plugins-manifest.json` listing `bytes` as `test-plugin.bin` at `version`, after `edit`.
fn manifest_json(bytes: &[u8], version: &str, edit: impl FnOnce(&mut Value)) -> String {
    let mut m = json!({"format": 1, "version": version, "plugins": [{
        "id": "test-plugin", "platform": current_platform(), "asset": "test-plugin.bin",
        "version": version, "abi_version": ABI_VERSION, "size": bytes.len(),
        "sha256": footnote_core::hash(bytes),
    }]});
    edit(&mut m);
    format!("{}\n", serde_json::to_string_pretty(&m).unwrap())
}

fn sign_manifest(pkcs8: &[u8], raw: &str, version: &str) -> String {
    sign_detached(
        pkcs8,
        MANIFEST_NAME,
        version,
        &footnote_core::hash(raw.as_bytes()),
    )
    .unwrap()
}

/// `release` that also publishes `manifest` and `manifest_sig` when given. `elsewhere` replaces the address of the
/// named links.
fn release_with_manifest(
    bytes: &[u8],
    sig: String,
    manifest: Option<String>,
    manifest_sig: Option<String>,
    elsewhere: &'static [(&'static str, &'static str)],
) -> Server {
    let sum = footnote_core::hash(bytes);
    let bytes = bytes.to_vec();
    Server::start(move |base: &str| {
        let link = |name: &str, route: &str| {
            let url = elsewhere
                .iter()
                .find(|(n, _)| *n == name)
                .map_or_else(|| format!("{base}{route}"), |(_, u)| (*u).to_string());
            json!({"name": name, "direct_asset_url": url})
        };
        let mut links = vec![
            link("test-plugin.bin", "/bin"),
            link("test-plugin.bin.sha256", "/sha"),
            link("test-plugin.bin.sig", "/sig"),
        ];
        if manifest.is_some() {
            links.push(link(MANIFEST_NAME, "/manifest"));
        }
        if manifest_sig.is_some() {
            links.push(link("plugins-manifest.json.sig", "/manifest.sig"));
        }
        let rel = json!({"tag_name": "v0", "assets": {"links": links}});
        vec![
            ("/release".to_string(), rel.to_string().into_bytes()),
            (
                "/sha".to_string(),
                format!("{sum}  test-plugin.bin\n").into_bytes(),
            ),
            ("/sig".to_string(), sig.into_bytes()),
            ("/bin".to_string(), bytes),
            (
                "/manifest".to_string(),
                manifest.unwrap_or_default().into_bytes(),
            ),
            (
                "/manifest.sig".to_string(),
                manifest_sig.unwrap_or_default().into_bytes(),
            ),
        ]
    })
}

#[test]
fn a_signed_manifest_is_checked_and_recorded() {
    let f = Fixture::new();
    let spec = test_spec("0.17.0");
    let bytes = b"manifest plugin bytes";
    let raw = manifest_json(bytes, "0.17.0", |_| {});
    let server = release_with_manifest(
        bytes,
        signed(&f.pkcs8, bytes, "0.17.0"),
        Some(raw.clone()),
        Some(sign_manifest(&f.pkcs8, &raw, "0.17.0")),
        &[],
    );
    let out = f.install(&spec, &server, true).unwrap();
    assert_eq!(out["result"]["manifest_verified"], true, "{out}");
    let hits = server.hits();
    assert!(
        hits.contains(&"/manifest".to_string()) && hits.contains(&"/manifest.sig".to_string()),
        "{hits:?}"
    );
    let receipt = read_receipt(&f.state(), spec.id).unwrap().unwrap();
    assert!(receipt.manifest_verified);
    assert_eq!(std::fs::read(spec.binary_path(&f.state())).unwrap(), bytes);
    assert!(verify_readonly(&f.state(), &spec, Some(f.policy())).is_ok());

    // A repeated install of identical bytes keeps the file and still records the manifest check.
    let again = f.install(&spec, &server, true).unwrap();
    assert_eq!(again["result"]["cached"], true, "{again}");
    assert_eq!(again["result"]["manifest_verified"], true, "{again}");
}

#[test]
fn a_release_without_a_manifest_still_installs_unverified_by_it() {
    let f = Fixture::new();
    let spec = test_spec("0.17.0");
    let bytes = b"older release bytes";
    let server = release(bytes, None, signed(&f.pkcs8, bytes, "0.17.0"));
    let out = f.install(&spec, &server, true).unwrap();
    assert_eq!(out["result"]["manifest_verified"], false, "{out}");
    assert!(
        !read_receipt(&f.state(), spec.id)
            .unwrap()
            .unwrap()
            .manifest_verified
    );
    // A receipt written before the field existed reads as not verified by a manifest.
    let mut old: Value =
        serde_json::from_slice(&std::fs::read(receipt_path(&f.state(), spec.id)).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("manifest_verified");
    std::fs::write(receipt_path(&f.state(), spec.id), old.to_string()).unwrap();
    let receipt = read_receipt(&f.state(), spec.id).unwrap().unwrap();
    assert!(!receipt.manifest_verified);
    assert!(verify_readonly(&f.state(), &spec, Some(f.policy())).is_ok());
}

#[test]
fn a_manifest_or_its_signature_alone_is_refused_before_any_download() {
    let f = Fixture::new();
    let spec = test_spec("0.17.0");
    let bytes = b"half published bytes";
    let raw = manifest_json(bytes, "0.17.0", |_| {});
    let manifest_sig = sign_manifest(&f.pkcs8, &raw, "0.17.0");
    for (manifest, sig, says) in [
        (Some(raw.clone()), None, "without its signature"),
        (
            None,
            Some(manifest_sig.clone()),
            "without plugins-manifest.json",
        ),
    ] {
        let server =
            release_with_manifest(bytes, signed(&f.pkcs8, bytes, "0.17.0"), manifest, sig, &[]);
        let err = f.install(&spec, &server, true).unwrap_err();
        assert!(format!("{err:#}").contains(says), "{err:#}");
        assert_eq!(server.hits(), vec!["/release".to_string()]);
        assert!(nothing_placed(&f.state(), &spec));
    }
}

#[test]
fn a_manifest_address_not_over_https_is_refused_before_any_request() {
    let f = Fixture::new();
    let spec = test_spec("0.17.0");
    let bytes = b"https only bytes";
    let raw = manifest_json(bytes, "0.17.0", |_| {});
    let manifest_sig = sign_manifest(&f.pkcs8, &raw, "0.17.0");
    const MANIFEST: &[(&str, &str)] = &[(MANIFEST_NAME, "http://example.com/m.json")];
    const SIG: &[(&str, &str)] = &[("plugins-manifest.json.sig", "file:///etc/passwd")];
    for elsewhere in [MANIFEST, SIG] {
        let server = release_with_manifest(
            bytes,
            signed(&f.pkcs8, bytes, "0.17.0"),
            Some(raw.clone()),
            Some(manifest_sig.clone()),
            elsewhere,
        );
        let err = f.install(&spec, &server, true).unwrap_err();
        assert!(format!("{err:#}").contains("HTTPS only"), "{err:#}");
        assert_eq!(server.hits(), vec!["/release".to_string()]);
        assert!(nothing_placed(&f.state(), &spec));
    }
}

#[test]
fn a_manifest_that_is_tampered_or_disagrees_is_refused_before_the_download() {
    let f = Fixture::new();
    let spec = test_spec("0.17.0");
    let bytes = b"checked plugin bytes";
    let entry = |m: &mut Value| m["plugins"][0].clone();
    type Edit = Box<dyn Fn(&mut Value)>;
    let cases: Vec<(&str, Edit, &str)> = vec![
        ("format", Box::new(|m| m["format"] = json!(2)), "format 2"),
        (
            "version",
            Box::new(|m| m["version"] = json!("0.18.0")),
            "is for version 0.18.0",
        ),
        (
            "entry version",
            Box::new(|m| m["plugins"][0]["version"] = json!("0.16.0")),
            "at version 0.16.0",
        ),
        (
            "abi",
            Box::new(|m| m["plugins"][0]["abi_version"] = json!(ABI_VERSION + 1)),
            "this engine needs ABI",
        ),
        (
            "asset",
            Box::new(|m| m["plugins"][0]["asset"] = json!("other.bin")),
            "names other.bin",
        ),
        (
            "unsafe asset",
            Box::new(|m| m["plugins"][0]["asset"] = json!("../test-plugin.bin")),
            "unexpected plugin or file",
        ),
        (
            "missing id",
            Box::new(|m| m["plugins"][0]["id"] = json!("other-plugin")),
            "lists no test-plugin",
        ),
        (
            "missing platform",
            Box::new(|m| m["plugins"][0]["platform"] = json!("plan9-mips")),
            "lists no test-plugin",
        ),
        (
            "duplicate",
            Box::new(move |m| {
                let e = entry(m);
                m["plugins"].as_array_mut().unwrap().push(e);
            }),
            "more than once",
        ),
        (
            "sha256",
            Box::new(|m| m["plugins"][0]["sha256"] = json!(ZEROS)),
            "but the release checksum is",
        ),
        (
            "unreadable sha256",
            Box::new(|m| m["plugins"][0]["sha256"] = json!("ABC")),
            "unreadable SHA-256",
        ),
        (
            "size",
            Box::new(|m| m["plugins"][0]["size"] = json!(0)),
            "with no size",
        ),
        (
            "schema",
            Box::new(|m| {
                m["plugins"][0].as_object_mut().unwrap().remove("size");
            }),
            "is not valid",
        ),
    ];
    for (what, edit, says) in cases {
        let raw = manifest_json(bytes, "0.17.0", |m| {
            edit(m);
        });
        let server = release_with_manifest(
            bytes,
            signed(&f.pkcs8, bytes, "0.17.0"),
            Some(raw.clone()),
            Some(sign_manifest(&f.pkcs8, &raw, "0.17.0")),
            &[],
        );
        let err = f.install(&spec, &server, true).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains(says), "{what}: {text}");
        assert!(text.contains("nothing was downloaded"), "{what}: {text}");
        assert!(!server.hits().contains(&"/bin".to_string()), "{what}");
        assert!(nothing_placed(&f.state(), &spec), "{what}");
    }

    // A manifest changed after it was signed, or signed by another key, is refused before any field is read.
    let raw = manifest_json(bytes, "0.17.0", |_| {});
    let tampered = manifest_json(bytes, "0.17.0", |m| m["format"] = json!(2));
    let (other, _) = keypair();
    for (served, sig) in [
        (tampered, sign_manifest(&f.pkcs8, &raw, "0.17.0")),
        (raw.clone(), sign_manifest(&other, &raw, "0.17.0")),
        (raw.clone(), sign_manifest(&f.pkcs8, &raw, "0.16.0")),
    ] {
        let server = release_with_manifest(
            bytes,
            signed(&f.pkcs8, bytes, "0.17.0"),
            Some(served),
            Some(sig),
            &[],
        );
        let err = f.install(&spec, &server, true).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("the signature of plugins-manifest.json is not valid"),
            "{text}"
        );
        assert!(!text.contains("format 2"), "{text}");
        assert!(!server.hits().contains(&"/bin".to_string()));
        assert!(nothing_placed(&f.state(), &spec));
    }
}

#[test]
fn a_download_of_another_size_than_the_manifest_is_not_kept() {
    let f = Fixture::new();
    let spec = test_spec("0.17.0");
    let bytes = b"sized plugin bytes";
    for size in [bytes.len() - 1, bytes.len() + 5] {
        let raw = manifest_json(bytes, "0.17.0", |m| m["plugins"][0]["size"] = json!(size));
        let server = release_with_manifest(
            bytes,
            signed(&f.pkcs8, bytes, "0.17.0"),
            Some(raw.clone()),
            Some(sign_manifest(&f.pkcs8, &raw, "0.17.0")),
            &[],
        );
        assert!(f.install(&spec, &server, true).is_err(), "size {size}");
        assert!(nothing_placed(&f.state(), &spec), "size {size}");
    }
    // The error names the size when the file is shorter than listed.
    let raw = manifest_json(bytes, "0.17.0", |m| {
        m["plugins"][0]["size"] = json!(bytes.len() + 5)
    });
    let server = release_with_manifest(
        bytes,
        signed(&f.pkcs8, bytes, "0.17.0"),
        Some(raw.clone()),
        Some(sign_manifest(&f.pkcs8, &raw, "0.17.0")),
        &[],
    );
    let err = f.install(&spec, &server, true).unwrap_err();
    assert!(
        format!("{err:#}").contains("bytes but plugins-manifest.json lists"),
        "{err:#}"
    );
}

#[test]
fn a_release_not_served_over_https_is_refused_before_any_download() {
    let f = Fixture::new();
    let spec = test_spec("0.17.0");
    for url in [
        "http://example.com/api/v4/projects/x/releases/v0.17.0",
        "file:///C:/Windows/System32/drivers/etc/hosts",
        "file:///etc/passwd",
    ] {
        let err = install_release(&f.state(), &spec, url, &f.ctx()).unwrap_err();
        assert!(format!("{err:#}").contains("HTTPS only"), "{url}: {err:#}");
        assert!(nothing_placed(&f.state(), &spec), "{url}");
    }
}

#[test]
fn a_receipt_for_another_platform_is_refused() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("0.17.0");
    let bytes = b"platform plugin bytes";
    let server = release(bytes, None, signed(&f.pkcs8, bytes, "0.17.0"));
    f.install(&spec, &server, true).unwrap();
    let mut receipt = read_receipt(&state, spec.id).unwrap().unwrap();
    receipt.platform = "plan9-mips".into();
    write_receipt(&state, &receipt).unwrap();
    for err in [
        verify_readonly(&state, &spec, Some(f.policy())).unwrap_err(),
        verify_spec(&state, &spec, Some(f.policy())).unwrap_err(),
    ] {
        assert!(format!("{err:#}").contains("platform mismatch"), "{err:#}");
    }
}

#[test]
fn upgrading_the_gpu_add_on_keeps_gpu_embedding_off() {
    let f = Fixture::new();
    let state = f.state();
    let ctx = f.ctx();
    let sign = |bytes: &[u8], version: &str| {
        sign_detached(&f.pkcs8, GPU_ASSET, version, &footnote_core::hash(bytes)).unwrap()
    };
    let old = b"gpu module for 0.17.0";
    let v17 = gpu_spec("0.17.0");
    let server17 = release_named(GPU_ASSET, old, None, sign(old, "0.17.0"));
    install_release(&state, &v17, &format!("{}/release", server17.base), &ctx).unwrap();
    // GPU embedding turned off by the user (or pending a restart) while the add-on stays installed.
    footnote_core::config::set_value(&state, "library", "embed_gpu", json!(false)).unwrap();

    let new = b"gpu module for 0.18.0";
    let v18 = gpu_spec("0.18.0");
    let server18 = release_named(GPU_ASSET, new, None, sign(new, "0.18.0"));
    let url18 = format!("{}/release", server18.base);
    let not_installed = test_spec("0.18.0");
    let up = upgrade_installed_with(
        &state,
        &[v18.clone(), not_installed.clone()],
        true,
        Some(f.policy()),
        |s| upgrade_spec(&state, s, &url18, &ctx),
    );
    assert_eq!(up["upgraded"][0]["id"], GPU_VULKAN, "{up}");
    assert_eq!(up["upgraded"].as_array().unwrap().len(), 1, "{up}");
    assert_eq!(up["failed"], json!([]), "{up}");
    let bin = v18.binary_path(&state);
    assert_eq!(std::fs::read(&bin).unwrap(), new);
    assert_eq!(
        footnote_search::device::recorded_gpu_module_hash(&bin).as_deref(),
        Some(footnote_core::hash(new).as_str())
    );
    let receipt = read_receipt(&state, GPU_VULKAN).unwrap().unwrap();
    assert_eq!(receipt.version, "0.18.0");
    assert!(verify_readonly(&state, &v18, Some(f.policy())).is_ok());
    let library = footnote_core::config::product_settings(&state, "library").unwrap();
    assert_eq!(library["embed_gpu"], json!(false), "{library}");
    assert!(nothing_placed(&state, &not_installed));
}

#[test]
fn the_consent_names_the_release_keys_and_the_checks_before_each_load() {
    let text = test_spec("0.17.0").verification();
    assert!(text.contains("before the file is placed"), "{text}");
    assert!(text.contains("before each load"), "{text}");
    for key in crate::signing::runtime_pinned_keys() {
        let id = crate::signing::key_id(&crate::signing::unhex(&key).unwrap());
        assert!(text.contains(&id), "{text}");
    }
}

// --- Plugins with several files (#458) -----------------------------------------------------------------------------------

/// A shared-library file name of this platform, for the folder checks.
fn lib(stem: &str) -> &'static str {
    format!("{stem}{}", std::env::consts::DLL_SUFFIX).leak()
}

/// A plugin shaped like the GGUF runtime: a main library, a dependency and one CPU module.
fn multi_spec(version: &str) -> PluginSpec {
    let companions: &'static [&'static str] = vec![lib("multi-dep"), lib("multi-cpu")].leak();
    PluginSpec {
        id: "multi-plugin",
        asset_name: lib("multi-main"),
        companions,
        job_kind: "multi.download",
        ..test_spec(version)
    }
}

/// The bytes of each file of `spec` at `version`.
fn multi_files(spec: &PluginSpec) -> Vec<(&'static str, Vec<u8>)> {
    spec.files()
        .into_iter()
        .map(|n| (n, format!("{n} for {}", spec.version).into_bytes()))
        .collect()
}

fn manifest_for(files: &[(&'static str, Vec<u8>)], spec: &PluginSpec) -> String {
    let plugins: Vec<Value> = files
        .iter()
        .map(|(name, bytes)| {
            json!({"id": spec.id, "platform": current_platform(), "asset": name, "version": spec.version,
                "abi_version": spec.abi_version, "size": bytes.len(), "sha256": footnote_core::hash(bytes)})
        })
        .collect();
    let m = json!({"format": 1, "version": spec.version, "plugins": plugins});
    format!("{}\n", serde_json::to_string_pretty(&m).unwrap())
}

/// A release of `files`, each served with `served` bytes (the signed ones by default), its checksum and `sig`, and the
/// manifest when given.
fn multi_release(
    files: &[(&'static str, Vec<u8>)],
    served: &[(&'static str, Vec<u8>)],
    sigs: Vec<String>,
    manifest: Option<(String, String)>,
) -> Server {
    let files = files.to_vec();
    let served = served.to_vec();
    Server::start(move |base: &str| {
        let mut links = Vec::new();
        let mut routes = Vec::new();
        for (i, (name, bytes)) in files.iter().enumerate() {
            links.push(json!({"name": name, "direct_asset_url": format!("{base}/f/{name}")}));
            links.push(json!({"name": format!("{name}.sha256"), "direct_asset_url": format!("{base}/s/{name}")}));
            links.push(json!({"name": format!("{name}.sig"), "direct_asset_url": format!("{base}/g/{name}")}));
            let body = served
                .iter()
                .find(|(n, _)| n == name)
                .map_or_else(|| bytes.clone(), |(_, b)| b.clone());
            routes.push((format!("/f/{name}"), body));
            routes.push((
                format!("/s/{name}"),
                format!("{}  {name}\n", footnote_core::hash(bytes)).into_bytes(),
            ));
            routes.push((format!("/g/{name}"), sigs[i].clone().into_bytes()));
        }
        if let Some((raw, sig)) = &manifest {
            links.push(
                json!({"name": MANIFEST_NAME, "direct_asset_url": format!("{base}/manifest")}),
            );
            links.push(json!({"name": "plugins-manifest.json.sig", "direct_asset_url": format!("{base}/manifest.sig")}));
            routes.push(("/manifest".to_string(), raw.clone().into_bytes()));
            routes.push(("/manifest.sig".to_string(), sig.clone().into_bytes()));
        }
        let rel = json!({"tag_name": "v0", "assets": {"links": links}});
        routes.push(("/release".to_string(), rel.to_string().into_bytes()));
        routes
    })
}

fn sign_all(f: &Fixture, files: &[(&'static str, Vec<u8>)], version: &str) -> Vec<String> {
    files
        .iter()
        .map(|(name, bytes)| {
            sign_detached(&f.pkcs8, name, version, &footnote_core::hash(bytes)).unwrap()
        })
        .collect()
}

fn downloads(server: &Server) -> Vec<String> {
    server
        .hits()
        .into_iter()
        .filter(|h| h.starts_with("/f/"))
        .collect()
}

#[test]
fn a_plugin_with_several_files_checks_records_and_removes_each_one() {
    let f = Fixture::new();
    let state = f.state();
    let spec = multi_spec("0.17.0");
    assert!(spec.validate().is_ok());
    let files = multi_files(&spec);
    let raw = manifest_for(&files, &spec);
    let server = multi_release(
        &files,
        &[],
        sign_all(&f, &files, "0.17.0"),
        Some((raw.clone(), sign_manifest(&f.pkcs8, &raw, "0.17.0"))),
    );

    // The offer names every file and fetches nothing.
    let offer = f.install(&spec, &server, false).unwrap();
    assert_eq!(offer["needs_consent"], true);
    assert_eq!(
        offer["plugin"]["files"].as_array().unwrap().len(),
        3,
        "{offer}"
    );
    assert!(server.hits().is_empty());

    let out = f.install(&spec, &server, true).unwrap();
    assert_eq!(out["result"]["manifest_verified"], true, "{out}");
    for (name, bytes) in &files {
        assert_eq!(&std::fs::read(spec.file_path(&state, name)).unwrap(), bytes);
    }
    let receipt = read_receipt(&state, spec.id).unwrap().unwrap();
    let mut names: Vec<&str> = receipt.files.iter().map(|f| f.name.as_str()).collect();
    names.sort_unstable();
    let mut want = spec.companions.to_vec();
    want.sort_unstable();
    assert_eq!(names, want);
    assert!(verify_readonly(&state, &spec, Some(f.policy())).is_ok());
    assert_eq!(
        list_with(&state, std::slice::from_ref(&spec), Some(f.policy()))["plugins"][0]["verified"],
        true
    );

    // A companion changed on disk is refused before use, by name.
    let cpu = spec.file_path(&state, spec.companions[1]);
    std::fs::write(&cpu, b"tampered").unwrap();
    let err = verify_readonly(&state, &spec, Some(f.policy())).unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");

    // A receipt that lists other companions than this machine needs (another CPU module) is refused.
    let mut other = read_receipt(&state, spec.id).unwrap().unwrap();
    other.files[1].name = lib("multi-other-cpu").to_string();
    write_receipt(&state, &other).unwrap();
    let err = verify_readonly(&state, &spec, Some(f.policy())).unwrap_err();
    assert!(format!("{err:#}").contains("reinstall it"), "{err:#}");

    // Reinstalling restores the file, and a library left from another machine's install is removed.
    let stray = spec.file_path(&state, lib("multi-old-cpu"));
    std::fs::write(&stray, b"old module").unwrap();
    f.install(&spec, &server, true).unwrap();
    assert!(!stray.exists());
    assert!(verify_readonly(&state, &spec, Some(f.policy())).is_ok());

    let out = remove_spec(&state, &spec).unwrap();
    assert_eq!(out["removed"], true, "{out}");
    for name in spec.files() {
        assert!(!spec.file_path(&state, name).exists(), "{name}");
    }
    assert!(!plugin_dir(&state, spec.id).exists());
}

#[test]
fn a_bad_companion_is_refused_before_anything_is_downloaded() {
    let f = Fixture::new();
    let spec = multi_spec("0.17.0");
    let files = multi_files(&spec);

    // Signed by another key.
    let (other, _) = keypair();
    let mut sigs = sign_all(&f, &files, "0.17.0");
    sigs[2] = sign_detached(
        &other,
        files[2].0,
        "0.17.0",
        &footnote_core::hash(&files[2].1),
    )
    .unwrap();
    let server = multi_release(&files, &[], sigs, None);
    let err = f.install(&spec, &server, true).unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains(&format!("the signature of {} is not valid", files[2].0)),
        "{text}"
    );
    assert!(text.contains("nothing was downloaded"), "{text}");
    assert!(downloads(&server).is_empty(), "{:?}", server.hits());

    // Signed for another version (a mismatched runtime).
    let mut sigs = sign_all(&f, &files, "0.17.0");
    sigs[1] = sign_detached(
        &f.pkcs8,
        files[1].0,
        "0.16.0",
        &footnote_core::hash(&files[1].1),
    )
    .unwrap();
    let server = multi_release(&files, &[], sigs, None);
    assert!(f.install(&spec, &server, true).is_err());
    assert!(downloads(&server).is_empty());

    // The signed manifest leaves a companion out, or lists it for another ABI.
    for edit in [0, 1] {
        let raw = manifest_for(&files, &spec);
        let mut m: Value = serde_json::from_str(&raw).unwrap();
        if edit == 0 {
            m["plugins"].as_array_mut().unwrap().pop();
        } else {
            m["plugins"][1]["abi_version"] = json!(ABI_VERSION + 1);
        }
        let raw = serde_json::to_string(&m).unwrap();
        let server = multi_release(
            &files,
            &[],
            sign_all(&f, &files, "0.17.0"),
            Some((raw.clone(), sign_manifest(&f.pkcs8, &raw, "0.17.0"))),
        );
        let err = f.install(&spec, &server, true).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("nothing was downloaded"), "{text}");
        assert!(
            text.contains(if edit == 0 {
                "lists no"
            } else {
                "this engine needs ABI"
            }),
            "{text}"
        );
        assert!(downloads(&server).is_empty());
    }

    // A companion whose download differs from its signed checksum is not kept, and no receipt is written.
    let server = multi_release(
        &files,
        &[(files[2].0, b"swapped".to_vec())],
        sign_all(&f, &files, "0.17.0"),
        None,
    );
    let err = f.install(&spec, &server, true).unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");
    assert!(!spec.file_path(&f.state(), files[2].0).exists());
    assert!(!receipt_path(&f.state(), spec.id).exists());
    assert!(verify_readonly(&f.state(), &spec, Some(f.policy())).is_err());
}

#[test]
fn a_plugin_with_several_files_installs_offline_from_one_folder() {
    let f = Fixture::new();
    let state = f.state();
    let spec = multi_spec(env!("CARGO_PKG_VERSION"));
    let files = multi_files(&spec);
    let folder = f.dir.path().join("download");
    std::fs::create_dir_all(&folder).unwrap();
    for (name, bytes) in &files {
        std::fs::write(folder.join(name), bytes).unwrap();
    }
    let main = folder.join(spec.asset_name);
    let ctx = f.ctx();
    std::fs::write(
        sibling_sig(&main),
        sign_detached(
            &f.pkcs8,
            files[0].0,
            &spec.version,
            &footnote_core::hash(&files[0].1),
        )
        .unwrap(),
    )
    .unwrap();
    // The companions' signatures are missing: refused, and nothing is placed, not even the checked main file.
    let err = install_file(&state, &spec, &main, None, &ctx).unwrap_err();
    assert!(format!("{err:#}").contains("no signature"), "{err:#}");
    assert!(!spec.binary_path(&state).exists());
    for (name, bytes) in &files[1..] {
        std::fs::write(
            sibling_sig(&folder.join(name)),
            sign_detached(&f.pkcs8, name, &spec.version, &footnote_core::hash(bytes)).unwrap(),
        )
        .unwrap();
    }
    let done = install_file(&state, &spec, &main, None, &ctx).unwrap();
    assert_eq!(done.files.len(), 2);
    assert!(verify_readonly(&state, &spec, Some(f.policy())).is_ok());
}

#[test]
fn a_runtime_for_a_model_is_offered_then_installed_only_with_consent() {
    let f = Fixture::new();
    let state = f.state();
    let spec = multi_spec("0.17.0");
    let files = multi_files(&spec);
    let server = multi_release(&files, &[], sign_all(&f, &files, "0.17.0"), None);
    let url = format!("{}/release", server.base);
    let ctx = f.ctx();

    // Declined (no consent): the offer, with version and size, and no request at all.
    let offer = runtime_for_model_with(&state, &spec, false, &url, &ctx)
        .unwrap()
        .unwrap();
    assert_eq!(offer["needs_consent"], true);
    assert_eq!(offer["plugin"]["version"], "0.17.0");
    assert_eq!(offer["plugin"]["size_bytes"], spec.estimated_bytes);
    assert!(server.hits().is_empty(), "{:?}", server.hits());
    assert!(!receipt_path(&state, spec.id).exists());

    // Forbidden by the company: refused, nothing fetched.
    std::fs::write(
        f.policy(),
        r#"{"plugins": {"multi-plugin": {"action": "forbid", "reason": "no side downloads"}}}"#,
    )
    .unwrap();
    let err = runtime_for_model_with(&state, &spec, true, &url, &ctx).unwrap_err();
    assert!(format!("{err:#}").contains("no side downloads"), "{err:#}");
    assert!(server.hits().is_empty());
    std::fs::remove_file(f.policy()).unwrap();

    // Accepted: installed and verified; asked again, nothing more is fetched.
    assert!(
        runtime_for_model_with(&state, &spec, true, &url, &ctx)
            .unwrap()
            .is_none()
    );
    assert!(verify_readonly(&state, &spec, Some(f.policy())).is_ok());
    let hits = server.hits().len();
    assert!(
        runtime_for_model_with(&state, &spec, false, &url, &ctx)
            .unwrap()
            .is_none()
    );
    assert_eq!(server.hits().len(), hits);

    // Removed: offered again.
    remove_spec(&state, &spec).unwrap();
    assert!(
        runtime_for_model_with(&state, &spec, false, &url, &ctx)
            .unwrap()
            .is_some()
    );
}

#[cfg(feature = "llama")]
#[test]
fn the_gguf_runtime_entry_names_its_files_for_this_processor() {
    let Some(spec) = gguf_spec("0.17.0") else {
        return; // not built for this platform
    };
    assert!(spec.validate().is_ok());
    assert_eq!(spec.id, GGUF_RUNTIME);
    assert_eq!(spec.install_kind, InstallKind::PluginDir);
    assert_eq!(
        spec.asset_name,
        footnote_search::llama::runtime_library_file()
    );
    let cpu: Vec<&&str> = spec
        .companions
        .iter()
        .filter(|n| n.contains("ggml-cpu-"))
        .collect();
    assert_eq!(
        cpu.len(),
        1,
        "exactly one CPU module: {:?}",
        spec.companions
    );
    let variant = footnote_search::llama::host_cpu_variant().unwrap();
    assert_eq!(*cpu[0], footnote_search::llama::cpu_module_file(variant));
    for dep in footnote_search::llama::runtime_dependency_files() {
        assert!(spec.companions.contains(&dep.as_str()), "{dep}");
    }
    assert!(!spec.companions.iter().any(|n| n.contains("llama-common")));
    let t = tempfile::tempdir().unwrap();
    assert_eq!(
        receipt_path(t.path(), spec.id),
        footnote_search::llama::runtime_receipt_path(t.path())
    );
    assert!(catalog().iter().any(|s| s.id == GGUF_RUNTIME));
}

#[test]
fn the_pdfium_entry_describes_the_plugin_and_installs_verifies_and_removes() {
    let spec = pdfium_spec(env!("CARGO_PKG_VERSION"));
    assert_eq!(spec.id, PDFIUM);
    assert_eq!(spec.install_kind, InstallKind::PluginDir);
    assert_eq!(spec.abi_version, PDFIUM_ABI_VERSION);
    assert_eq!(spec.job_kind, "pdfium.download");
    assert!(spec.companions.is_empty());
    assert!(spec.validate().is_ok());
    #[cfg(windows)]
    assert_eq!(spec.asset_name, "pdfium.dll");
    #[cfg(target_os = "macos")]
    assert_eq!(spec.asset_name, "libpdfium.dylib");
    #[cfg(all(unix, not(target_os = "macos")))]
    assert_eq!(spec.asset_name, "libpdfium.so");
    assert!(find(PDFIUM).is_ok());
    assert!(catalog().iter().any(|s| s.id == PDFIUM));

    let f = Fixture::new();
    let state = f.state();
    let expected_bin = state.join("plugins").join("pdfium").join(spec.asset_name);
    assert_eq!(spec.binary_path(&state), expected_bin);

    // Prepare a signed local file for offline install.
    let src_dir = tempfile::tempdir().unwrap();
    let payload = b"fake-pdfium-shared-library";
    let local_file = src_dir.path().join(spec.asset_name);
    std::fs::write(&local_file, payload).unwrap();
    let sig_text = crate::signing::sign_detached(
        &f.pkcs8,
        spec.asset_name,
        &spec.version,
        &footnote_core::hash(payload),
    )
    .unwrap();
    let sig_file = src_dir.path().join(format!("{}.sig", spec.asset_name));
    std::fs::write(&sig_file, &sig_text).unwrap();

    // Offer-first consent: without --yes nothing is installed.
    let offer_out =
        install_with(&state, &spec, false, Some(&local_file), None, "", &f.ctx()).unwrap();
    assert_eq!(offer_out["needs_consent"], true);
    assert!(!expected_bin.exists());

    // Bad signature must be refused and nothing placed.
    let bad_sig = src_dir.path().join("bad.sig");
    let wrong_sig =
        crate::signing::sign_detached(&f.pkcs8, spec.asset_name, &spec.version, &"f".repeat(64))
            .unwrap();
    std::fs::write(&bad_sig, wrong_sig).unwrap();
    assert!(
        install_with(
            &state,
            &spec,
            true,
            Some(&local_file),
            Some(&bad_sig),
            "",
            &f.ctx(),
        )
        .is_err()
    );
    assert!(!expected_bin.exists());

    // Consented local install places binary + receipt and verifies cleanly.
    let done = install_with(&state, &spec, true, Some(&local_file), None, "", &f.ctx()).unwrap();
    assert_eq!(done["installed"], true, "{done}");
    assert!(expected_bin.is_file());
    assert!(verify_spec(&state, &spec, Some(f.policy())).is_ok());

    let listed = list_with(&state, std::slice::from_ref(&spec), Some(f.policy()));
    let row = &listed["plugins"][0];
    assert_eq!(row["id"], PDFIUM);
    assert_eq!(row["installed"], true);
    assert_eq!(row["verified"], true);

    // Tampering with the installed binary must fail verification.
    std::fs::write(&expected_bin, b"tampered").unwrap();
    assert!(verify_readonly(&state, &spec, Some(f.policy())).is_err());

    // Remove cleans up the binary and receipt.
    let removed = remove_spec(&state, &spec).unwrap();
    assert_eq!(removed["removed"], true);
    assert!(!expected_bin.exists());
    assert!(!receipt_path(&state, PDFIUM).exists());
}

#[test]
fn the_onnxruntime_entry_describes_the_plugin_and_installs_verifies_and_removes() {
    let spec = onnxruntime_spec(env!("CARGO_PKG_VERSION"));
    assert_eq!(spec.id, ONNXRUNTIME);
    assert_eq!(spec.install_kind, InstallKind::PluginDir);
    assert_eq!(spec.abi_version, ONNXRUNTIME_ABI_VERSION);
    assert_eq!(spec.job_kind, "onnxruntime.download");
    assert!(spec.companions.is_empty());
    assert!(spec.validate().is_ok());
    #[cfg(windows)]
    assert_eq!(spec.asset_name, "onnxruntime.dll");
    #[cfg(target_os = "macos")]
    assert_eq!(spec.asset_name, "libonnxruntime.dylib");
    #[cfg(all(unix, not(target_os = "macos")))]
    assert_eq!(spec.asset_name, "libonnxruntime.so");
    assert!(find(ONNXRUNTIME).is_ok());
    assert!(catalog().iter().any(|s| s.id == ONNXRUNTIME));

    let f = Fixture::new();
    let state = f.state();
    let expected_bin = state
        .join("plugins")
        .join(ONNXRUNTIME)
        .join(spec.asset_name);
    assert_eq!(spec.binary_path(&state), expected_bin);

    let src_dir = tempfile::tempdir().unwrap();
    let payload = b"fake-onnxruntime-shared-library";
    let local_file = src_dir.path().join(spec.asset_name);
    std::fs::write(&local_file, payload).unwrap();
    let sig_text = crate::signing::sign_detached(
        &f.pkcs8,
        spec.asset_name,
        &spec.version,
        &footnote_core::hash(payload),
    )
    .unwrap();
    let sig_file = src_dir.path().join(format!("{}.sig", spec.asset_name));
    std::fs::write(&sig_file, &sig_text).unwrap();

    // Offer-first consent: without --yes nothing is installed.
    let offer_out =
        install_with(&state, &spec, false, Some(&local_file), None, "", &f.ctx()).unwrap();
    assert_eq!(offer_out["needs_consent"], true);
    assert!(!expected_bin.exists());

    // Consented local install places binary + receipt and verifies cleanly.
    let done = install_with(&state, &spec, true, Some(&local_file), None, "", &f.ctx()).unwrap();
    assert_eq!(done["installed"], true, "{done}");
    assert!(expected_bin.is_file());
    assert!(verify_spec(&state, &spec, Some(f.policy())).is_ok());

    let listed = list_with(&state, std::slice::from_ref(&spec), Some(f.policy()));
    let row = &listed["plugins"][0];
    assert_eq!(row["id"], ONNXRUNTIME);
    assert_eq!(row["installed"], true);
    assert_eq!(row["verified"], true);

    // Tampering with the installed binary must fail verification.
    std::fs::write(&expected_bin, b"tampered").unwrap();
    assert!(verify_readonly(&state, &spec, Some(f.policy())).is_err());

    // Remove cleans up the binary and receipt.
    let removed = remove_spec(&state, &spec).unwrap();
    assert_eq!(removed["removed"], true);
    assert!(!expected_bin.exists());
    assert!(!receipt_path(&state, ONNXRUNTIME).exists());
}

#[test]
fn the_lang_cpp_entry_describes_the_plugin_and_installs_verifies_and_removes() {
    let spec = lang_cpp_spec(env!("CARGO_PKG_VERSION"));
    assert_eq!(spec.id, LANG_CPP);
    assert_eq!(spec.asset_name, LANG_CPP_ASSET);
    #[cfg(feature = "code")]
    assert_eq!(spec.asset_name, footnote_code::LANG_CPP_ASSET);
    assert_eq!(spec.install_kind, InstallKind::PluginDir);
    assert_eq!(spec.abi_version, LANG_CPP_ABI_VERSION);
    assert_eq!(spec.job_kind, "lang-cpp.download");
    assert!(spec.companions.is_empty());
    assert!(spec.validate().is_ok());
    #[cfg(all(windows, target_arch = "aarch64"))]
    assert_eq!(
        spec.asset_name,
        "footnote-lang-cpp-aarch64-pc-windows-msvc.dll"
    );
    #[cfg(all(windows, not(target_arch = "aarch64")))]
    assert_eq!(
        spec.asset_name,
        "footnote-lang-cpp-x86_64-pc-windows-msvc.dll"
    );
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    assert_eq!(
        spec.asset_name,
        "footnote-lang-cpp-aarch64-apple-darwin.dylib"
    );
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    assert_eq!(
        spec.asset_name,
        "footnote-lang-cpp-x86_64-apple-darwin.dylib"
    );
    #[cfg(all(unix, not(target_os = "macos"), target_arch = "aarch64"))]
    assert_eq!(
        spec.asset_name,
        "footnote-lang-cpp-aarch64-unknown-linux-gnu.so"
    );
    #[cfg(all(unix, not(target_os = "macos"), not(target_arch = "aarch64")))]
    assert_eq!(
        spec.asset_name,
        "footnote-lang-cpp-x86_64-unknown-linux-gnu.so"
    );
    assert!(find(LANG_CPP).is_ok());
    assert!(catalog().iter().any(|s| s.id == LANG_CPP));

    let f = Fixture::new();
    let state = f.state();
    let expected_bin = state.join("plugins").join(LANG_CPP).join(spec.asset_name);
    assert_eq!(spec.binary_path(&state), expected_bin);

    let src_dir = tempfile::tempdir().unwrap();
    let payload = b"fake-lang-cpp-shared-library";
    let local_file = src_dir.path().join(spec.asset_name);
    std::fs::write(&local_file, payload).unwrap();
    let sig_text = crate::signing::sign_detached(
        &f.pkcs8,
        spec.asset_name,
        &spec.version,
        &footnote_core::hash(payload),
    )
    .unwrap();
    let sig_file = src_dir.path().join(format!("{}.sig", spec.asset_name));
    std::fs::write(&sig_file, &sig_text).unwrap();

    // Offer-first consent: without --yes nothing is installed.
    let offer_out =
        install_with(&state, &spec, false, Some(&local_file), None, "", &f.ctx()).unwrap();
    assert_eq!(offer_out["needs_consent"], true);
    assert!(!expected_bin.exists());

    // Consented local install places binary + receipt and verifies cleanly.
    let done = install_with(&state, &spec, true, Some(&local_file), None, "", &f.ctx()).unwrap();
    assert_eq!(done["installed"], true, "{done}");
    assert!(expected_bin.is_file());
    assert!(verify_spec(&state, &spec, Some(f.policy())).is_ok());

    let listed = list_with(&state, std::slice::from_ref(&spec), Some(f.policy()));
    let row = &listed["plugins"][0];
    assert_eq!(row["id"], LANG_CPP);
    assert_eq!(row["installed"], true);
    assert_eq!(row["verified"], true);

    // Tampering with the installed binary must fail verification.
    std::fs::write(&expected_bin, b"tampered").unwrap();
    assert!(verify_readonly(&state, &spec, Some(f.policy())).is_err());

    // Remove cleans up the binary and receipt.
    let removed = remove_spec(&state, &spec).unwrap();
    assert_eq!(removed["removed"], true);
    assert!(!expected_bin.exists());
    assert!(!receipt_path(&state, LANG_CPP).exists());
}

#[test]
fn signed_manifest_larger_than_4kib_is_accepted() {
    let f = Fixture::new();
    let spec = test_spec("0.28.4");
    let bytes = b"payload-over-4kib-manifest";
    let files = [(spec.asset_name, bytes.to_vec())];
    let mut plugins = vec![json!({
        "id": spec.id,
        "platform": current_platform(),
        "asset": spec.asset_name,
        "version": spec.version,
        "abi_version": spec.abi_version,
        "size": bytes.len(),
        "sha256": footnote_core::hash(bytes),
    })];
    for i in 0..30 {
        plugins.push(json!({
            "id": format!("extra-plugin-{i}"),
            "platform": "linux-x64",
            "asset": format!("libextra-{i}.so"),
            "version": spec.version,
            "abi_version": 1,
            "size": 1234,
            "sha256": "0".repeat(64),
        }));
    }
    let manifest_raw = format!(
        "{}\n",
        serde_json::to_string_pretty(&json!({
            "format": 1,
            "version": spec.version,
            "plugins": plugins,
        }))
        .unwrap()
    );
    assert!(
        manifest_raw.len() > crate::signing::MAX_TEXT_METADATA_BYTES as usize,
        "expected > 4 KiB manifest, got {} bytes",
        manifest_raw.len()
    );
    let manifest_sig = sign_manifest(&f.pkcs8, &manifest_raw, &spec.version);
    let server = multi_release(
        &files,
        &[],
        sign_all(&f, &files, &spec.version),
        Some((manifest_raw, manifest_sig)),
    );
    let out = f.install(&spec, &server, true).unwrap();
    assert_eq!(out["installed"], true);
    assert_eq!(out["result"]["manifest_verified"], true);
}

#[test]
fn upgrade_installed_reuses_release_and_manifest_across_plugins() {
    let f = Fixture::new();
    let state = f.state();
    let p1_old = test_spec("0.28.3");
    let p2_old = PluginSpec {
        id: "second-plugin",
        asset_name: "second-plugin.bin",
        ..test_spec("0.28.3")
    };
    let p1_new = test_spec("0.28.4");
    let p2_new = PluginSpec {
        id: "second-plugin",
        asset_name: "second-plugin.bin",
        ..test_spec("0.28.4")
    };

    // Pre-install old versions cleanly via multi_release.
    for spec in [&p1_old, &p2_old] {
        let files = [(spec.asset_name, format!("old-{}", spec.id).into_bytes())];
        let server = multi_release(&files, &[], sign_all(&f, &files, &spec.version), None);
        f.install(spec, &server, true).unwrap();
    }

    let new_files = [
        (p1_new.asset_name, b"new-one".to_vec()),
        (p2_new.asset_name, b"new-two".to_vec()),
    ];
    let manifest_raw = format!(
        "{}\n",
        serde_json::to_string_pretty(&json!({
            "format": 1,
            "version": "0.28.4",
            "plugins": [
                {
                    "id": p1_new.id,
                    "platform": current_platform(),
                    "asset": p1_new.asset_name,
                    "version": "0.28.4",
                    "abi_version": p1_new.abi_version,
                    "size": new_files[0].1.len(),
                    "sha256": footnote_core::hash(&new_files[0].1),
                },
                {
                    "id": p2_new.id,
                    "platform": current_platform(),
                    "asset": p2_new.asset_name,
                    "version": "0.28.4",
                    "abi_version": p2_new.abi_version,
                    "size": new_files[1].1.len(),
                    "sha256": footnote_core::hash(&new_files[1].1),
                },
            ],
        }))
        .unwrap()
    );
    let manifest_sig = sign_manifest(&f.pkcs8, &manifest_raw, "0.28.4");
    let server = multi_release(
        &new_files,
        &[],
        sign_all(&f, &new_files, "0.28.4"),
        Some((manifest_raw, manifest_sig)),
    );

    let ctx = f.ctx();
    let release_url = format!("{}/release", server.base);
    let mut cache = ReleaseCache::default();
    let out = upgrade_installed_with(
        &state,
        &[p1_new.clone(), p2_new.clone()],
        true,
        ctx.policy_file.clone(),
        |spec| upgrade_spec_cached(&state, spec, &release_url, &ctx, &mut cache),
    );
    assert_eq!(out["upgraded"].as_array().unwrap().len(), 2, "{out}");
    assert_eq!(out["failed"].as_array().unwrap().len(), 0, "{out}");
    let hits = server.hits();
    assert_eq!(
        hits.iter().filter(|h| *h == "/release").count(),
        1,
        "expected 1 /release fetch: {hits:?}"
    );
    assert_eq!(
        hits.iter().filter(|h| *h == "/manifest").count(),
        1,
        "expected 1 /manifest fetch: {hits:?}"
    );
    assert_eq!(
        hits.iter().filter(|h| *h == "/manifest.sig").count(),
        1,
        "expected 1 /manifest.sig fetch: {hits:?}"
    );
}

#[test]
fn remove_strays_cleans_up_so_versioned_and_uppercase_dll() {
    let f = Fixture::new();
    let state = f.dir.path().join("state");
    let spec = PluginSpec {
        companions: &["companion.dll"],
        ..test_spec("1.0.0")
    };
    let dir = plugin_dir(&state, spec.id);
    std::fs::create_dir_all(&dir).unwrap();
    for valid in [spec.asset_name, "companion.dll"] {
        std::fs::write(dir.join(valid), b"keep").unwrap();
    }
    let strays = [
        "ggml-cpu-evil.DLL",
        "libggml-cpu-evil.so",
        "libggml-cpu-evil.so.0",
    ];
    for stray in strays {
        let p = dir.join(stray);
        std::fs::write(&p, b"stray").unwrap();
        std::fs::write(
            footnote_search::device::gpu_module_hash_path(&p),
            "deadbeef\n",
        )
        .unwrap();
    }
    remove_strays(&state, &spec);
    assert!(dir.join(spec.asset_name).is_file());
    assert!(dir.join("companion.dll").is_file());
    for stray in strays {
        let p = dir.join(stray);
        assert!(!p.exists(), "{stray} should be removed by remove_strays");
        assert!(
            !footnote_search::device::gpu_module_hash_path(&p).exists(),
            "{stray}.sha256 should be removed"
        );
    }
}

#[test]
fn multi_file_install_verifies_all_files_before_swapping_active_dir() {
    let f = Fixture::new();
    let state = f.dir.path().join("state");
    let spec = PluginSpec {
        companions: &["companion.bin"],
        ..test_spec("1.0.0")
    };

    // Install v1 cleanly via offline install_file.
    let v1_dir = f.dir.path().join("v1");
    std::fs::create_dir_all(&v1_dir).unwrap();
    let v1_main = v1_dir.join(spec.asset_name);
    let v1_comp = v1_dir.join("companion.bin");
    std::fs::write(&v1_main, b"v1-main").unwrap();
    std::fs::write(&v1_comp, b"v1-comp").unwrap();
    std::fs::write(
        sibling_sig(&v1_main),
        sign_detached(
            &f.pkcs8,
            spec.asset_name,
            "1.0.0",
            &footnote_core::hash(b"v1-main"),
        )
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        sibling_sig(&v1_comp),
        sign_detached(
            &f.pkcs8,
            "companion.bin",
            "1.0.0",
            &footnote_core::hash(b"v1-comp"),
        )
        .unwrap(),
    )
    .unwrap();
    install_file(&state, &spec, &v1_main, None, &f.ctx()).unwrap();

    // Now test release install where main succeeds & verifies, but companion fails SHA-256 on download.
    let v2_spec = PluginSpec {
        companions: &["companion.bin"],
        ..test_spec("2.0.0")
    };
    let v2_main_bytes = b"v2-main".to_vec();
    let v2_comp_claimed = b"v2-comp-expected".to_vec();
    let v2_comp_actual = b"v2-comp-tampered".to_vec();
    let main_sum = footnote_core::hash(&v2_main_bytes);
    let comp_sum = footnote_core::hash(&v2_comp_claimed);
    let main_sig = sign_detached(&f.pkcs8, v2_spec.asset_name, "2.0.0", &main_sum).unwrap();
    let comp_sig = sign_detached(&f.pkcs8, "companion.bin", "2.0.0", &comp_sum).unwrap();
    let server = Server::start(move |base: &str| {
        let rel = json!({"tag_name": "v2.0.0", "assets": {"links": [
            {"name": "test-plugin.bin", "direct_asset_url": format!("{base}/main")},
            {"name": "test-plugin.bin.sha256", "direct_asset_url": format!("{base}/main.sha")},
            {"name": "test-plugin.bin.sig", "direct_asset_url": format!("{base}/main.sig")},
            {"name": "companion.bin", "direct_asset_url": format!("{base}/comp")},
            {"name": "companion.bin.sha256", "direct_asset_url": format!("{base}/comp.sha")},
            {"name": "companion.bin.sig", "direct_asset_url": format!("{base}/comp.sig")},
        ]}});
        vec![
            ("/release".to_string(), rel.to_string().into_bytes()),
            ("/main".to_string(), v2_main_bytes.clone()),
            (
                "/main.sha".to_string(),
                format!("{main_sum}  test-plugin.bin\n").into_bytes(),
            ),
            ("/main.sig".to_string(), main_sig.clone().into_bytes()),
            ("/comp".to_string(), v2_comp_actual.clone()),
            (
                "/comp.sha".to_string(),
                format!("{comp_sum}  companion.bin\n").into_bytes(),
            ),
            ("/comp.sig".to_string(), comp_sig.clone().into_bytes()),
        ]
    });
    let err = install_release(
        &state,
        &v2_spec,
        &format!("{}/release", server.base),
        &f.ctx(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("SHA-256"), "{err:#}");
    // Active directory MUST still hold intact v1 main file (not overwritten by v2 main).
    assert_eq!(
        std::fs::read(v2_spec.file_path(&state, v2_spec.asset_name)).unwrap(),
        b"v1-main"
    );
    assert_eq!(
        std::fs::read(v2_spec.file_path(&state, "companion.bin")).unwrap(),
        b"v1-comp"
    );
}

fn github_mirror_server(f: &Fixture, version: &str, bytes: &[u8]) -> Server {
    let sum = footnote_core::hash(bytes);
    let sig = sign_detached(&f.pkcs8, "test-plugin.bin", version, &sum).unwrap();
    let manifest_raw = manifest_json(bytes, version, |_| {});
    let manifest_sig = sign_manifest(&f.pkcs8, &manifest_raw, version);
    let bytes = bytes.to_vec();
    let version = version.to_string();
    Server::start(move |base: &str| {
        let rel = json!({
            "tag_name": format!("v{version}"),
            "assets": [
                {"name": "test-plugin.bin", "browser_download_url": format!("{base}/test-plugin.bin"), "size": bytes.len()},
                {"name": "test-plugin.bin.sha256", "browser_download_url": format!("{base}/test-plugin.bin.sha256")},
                {"name": "test-plugin.bin.sig", "browser_download_url": format!("{base}/test-plugin.bin.sig")},
                {"name": MANIFEST_NAME, "browser_download_url": format!("{base}/{MANIFEST_NAME}")},
                {"name": format!("{MANIFEST_NAME}.sig"), "browser_download_url": format!("{base}/{MANIFEST_NAME}.sig")},
            ]
        });
        vec![
            ("/release".to_string(), rel.to_string().into_bytes()),
            ("/test-plugin.bin".to_string(), bytes),
            (
                "/test-plugin.bin.sha256".to_string(),
                format!("{sum}  test-plugin.bin\n").into_bytes(),
            ),
            ("/test-plugin.bin.sig".to_string(), sig.into_bytes()),
            (format!("/{MANIFEST_NAME}"), manifest_raw.into_bytes()),
            (format!("/{MANIFEST_NAME}.sig"), manifest_sig.into_bytes()),
        ]
    })
}

#[test]
fn install_falls_back_to_github_api_mirror_when_primary_fails() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("1.2.3");
    let primary_down = Server::start(|_| vec![]);
    let mirror = github_mirror_server(&f, "1.2.3", b"mirror-plugin-bytes");
    let sources = vec![
        ReleaseSource::Api(format!("{}/release", primary_down.base)),
        ReleaseSource::Api(format!("{}/release", mirror.base)),
    ];
    let mut cache = ReleaseCache::default();
    let done = install_release_with_sources(&state, &spec, &sources, &f.ctx(), &mut cache).unwrap();
    assert!(done.manifest_verified);
    assert_eq!(
        std::fs::read(spec.binary_path(&state)).unwrap(),
        b"mirror-plugin-bytes"
    );
    assert_eq!(primary_down.hits(), vec!["/release"]);
    assert!(mirror.hits().contains(&"/test-plugin.bin".to_string()));
}

#[test]
fn install_falls_back_to_direct_github_urls_when_both_apis_fail() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("1.2.3");
    let primary_down = Server::start(|_| vec![]);
    let api_mirror_down = Server::start(|_| vec![]);
    let direct = github_mirror_server(&f, "1.2.3", b"direct-plugin-bytes");
    let sources = vec![
        ReleaseSource::Api(format!("{}/release", primary_down.base)),
        ReleaseSource::Api(format!("{}/release", api_mirror_down.base)),
        ReleaseSource::DirectBase(direct.base.clone()),
    ];
    let mut cache = ReleaseCache::default();
    let done = install_release_with_sources(&state, &spec, &sources, &f.ctx(), &mut cache).unwrap();
    assert!(done.manifest_verified);
    assert_eq!(
        std::fs::read(spec.binary_path(&state)).unwrap(),
        b"direct-plugin-bytes"
    );
    assert_eq!(primary_down.hits(), vec!["/release"]);
    assert_eq!(api_mirror_down.hits(), vec!["/release"]);
    assert!(!direct.hits().contains(&"/release".to_string()));
    assert!(direct.hits().contains(&"/test-plugin.bin".to_string()));
}

#[test]
fn install_falls_back_when_primary_asset_download_fails() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("1.2.3");
    let primary = Server::start(|base: &str| {
        let rel = json!({"tag_name": "v1.2.3", "assets": {"links": [
            {"name": "test-plugin.bin", "direct_asset_url": format!("{base}/missing.bin")},
            {"name": "test-plugin.bin.sha256", "direct_asset_url": format!("{base}/missing.sha256")},
            {"name": "test-plugin.bin.sig", "direct_asset_url": format!("{base}/missing.sig")},
        ]}});
        vec![("/release".to_string(), rel.to_string().into_bytes())]
    });
    let mirror = github_mirror_server(&f, "1.2.3", b"fallback-after-asset-404");
    let sources = vec![
        ReleaseSource::Api(format!("{}/release", primary.base)),
        ReleaseSource::Api(format!("{}/release", mirror.base)),
    ];
    let mut cache = ReleaseCache::default();
    let done = install_release_with_sources(&state, &spec, &sources, &f.ctx(), &mut cache).unwrap();
    assert!(done.manifest_verified);
    assert_eq!(
        std::fs::read(spec.binary_path(&state)).unwrap(),
        b"fallback-after-asset-404"
    );
    assert!(primary.hits().contains(&"/missing.sha256".to_string()));
    assert!(mirror.hits().contains(&"/test-plugin.bin".to_string()));
}

#[test]
fn install_never_falls_back_on_invalid_signature() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("1.2.3");
    let bytes = b"authentic-bytes";
    let sum = footnote_core::hash(bytes);
    let bad_sig = sign_detached(&f.pkcs8, "test-plugin.bin", "1.2.3", &sum)
        .unwrap()
        .replacen("sig=", "sig=00", 1);
    let primary = release_with_manifest(bytes, bad_sig, None, None, &[]);
    let untouched_mirror = github_mirror_server(&f, "1.2.3", bytes);
    let sources = vec![
        ReleaseSource::Api(format!("{}/release", primary.base)),
        ReleaseSource::Api(format!("{}/release", untouched_mirror.base)),
    ];
    let mut cache = ReleaseCache::default();
    let err =
        install_release_with_sources(&state, &spec, &sources, &f.ctx(), &mut cache).unwrap_err();
    assert!(
        format!("{err:#}").contains("signature of test-plugin.bin is not valid"),
        "{err:#}"
    );
    assert!(
        untouched_mirror.hits().is_empty(),
        "mirror must not be called after invalid signature: {:?}",
        untouched_mirror.hits()
    );
}

#[test]
fn upgrade_batch_caches_failed_primary_and_skips_it_for_second_plugin() {
    let f = Fixture::new();
    let state = f.state();
    let p1 = PluginSpec {
        id: "p1",
        asset_name: "p1.bin",
        ..test_spec("2.0.0")
    };
    let p2 = PluginSpec {
        id: "p2",
        asset_name: "p2.bin",
        ..test_spec("2.0.0")
    };
    let b1 = b"p1-new-bytes".to_vec();
    let b2 = b"p2-new-bytes".to_vec();
    let s1 = footnote_core::hash(&b1);
    let s2 = footnote_core::hash(&b2);
    let sig1 = sign_detached(&f.pkcs8, "p1.bin", "2.0.0", &s1).unwrap();
    let sig2 = sign_detached(&f.pkcs8, "p2.bin", "2.0.0", &s2).unwrap();
    let manifest_raw = format!(
        "{}\n",
        serde_json::to_string_pretty(&json!({
            "format": 1,
            "version": "2.0.0",
            "plugins": [
                {"id": "p1", "platform": current_platform(), "asset": "p1.bin", "version": "2.0.0", "abi_version": ABI_VERSION, "size": b1.len(), "sha256": s1},
                {"id": "p2", "platform": current_platform(), "asset": "p2.bin", "version": "2.0.0", "abi_version": ABI_VERSION, "size": b2.len(), "sha256": s2},
            ]
        }))
        .unwrap()
    );
    let manifest_sig = sign_manifest(&f.pkcs8, &manifest_raw, "2.0.0");

    let primary_down = Server::start(|_| vec![]);
    let mirror = Server::start(move |base: &str| {
        let rel = json!({
            "tag_name": "v2.0.0",
            "assets": [
                {"name": "p1.bin", "browser_download_url": format!("{base}/p1.bin"), "size": b1.len()},
                {"name": "p1.bin.sha256", "browser_download_url": format!("{base}/p1.bin.sha256")},
                {"name": "p1.bin.sig", "browser_download_url": format!("{base}/p1.bin.sig")},
                {"name": "p2.bin", "browser_download_url": format!("{base}/p2.bin"), "size": b2.len()},
                {"name": "p2.bin.sha256", "browser_download_url": format!("{base}/p2.bin.sha256")},
                {"name": "p2.bin.sig", "browser_download_url": format!("{base}/p2.bin.sig")},
                {"name": MANIFEST_NAME, "browser_download_url": format!("{base}/{MANIFEST_NAME}")},
                {"name": format!("{MANIFEST_NAME}.sig"), "browser_download_url": format!("{base}/{MANIFEST_NAME}.sig")},
            ]
        });
        vec![
            ("/release".to_string(), rel.to_string().into_bytes()),
            ("/p1.bin".to_string(), b1),
            (
                "/p1.bin.sha256".to_string(),
                format!("{s1}  p1.bin\n").into_bytes(),
            ),
            ("/p1.bin.sig".to_string(), sig1.into_bytes()),
            ("/p2.bin".to_string(), b2),
            (
                "/p2.bin.sha256".to_string(),
                format!("{s2}  p2.bin\n").into_bytes(),
            ),
            ("/p2.bin.sig".to_string(), sig2.into_bytes()),
            (format!("/{MANIFEST_NAME}"), manifest_raw.into_bytes()),
            (format!("/{MANIFEST_NAME}.sig"), manifest_sig.into_bytes()),
        ]
    });

    let sources = vec![
        ReleaseSource::Api(format!("{}/release", primary_down.base)),
        ReleaseSource::Api(format!("{}/release", mirror.base)),
    ];
    let mut cache = ReleaseCache::default();
    install_release_with_sources(&state, &p1, &sources, &f.ctx(), &mut cache).unwrap();
    install_release_with_sources(&state, &p2, &sources, &f.ctx(), &mut cache).unwrap();
    assert_eq!(
        primary_down
            .hits()
            .iter()
            .filter(|h| *h == "/release")
            .count(),
        1,
        "failed primary API must be cached across batch: {:?}",
        primary_down.hits()
    );
    assert_eq!(
        mirror.hits().iter().filter(|h| *h == "/release").count(),
        1,
        "mirror API must be cached across batch: {:?}",
        mirror.hits()
    );
}

#[test]
fn install_never_falls_back_on_symlinked_dest() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("1.2.3");
    let dest = spec.binary_path(&state);
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    let target = f.dir.path().join("outside-target.bin");
    std::fs::write(&target, b"outside").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &dest).unwrap();
    #[cfg(windows)]
    match std::os::windows::fs::symlink_file(&target, &dest) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(1314) => {
            let dir = f.dir.path().join("outside-target-dir");
            std::fs::create_dir(&dir).unwrap();
            let linked = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&dest)
                .arg(&dir)
                .output()
                .unwrap();
            assert!(linked.status.success(), "mklink /J failed: {linked:?}");
        }
        Err(e) => panic!("create symlink: {e}"),
    }

    let bytes = b"plugin-bytes";
    let raw = manifest_json(bytes, "1.2.3", |_| {});
    let primary = release_with_manifest(
        bytes,
        signed(&f.pkcs8, bytes, "1.2.3"),
        Some(raw.clone()),
        Some(sign_manifest(&f.pkcs8, &raw, "1.2.3")),
        &[],
    );
    let untouched_mirror = github_mirror_server(&f, "1.2.3", bytes);
    let sources = vec![
        ReleaseSource::Api(format!("{}/release", primary.base)),
        ReleaseSource::Api(format!("{}/release", untouched_mirror.base)),
    ];
    let mut cache = ReleaseCache::default();
    let err =
        install_release_with_sources(&state, &spec, &sources, &f.ctx(), &mut cache).unwrap_err();
    assert!(
        format!("{err:#}").contains("symlinks/reparse points"),
        "{err:#}"
    );
    assert!(
        !primary.hits().contains(&"/bin".to_string()),
        "primary /bin must not be downloaded when dest is a link"
    );
    assert!(
        untouched_mirror.hits().is_empty(),
        "mirror must not be called on symlinked dest: {:?}",
        untouched_mirror.hits()
    );
}

#[test]
fn install_refuses_manifest_stripping_fallback_after_primary_advertises_manifest() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("1.2.3");
    let bytes = b"plugin-bytes";
    let sum = footnote_core::hash(bytes);
    let sig = sign_detached(&f.pkcs8, "test-plugin.bin", "1.2.3", &sum).unwrap();

    // 1. Primary advertises manifest + sig, fails with 404 (transport) on /manifest.
    let p_sum = sum.clone();
    let p_sig = sig.clone();
    let primary = Server::start(move |base: &str| {
        let rel = json!({"tag_name": "v1.2.3", "assets": {"links": [
            {"name": "test-plugin.bin", "direct_asset_url": format!("{base}/bin")},
            {"name": "test-plugin.bin.sha256", "direct_asset_url": format!("{base}/sha")},
            {"name": "test-plugin.bin.sig", "direct_asset_url": format!("{base}/sig")},
            {"name": MANIFEST_NAME, "direct_asset_url": format!("{base}/manifest")},
            {"name": format!("{MANIFEST_NAME}.sig"), "direct_asset_url": format!("{base}/manifest.sig")},
        ]}});
        vec![
            ("/release".to_string(), rel.to_string().into_bytes()),
            (
                "/sha".to_string(),
                format!("{p_sum}  test-plugin.bin\n").into_bytes(),
            ),
            ("/sig".to_string(), p_sig.into_bytes()),
        ]
    });

    // Mirror omits both plugins-manifest.json and plugins-manifest.json.sig.
    let m_bytes = bytes.to_vec();
    let m_sum = sum;
    let m_sig = sig;
    let stripped_mirror = Server::start(move |base: &str| {
        let rel = json!({
            "tag_name": "v1.2.3",
            "assets": [
                {"name": "test-plugin.bin", "browser_download_url": format!("{base}/test-plugin.bin"), "size": m_bytes.len()},
                {"name": "test-plugin.bin.sha256", "browser_download_url": format!("{base}/test-plugin.bin.sha256")},
                {"name": "test-plugin.bin.sig", "browser_download_url": format!("{base}/test-plugin.bin.sig")},
            ]
        });
        vec![
            ("/release".to_string(), rel.to_string().into_bytes()),
            ("/test-plugin.bin".to_string(), m_bytes),
            (
                "/test-plugin.bin.sha256".to_string(),
                format!("{m_sum}  test-plugin.bin\n").into_bytes(),
            ),
            ("/test-plugin.bin.sig".to_string(), m_sig.into_bytes()),
        ]
    });

    let sources = vec![
        ReleaseSource::Api(format!("{}/release", primary.base)),
        ReleaseSource::Api(format!("{}/release", stripped_mirror.base)),
    ];
    let mut cache = ReleaseCache::default();
    let err =
        install_release_with_sources(&state, &spec, &sources, &f.ctx(), &mut cache).unwrap_err();
    assert!(
        format!("{err:#}").contains(MANIFEST_NAME),
        "expected manifest downgrade error, got: {err:#}"
    );
    assert!(
        !stripped_mirror
            .hits()
            .contains(&"/test-plugin.bin".to_string()),
        "must not download from manifest-stripping mirror: {:?}",
        stripped_mirror.hits()
    );
    assert!(nothing_placed(&state, &spec));

    // 2. Primary advertises manifest + sig but misses the plugin asset link; fallback still cannot strip manifest.
    let primary_missing_asset = Server::start(|base: &str| {
        let rel = json!({"tag_name": "v1.2.3", "assets": {"links": [
            {"name": MANIFEST_NAME, "direct_asset_url": format!("{base}/manifest")},
            {"name": format!("{MANIFEST_NAME}.sig"), "direct_asset_url": format!("{base}/manifest.sig")},
        ]}});
        vec![("/release".to_string(), rel.to_string().into_bytes())]
    });
    let sources2 = vec![
        ReleaseSource::Api(format!("{}/release", primary_missing_asset.base)),
        ReleaseSource::Api(format!("{}/release", stripped_mirror.base)),
    ];
    let mut cache2 = ReleaseCache::default();
    let err2 =
        install_release_with_sources(&state, &spec, &sources2, &f.ctx(), &mut cache2).unwrap_err();
    assert!(
        format!("{err:#}").contains(MANIFEST_NAME),
        "expected manifest downgrade error when primary missed asset, got: {err2:#}"
    );
    assert!(
        !stripped_mirror
            .hits()
            .contains(&"/test-plugin.bin".to_string()),
        "must not download from manifest-stripping mirror: {:?}",
        stripped_mirror.hits()
    );
    assert!(nothing_placed(&state, &spec));
}

#[test]
fn install_never_falls_back_on_oversize_streaming_body() {
    use std::io::{Read, Write};
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("1.2.3");
    let bytes = b"12345"; // 5 bytes
    let raw = manifest_json(bytes, "1.2.3", |_| {});
    let manifest_sig = sign_manifest(&f.pkcs8, &raw, "1.2.3");
    let sum = footnote_core::hash(bytes);
    let sig = signed(&f.pkcs8, bytes, "1.2.3");

    // Raw HTTP server returning 10 bytes with NO Content-Length to hit `exceeded cap of`.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bin_base = format!("http://{}", listener.local_addr().unwrap());
    let bin_handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            if path == "/__stop" {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                break;
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n0123456789");
        }
    });
    let bin_url = format!("{bin_base}/bin");
    let primary = Server::start(move |base: &str| {
        let rel = json!({"tag_name": "v1.2.3", "assets": {"links": [
            {"name": "test-plugin.bin", "direct_asset_url": bin_url},
            {"name": "test-plugin.bin.sha256", "direct_asset_url": format!("{base}/sha")},
            {"name": "test-plugin.bin.sig", "direct_asset_url": format!("{base}/sig")},
            {"name": MANIFEST_NAME, "direct_asset_url": format!("{base}/manifest")},
            {"name": format!("{MANIFEST_NAME}.sig"), "direct_asset_url": format!("{base}/manifest.sig")},
        ]}});
        vec![
            ("/release".to_string(), rel.to_string().into_bytes()),
            (
                "/sha".to_string(),
                format!("{sum}  test-plugin.bin\n").into_bytes(),
            ),
            ("/sig".to_string(), sig.into_bytes()),
            ("/manifest".to_string(), raw.into_bytes()),
            ("/manifest.sig".to_string(), manifest_sig.into_bytes()),
        ]
    });
    let untouched_mirror = github_mirror_server(&f, "1.2.3", bytes);
    let sources = vec![
        ReleaseSource::Api(format!("{}/release", primary.base)),
        ReleaseSource::Api(format!("{}/release", untouched_mirror.base)),
    ];
    let mut cache = ReleaseCache::default();
    let err =
        install_release_with_sources(&state, &spec, &sources, &f.ctx(), &mut cache).unwrap_err();
    let _ = crate::models::agent()
        .get(&format!("{bin_base}/__stop"))
        .call();
    let _ = bin_handle.join();
    assert!(format!("{err:#}").contains("exceeded cap of"), "{err:#}");
    assert!(
        untouched_mirror.hits().is_empty(),
        "mirror must not be called on oversize streaming body: {:?}",
        untouched_mirror.hits()
    );
    assert!(nothing_placed(&state, &spec));
}

#[test]
fn commit_install_rolls_back_when_companion_record_hash_fails() {
    let f = Fixture::new();
    let state = f.state();
    let spec = PluginSpec {
        companions: &["companion.bin"],
        ..test_spec("2.0.0")
    };
    let dir = plugin_dir(&state, spec.id);
    std::fs::create_dir_all(&dir).unwrap();

    let main_dest = spec.file_path(&state, spec.asset_name);
    let comp_dest = spec.file_path(&state, "companion.bin");
    let old_main = b"old main";
    let old_comp = b"old comp";
    let new_main = b"new main";
    let new_comp = b"new comp";
    let old_main_sha = footnote_core::hash(old_main);
    let old_comp_sha = footnote_core::hash(old_comp);
    let new_main_sha = footnote_core::hash(new_main);
    let new_comp_sha = footnote_core::hash(new_comp);

    std::fs::write(&main_dest, old_main).unwrap();
    std::fs::write(&comp_dest, old_comp).unwrap();
    footnote_core::plugin_verify::write_hash_sidecar(&main_dest, &old_main_sha).unwrap();
    footnote_core::plugin_verify::write_hash_sidecar(&comp_dest, &old_comp_sha).unwrap();
    let stray = dir.join(format!("stray{}", std::env::consts::DLL_SUFFIX));
    std::fs::write(&stray, b"stray").unwrap();

    let old_receipt = Receipt {
        id: spec.id.to_string(),
        name: spec.name.to_string(),
        platform: spec.platform.to_string(),
        version: "1.0.0".to_string(),
        abi_version: spec.abi_version,
        sha256: old_main_sha.clone(),
        size_bytes: old_main.len() as u64,
        source: "old".to_string(),
        path: main_dest.clone(),
        installed_at: 1,
        verified_at: 1,
        signature_key_id: None,
        manifest_verified: false,
        files: vec![receipt::ReceiptFile {
            name: "companion.bin".to_string(),
            sha256: old_comp_sha.clone(),
            size_bytes: old_comp.len() as u64,
        }],
        provider: None,
    };
    write_receipt(&state, &old_receipt).unwrap();

    let main_staged = dir.join("test-plugin.bin.staged");
    let comp_staged = dir.join("companion.bin.staged");
    std::fs::write(&main_staged, new_main).unwrap();
    std::fs::write(&comp_staged, new_comp).unwrap();

    let swaps = vec![
        (main_staged, main_dest.clone()),
        (comp_staged, comp_dest.clone()),
    ];
    let hash_files = vec![
        (main_dest.clone(), new_main_sha.clone()),
        (comp_dest.clone(), new_comp_sha),
    ];
    let calls = std::cell::Cell::new(0usize);
    let err = install::commit_install(
        &state,
        &spec,
        &swaps,
        &hash_files,
        || panic!("build_done must not run after record_hash fails"),
        |dest, sha| {
            let n = calls.get();
            calls.set(n + 1);
            if n == 1 {
                anyhow::bail!("injected companion sidecar failure for {}", dest.display());
            }
            receipt::record_hash(dest, sha)
        },
        receipt::record_install,
    )
    .unwrap_err();

    assert!(
        format!("{err:#}").contains("injected companion sidecar failure"),
        "{err:#}"
    );
    assert_eq!(std::fs::read(&main_dest).unwrap(), old_main);
    assert_eq!(std::fs::read(&comp_dest).unwrap(), old_comp);
    assert_eq!(
        footnote_core::plugin_verify::read_hash_sidecar(&main_dest).as_deref(),
        Some(old_main_sha.as_str())
    );
    assert_eq!(
        footnote_core::plugin_verify::read_hash_sidecar(&comp_dest).as_deref(),
        Some(old_comp_sha.as_str())
    );
    assert_eq!(read_receipt(&state, spec.id).unwrap(), Some(old_receipt));
    assert!(
        stray.exists(),
        "stray must not be deleted on failed install"
    );
    assert!(!dir.join("test-plugin.bin.bak").exists());
    assert!(!dir.join("companion.bin.bak").exists());
}

#[test]
fn commit_install_rolls_back_when_record_install_fails_and_keeps_strays() {
    let f = Fixture::new();
    let state = f.state();
    let spec = PluginSpec {
        companions: &["companion.bin"],
        ..test_spec("2.0.0")
    };
    let dir = plugin_dir(&state, spec.id);
    std::fs::create_dir_all(&dir).unwrap();

    let main_dest = spec.file_path(&state, spec.asset_name);
    let comp_dest = spec.file_path(&state, "companion.bin");
    let old_main = b"old main";
    let old_comp = b"old comp";
    let new_main = b"new main";
    let new_comp = b"new comp";
    let old_main_sha = footnote_core::hash(old_main);
    let old_comp_sha = footnote_core::hash(old_comp);
    let new_main_sha = footnote_core::hash(new_main);
    let new_comp_sha = footnote_core::hash(new_comp);

    std::fs::write(&main_dest, old_main).unwrap();
    std::fs::write(&comp_dest, old_comp).unwrap();
    footnote_core::plugin_verify::write_hash_sidecar(&main_dest, &old_main_sha).unwrap();
    footnote_core::plugin_verify::write_hash_sidecar(&comp_dest, &old_comp_sha).unwrap();
    let stray = dir.join(format!("stray{}", std::env::consts::DLL_SUFFIX));
    std::fs::write(&stray, b"stray").unwrap();

    let old_receipt = Receipt {
        id: spec.id.to_string(),
        name: spec.name.to_string(),
        platform: spec.platform.to_string(),
        version: "1.0.0".to_string(),
        abi_version: spec.abi_version,
        sha256: old_main_sha.clone(),
        size_bytes: old_main.len() as u64,
        source: "old".to_string(),
        path: main_dest.clone(),
        installed_at: 1,
        verified_at: 1,
        signature_key_id: None,
        manifest_verified: false,
        files: vec![receipt::ReceiptFile {
            name: "companion.bin".to_string(),
            sha256: old_comp_sha.clone(),
            size_bytes: old_comp.len() as u64,
        }],
        provider: None,
    };
    write_receipt(&state, &old_receipt).unwrap();

    let main_staged = dir.join("test-plugin.bin.staged");
    let comp_staged = dir.join("companion.bin.staged");
    std::fs::write(&main_staged, new_main).unwrap();
    std::fs::write(&comp_staged, new_comp).unwrap();

    let swaps = vec![
        (main_staged, main_dest.clone()),
        (comp_staged, comp_dest.clone()),
    ];
    let hash_files = vec![
        (main_dest.clone(), new_main_sha.clone()),
        (comp_dest.clone(), new_comp_sha.clone()),
    ];
    let err = install::commit_install(
        &state,
        &spec,
        &swaps,
        &hash_files,
        || {
            Ok(Installed {
                path: main_dest.clone(),
                sha256: new_main_sha.clone(),
                cached: false,
                signature_key_id: None,
                source: "new".to_string(),
                manifest_verified: false,
                files: vec![receipt::ReceiptFile {
                    name: "companion.bin".to_string(),
                    sha256: new_comp_sha.clone(),
                    size_bytes: new_comp.len() as u64,
                }],
            })
        },
        receipt::record_hash,
        |_, _, _| anyhow::bail!("injected receipt write failure"),
    )
    .unwrap_err();

    assert!(
        format!("{err:#}").contains("injected receipt write failure"),
        "{err:#}"
    );
    assert_eq!(std::fs::read(&main_dest).unwrap(), old_main);
    assert_eq!(std::fs::read(&comp_dest).unwrap(), old_comp);
    assert_eq!(
        footnote_core::plugin_verify::read_hash_sidecar(&main_dest).as_deref(),
        Some(old_main_sha.as_str())
    );
    assert_eq!(
        footnote_core::plugin_verify::read_hash_sidecar(&comp_dest).as_deref(),
        Some(old_comp_sha.as_str())
    );
    assert_eq!(read_receipt(&state, spec.id).unwrap(), Some(old_receipt));
    assert!(
        stray.exists(),
        "stray must not be deleted on failed install"
    );
    assert!(!dir.join("test-plugin.bin.bak").exists());
    assert!(!dir.join("companion.bin.bak").exists());
}

#[test]
fn commit_install_surfaces_rollback_failures() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("2.0.0");
    let dir = plugin_dir(&state, spec.id);
    std::fs::create_dir_all(&dir).unwrap();

    let main_dest = spec.file_path(&state, spec.asset_name);
    let old_main = b"old main";
    let new_main = b"new main";
    let old_main_sha = footnote_core::hash(old_main);
    let new_main_sha = footnote_core::hash(new_main);

    std::fs::write(&main_dest, old_main).unwrap();
    footnote_core::plugin_verify::write_hash_sidecar(&main_dest, &old_main_sha).unwrap();
    let main_staged = dir.join("test-plugin.bin.staged");
    std::fs::write(&main_staged, new_main).unwrap();

    let swaps = vec![(main_staged, main_dest.clone())];
    let hash_files = vec![(main_dest.clone(), new_main_sha.clone())];
    let err = install::commit_install(
        &state,
        &spec,
        &swaps,
        &hash_files,
        || {
            Ok(Installed {
                path: main_dest.clone(),
                sha256: new_main_sha.clone(),
                cached: false,
                signature_key_id: None,
                source: "new".to_string(),
                manifest_verified: false,
                files: vec![],
            })
        },
        receipt::record_hash,
        |_, _, _| {
            // Remove the backup and replace the sidecar with a directory so both rollback steps fail.
            std::fs::remove_file(dir.join("test-plugin.bin.bak")).unwrap();
            let sidecar = footnote_core::plugin_verify::hash_sidecar_path(&main_dest);
            std::fs::remove_file(&sidecar).unwrap();
            std::fs::create_dir(&sidecar).unwrap();
            anyhow::bail!("injected receipt failure");
        },
    )
    .unwrap_err();

    let msg = format!("{err:#}");
    assert!(msg.contains("injected receipt failure"), "{msg}");
    assert!(msg.contains("rollback failed"), "{msg}");
    assert!(msg.contains("restore"), "{msg}");
    assert!(msg.contains("test-plugin.bin.sha256"), "{msg}");
    assert!(msg.contains("test-plugin.bin.bak"), "{msg}");
}

#[test]
fn refresh_after_update_is_noop_when_nothing_is_due() {
    let f = Fixture::new();
    let state = f.state();
    let spec = test_spec("1.0.0");
    let restarts = std::cell::Cell::new(0);
    let installs = std::cell::Cell::new(0);
    let backfills = std::cell::Cell::new(0);

    let out = refresh_after_update_with(
        &state,
        std::slice::from_ref(&spec),
        Some(f.policy()),
        |_| true,
        |_| {
            restarts.set(restarts.get() + 1);
            Ok(json!({"stopped": 1}))
        },
        |_| {
            installs.set(installs.get() + 1);
            Ok(json!({"ok": true}))
        },
        |_| {
            backfills.set(backfills.get() + 1);
            true
        },
    );
    assert_eq!(
        restarts.get(),
        0,
        "must not restart when nothing is installed"
    );
    assert_eq!(installs.get(), 0, "must never install unconsented plugins");
    assert_eq!(backfills.get(), 0);
    assert_eq!(out["upgraded"], json!([]));
    assert_eq!(out["pending"], json!([]));
    assert_eq!(out["failed"], json!([]));
}

#[test]
fn refresh_after_update_restarts_workers_for_allowed_multifile_and_backfills() {
    let f = Fixture::new();
    let state = f.state();
    let spec = PluginSpec {
        id: "gguf-runtime",
        companions: &["companion.bin"],
        ..test_spec("2.0.0")
    };
    let dir = plugin_dir(&state, spec.id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(spec.binary_path(&state), b"old-main").unwrap();
    let old = Receipt {
        id: spec.id.to_string(),
        name: spec.name.to_string(),
        platform: spec.platform.to_string(),
        version: "1.9.0".to_string(),
        abi_version: spec.abi_version,
        sha256: footnote_core::hash(b"old-main"),
        size_bytes: 8,
        source: "old".to_string(),
        path: spec.binary_path(&state),
        installed_at: 1,
        verified_at: 1,
        signature_key_id: None,
        manifest_verified: false,
        files: vec![],
        provider: None,
    };
    write_receipt(&state, &old).unwrap();

    let order = std::cell::RefCell::new(Vec::<&str>::new());
    let out = refresh_after_update_with(
        &state,
        std::slice::from_ref(&spec),
        Some(f.policy()),
        |_| true,
        |_| {
            order.borrow_mut().push("restart");
            Ok(json!({"stopped": 1}))
        },
        |s| {
            assert_eq!(s.id, "gguf-runtime");
            order.borrow_mut().push("install");
            Ok(json!({"ok": true}))
        },
        |_| {
            order.borrow_mut().push("backfill");
            true
        },
    );
    assert_eq!(*order.borrow(), vec!["restart", "install", "backfill"]);
    assert_eq!(out["workers_restarted"]["stopped"], 1);
    assert_eq!(out["memory_backfill_started"], true);
    assert_eq!(out["upgraded"][0]["id"], "gguf-runtime");
}

#[test]
fn refresh_after_update_skips_worker_restart_when_policy_forbids() {
    let f = Fixture::new();
    let state = f.state();
    let spec = PluginSpec {
        id: "gguf-runtime",
        companions: &["companion.bin"],
        ..test_spec("2.0.0")
    };
    std::fs::create_dir_all(plugin_dir(&state, spec.id)).unwrap();
    std::fs::write(spec.binary_path(&state), b"old-main").unwrap();
    std::fs::write(
        f.policy(),
        json!({"plugins": {"gguf-runtime": {"action": "forbid", "reason": "IT lock"}}}).to_string(),
    )
    .unwrap();

    let restarts = std::cell::Cell::new(0);
    let installs = std::cell::Cell::new(0);
    let backfills = std::cell::Cell::new(0);
    let out = refresh_after_update_with(
        &state,
        std::slice::from_ref(&spec),
        Some(f.policy()),
        |_| true,
        |_| {
            restarts.set(restarts.get() + 1);
            Ok(json!({"stopped": 1}))
        },
        |_| {
            installs.set(installs.get() + 1);
            Ok(json!({"ok": true}))
        },
        |_| {
            backfills.set(backfills.get() + 1);
            true
        },
    );
    assert_eq!(
        restarts.get(),
        0,
        "must not stop workers for forbidden plugin"
    );
    assert_eq!(installs.get(), 0);
    assert_eq!(backfills.get(), 0);
    assert_eq!(out["failed"][0]["id"], "gguf-runtime");
    assert!(
        out["failed"][0]["error"]
            .as_str()
            .unwrap_or("")
            .contains("forbidden"),
        "{out}"
    );
}

#[test]
fn ensure_plugins_writable_refuses_valid_overrides_and_allows_unset_or_invalid() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("shared");
    assert!(ensure_plugins_writable_with(|_| None).is_ok());
    assert!(
        ensure_plugins_writable_with(|k| match k {
            "FOOTNOTE_PLUGINS_DIR" | "FOOTNOTE_RUNTIME_DIR" => Some(std::ffi::OsString::new()),
            _ => None,
        })
        .is_ok()
    );
    assert!(
        ensure_plugins_writable_with(|k| match k {
            "FOOTNOTE_PLUGINS_DIR" => Some(std::ffi::OsString::from("relative/plugins")),
            _ => None,
        })
        .is_ok()
    );

    let err_plugins = ensure_plugins_writable_with(|k| match k {
        "FOOTNOTE_PLUGINS_DIR" => Some(dir.as_os_str().to_os_string()),
        _ => None,
    })
    .unwrap_err()
    .to_string();
    assert!(
        err_plugins.contains("FOOTNOTE_PLUGINS_DIR"),
        "{err_plugins}"
    );

    let err_runtime = ensure_plugins_writable_with(|k| match k {
        "FOOTNOTE_RUNTIME_DIR" => Some(dir.as_os_str().to_os_string()),
        _ => None,
    })
    .unwrap_err()
    .to_string();
    assert!(
        err_runtime.contains("FOOTNOTE_RUNTIME_DIR"),
        "{err_runtime}"
    );
}

#[test]
fn plugins_read_only_override_allows_verify_without_writes_and_refuses_mutations() {
    const CHILD: &str = "FOOTNOTE_PLUGINS_RO_OVERRIDE_CHILD";
    if let Ok(expected_var) = std::env::var(CHILD) {
        let f = Fixture::new();
        let state = f.state();
        std::fs::create_dir_all(&state).unwrap();
        let spec = test_spec("0.17.0");
        let newer = test_spec("0.18.0");

        // Read-only listing and verification succeed from the override directory without modifying receipt.
        let before = std::fs::read(receipt_path(&state, spec.id)).unwrap();
        let listed = list_with(&state, std::slice::from_ref(&spec), Some(f.policy()));
        assert_eq!(listed["plugins"][0]["installed"], true, "{listed}");
        assert_eq!(listed["plugins"][0]["verified"], true, "{listed}");
        let verified = verify_spec(&state, &spec, Some(f.policy())).unwrap();
        assert_eq!(verified.verified_at, 42);
        let after = std::fs::read(receipt_path(&state, spec.id)).unwrap();
        assert_eq!(
            before, after,
            "verify_spec must not rewrite verified_at in a read-only override directory"
        );

        // Mutating operations fail closed and mention the active env var.
        let lock_err = change_lock(&state, &spec).err().unwrap().to_string();
        assert!(lock_err.contains(&expected_var), "{lock_err}");

        let install_err = install_with(
            &state,
            &spec,
            true,
            None,
            None,
            "https://example.invalid/release",
            &f.ctx(),
        )
        .unwrap_err()
        .to_string();
        assert!(install_err.contains(&expected_var), "{install_err}");

        let remove_err = remove_spec(&state, &spec).unwrap_err().to_string();
        assert!(remove_err.contains(&expected_var), "{remove_err}");

        let restarts = std::cell::Cell::new(0);
        let installs = std::cell::Cell::new(0);
        let backfills = std::cell::Cell::new(0);
        let refresh = refresh_after_update_with(
            &state,
            std::slice::from_ref(&newer),
            Some(f.policy()),
            |_| true,
            |_| {
                restarts.set(restarts.get() + 1);
                Ok(json!({"stopped": 1}))
            },
            |_| {
                installs.set(installs.get() + 1);
                Ok(json!({"ok": true}))
            },
            |_| {
                backfills.set(backfills.get() + 1);
                true
            },
        );
        assert_eq!(
            restarts.get(),
            0,
            "must not restart workers on read-only override"
        );
        assert_eq!(
            installs.get(),
            0,
            "must not run installer on read-only override"
        );
        assert_eq!(
            backfills.get(),
            0,
            "must not trigger backfill on read-only override"
        );
        assert_eq!(refresh["read_only"], true, "{refresh}");
        assert!(
            refresh["error"]
                .as_str()
                .unwrap_or("")
                .contains(&expected_var),
            "{refresh}"
        );
        assert_eq!(refresh["failed"][0]["id"], newer.id, "{refresh}");

        let upgrade = upgrade_installed_with(
            &state,
            std::slice::from_ref(&newer),
            false,
            Some(f.policy()),
            |_| panic!("upgrade installer must not run on read-only override"),
        );
        assert_eq!(upgrade["read_only"], true, "{upgrade}");
        assert!(
            upgrade["error"]
                .as_str()
                .unwrap_or("")
                .contains(&expected_var),
            "{upgrade}"
        );
        assert!(
            !state.join("plugins-change.lock").exists(),
            "read-only refusal must not create lock files in state"
        );
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let rt_root = tmp.path().join("shared-runtime");
    let pdir = rt_root.join("plugins").join("test-plugin");
    std::fs::create_dir_all(&pdir).unwrap();
    let bin = pdir.join("test-plugin.bin");
    let payload = b"verified-plugin-bytes";
    std::fs::write(&bin, payload).unwrap();
    let receipt = Receipt {
        id: "test-plugin".to_string(),
        name: "Test plugin".to_string(),
        platform: current_platform().to_string(),
        version: "0.17.0".to_string(),
        abi_version: ABI_VERSION,
        sha256: footnote_core::hash(payload),
        size_bytes: payload.len() as u64,
        source: "test".to_string(),
        path: bin,
        installed_at: 42,
        verified_at: 42,
        signature_key_id: None,
        manifest_verified: true,
        files: vec![],
        provider: None,
    };
    std::fs::write(
        pdir.join("installed.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    )
    .unwrap();

    for (var, val) in [
        ("FOOTNOTE_PLUGINS_DIR", rt_root.join("plugins")),
        ("FOOTNOTE_RUNTIME_DIR", rt_root.clone()),
    ] {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "plugins::tests::plugins_read_only_override_allows_verify_without_writes_and_refuses_mutations",
                "--nocapture",
            ])
            .env(CHILD, var)
            .env_remove("FOOTNOTE_RUNTIME_DIR")
            .env_remove("FOOTNOTE_PLUGINS_DIR")
            .env_remove("FOOTNOTE_MODELS_DIR")
            .env(var, &val)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "var={var} failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

mod providers;
