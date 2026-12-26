use super::crypto::{canonical, entry_hash, full_entry_mac, verify_entry_mac};
use super::*;

#[test]
fn appended_lines_are_canonical_json() {
    let (_t, root) = clean_tempdir();
    for (name, key) in [("keyed", Some(vec![7_u8; 32])), ("plain", None)] {
        let path = root.join(name);
        let mut audit = Audit::open(&path, key.clone()).unwrap();
        let odd = ",\"ok\":,\"mac\":,\"mac_version\":";
        for ok in [true, false] {
            audit
                .append(odd, odd, &json!({}), ok, &json!({}), 1)
                .unwrap();
        }
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            let parsed: Value = serde_json::from_str(line).unwrap();
            assert_eq!(parsed.to_string(), line);
        }
        assert_eq!(verify(&path, key.as_deref()).unwrap().0, 2);
    }
}

fn clean_tempdir() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let root = std::fs::canonicalize(t.path()).unwrap();
    #[cfg(windows)]
    let root = t.path().to_path_buf();
    (t, root)
}

fn link_dir(target: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|o| o.status.success())
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

fn remove_dir_link(link: &Path) {
    #[cfg(windows)]
    let _ = std::fs::remove_dir(link);
    #[cfg(unix)]
    let _ = std::fs::remove_file(link);
}

