//! `footnote docs bundle|install`: signed prebuilt indexes (#309). No network: bundles are files.
use crate::common;
use serde_json::Value;
use std::{fs, path::Path, sync::OnceLock};

struct Env {
    _t: tempfile::TempDir,
    root: std::path::PathBuf,
}

struct SharedBundle {
    bytes: Vec<u8>,
    public_key: String,
    secret_key_hex: String,
    other_public_key: String,
}

fn shared_bundle() -> &'static SharedBundle {
    static BUNDLE: OnceLock<SharedBundle> = OnceLock::new();
    BUNDLE.get_or_init(|| {
        let (env, src, public_key) = setup(true);
        let b = build(&env, &src);
        let bytes = fs::read(&b).unwrap();
        let secret_key_hex = fs::read_to_string(env.root.join("key.hex")).unwrap();
        let other_public_key = ok(
            &src,
            &[
                "docs",
                "keygen",
                env.root.join("other.hex").to_str().unwrap(),
            ],
        )["public_key"]
            .as_str()
            .unwrap()
            .to_string();
        SharedBundle {
            bytes,
            public_key,
            secret_key_hex,
            other_public_key,
        }
    })
}

fn footnote(state: &Path, args: &[&str]) -> std::process::Output {
    common::cli_cmd(state).args(args).output().unwrap()
}
fn ok(state: &Path, args: &[&str]) -> Value {
    let o = footnote(state, args);
    assert!(o.status.success(), "{args:?}: {o:?}");
    serde_json::from_slice(&o.stdout).unwrap()
}
fn err(state: &Path, args: &[&str]) -> String {
    let o = footnote(state, args);
    assert!(!o.status.success(), "{args:?} should fail");
    String::from_utf8_lossy(&o.stderr).into_owned() + &String::from_utf8_lossy(&o.stdout)
}

/// A source machine with one cached library, a signing key, and its built bundle.
fn setup(redistributable: bool) -> (Env, std::path::PathBuf, String) {
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = t.path().to_path_buf();
    let src = root.join("src-state");
    let notes = root.join("notes");
    fs::create_dir(&notes).unwrap();
    fs::write(
        notes.join("a.md"),
        "# Pool\n## Sizing\nConnections are reused from the pool.\n",
    )
    .unwrap();
    ok(
        &src,
        &[
            "docs",
            "add",
            "--from",
            notes.to_str().unwrap(),
            "--site",
            "acme",
            "--version",
            "1.0",
            "--no-embed",
        ],
    );
    let key = root.join("key.hex");
    let public = ok(&src, &["docs", "keygen", key.to_str().unwrap()])["public_key"]
        .as_str()
        .unwrap()
        .to_string();
    assert_private(&key);
    ok(
        &src,
        &[
            "docs",
            "licence",
            "acme",
            "--name",
            "MIT",
            "--redistributable",
            if redistributable { "true" } else { "false" },
            "--url",
            "https://docs.acme.example",
        ],
    );
    (Env { _t: t, root }, src, public)
}