fn link_file(target: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

#[test]
fn append_authenticates_the_versioned_entry_body() {
    let (_t, root) = clean_tempdir();
    let path = root.join("audit.jsonl");
    let key = [0x42; 32];
    let mut audit = Audit::open(&path, Some(key.to_vec())).unwrap();
    let appended = audit
        .append("session", "tool", &json!({"n": 1}), true, &json!({}), 7)
        .unwrap();

    let mut body: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(body["mac_version"], 2);
    let fields = body.as_object_mut().unwrap();
    fields.remove("hash").unwrap();
    let declared_mac = fields.remove("mac").unwrap();
    body.sort_all_objects();
    let expected_mac = hmac_sha256(&key, format!("footnote.audit.v2\0{body}").as_bytes());
    assert_eq!(appended.mac.as_deref(), declared_mac.as_str());
    assert_eq!(declared_mac, expected_mac);
    assert_eq!(verify(&path, Some(&key)).unwrap().0, 1);
}

#[test]
fn full_entry_mac_binds_every_field() {
    let key = [0x42; 32];
    let mut body = json!({
        "mac_version": 2, "seq": 1, "prev": GENESIS, "ts_ms": 100,
        "session": "session", "tool": "tool", "args_sha256": hash(b"args"),
        "ok": true, "result_sha256": hash(b"result"), "elapsed_ms": 7,
    });
    let mac = full_entry_mac(&hmac_key(&key), &body).unwrap();
    let mut signed = body.clone();
    signed["mac"] = json!(mac);
    assert!(verify_entry_mac(
        &hmac_key(&key),
        MacVersion::FullEntry,
        signed
    ));

    for (field, value) in [
        ("seq", json!(2)),
        ("prev", json!(hash(b"previous"))),
        ("ts_ms", json!(200)),
        ("session", json!("other session")),
        ("tool", json!("other tool")),
        ("args_sha256", json!(hash(b"other args"))),
        ("ok", json!(false)),
        ("result_sha256", json!(hash(b"other result"))),
        ("elapsed_ms", json!(8)),
        ("mac_version", json!(3)),
    ] {
        let mut changed = body.clone();
        changed[field] = value;
        assert_ne!(
            full_entry_mac(&hmac_key(&key), &changed).unwrap(),
            mac,
            "{field}"
        );
        changed["mac"] = json!(mac);
        assert!(
            !verify_entry_mac(&hmac_key(&key), MacVersion::FullEntry, changed),
            "{field}"
        );
    }

    body.as_object_mut().unwrap().remove("mac_version");
    body["mac"] = json!(mac);
    assert!(!verify_entry_mac(&hmac_key(&key), MacVersion::Legacy, body));
}

/// RFC 4231 section 4 test cases 1-4, 6 and 7 (case 5 is a truncated tag); cases 6 and 7 use a 131-byte key, so
/// the key is hashed first.
#[test]
fn hmac_sha256_matches_rfc_4231() {
    let cases: [(Vec<u8>, Vec<u8>, &str); 6] = [
        (
            vec![0x0b; 20],
            b"Hi There".to_vec(),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        (
            b"Jefe".to_vec(),
            b"what do ya want for nothing?".to_vec(),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        ),
        (
            vec![0xaa; 20],
            vec![0xdd; 50],
            "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe",
        ),
        (
            (1..=25).collect(),
            vec![0xcd; 50],
            "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b",
        ),
        (
            vec![0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First".to_vec(),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
        ),
        (
            vec![0xaa; 131],
            b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.".to_vec(),
            "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2",
        ),
    ];
    for (i, (key, data, expected)) in cases.iter().enumerate() {
        assert_eq!(hmac_sha256(key, data), *expected, "case {i}");
    }
    // Case 5: the RFC only publishes the first 128 bits.
    let truncated = hmac_sha256(&[0x0c; 20], b"Test With Truncation");
    assert_eq!(&truncated[..32], "a3b6167473100ee06e0c796c2955552b");
}

/// Keys just under, at and just over the 64-byte block size take different paths in a hand-rolled HMAC.
#[test]
fn hmac_sha256_block_size_boundary_keys() {
    for (len, expected) in [
        (
            63,
            "171c259ec4b523e14ae60dbe1998ede82435a5c0797b99fb432194be784ae567",
        ),
        (
            64,
            "0311bd4b10365a43f7a6173c410c6652e7fd5c78c73f0ee5999803b665889953",
        ),
        (
            65,
            "64856a62ee8b2653143c2de156faf481fad82106b7e02c1d22fd1a77f4bcb076",
        ),
    ] {
        assert_eq!(
            hmac_sha256(&vec![0x07; len], b"boundary"),
            expected,
            "{len}"
        );
    }
    // The empty key is legal for HMAC and must not panic.
    assert_eq!(hmac_sha256(b"", b"").len(), 64);
}

/// Golden values computed with Python `hmac`/`hashlib`, for the exact bytes `append` MACs and chains.
#[test]
fn audit_chain_entry_golden_values() {
    let key = [0x42; 32];
    let mut body = json!({
        "mac_version": 2, "seq": 1, "prev": GENESIS, "ts_ms": 100,
        "session": "session", "tool": "tool", "args_sha256": hash(b"args"),
        "ok": true, "result_sha256": hash(b"result"), "elapsed_ms": 7,
    });
    let mac = full_entry_mac(&hmac_key(&key), &body).unwrap();
    assert_eq!(
        mac,
        "0a3d11da663dc54f8b7c970c5d0fa4eccc490fa1015cc9a83103d51733d7fe7e"
    );
    body["mac"] = json!(mac);
    body.sort_all_objects();
    assert_eq!(
        hash(format!("{GENESIS}|{}", canonical(&body)).as_bytes()),
        "91e62eebb81c0b9bf45a803da68da44cd0a540f44b3161597b44e2c1eb6acc7d"
    );

    let line = legacy_fixture(&key, 1, GENESIS);
    let legacy: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        legacy["mac"],
        "a32ebd2d3ad73abfc5665187dff4be32db34b2ab83a70089ef8714e5ae8c701a"
    );
    assert_eq!(
        legacy["hash"],
        "015fff6f928e86a7496e64eb4db77f7497ca666d4e8053e993f7049ad4d9b9f5"
    );
}

fn legacy_fixture(key: &[u8], seq: u64, prev: &str) -> String {
    let result_sha = hash(b"legacy result");
    let mut entry = json!({
        "seq": seq, "prev": prev, "ts_ms": 100, "session": "legacy session",
        "tool": "legacy tool", "args_sha256": hash(b"legacy args"), "ok": true,
        "result_sha256": result_sha, "elapsed_ms": 7,
        "mac": hmac_sha256(key, format!("{seq}|{result_sha}|{prev}").as_bytes()),
    });
    entry["hash"] = json!(hash(format!("{prev}|{entry}").as_bytes()));
    format!("{entry}\n")
}

#[test]
fn versioned_chain_accepts_only_a_legacy_prefix() {
    let (_t, root) = clean_tempdir();
    let path = root.join("mixed.jsonl");
    let key = [0x42; 32];
    let legacy = legacy_fixture(&key, 1, GENESIS);
    std::fs::write(&path, &legacy).unwrap();
    assert_eq!(verify(&path, Some(&key)).unwrap().0, 1);
    let mut unkeyed = Audit::open(&path, None).unwrap();
    let mut audit = Audit::open(&path, Some(key.to_vec())).unwrap();
    let appended = audit
        .append("session", "tool", &json!({}), true, &json!({}), 1)
        .unwrap();
    assert_eq!(appended.seq, 2);

    let mixed = std::fs::read_to_string(&path).unwrap();
    assert!(mixed.starts_with(&legacy));
    let (count, head) = verify(&path, Some(&key)).unwrap();
    assert_eq!(count, 2);
    assert_eq!(verify(&path, None).unwrap(), (count, head.clone()));
    assert!(Audit::open(&path, None).is_err());
    assert!(
        unkeyed
            .append("session", "tool", &json!({}), true, &json!({}), 1)
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), mixed);
    drop((audit, unkeyed));

    std::fs::write(&path, format!("{mixed}{}", legacy_fixture(&key, 3, &head))).unwrap();
    for key in [Some(key.as_slice()), None] {
        let err = verify(&path, key).unwrap_err();
        assert!(
            err.to_string().contains("legacy entry after versioned MAC"),
            "{err:#}"
        );
    }
}

/// #466: a legacy MAC does not cover `tool`, so an edit plus a recomputed hash chain still verifies. The report must
/// say how many entries carry only that partial MAC.
#[test]
fn a_retooled_legacy_entry_is_reported_as_partial() {
    let (_t, root) = clean_tempdir();
    let path = root.join("legacy.jsonl");
    let key = [0x42; 32];
    let mut entry: Value = serde_json::from_str(&legacy_fixture(&key, 1, GENESIS)).unwrap();
    entry.as_object_mut().unwrap().remove("hash");
    entry["tool"] = json!("forged tool");
    entry["hash"] = json!(entry_hash(GENESIS, &entry).unwrap());
    std::fs::write(&path, format!("{entry}\n")).unwrap();

    let report = verify_detailed(&path, Some(&key)).unwrap();
    assert_eq!(report.entries, 1);
    assert_eq!(report.legacy_partial, 1);
    assert_eq!(verify_detailed(&path, None).unwrap().legacy_partial, 0);

    // A v2 entry edited and re-chained the same way still fails its MAC.
    let v2 = root.join("v2.jsonl");
    Audit::open(&v2, Some(key.to_vec()))
        .unwrap()
        .append("session", "tool", &json!({}), true, &json!({}), 1)
        .unwrap();
    assert_eq!(verify_detailed(&v2, Some(&key)).unwrap().legacy_partial, 0);
    let mut entry: Value =
        serde_json::from_str(std::fs::read_to_string(&v2).unwrap().trim()).unwrap();
    entry.as_object_mut().unwrap().remove("hash");
    entry["tool"] = json!("forged tool");
    entry.sort_all_objects();
    entry["hash"] = json!(entry_hash(GENESIS, &entry).unwrap());
    std::fs::write(&v2, format!("{entry}\n")).unwrap();
    let err = verify_detailed(&v2, Some(&key)).unwrap_err();
    assert!(err.to_string().contains("MAC mismatch"), "{err:#}");
}

#[test]
fn audit_open_creates_private_file() {
    let (_t, root) = clean_tempdir();
    let parent = root.join("loose");
    std::fs::create_dir_all(&parent).unwrap();
    #[cfg(windows)]
    {
        let grant = std::process::Command::new("icacls")
            .arg(&parent)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(grant.status.success(), "{grant:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = parent.join("audit.jsonl");
    let _audit = Audit::open(&path, None).unwrap();
    #[cfg(windows)]
    {
        let out = std::process::Command::new("icacls")
            .arg(&path)
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&out.stdout).to_lowercase();
        assert!(
            !listing.contains("(i)"),
            "inherited ACE survived: {listing}"
        );
        assert!(
            !listing.contains("everyone"),
            "Everyone survived: {listing}"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn audit_append_verifies_last_entry_on_tamper() {
    let (_t, root) = clean_tempdir();
    let path = root.join("audit.jsonl");
    let key = vec![0x42; 32];
    let mut audit = Audit::open(&path, Some(key)).unwrap();
    audit
        .append("s1", "tool_ok", &json!({}), true, &json!({}), 1)
        .unwrap();

    let original = std::fs::read_to_string(&path).unwrap();
    let mut tampered: Value = serde_json::from_str(original.trim()).unwrap();
    tampered["tool"] = json!("tampered_tool_name");
    std::fs::write(&path, format!("{tampered}\n")).unwrap();

    let err = audit
        .append("s1", "next", &json!({}), true, &json!({}), 1)
        .err()
        .expect("append must reject tampered last entry when file length changed");
    assert!(
        format!("{err:#}").contains("mismatch"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn torn_tail_offset_rejects_line_exceeding_max_line_bytes() {
    let (_t, root) = clean_tempdir();
    let path = root.join("giant_torn.jsonl");
    let mut file = File::create(&path).unwrap();
    let chunk = vec![b'x'; 65_536];
    for _ in 0..65 {
        file.write_all(&chunk).unwrap();
    }
    file.flush().unwrap();
    drop(file);

    let mut file = File::open(&path).unwrap();
    let res = torn_tail_offset(&mut file);
    assert!(
        res.is_err(),
        "torn_tail_offset must fail when unterminated tail exceeds MAX_LINE_BYTES"
    );
}

#[test]
fn explicit_unknown_mac_versions_are_rejected() {
    let (_t, root) = clean_tempdir();
    let path = root.join("unknown.jsonl");
    for version in [json!(null), json!(1), json!(3), json!("2")] {
        // Version validation precedes hash and MAC validation.
        let entry = json!({"seq": 1, "prev": GENESIS, "mac_version": version});
        std::fs::write(&path, format!("{entry}\n")).unwrap();
        let err = verify(&path, None).unwrap_err();
        assert!(
            format!("{err:#}").contains("unsupported audit MAC version"),
            "{err:#}"
        );
    }
}

#[test]
fn append_recovers_when_64k_tail_seek_lands_mid_utf8() {
    let (_t, root) = clean_tempdir();
    let path = root.join("audit.jsonl");
    let mut audit = Audit::open(&path, None).unwrap();

    // Start with ~8 KiB of 4-byte UTF-8 emojis so bytes ~370..8500 are multi-byte sequences.
    let emojis = "🚀".repeat(2048);
    let mut count = 1_u64;
    audit
        .append("s1", &emojis, &json!({}), true, &json!({}), 1)
        .unwrap();

    let filler = "x".repeat(4000);
    while std::fs::metadata(&path).unwrap().len() <= 65_536 {
        count += 1;
        audit
            .append("s1", &filler, &json!({}), true, &json!({}), 1)
            .unwrap();
    }

    // Adjust until `len - 65_536` falls on a UTF-8 continuation byte (0b10xx_xxxx).
    let mut pad = 1_usize;
    loop {
        let raw = std::fs::read(&path).unwrap();
        let cut = raw.len() - 65_536;
        if (raw[cut] & 0xC0) == 0x80 {
            break;
        }
        assert!(
            pad < 16,
            "failed to land cut offset {cut} inside UTF-8 continuation byte"
        );
        let tool = if cut < 512 {
            "x".repeat(1000)
        } else {
            let s = "a".repeat(pad);
            pad += 1;
            s
        };
        count += 1;
        audit
            .append("s1", &tool, &json!({}), true, &json!({}), 1)
            .unwrap();
    }

    let raw = std::fs::read(&path).unwrap();
    assert!(raw.len() > 65_536);
    assert_eq!(raw[raw.len() - 65_536] & 0xC0, 0x80);

    let appended = audit
        .append(
            "s1",
            "café_after_boundary",
            &json!({}),
            true,
            &json!({"ok": true}),
            2,
        )
        .unwrap();
    assert_eq!(appended.seq, count + 1);
    let (verified_count, verified_head) = verify(&path, None).unwrap();
    assert_eq!(verified_count, appended.seq);
    assert_eq!(verified_head, audit.head.hash);
}

#[test]
fn append_handles_single_entry_larger_than_64kib() {
    let (_t, root) = clean_tempdir();
    let path = root.join("huge.jsonl");
    let mut audit = Audit::open(&path, None).unwrap();

    audit
        .append("s1", "small", &json!({}), true, &json!({}), 1)
        .unwrap();
    let huge = "é".repeat(40_000);
    audit
        .append("s1", &huge, &json!({}), true, &json!({}), 1)
        .unwrap();
    assert!(std::fs::metadata(&path).unwrap().len() > 65_536);

    let appended = audit
        .append("s1", "after_huge", &json!({}), true, &json!({}), 1)
        .unwrap();
    assert_eq!(appended.seq, 3);
    let (verified_count, verified_head) = verify(&path, None).unwrap();
    assert_eq!(verified_count, 3);
    assert_eq!(verified_head, audit.head.hash);
}

#[test]
fn append_rejects_log_replaced_by_link_to_the_same_file() {
    let (_t, root) = clean_tempdir();
    let path = root.join("audit.jsonl");
    let moved = root.join("moved.jsonl");
    let mut audit = Audit::open(&path, None).unwrap();
    audit
        .append("s", "one", &json!({}), true, &json!({}), 1)
        .unwrap();
    // The link names the very file the cached handle holds, so identity alone would accept it.
    std::fs::rename(&path, &moved).unwrap();
    if !link_file(&moved, &path) {
        return; // no symlink right (Windows without elevation)
    }
    let err = audit
        .append("s", "two", &json!({}), true, &json!({}), 1)
        .err()
        .expect("append must refuse a log that is now a link");
    assert!(
        format!("{err:#}").contains("symlinks/reparse points"),
        "{err:#}"
    );
}

#[test]
fn audit_paths_reject_symlinks_and_junctions() {
    let (_t, root) = clean_tempdir();
    let real_dir = root.join("real");
    std::fs::create_dir_all(&real_dir).unwrap();
    std::fs::write(real_dir.join("key.hex"), "a1".repeat(32)).unwrap();
    std::fs::write(real_dir.join("audit.jsonl"), "").unwrap();

    let link_dir_path = root.join("linked");
    assert!(link_dir(&real_dir, &link_dir_path));

    let err = verify(&link_dir_path.join("audit.jsonl"), None)
        .expect_err("verify must reject symlinked/junction parent");
    assert!(
        err.to_string().contains("symlinks/reparse points"),
        "{err:#}"
    );

    let err = Audit::open(&link_dir_path.join("audit.jsonl"), None)
        .err()
        .expect("Audit::open must reject symlinked/junction parent");
    assert!(
        format!("{err:#}").contains("symlinks/reparse points"),
        "{err:#}"
    );

    let err = load_key(&link_dir_path.join("key.hex"))
        .expect_err("load_key must reject symlinked/junction parent");
    assert!(
        format!("{err:#}").contains("symlinks/reparse points"),
        "{err:#}"
    );

    // Post-open swap for Audit::append.
    let swap_dir = root.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    let mut audit = Audit::open(&swap_dir.join("audit.jsonl"), None).unwrap();
    audit
        .append("s1", "ok", &json!({}), true, &json!({}), 1)
        .unwrap();
    std::fs::remove_dir_all(&swap_dir).unwrap();
    assert!(link_dir(&real_dir, &swap_dir));
    let err = audit
        .append("s1", "after_swap", &json!({}), true, &json!({}), 1)
        .err()
        .expect("Audit::append must reject symlinked/junction path");
    assert!(
        format!("{err:#}").contains("symlinks/reparse points"),
        "{err:#}"
    );
    remove_dir_link(&swap_dir);

    // Direct file symlinks (always created on Unix; best-effort without elevation on Windows).
    let file_dir = root.join("files");
    std::fs::create_dir_all(&file_dir).unwrap();
    let real_key = file_dir.join("real.key");
    std::fs::write(&real_key, "a1".repeat(32)).unwrap();
    let sym_key = file_dir.join("sym.key");
    let real_log = file_dir.join("real.jsonl");
    std::fs::write(&real_log, "").unwrap();
    let sym_log = file_dir.join("sym.jsonl");
    let file_links_ok = link_file(&real_key, &sym_key) && link_file(&real_log, &sym_log);
    #[cfg(unix)]
    assert!(file_links_ok, "Unix must support creating file symlinks");
    if file_links_ok {
        let err = verify(&sym_log, None).expect_err("verify must reject symlinked file");
        assert!(
            err.to_string().contains("symlinks/reparse points"),
            "{err:#}"
        );

        let err = load_key(&sym_key).expect_err("load_key must reject symlinked file");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );
        let err = Audit::open(&sym_log, None)
            .err()
            .expect("Audit::open must reject symlinked file");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );

        let swap_log = file_dir.join("swap.jsonl");
        let mut swap_audit = Audit::open(&swap_log, None).unwrap();
        swap_audit
            .append("s1", "ok", &json!({}), true, &json!({}), 1)
            .unwrap();
        std::fs::remove_file(&swap_log).unwrap();
        assert!(link_file(&real_log, &swap_log));
        let err = swap_audit
            .append("s1", "after_swap", &json!({}), true, &json!({}), 1)
            .err()
            .expect("Audit::append must reject symlinked file");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );
    }

    remove_dir_link(&link_dir_path);
}

fn put(audit: &mut Audit) -> Result<Appended> {
    audit.append("s", "t", &json!({}), true, &json!({}), 1)
}

#[test]
fn a_torn_append_is_truncated_and_the_next_one_succeeds() {
    let (_t, root) = clean_tempdir();
    let path = root.join("a.jsonl");
    let mut audit = Audit::open(&path, Some(b"k".to_vec())).unwrap();
    assert_eq!(put(&mut audit).unwrap().seq, 1);
    let good = std::fs::read(&path).unwrap();
    audit.fail_after = Some(40);
    assert!(put(&mut audit).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), good, "partial line removed");
    assert_eq!(put(&mut audit).unwrap().seq, 2);
    assert_eq!(verify(&path, Some(b"k")).unwrap().0, 2);
    // A fresh handle opens cleanly too.
    let mut again = Audit::open(&path, Some(b"k".to_vec())).unwrap();
    assert_eq!(put(&mut again).unwrap().seq, 3);
}

#[test]
fn an_unterminated_final_line_is_dropped_on_open_but_a_bad_line_still_fails() {
    let (_t, root) = clean_tempdir();
    let path = root.join("a.jsonl");
    let mut audit = Audit::open(&path, None).unwrap();
    put(&mut audit).unwrap();
    let good = std::fs::read(&path).unwrap();
    // Killed mid-write: a partial line, no newline.
    let mut torn = good.clone();
    torn.extend_from_slice(b"{\"seq\":2,\"ts_ms\":1");
    std::fs::write(&path, &torn).unwrap();
    // The running handle recovers on its next append (another file length).
    assert_eq!(put(&mut audit).unwrap().seq, 2);
    assert_eq!(verify(&path, None).unwrap().0, 2);
    // A fresh open recovers it as well.
    std::fs::write(&path, &torn).unwrap();
    let mut fresh = Audit::open(&path, None).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), good);
    assert_eq!(put(&mut fresh).unwrap().seq, 2);
    // A complete line that is not JSON is tampering: never dropped.
    let mut bad = good;
    bad.extend_from_slice(
        b"garbage
",
    );
    std::fs::write(&path, &bad).unwrap();
    assert!(Audit::open(&path, None).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bad);
}

#[test]
fn append_refuses_an_ancestor_swap_that_keeps_the_leaf_identity() {
    let (_t, root) = clean_tempdir();
    let swap_dir = root.join("swap");
    std::fs::create_dir_all(&swap_dir).unwrap();
    let mut audit = Audit::open(&swap_dir.join("audit.jsonl"), None).unwrap();
    audit
        .append("s1", "ok", &json!({}), true, &json!({}), 1)
        .unwrap();
    // The same file stays reachable under another directory (a rename keeps inode / file index), and the
    // original directory becomes a link to it: the leaf identity matches, only an ancestor changed.
    let moved = root.join("moved");
    std::fs::create_dir_all(&moved).unwrap();
    std::fs::hard_link(swap_dir.join("audit.jsonl"), moved.join("audit.jsonl")).unwrap();
    std::fs::remove_dir_all(&swap_dir).unwrap();
    assert!(link_dir(&moved, &swap_dir));
    let err = audit
        .append("s1", "after_swap", &json!({}), true, &json!({}), 1)
        .err()
        .expect("append must refuse a swapped ancestor even when the leaf id still matches");
    assert!(
        format!("{err:#}").contains("symlinks/reparse points"),
        "{err:#}"
    );
    remove_dir_link(&swap_dir);
    assert_eq!(
        verify(&moved.join("audit.jsonl"), None).unwrap().0,
        1,
        "nothing may be appended through the link"
    );
}

#[test]
fn last_entry_caps_its_window_and_rejects_seq_zero() {
    let (_t, root) = clean_tempdir();
    let big = root.join("big.jsonl");
    let mut bytes = b"{\"seq\":1}\n".to_vec();
    bytes.extend(std::iter::repeat_n(b'a', MAX_LINE_BYTES + 1024));
    std::fs::write(&big, &bytes).unwrap();
    let mut f = File::open(&big).unwrap();
    let err = last_entry(&mut f, None).err().expect("oversized tail");
    assert!(
        format!("{err:#}").contains("exceeds"),
        "an oversized tail must stop at the line cap: {err:#}"
    );

    let body = json!({
        "seq": 0, "ts_ms": 1, "session": "s", "tool": "t", "args_sha256": "a",
        "ok": true, "result_sha256": "r", "elapsed_ms": 1, "prev": GENESIS,
    });
    let mut entry = body.clone();
    entry["hash"] = json!(entry_hash(GENESIS, &body).unwrap());
    let zero = root.join("zero.jsonl");
    std::fs::write(&zero, format!("{entry}\n")).unwrap();
    let mut f = File::open(&zero).unwrap();
    let err = last_entry(&mut f, None).err().expect("seq 0 tail");
    assert!(format!("{err:#}").contains("seq"), "{err:#}");
}

#[test]
fn last_entry_returns_none_for_empty_or_whitespace_only_file() {
    let (_t, root) = clean_tempdir();
    let empty = root.join("empty.jsonl");
    std::fs::write(&empty, b"").unwrap();
    let mut f = File::open(&empty).unwrap();
    assert!(last_entry(&mut f, None).unwrap().is_none());

    let blanks = root.join("blanks.jsonl");
    std::fs::write(&blanks, b" \n\r\n\t\n").unwrap();
    let mut f = File::open(&blanks).unwrap();
    assert!(last_entry(&mut f, None).unwrap().is_none());
}

#[test]
fn two_handles_interleaved_appends_stay_verified() {
    let (_t, root) = clean_tempdir();
    let plain_path = root.join("plain.jsonl");
    let mut a1 = Audit::open(&plain_path, None).unwrap();
    let mut a2 = Audit::open(&plain_path, None).unwrap();

    let e1 = a1
        .append("s1", "t1", &json!({"n": 1}), true, &json!({"ok": 1}), 1)
        .unwrap();
    let e2 = a2
        .append("s2", "t2", &json!({"n": 2}), true, &json!({"ok": 2}), 2)
        .unwrap();
    let e3 = a1
        .append("s1", "t3", &json!({"n": 3}), false, &json!({"err": 3}), 3)
        .unwrap();
    let e4 = a2
        .append("s2", "t4", &json!({"n": 4}), true, &json!({"ok": 4}), 4)
        .unwrap();
    assert_eq!([e1.seq, e2.seq, e3.seq, e4.seq], [1, 2, 3, 4]);
    let (count, head) = verify(&plain_path, None).unwrap();
    assert_eq!(count, 4);
    assert_eq!(head, a2.head.hash);

    // Interleaved appends with MAC key, including external append while handle is still on len 0.
    let mac_path = root.join("mac.jsonl");
    let key = vec![0x4b; 32];
    let mut b1 = Audit::open(&mac_path, Some(key.clone())).unwrap();
    let mut b2 = Audit::open(&mac_path, Some(key.clone())).unwrap();
    for round in 0..3_u64 {
        let first = b2
            .append(
                "sb",
                "tool_b",
                &json!({"r": round}),
                true,
                &json!({"step": "b"}),
                1,
            )
            .unwrap();
        let second = b1
            .append(
                "sa",
                "tool_a",
                &json!({"r": round}),
                true,
                &json!({"step": "a"}),
                1,
            )
            .unwrap();
        assert_eq!(first.seq, round * 2 + 1);
        assert_eq!(second.seq, round * 2 + 2);
        assert!(first.mac.is_some() && second.mac.is_some());
    }
    let (count, head) = verify(&mac_path, Some(&key)).unwrap();
    assert_eq!(count, 6);
    assert_eq!(head, b1.head.hash);
}

#[test]
fn cached_append_releases_lock_between_calls_and_verifies() {
    let (_t, root) = clean_tempdir();
    let path = root.join("cached.jsonl");
    let key = vec![0x7c; 32];
    let mut audit = Audit::open(&path, Some(key.clone())).unwrap();
    assert_eq!(audit.known_len, Some(0));

    // Consecutive appends must release the exclusive OS lock so `verify` (`lock_shared`) succeeds between them,
    // and must keep tracking exact file length past 64 KiB without re-seeking.
    let payload = "x".repeat(16_384);
    for expected_seq in 1..=6_u64 {
        let res = audit
            .append(
                "s1",
                &payload,
                &json!({"i": expected_seq}),
                true,
                &json!({"ok": expected_seq}),
                1,
            )
            .unwrap();
        assert_eq!(res.seq, expected_seq);
        let disk_len = std::fs::metadata(&path).unwrap().len();
        assert_eq!(audit.known_len, Some(disk_len));
        let (count, head) = verify(&path, Some(&key)).unwrap();
        assert_eq!(count, expected_seq);
        assert_eq!(head, audit.head.hash);
    }
    assert!(std::fs::metadata(&path).unwrap().len() > 65_536);

    // External file removal resets cached handle + length and starts a clean fresh chain.
    std::fs::remove_file(&path).unwrap();
    let reset = audit
        .append("s1", "reopened", &json!({}), true, &json!({}), 1)
        .unwrap();
    assert_eq!(reset.seq, 1);
    let (count, head) = verify(&path, Some(&key)).unwrap();
    assert_eq!(count, 1);
    assert_eq!(head, audit.head.hash);
}

#[test]
fn load_key_preserves_raw_whitespace_and_trims_hex() {
    let (_t, root) = clean_tempdir();

    let raw_path = root.join("raw.key");
    let mut raw_key = vec![0xab; 28];
    raw_key.extend_from_slice(&[0x09, 0x0a, 0x0d, 0x20]);
    assert_eq!(raw_key.len(), 32);
    std::fs::write(&raw_path, &raw_key).unwrap();
    assert_eq!(load_key(&raw_path).unwrap(), raw_key);

    let hex_path = root.join("hex.key");
    let hex_with_ws = format!("  {}\n\t{}\r\n", "ab".repeat(16), "cd".repeat(16));
    std::fs::write(&hex_path, hex_with_ws).unwrap();
    let mut expected_hex = vec![0xab; 16];
    expected_hex.extend_from_slice(&[0xcd; 16]);
    assert_eq!(load_key(&hex_path).unwrap(), expected_hex);
}

#[cfg(windows)]
#[test]
fn cached_append_detects_windows_rotation() {
    let (_t, root) = clean_tempdir();
    let path = root.join("audit.jsonl");
    let rotated = root.join("audit.jsonl.1");
    let key = vec![0x5a; 32];

    let mut first = Audit::open(&path, Some(key.clone())).unwrap();
    let e1 = first
        .append("s1", "tool_1", &json!({}), true, &json!({}), 1)
        .unwrap();
    assert_eq!(e1.seq, 1);

    std::fs::rename(&path, &rotated).unwrap();

    let mut second = Audit::open(&path, Some(key.clone())).unwrap();
    let e_new = second
        .append("s2", "tool_2", &json!({}), true, &json!({}), 1)
        .unwrap();
    assert_eq!(e_new.seq, 1);

    let e2 = first
        .append("s1", "tool_3", &json!({}), true, &json!({}), 1)
        .unwrap();
    assert_eq!(e2.seq, 2);

    let (rotated_count, _) = verify(&rotated, Some(&key)).unwrap();
    assert_eq!(rotated_count, 1);
    let (current_count, current_head) = verify(&path, Some(&key)).unwrap();
    assert_eq!(current_count, 2);
    assert_eq!(current_head, first.head.hash);
}

/// The streamed hashes must produce the exact bytes the former `String`-based formulas did, so logs written before and
/// after the change form one verifiable chain.
#[test]
fn streamed_hashes_match_the_string_formulas() {
    let (_t, root) = clean_tempdir();
    let path = root.join("compat.jsonl");
    let key = [0x42; 32];

    // A versioned entry built with the former formulas, as an older binary wrote it.
    let mut old = json!({
        "mac_version": 2, "seq": 1, "prev": GENESIS, "ts_ms": 100, "session": "old",
        "tool": "tool", "args_sha256": hash(canonical(&json!({"q": "é"})).as_bytes()),
        "ok": true, "result_sha256": hash(canonical(&json!({"r": [1, 2]})).as_bytes()),
        "elapsed_ms": 7,
    });
    old.sort_all_objects();
    let mac = hmac_sha256(
        &key,
        format!("footnote.audit.v2\0{}", canonical(&old)).as_bytes(),
    );
    old["mac"] = json!(mac);
    old.sort_all_objects();
    old["hash"] = json!(hash(format!("{GENESIS}|{}", canonical(&old)).as_bytes()));
    std::fs::write(&path, format!("{}\n", canonical(&old))).unwrap();
    assert_eq!(verify(&path, Some(&key)).unwrap().0, 1);

    // A new append continues that chain and matches the former formulas byte for byte.
    let args = json!({"query": "naïve \u{1F600}", "n": [1, 2.5, null]});
    let result = json!({"text": "x".repeat(100_000), "nested": {"b": 1, "a": 2}});
    let mut audit = Audit::open(&path, Some(key.to_vec())).unwrap();
    let appended = audit
        .append("new", "tool", &args, true, &result, 9)
        .unwrap();
    assert_eq!(appended.seq, 2);
    assert_eq!(appended.result_sha256, hash(canonical(&result).as_bytes()));

    let text = std::fs::read_to_string(&path).unwrap();
    let line = text.lines().nth(1).unwrap();
    let entry: Value = serde_json::from_str(line).unwrap();
    assert_eq!(line, canonical(&entry));
    assert_eq!(entry["args_sha256"], hash(canonical(&args).as_bytes()));
    assert_eq!(entry["prev"], old["hash"]);
    let mut body = entry.clone();
    let object = body.as_object_mut().unwrap();
    let declared_hash = object.remove("hash").unwrap();
    assert_eq!(
        declared_hash,
        hash(format!("{}|{}", old["hash"].as_str().unwrap(), canonical(&body)).as_bytes())
    );
    let declared_mac = body.as_object_mut().unwrap().remove("mac").unwrap();
    assert_eq!(
        declared_mac,
        hmac_sha256(
            &key,
            format!("footnote.audit.v2\0{}", canonical(&body)).as_bytes()
        )
    );
    assert_eq!(appended.mac.as_deref(), declared_mac.as_str());
    assert_eq!(verify(&path, Some(&key)).unwrap().0, 2);
}

const CHILD_PATH: &str = "FOOTNOTE_AUDIT_TEST_CHILD_PATH";
const CHILD_SESSION: &str = "FOOTNOTE_AUDIT_TEST_CHILD_SESSION";
const PER_WRITER: u64 = 40;
const CONCURRENT_KEY: [u8; 32] = [0x3c; 32];

/// Writer loop shared by the threads and the child processes. Large results keep each writer busy hashing outside the
/// lock while others append, which is the window a stale head would fork the chain in.
fn concurrent_writer(path: &Path, session: &str) {
    let mut audit = Audit::open(path, Some(CONCURRENT_KEY.to_vec())).unwrap();
    let result = json!({"blob": "r".repeat(32_768)});
    for i in 0..PER_WRITER {
        audit
            .append(session, "tool", &json!({"i": i}), true, &result, i)
            .unwrap();
    }
}

/// Body of the child processes `concurrent_writers_keep_one_chain` spawns; a no-op in a normal test run.
#[test]
fn concurrent_writer_child() {
    if let (Ok(path), Ok(session)) = (std::env::var(CHILD_PATH), std::env::var(CHILD_SESSION)) {
        concurrent_writer(Path::new(&path), &session);
    }
}

#[test]
fn concurrent_writers_keep_one_chain() {
    let (_t, root) = clean_tempdir();
    let path = root.join("concurrent.jsonl");
    let exe = std::env::current_exe().unwrap();
    let children: Vec<_> = (0..2)
        .map(|n| {
            std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "audit::tests::concurrent_writer_child",
                    "--quiet",
                ])
                .env(CHILD_PATH, &path)
                .env(CHILD_SESSION, format!("process-{n}"))
                .spawn()
                .unwrap()
        })
        .collect();
    let threads: Vec<_> = (0..4)
        .map(|n| {
            let path = path.clone();
            std::thread::spawn(move || concurrent_writer(&path, &format!("thread-{n}")))
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }

    let writers = 6;
    let (count, _) = verify(&path, Some(&CONCURRENT_KEY)).unwrap();
    assert_eq!(count, writers * PER_WRITER);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut per_session = std::collections::BTreeMap::<String, u64>::new();
    for line in text.lines() {
        let entry: Value = serde_json::from_str(line).unwrap();
        *per_session
            .entry(entry["session"].as_str().unwrap().to_string())
            .or_default() += 1;
    }
    assert_eq!(per_session.len(), 6);
    assert!(
        per_session.values().all(|&n| n == PER_WRITER),
        "{per_session:?}"
    );
}

#[test]
fn load_key_rejects_oversized_file_and_directory() {
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big.key");
    std::fs::write(&big, vec![b'a'; 1025]).unwrap();
    let err = load_key(&big).unwrap_err();
    assert!(
        err.to_string().contains("1024"),
        "expected size limit error, got: {err}"
    );
    assert!(load_key(dir.path()).is_err());
}

#[test]
fn verify_rejects_overlong_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit.jsonl");
    let mut big = vec![b'x'; 4 * 1024 * 1024 + 16];
    big.push(b'\n');
    std::fs::write(&path, &big).unwrap();
    let err = verify(&path, None).unwrap_err();
    assert!(
        err.to_string().contains("exceeds"),
        "expected overlong line error, got: {err}"
    );

    // Multi-byte UTF-8 char straddling MAX_LINE_BYTES + 1 must still report the size error.
    let utf8_path = dir.path().join("audit_utf8.jsonl");
    let mut straddle = vec![b'x'; 4 * 1024 * 1024];
    straddle.extend_from_slice("é".as_bytes());
    straddle.push(b'\n');
    std::fs::write(&utf8_path, &straddle).unwrap();
    let utf8_err = verify(&utf8_path, None).unwrap_err();
    assert!(
        utf8_err.to_string().contains("exceeds"),
        "expected overlong line error on UTF-8 straddle, got: {utf8_err}"
    );
}

#[test]
fn append_normalizes_valid_final_line_missing_trailing_newline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit.jsonl");

    let mut log = Audit::open(&path, None).unwrap();
    log.append("s1", "t1", &json!({}), true, &json!({}), 1)
        .unwrap();
    drop(log);

    // Strip trailing newline from a valid final JSON line.
    let content = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, content.trim_end_matches('\n')).unwrap();

    // Re-opening and appending must not glue the next entry onto the same line.
    let mut log = Audit::open(&path, None).unwrap();
    log.append("s1", "t2", &json!({}), true, &json!({}), 2)
        .unwrap();
    let (count, _) = verify(&path, None).unwrap();
    assert_eq!(count, 2);

    // Also cover an already-open handle whose file lost its trailing newline externally.
    let content = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, content.trim_end_matches('\n')).unwrap();
    log.append("s1", "t3", &json!({}), true, &json!({}), 3)
        .unwrap();
    let (count, _) = verify(&path, None).unwrap();
    assert_eq!(count, 3);
}

#[test]
fn audit_open_preserves_disk_bytes_on_tampered_chain_with_torn_tail() {
    let (_t, root) = clean_tempdir();
    let path = root.join("tampered.jsonl");
    let mut audit = Audit::open(&path, None).unwrap();
    put(&mut audit).unwrap();
    drop(audit);

    let original = std::fs::read_to_string(&path).unwrap();
    let mut tampered: Value = serde_json::from_str(original.trim()).unwrap();
    tampered["tool"] = json!("forged");
    let mut bytes = format!("{tampered}\n").into_bytes();
    bytes.extend_from_slice(b"{\"seq\":2,\"partial");
    std::fs::write(&path, &bytes).unwrap();

    let err = Audit::open(&path, None)
        .err()
        .expect("tampered prefix must fail Audit::open");
    assert!(
        format!("{err:#}").contains("does not verify"),
        "unexpected error: {err:#}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        bytes,
        "Audit::open must not truncate torn tail when prefix chain is tampered"
    );

    // Also cover a tampered valid-JSON final line missing its trailing newline.
    let no_nl = format!("{tampered}").into_bytes();
    std::fs::write(&path, &no_nl).unwrap();
    assert!(Audit::open(&path, None).is_err());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        no_nl,
        "Audit::open must not append trailing newline when chain is tampered"
    );
}