fn build(env: &Env, src: &Path) -> std::path::PathBuf {
    let out = env.root.join("acme.fnbundle");
    ok(
        src,
        &[
            "docs",
            "bundle",
            "acme",
            "--key",
            env.root.join("key.hex").to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
    );
    out
}

fn dest(env: &Env) -> std::path::PathBuf {
    env.root.join("dst-state")
}

#[test]
fn good_bundle_installs_lists_and_is_searchable() {
    let sb = shared_bundle();
    let t = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let b = t.path().join("acme.fnbundle");
    fs::write(&b, &sb.bytes).unwrap();
    let d = t.path().join("dst-state");
    let r = ok(
        &d,
        &[
            "docs",
            "install",
            b.to_str().unwrap(),
            "--trust-key",
            &sb.public_key,
        ],
    );
    assert_eq!(r["installed"], "acme", "{r}");
    let l = ok(&d, &["docs", "list"]);
    assert_eq!(l["docs"][0]["site"], "acme", "{l}");
    assert_eq!(l["docs"][0]["pages"], 1, "{l}");
    assert_eq!(ok(&d, &["corpora"])["corpora"].as_array().unwrap().len(), 1);
    let hit = ok(&d, &["find", "connections pool"]).to_string();
    assert!(hit.contains("reused from the pool"), "{hit}");
    // Installing again does not overwrite.
    assert!(
        err(
            &d,
            &[
                "docs",
                "install",
                b.to_str().unwrap(),
                "--trust-key",
                &sb.public_key
            ]
        )
        .contains("already installed")
    );
}

#[test]
fn tampered_database_manifest_and_wrong_key_are_rejected() {
    let sb = shared_bundle();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let d = dir.path().join("dst-state");
    let good = sb.bytes.clone();
    let t = |bytes: Vec<u8>, key: &str| {
        let p = dir.path().join("t.fnbundle");
        fs::write(&p, bytes).unwrap();
        err(
            &d,
            &["docs", "install", p.to_str().unwrap(), "--trust-key", key],
        )
    };
    // Last byte of the database.
    let mut db = good.clone();
    *db.last_mut().unwrap() ^= 1;
    assert!(t(db, &sb.public_key).contains("hash does not match"));
    // A byte inside the manifest (the sha256 text), signature no longer fits.
    let mut mf = good.clone();
    mf[20] ^= 1;
    assert!(t(mf, &sb.public_key).contains("signature"));
    // Signed by a key nobody trusts.
    assert!(t(good, &sb.other_public_key).contains("signature"));
    assert!(!d.join("docs/acme/1.0.db").exists());
}

#[test]
fn manifest_names_cannot_leave_the_cache() {
    let sb = shared_bundle();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    // Re-sign a manifest whose library climbs out, with a key the destination trusts: still refused.
    let bytes = &sb.bytes;
    let len = u32::from_be_bytes(bytes[10..14].try_into().unwrap()) as usize;
    let m = String::from_utf8(bytes[14..14 + len].to_vec())
        .unwrap()
        .replace("\"acme\"", "\"../../evil\"");
    let key = dir.path().join("key.hex");
    fs::write(&key, &sb.secret_key_hex).unwrap();
    let forged = dir.path().join("forged.fnbundle");
    // Build the forged file through the same signer: write a bundle by hand using `docs bundle`'s layout.
    let sig = sign(&key, m.as_bytes());
    let mut out = bytes[..10].to_vec();
    out.extend((m.len() as u32).to_be_bytes());
    out.extend(m.as_bytes());
    out.extend(sig);
    out.extend(&bytes[14 + len + 64..]);
    fs::write(&forged, out).unwrap();
    let d = dir.path().join("dst-state");
    assert!(
        err(
            &d,
            &[
                "docs",
                "install",
                forged.to_str().unwrap(),
                "--trust-key",
                &sb.public_key
            ]
        )
        .contains("plain cache name")
    );
    assert!(
        !dir.path().join("evil").exists()
            && !d.join("docs").join("..").join("..").join("evil").exists()
    );
}

/// Sign with the key file (test helper through ring, the same crate the binary uses).
fn sign(key: &Path, msg: &[u8]) -> Vec<u8> {
    let raw = fs::read_to_string(key).unwrap();
    let der: Vec<u8> = (0..raw.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&raw[i..i + 2], 16).unwrap())
        .collect();
    let mut payload = b"footnote-bundle-v1\0".to_vec();
    payload.extend_from_slice(msg);
    crate::common::sign_ed25519_pkcs8(&der, &payload)
}