#[test]
fn audit_open_preserves_disk_bytes_on_wrong_mac_key_with_torn_tail() {
    let (_t, root) = clean_tempdir();
    let path = root.join("wrong_key.jsonl");
    let good_key = vec![0x42_u8; 32];
    let wrong_key = vec![0x99_u8; 32];
    let mut audit = Audit::open(&path, Some(good_key)).unwrap();
    put(&mut audit).unwrap();
    drop(audit);

    let valid = std::fs::read(&path).unwrap();
    let mut with_torn = valid.clone();
    with_torn.extend_from_slice(b"{\"seq\":2,\"partial");
    std::fs::write(&path, &with_torn).unwrap();

    let err = Audit::open(&path, Some(wrong_key.clone()))
        .err()
        .expect("wrong MAC key must fail Audit::open");
    assert!(
        format!("{err:#}").contains("MAC mismatch"),
        "unexpected error: {err:#}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        with_torn,
        "Audit::open must not truncate torn tail when MAC key is wrong"
    );

    // Also cover a valid v2 entry missing its trailing newline opened with wrong key.
    let no_nl = valid
        .strip_suffix(b"\n")
        .expect("entry ends with newline")
        .to_vec();
    std::fs::write(&path, &no_nl).unwrap();
    assert!(Audit::open(&path, Some(wrong_key)).is_err());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        no_nl,
        "Audit::open must not append trailing newline when MAC key is wrong"
    );
}

#[test]
fn audit_open_preserves_disk_bytes_on_missing_mac_key_with_torn_tail() {
    let (_t, root) = clean_tempdir();
    let path = root.join("missing_key.jsonl");
    let key = vec![0x42_u8; 32];
    let mut audit = Audit::open(&path, Some(key)).unwrap();
    put(&mut audit).unwrap();
    drop(audit);

    let valid = std::fs::read(&path).unwrap();
    let mut with_torn = valid.clone();
    with_torn.extend_from_slice(b"{\"seq\":2,\"partial");
    std::fs::write(&path, &with_torn).unwrap();

    let err = Audit::open(&path, None)
        .err()
        .expect("missing MAC key on v2 log must fail Audit::open");
    assert!(
        format!("{err:#}").contains("requires a MAC key"),
        "unexpected error: {err:#}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        with_torn,
        "Audit::open must not truncate torn tail when MAC key is missing on v2 log"
    );

    // Also cover a valid v2 entry missing its trailing newline opened without key.
    let no_nl = valid
        .strip_suffix(b"\n")
        .expect("entry ends with newline")
        .to_vec();
    std::fs::write(&path, &no_nl).unwrap();
    assert!(Audit::open(&path, None).is_err());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        no_nl,
        "Audit::open must not append trailing newline when MAC key is missing on v2 log"
    );
}