#[test]
fn non_redistributable_or_unrecorded_licence_is_refused_at_build() {
    let (env, src, _) = setup(false);
    let key = env.root.join("key.hex");
    let out = env.root.join("x.fnbundle");
    let msg = err(
        &src,
        &[
            "docs",
            "bundle",
            "acme",
            "--key",
            key.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert!(msg.contains("does not allow redistribution"), "{msg}");
    assert!(!out.exists());
    // No licence recorded at all.
    fs::remove_file(src.join("docs/acme/1.0.licence.json")).unwrap();
    let msg = err(
        &src,
        &[
            "docs",
            "bundle",
            "acme",
            "--key",
            key.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert!(msg.contains("no licence recorded"), "{msg}");
}

#[test]
fn bundle_vectors_from_another_model_are_not_installed() {
    let (env, src, public) = setup(true);
    // Pretend the source index carries vectors from a model the destination has not selected.
    let db = src.join("docs/acme/1.0.db");
    let c = rusqlite::Connection::open(&db).unwrap();
    let has: i64 = c
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='embedding_models'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(has, 1, "embedding tables exist even for --no-embed");
    c.execute(
        "INSERT INTO embedding_models VALUES('model-x','{}','h',2)",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO embeddings VALUES('model-x','chunk',1,'s','[0.1,0.2]')",
        [],
    )
    .unwrap();
    drop(c);
    let b = build(&env, &src);
    let d = dest(&env);
    let r = ok(
        &d,
        &[
            "docs",
            "install",
            b.to_str().unwrap(),
            "--trust-key",
            &public,
        ],
    );
    assert!(
        r["embeddings"].as_str().unwrap().contains("docs embed"),
        "{r}"
    );
    let c = rusqlite::Connection::open(d.join("docs/acme/1.0.db")).unwrap();
    let n: i64 = c
        .query_row("SELECT count(*) FROM embeddings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
    assert!(ok(&d, &["find", "pool"]).to_string().contains("pool"));
}

/// The signing key is readable by its owner only: 0600, or on Windows an access list with no inherited entries.
fn assert_private(file: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "key file mode {mode:o}");
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("icacls")
            .arg(file)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "icacls failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let acl = String::from_utf8_lossy(&out.stdout);
        assert!(!acl.contains("(I)"), "key file inherits access: {acl}");
    }
}

#[test]
fn concurrent_docs_bundle_calls_serialize_on_entry_lock() {
    let (env, src, _public) = setup(true);
    let key = env.root.join("key.hex");
    let outs: Vec<_> = (0..3)
        .map(|i| env.root.join(format!("concurrent-{i}.fnbundle")))
        .collect();
    let results: Vec<_> = std::thread::scope(|s| {
        let handles: Vec<_> = outs
            .iter()
            .map(|out| {
                let src = &src;
                let key = &key;
                s.spawn(move || {
                    ok(
                        src,
                        &[
                            "docs",
                            "bundle",
                            "acme",
                            "--version",
                            "1.0",
                            "--key",
                            key.to_str().unwrap(),
                            "--out",
                            out.to_str().unwrap(),
                        ],
                    )
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(results.len(), 3);
    let first_sha = results[0]["sha256"].as_str().unwrap();
    for (i, r) in results.iter().enumerate() {
        assert_eq!(r["sha256"].as_str().unwrap(), first_sha, "{i}: {r}");
        assert!(outs[i].is_file(), "missing bundle {i}");
    }
    assert!(
        src.join("docs/acme/1.0.lock").exists(),
        "docs bundle must acquire docs/acme/1.0.lock"
    );
}

#[test]
fn preexisting_db_part_survives_bundle_export() {
    let (env, src, _public) = setup(true);
    let key = env.root.join("key.hex");
    let out = env.root.join("report.fnbundle");
    let unrelated = env.root.join("report.db.part");
    fs::write(&unrelated, b"unrelated-user-file").unwrap();
    ok(
        &src,
        &[
            "docs",
            "bundle",
            "acme",
            "--version",
            "1.0",
            "--key",
            key.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert!(out.is_file(), "expected exported bundle");
    assert_eq!(
        fs::read(&unrelated).expect("pre-existing report.db.part must survive"),
        b"unrelated-user-file"
    );
    let leftovers: Vec<_> = fs::read_dir(&env.root)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".bundle-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
}

#[test]
fn bundle_rejects_oversized_manifest_without_creating_out() {
    let (env, src, _public) = setup(true);
    let lic_path = src.join("docs/acme/1.0.licence.json");
    let lic = serde_json::json!({
        "name": "MIT",
        "redistributable": true,
        "url": format!("https://docs.acme.example/{}", "x".repeat(64 * 1024)),
    });
    fs::write(&lic_path, serde_json::to_vec(&lic).unwrap()).unwrap();
    let key = env.root.join("key.hex");
    let out = env.root.join("too-big-manifest.fnbundle");
    let msg = err(
        &src,
        &[
            "docs",
            "bundle",
            "acme",
            "--version",
            "1.0",
            "--key",
            key.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert!(msg.contains("manifest"), "{msg}");
    assert!(!out.exists(), "oversized manifest must not create out");
}

#[test]
fn bundle_rejects_oversized_manifest_without_clobbering_existing_out() {
    let (env, src, _public) = setup(true);
    let lic_path = src.join("docs/acme/1.0.licence.json");
    let lic = serde_json::json!({
        "name": "MIT",
        "redistributable": true,
        "url": format!("https://docs.acme.example/{}", "x".repeat(64 * 1024)),
    });
    fs::write(&lic_path, serde_json::to_vec(&lic).unwrap()).unwrap();
    let key = env.root.join("key.hex");
    let out = env.root.join("existing.fnbundle");
    fs::write(&out, b"previous-bundle-bytes").unwrap();
    let msg = err(
        &src,
        &[
            "docs",
            "bundle",
            "acme",
            "--version",
            "1.0",
            "--key",
            key.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert!(msg.contains("manifest"), "{msg}");
    assert_eq!(fs::read(&out).unwrap(), b"previous-bundle-bytes");
}

#[test]
fn bundle_rejects_symlink_or_junction_out() {
    let (env, src, _public) = setup(true);
    let key = env.root.join("key.hex");
    let target = env.root.join("link-target");
    fs::create_dir_all(&target).unwrap();
    let link = env.root.join("link-parent");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
    }
    let out = link.join("report.fnbundle");
    let msg = err(
        &src,
        &[
            "docs",
            "bundle",
            "acme",
            "--version",
            "1.0",
            "--key",
            key.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert!(
        msg.contains("symlink") || msg.contains("reparse"),
        "expected link rejection, got: {msg}"
    );
    assert!(
        fs::read_dir(&target).unwrap().next().is_none(),
        "target directory must remain empty"
    );
    #[cfg(unix)]
    {
        let victim = env.root.join("victim.txt");
        fs::write(&victim, b"do-not-overwrite").unwrap();
        let file_link = env.root.join("linked.fnbundle");
        std::os::unix::fs::symlink(&victim, &file_link).unwrap();
        let msg = err(
            &src,
            &[
                "docs",
                "bundle",
                "acme",
                "--version",
                "1.0",
                "--key",
                key.to_str().unwrap(),
                "--out",
                file_link.to_str().unwrap(),
            ],
        );
        assert!(msg.contains("symlink") || msg.contains("reparse"), "{msg}");
        assert_eq!(fs::read(&victim).unwrap(), b"do-not-overwrite");
    }
}