#[test]
fn audit_open_tightens_permissions_on_existing_loose_file() {
    let (_t, root) = clean_tempdir();
    let seed_path = root.join("seed.jsonl");
    let key = vec![0x42_u8; 32];
    let mut seed = Audit::open(&seed_path, Some(key.clone())).unwrap();
    put(&mut seed).unwrap();
    drop(seed);
    let valid_bytes = std::fs::read(&seed_path).unwrap();

    let parent = root.join("loose_existing");
    std::fs::create_dir_all(&parent).unwrap();
    #[cfg(windows)]
    {
        let grant = std::process::Command::new("icacls")
            .arg(&parent)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(grant.status.success(), "{grant:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let path = parent.join("audit.jsonl");
    std::fs::write(&path, &valid_bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_ne!(before & 0o077, 0, "fixture must start loose");
    }
    #[cfg(windows)]
    {
        assert!(
            crate::state::dir_needs_acl_restriction(&path).unwrap(),
            "fixture must start with loose/inherited ACL"
        );
    }

    let mut reopened = Audit::open(&path, Some(key.clone())).unwrap();
    #[cfg(windows)]
    {
        assert!(
            !crate::state::dir_needs_acl_restriction(&path).unwrap(),
            "Audit::open must tighten ACL on pre-existing loose audit.jsonl"
        );
        let out = std::process::Command::new("icacls")
            .arg(&path)
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&out.stdout).to_lowercase();
        assert!(
            !listing.contains("(i)"),
            "inherited ACE survived: {listing}"
        );
        assert!(
            !listing.contains("everyone"),
            "Everyone survived: {listing}"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert_eq!(put(&mut reopened).unwrap().seq, 2);
    assert_eq!(verify(&path, Some(&key)).unwrap().0, 2);
}

#[test]
fn open_audit_file_and_audit_open_reject_links_and_non_regular_targets() {
    let (_t, root) = clean_tempdir();
    let dir = root.join("subdir");
    std::fs::create_dir_all(&dir).unwrap();
    assert!(
        open_audit_file(&dir).is_err(),
        "open_audit_file must reject a directory"
    );
    assert!(
        Audit::open(&dir, None).is_err(),
        "Audit::open must reject a directory"
    );

    // Directory junction / symlink ancestor must be rejected by open_audit_file directly.
    let real_dir = root.join("real_dir");
    std::fs::create_dir_all(&real_dir).unwrap();
    let real_file = real_dir.join("audit.jsonl");
    std::fs::write(&real_file, b"").unwrap();
    let junc_dir = root.join("junc_dir");
    assert!(link_dir(&real_dir, &junc_dir));
    let err = open_audit_file(&junc_dir.join("audit.jsonl"))
        .expect_err("open_audit_file must reject file behind directory link/junction");
    assert!(
        format!("{err:#}").contains("symlinks/reparse points"),
        "unexpected error: {err:#}"
    );
    remove_dir_link(&junc_dir);

    // Direct file symlink (existing and dangling) must be rejected by open_audit_file directly.
    let sym_existing = root.join("sym_existing.jsonl");
    let missing_target = root.join("never_created.jsonl");
    let sym_dangling = root.join("sym_dangling.jsonl");
    let existing_ok = link_file(&real_file, &sym_existing);
    let dangling_ok = link_file(&missing_target, &sym_dangling);
    #[cfg(unix)]
    assert!(
        existing_ok && dangling_ok,
        "Unix must support creating file symlinks"
    );
    if existing_ok {
        let err =
            open_audit_file(&sym_existing).expect_err("open_audit_file must reject file symlink");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "unexpected error: {err:#}"
        );
    }
    if dangling_ok {
        let err = open_audit_file(&sym_dangling)
            .expect_err("open_audit_file must reject dangling file symlink");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "unexpected error: {err:#}"
        );
        assert!(
            !missing_target.exists(),
            "dangling symlink target must never be created"
        );
    }
}

#[test]
fn audit_open_recovers_torn_tail_and_appends_with_reused_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit.jsonl");
    let key = b"0123456789abcdef0123456789abcdef".to_vec();
    let mut audit = Audit::open(&path, Some(key.clone())).unwrap();
    let first = audit
        .append(
            "s1",
            "footnote_recall",
            &json!({"q": "a"}),
            true,
            &json!({"ok": 1}),
            3,
        )
        .unwrap();
    assert_eq!(first.seq, 1);
    assert!(first.mac.is_some());
    drop(audit);

    // Append a torn partial line simulating a killed writer.
    {
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"seq\":2,\"partial").unwrap();
    }

    // Single-pass open recovers the torn tail, verifies seq 1, and lets seq 2 append cleanly.
    let mut reopened = Audit::open(&path, Some(key.clone())).unwrap();
    let second = reopened
        .append(
            "s1",
            "footnote_code",
            &json!({"op": "map"}),
            true,
            &json!({"ok": 2}),
            5,
        )
        .unwrap();
    assert_eq!(second.seq, 2);
    drop(reopened);

    let report = verify_detailed(&path, Some(&key)).unwrap();
    assert_eq!(report.entries, 2);
    assert_eq!(report.legacy_partial, 0);
}

#[test]
fn append_with_meta_logs_engine_version_and_bounded_error_category() {
    let t = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let root = std::fs::canonicalize(t.path()).unwrap();
    #[cfg(windows)]
    let root = t.path().to_path_buf();
    let path = root.join("audit.jsonl");
    let key = vec![0x42_u8; 32];
    let mut audit = Audit::open(&path, Some(key.clone())).unwrap();

    audit
        .append_with_meta(
            "s1",
            "footnote_recall",
            &json!({"query": "super-secret-prompt"}),
            true,
            &json!({"ok": true}),
            10,
            "1.2.3",
            None,
        )
        .unwrap();

    let categories = [
        (Some(ErrorCategory::Validation), "validation"),
        (Some(ErrorCategory::Configuration), "configuration"),
        (Some(ErrorCategory::Storage), "storage"),
        (Some(ErrorCategory::Timeout), "timeout"),
        (Some(ErrorCategory::Internal), "internal"),
        (Some(ErrorCategory::Unknown), "unknown"),
        (None, "unknown"),
    ];
    for (cat, expected) in categories {
        audit
            .append_with_meta(
                "s1",
                "footnote_recall",
                &json!({"path": "/secret/path"}),
                false,
                &json!({"error": "raw-secret-error-message"}),
                5,
                "1.2.3",
                cat,
            )
            .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let last: Value = serde_json::from_str(raw.lines().last().unwrap()).unwrap();
        assert_eq!(last["engine_version"], "1.2.3");
        assert_eq!(last["error_category"], expected);
        assert!(!raw.contains("raw-secret-error-message"));
        assert!(!raw.contains("/secret/path"));
        assert!(!raw.contains("super-secret-prompt"));
    }

    let raw = std::fs::read_to_string(&path).unwrap();
    let first: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
    assert_eq!(first["engine_version"], "1.2.3");
    assert!(first.get("error_category").is_none());

    let report = verify_detailed(&path, Some(&key)).unwrap();
    assert_eq!(report.entries, 8);
}

#[test]
fn historical_entries_without_version_or_category_verify_and_allow_append() {
    let t = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let root = std::fs::canonicalize(t.path()).unwrap();
    #[cfg(windows)]
    let root = t.path().to_path_buf();
    let path = root.join("audit.jsonl");
    let key = vec![0x77_u8; 32];
    let mut entry = json!({
        "seq": 1,
        "ts_ms": 1_700_000_000_000_u64,
        "session": "old-session",
        "tool": "footnote_recall",
        "args_sha256": canonical_hash(&json!({"q": "x"})).unwrap(),
        "ok": false,
        "result_sha256": canonical_hash(&json!({"error": "old"})).unwrap(),
        "elapsed_ms": 3,
        "prev": GENESIS,
        "mac_version": FULL_ENTRY_MAC_VERSION,
    });
    let mac = full_entry_mac(&hmac_key(&key), &entry).unwrap();
    entry["mac"] = json!(mac);
    entry.sort_all_objects();
    let h = entry_hash(GENESIS, &entry).unwrap();
    entry["hash"] = json!(h);
    std::fs::write(&path, format!("{entry}\n")).unwrap();

    let mut audit = Audit::open(&path, Some(key.clone())).unwrap();
    let appended = audit
        .append(
            "new-session",
            "footnote_recall",
            &json!({"q": "y"}),
            true,
            &json!({"ok": true}),
            4,
        )
        .unwrap();
    assert_eq!(appended.seq, 2);
    drop(audit);

    let raw = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].get("engine_version").is_none());
    assert!(lines[0].get("error_category").is_none());
    assert_eq!(lines[1]["engine_version"], env!("CARGO_PKG_VERSION"));
    assert!(lines[1].get("error_category").is_none());

    let report = verify_detailed(&path, Some(&key)).unwrap();
    assert_eq!(report.entries, 2);
}

#[test]
fn append_prepared_chains_the_same_hashes_as_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit.jsonl");
    let args = json!({"q": "x"});
    let result = json!({"rows": [1, 2, 3]});
    let mut audit = Audit::open(&path, None).unwrap();
    let prepared = Audit::prepare_entry_hashes(&args, &result).unwrap();
    // An entry appended between hashing and chaining: the link comes from the head at append time.
    let first = audit.append("s", "one", &args, true, &result, 1).unwrap();
    let second = audit
        .append_prepared("s", "two", prepared, true, 1, "v", None)
        .unwrap();
    assert_eq!(second.seq, first.seq + 1);
    assert_eq!(second.result_sha256, first.result_sha256);
    assert_eq!(verify(&path, None).unwrap().0, 2);
}

#[test]
fn load_key_and_verify_reject_non_regular_files() {
    let (_t, root) = clean_tempdir();
    let dir = root.join("not_a_file");
    std::fs::create_dir(&dir).unwrap();
    assert!(load_key(&dir).is_err(), "load_key must reject a directory");
    assert!(
        verify(&dir, None).is_err(),
        "verify must reject a directory"
    );

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let fifo = root.join("pipe");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path inside our tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o644) }, 0);
        assert!(load_key(&fifo).is_err(), "load_key must reject a FIFO");
        assert!(verify(&fifo, None).is_err(), "verify must reject a FIFO");
    }
}

/// Segment rotation and retention (#1071).
mod segments {
    use super::*;
    use crate::audit::segment::prune_segments;
    use crate::audit::verify::verify_detailed_at;
    use crate::state::DAY_MS;
    use std::path::{Path, PathBuf};

    const KEY: [u8; 32] = [0x42; 32];

    fn archives(dir: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "seg"))
            .collect();
        found.sort();
        found
    }

    fn call(audit: &mut Audit) -> u64 {
        audit
            .append("s", "tool", &json!({}), true, &json!({}), 1)
            .unwrap()
            .seq
    }

    /// Two entries, then a third that seals them into an archive.
    fn rotated(path: &Path) -> Audit {
        let mut audit = Audit::open(path, Some(KEY.to_vec())).unwrap();
        call(&mut audit);
        call(&mut audit);
        audit.rotate_after_ms = 0;
        call(&mut audit);
        audit.rotate_after_ms = u64::MAX;
        audit
    }

    fn first_line(path: &Path) -> Value {
        let text = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(text.lines().next().unwrap()).unwrap()
    }

    #[test]
    fn young_segment_does_not_rotate() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        let mut audit = Audit::open(&path, Some(KEY.to_vec())).unwrap();
        for expected in 1..=3 {
            assert_eq!(call(&mut audit), expected);
        }
        assert!(archives(&root).is_empty());
    }

    #[test]
    fn rotation_seals_the_whole_segment_and_both_verify() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        drop(rotated(&path));

        let sealed = archives(&root);
        assert_eq!(sealed.len(), 1);
        let (count, head) = verify(&sealed[0], Some(&KEY)).unwrap();
        assert_eq!(count, 2);
        let boundary = first_line(&path);
        assert_eq!(boundary["tool"], "audit.segment");
        assert_eq!(boundary["seq"], 1);
        assert_eq!(boundary["prev"], GENESIS);
        assert_eq!(boundary["previous_hash"], head.as_str());
        assert_eq!(boundary["previous_seq"], 2);
        let report = verify_detailed(&path, Some(&KEY)).unwrap();
        assert_eq!((report.entries, report.legacy_partial), (2, 0));
        // Reopening verifies the new segment and continues it.
        let mut reopened = Audit::open(&path, Some(KEY.to_vec())).unwrap();
        assert_eq!(call(&mut reopened), 3);
    }

    #[test]
    fn tampered_archive_or_boundary_fails_verify() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        drop(rotated(&path));
        let sealed = archives(&root).remove(0);
        let original = std::fs::read_to_string(&sealed).unwrap();

        std::fs::write(&sealed, original.replacen("\"ok\":true", "\"ok\":false", 1)).unwrap();
        assert!(verify(&path, Some(&KEY)).is_err());

        // Cutting the archive's last entry leaves a valid chain that no longer ends at the boundary's head.
        std::fs::write(&sealed, format!("{}\n", original.lines().next().unwrap())).unwrap();
        let err = verify(&path, Some(&KEY)).unwrap_err().to_string();
        assert!(err.contains("does not end"), "{err}");

        std::fs::write(&sealed, &original).unwrap();
        let active = std::fs::read_to_string(&path).unwrap();
        let forged = active.replacen("\"previous_seq\":2", "\"previous_seq\":1", 1);
        std::fs::write(&path, forged).unwrap();
        assert!(verify(&path, Some(&KEY)).is_err());
    }

    #[test]
    fn missing_archive_is_accepted_only_once_retention_could_remove_it() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        drop(rotated(&path));
        std::fs::remove_file(archives(&root).remove(0)).unwrap();
        let sealed_at = first_line(&path)["previous_last_ts_ms"].as_u64().unwrap();

        let at = |age: u64| verify_detailed_at(&path, Some(&KEY), sealed_at + age);
        assert!(at(45 * DAY_MS).is_err());
        assert_eq!(at(45 * DAY_MS + 1).unwrap().entries, 2);
    }

    #[test]
    fn prune_removes_only_segments_older_than_retention() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        let now = 1_000 * DAY_MS;
        let name = |age: u64| root.join(format!("audit.jsonl.{}-00000000.seg", now - age));
        let expired = name(60 * DAY_MS + 1);
        let edge = name(60 * DAY_MS);
        let other = root.join("routing.jsonl.1-00000000.seg");
        for file in [&path, &expired, &edge, &other] {
            std::fs::write(file, "").unwrap();
        }
        prune_segments(&path, now, 60 * DAY_MS);
        assert!(!expired.exists());
        assert!(edge.exists() && other.exists() && path.exists());
    }

    #[test]
    fn writer_with_a_cached_handle_follows_a_rotation() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        let mut stale = Audit::open(&path, Some(KEY.to_vec())).unwrap();
        call(&mut stale);
        drop(rotated(&path));
        assert_eq!(call(&mut stale), 3);
        assert_eq!(verify(&path, Some(&KEY)).unwrap().0, 3);
    }

    #[test]
    fn concurrent_writers_lose_no_entry_across_rotations() {
        let (_t, root) = clean_tempdir();
        let path = root.join("audit.jsonl");
        let mut rotator = Audit::open(&path, Some(KEY.to_vec())).unwrap();
        call(&mut rotator);
        call(&mut rotator);
        rotator.rotate_after_ms = 0;
        // Five rotations at most, so no writer can exhaust its reopen attempts.
        let writers: Vec<_> = (0..3)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut audit = Audit::open(&path, Some(KEY.to_vec())).unwrap();
                    for _ in 0..10 {
                        call(&mut audit);
                    }
                })
            })
            .collect();
        for _ in 0..5 {
            call(&mut rotator);
        }
        for writer in writers {
            writer.join().unwrap();
        }
        verify(&path, Some(&KEY)).unwrap();
        let mut logs = archives(&root);
        assert!(!logs.is_empty());
        logs.push(path);
        let calls: usize = logs
            .iter()
            .map(|log| {
                let text = std::fs::read_to_string(log).unwrap();
                text.matches("\"tool\":\"tool\"").count()
            })
            .sum();
        assert_eq!(calls, 37);
    }
}
