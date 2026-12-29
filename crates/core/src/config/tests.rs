use super::catalogue::spec;
use super::policy::policy_at;
use super::{MemoryTtl, catalogue, get, memory_ttl, set};

#[test]
fn compact_startup_option_describes_project_fallback() {
    let spec = catalogue()
        .iter()
        .find(|s| s.key == "memory.startup_pack")
        .unwrap();
    assert!(
        spec.gain.contains("memory.compact_fallback_days"),
        "{}",
        spec.gain
    );
}

#[test]
fn compact_fallback_days_defaults_off_reads_settings_and_ignores_bad_values() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    assert_eq!(super::compact_fallback_days(state), 0);
    assert_eq!(super::DEFAULT_COMPACT_FALLBACK_DAYS, 0);

    set(state, "memory.compact_fallback_days", "14").unwrap();
    assert_eq!(super::compact_fallback_days(state), 14);

    set(state, "memory.compact_fallback_days", "0").unwrap();
    assert_eq!(super::compact_fallback_days(state), 0);

    assert!(set(state, "memory.compact_fallback_days", "91").is_err());

    for bad in [
        r#"{"compact_fallback_days": 91}"#,
        r#"{"compact_fallback_days": "x"}"#,
    ] {
        std::fs::write(state.join("memory.json"), bad).unwrap();
        assert_eq!(
            super::compact_fallback_days(state),
            super::DEFAULT_COMPACT_FALLBACK_DAYS,
            "{bad}"
        );
    }
}

#[test]
fn routing_provider_choices_match_the_provider_table() {
    let spec = catalogue()
        .iter()
        .find(|s| s.key == "routing.provider")
        .unwrap();
    let mut choices: Vec<&str> = spec.choices.unwrap().to_vec();
    assert_eq!(choices.remove(0), "auto");
    let mut table: Vec<&str> = footnote_fellowship::Ladders::shared().providers().collect();
    choices.sort_unstable();
    table.sort_unstable();
    assert_eq!(choices, table);
}

#[test]
fn memory_lifetimes_default_come_from_settings_and_ignore_bad_values() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    assert_eq!(memory_ttl(state), MemoryTtl::default());
    assert_eq!(MemoryTtl::default().handoff_hours, 48);
    assert_eq!(MemoryTtl::default().session_days, 14);
    set(state, "memory.handoff_ttl_hours", "72").unwrap();
    set(state, "memory.session_ttl_days", "30").unwrap();
    let ttl = memory_ttl(state);
    assert_eq!((ttl.handoff_hours, ttl.session_days), (72, 30));
    assert!(set(state, "memory.handoff_ttl_hours", "0").is_err());
    assert!(set(state, "memory.session_ttl_days", "366").is_err());
    // A hand-edited file with an out-of-range value falls back to the default, never to "retire everything".
    std::fs::write(
        state.join("memory.json"),
        r#"{"handoff_ttl_hours": 0, "session_ttl_days": "x"}"#,
    )
    .unwrap();
    assert_eq!(memory_ttl(state), MemoryTtl::default());
}

#[test]
fn quick_palette_hotkey_defaults_false_and_toggles_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let initial = get(dir.path(), Some("launcher.quick_palette_hotkey")).unwrap();
    assert_eq!(initial["value"], false);
    assert_eq!(initial["default"], false);
    assert_eq!(initial["source"], "default");

    let on = set(dir.path(), "launcher.quick_palette_hotkey", "true").unwrap();
    assert_eq!(on["value"], true);
    let after_on = get(dir.path(), Some("launcher.quick_palette_hotkey")).unwrap();
    assert_eq!(after_on["value"], true);
    assert_eq!(after_on["source"], "user");

    let off = set(dir.path(), "launcher.quick_palette_hotkey", "false").unwrap();
    assert_eq!(off["value"], false);
}

#[test]
fn update_check_defaults_true_and_toggles_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let initial = get(dir.path(), Some("launcher.update_check")).unwrap();
    assert_eq!(initial["value"], true);
    assert_eq!(initial["default"], true);
    assert_eq!(initial["source"], "default");

    let off = set(dir.path(), "launcher.update_check", "false").unwrap();
    assert_eq!(off["value"], false);
    let after_off = get(dir.path(), Some("launcher.update_check")).unwrap();
    assert_eq!(after_off["value"], false);
    assert_eq!(after_off["source"], "user");

    let on = set(dir.path(), "launcher.update_check", "true").unwrap();
    assert_eq!(on["value"], true);
    assert!(set(dir.path(), "launcher.update_check", "maybe").is_err());
}

#[test]
fn corpora_dir_validates_paths_and_resets() {
    let dir = tempfile::tempdir().unwrap();
    let initial = get(dir.path(), Some("library.corpora_dir")).unwrap();
    assert_eq!(initial["value"], "");
    assert_eq!(initial["default"], "");

    let corpora = dir.path().join("corpora-store");
    let saved = set(dir.path(), "library.corpora_dir", corpora.to_str().unwrap()).unwrap();
    assert_eq!(saved["value"], corpora.to_str().unwrap());

    let reset = set(dir.path(), "library.corpora_dir", "").unwrap();
    assert_eq!(reset["value"], "");

    assert!(set(dir.path(), "library.corpora_dir", "relative/dir").is_err());
    let traversal = format!("{}/../escape", dir.path().display());
    assert!(set(dir.path(), "library.corpora_dir", &traversal).is_err());
    assert!(
        set(
            dir.path(),
            "library.corpora_dir",
            "https://example.com/corpora"
        )
        .is_err()
    );
    assert!(set(dir.path(), "library.corpora_dir", "C:\\bad\ndir").is_err());

    let file = dir.path().join("not-a-dir.txt");
    std::fs::write(&file, "x").unwrap();
    assert!(set(dir.path(), "library.corpora_dir", file.to_str().unwrap()).is_err());
}

#[test]
fn policy_fails_closed_when_policy_path_is_none() {
    assert!(policy_at(None).is_err());
}

#[cfg(windows)]
#[test]
fn windows_policy_path_child_probe() {
    if std::env::var_os("FOOTNOTE_TEST_PROGRAM_DATA_CHILD").is_none() {
        return;
    }
    let resolved = super::policy::resolve_windows_program_data()
        .expect("SHGetKnownFolderPath(FOLDERID_ProgramData) must resolve on Windows");
    let default =
        super::policy::default_policy_path().expect("default_policy_path must resolve on Windows");
    assert_eq!(default, resolved.join("footnote/policy.json"));
    if let Some(bogus) = std::env::var_os("FOOTNOTE_TEST_BOGUS_PROGRAM_DATA") {
        assert!(
            !resolved.starts_with(&bogus),
            "resolve_windows_program_data must not resolve from ProgramData env var: {}",
            resolved.display()
        );
    }
    if let Some(expected) = std::env::var_os("FOOTNOTE_TEST_EXPECTED_POLICY_PATH") {
        assert_eq!(default, std::path::PathBuf::from(expected));
    }
}

#[cfg(windows)]
#[test]
fn windows_policy_path_ignores_program_data_env_var() {
    let expected = super::policy::windows_program_data()
        .expect("SHGetKnownFolderPath(FOLDERID_ProgramData) must resolve on Windows")
        .join("footnote/policy.json");
    assert_eq!(
        super::policy::default_policy_path().as_ref(),
        Some(&expected)
    );

    let bogus = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    for mode in ["bogus", "unset"] {
        let mut cmd = std::process::Command::new(&exe);
        cmd.args([
            "--exact",
            "config::tests::windows_policy_path_child_probe",
            "--quiet",
        ])
        .env("FOOTNOTE_TEST_PROGRAM_DATA_CHILD", "1")
        .env("FOOTNOTE_TEST_EXPECTED_POLICY_PATH", &expected);
        if mode == "bogus" {
            cmd.env("ProgramData", bogus.path())
                .env("FOOTNOTE_TEST_BOGUS_PROGRAM_DATA", bogus.path());
        } else {
            cmd.env_remove("ProgramData")
                .env_remove("FOOTNOTE_TEST_BOGUS_PROGRAM_DATA");
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "child probe failed for mode={mode}: status={} stdout={stdout} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn set_value_concurrent_writers_never_collide_or_leak_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().to_path_buf();

    let workers: Vec<_> = (0..8)
        .map(|i| {
            let state = state.clone();
            std::thread::spawn(move || {
                for iter in 0..8 {
                    super::set_value(
                        &state,
                        "memory",
                        "every_turns",
                        serde_json::json!(i * 10 + iter + 1),
                    )
                    .unwrap_or_else(|e| panic!("writer {i} iteration {iter}: {e:#}"));
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state.join("memory.json")).unwrap()).unwrap();
    assert!(saved["every_turns"].as_u64().is_some(), "{saved}");
    let entries: Vec<_> = std::fs::read_dir(&state)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    // Only the settings file and the lock file stay behind, no temp files.
    let mut entries = entries;
    entries.sort();
    assert_eq!(
        entries,
        vec![".memory.json.lock".to_string(), "memory.json".to_string()]
    );
}

#[test]
fn set_value_concurrent_writers_of_different_keys_keep_both() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().to_path_buf();

    let workers: Vec<_> = [("resident", false), ("every_turns", true)]
        .into_iter()
        .map(|(name, as_number)| {
            let state = state.clone();
            std::thread::spawn(move || {
                for iter in 0..200u64 {
                    let value = if as_number {
                        serde_json::json!(iter + 1)
                    } else {
                        serde_json::json!(iter % 2 == 0)
                    };
                    super::set_value(&state, "memory", name, value)
                        .unwrap_or_else(|e| panic!("{name} iteration {iter}: {e:#}"));
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state.join("memory.json")).unwrap()).unwrap();
    assert_eq!(saved["every_turns"], 200, "{saved}");
    assert_eq!(saved["resident"], false, "{saved}");
    let mut entries: Vec<_> = std::fs::read_dir(&state)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![".memory.json.lock".to_string(), "memory.json".to_string()]
    );
}

#[cfg(all(test, windows))]
#[test]
fn retries_transient_permission_denied_settings_reads() {
    let mut attempts = 0;
    let result: anyhow::Result<i32> = crate::state::retry_windows_sharing(
        std::time::Duration::from_millis(50),
        || {
            attempts += 1;
            if attempts == 1 {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())
            } else {
                Ok(7)
            }
        },
        |e: &anyhow::Error| {
            e.downcast_ref::<std::io::Error>()
                .is_some_and(crate::state::is_windows_sharing_or_lock_error)
        },
    );

    assert_eq!(result.unwrap(), 7);
    assert_eq!(attempts, 2);
}

#[test]
fn set_value_rejects_links_and_cleans_up_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let real_state = dir.path().join("real-state");
    std::fs::create_dir_all(&real_state).unwrap();
    let linked_state = dir.path().join("linked-state");
    let linked = {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&linked_state)
                .arg(&real_state)
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_state, &linked_state).is_ok()
        }
    };
    assert!(linked, "creating directory link failed");
    assert!(
        super::set_value(&linked_state, "memory", "enabled", serde_json::json!(false)).is_err()
    );
    assert!(!real_state.join("memory.json").exists());

    #[cfg(windows)]
    {
        let ro_state = dir.path().join("ro-state");
        std::fs::create_dir_all(&ro_state).unwrap();
        let dest = ro_state.join("ro.json");
        std::fs::write(&dest, "{}").unwrap();
        let mut perms = std::fs::metadata(&dest).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&dest, perms).unwrap();
        assert!(super::set_value(&ro_state, "ro", "k", serde_json::json!(1)).is_err());
        let mut perms = std::fs::metadata(&dest).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(&dest, perms);
        let mut leftovers: Vec<_> = std::fs::read_dir(&ro_state)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        leftovers.sort();
        assert_eq!(
            leftovers,
            vec![".ro.json.lock".to_string(), "ro.json".to_string()]
        );
    }
}

#[test]
fn product_settings_cache_reflects_user_and_policy_edits_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();

    // Missing file -> empty settings.
    let initial = super::product_settings(state, "memory").unwrap();
    assert_eq!(initial, serde_json::json!({}));

    // User write via `set_value` invalidates cache immediately.
    super::set_value(state, "memory", "every_turns", serde_json::json!(7)).unwrap();
    let after_set = super::product_settings(state, "memory").unwrap();
    assert_eq!(after_set["every_turns"], 7);

    // External file edit with changed contents/size invalidates the mtime+len cache.
    std::fs::write(
        state.join("memory.json"),
        r#"{"every_turns": 12, "infer_tags": true}"#,
    )
    .unwrap();
    let after_external = super::product_settings(state, "memory").unwrap();
    assert_eq!(after_external["every_turns"], 12);
    assert_eq!(after_external["infer_tags"], true);

    // Removing the user file resets back to empty.
    std::fs::remove_file(state.join("memory.json")).unwrap();
    assert_eq!(
        super::product_settings(state, "memory").unwrap(),
        serde_json::json!({})
    );

    // Corrupt JSON is never masked by a previously cached read.
    std::fs::write(state.join("memory.json"), "{broken").unwrap();
    assert!(super::product_settings(state, "memory").is_err());

    // Policy cache reflects creation, edits, and removal immediately.
    let policy_path = state.join("test-policy.json");
    assert!(policy_at(Some(policy_path.clone())).unwrap().is_empty());
    std::fs::write(
        &policy_path,
        r#"{"options":{"memory.resident":{"value":false,"reason":"managed"}}}"#,
    )
    .unwrap();
    let p1 = policy_at(Some(policy_path.clone())).unwrap();
    assert_eq!(p1["memory.resident"]["value"], false);

    std::fs::write(
        &policy_path,
        r#"{"options":{"memory.resident":{"value":true,"reason":"allowed now"}}}"#,
    )
    .unwrap();
    let p2 = policy_at(Some(policy_path.clone())).unwrap();
    assert_eq!(p2["memory.resident"]["value"], true);

    std::fs::remove_file(&policy_path).unwrap();
    assert!(policy_at(Some(policy_path)).unwrap().is_empty());
}

fn set_mtime(path: &std::path::Path, mtime: std::time::SystemTime) {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

/// Date `path` well past the racy window, so the next read is cached.
fn age(path: &std::path::Path) -> std::time::SystemTime {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    set_mtime(path, old);
    old
}

/// `product_settings_arc` against a policy file only this test reads. With the shared system path, parallel tests
/// that miss a cold policy cache each store their own `Arc`, which breaks `ptr_eq` between two calls (#989).
fn private_policy_settings(
    state: &std::path::Path,
    product: &str,
) -> anyhow::Result<std::sync::Arc<serde_json::Value>> {
    super::product_settings_arc_at(Some(state.join("policy.json")), state, product)
}

#[test]
fn product_settings_arc_is_shared_until_a_source_file_changes() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    std::fs::write(state.join("memory.json"), r#"{"every_turns": 3}"#).unwrap();
    age(&state.join("memory.json"));

    let a = private_policy_settings(state, "memory").unwrap();
    let b = private_policy_settings(state, "memory").unwrap();
    // Same allocation: a warm call neither re-read the file nor cloned the merged map.
    assert!(std::sync::Arc::ptr_eq(&a, &b));
    assert_eq!(a["every_turns"], 3);
    // Another product has its own entry.
    let other = private_policy_settings(state, "library").unwrap();
    assert!(!std::sync::Arc::ptr_eq(&a, &other));

    // A different length forces a new stamp even on a coarse mtime clock.
    std::fs::write(state.join("memory.json"), r#"{"every_turns": 11}"#).unwrap();
    let c = private_policy_settings(state, "memory").unwrap();
    assert!(!std::sync::Arc::ptr_eq(&a, &c));
    assert_eq!(c["every_turns"], 11);
    assert_eq!(a["every_turns"], 3, "old readers keep their snapshot");
}

#[test]
fn missing_user_settings_file_hits_the_merged_cache() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    assert!(!super::settings_file(state, "memory").exists());
    let a = private_policy_settings(state, "memory").unwrap();
    let b = private_policy_settings(state, "memory").unwrap();
    assert!(std::sync::Arc::ptr_eq(&a, &b));
    let u1 = super::read_user_arc(state, "memory").unwrap();
    let u2 = super::read_user_arc(state, "memory").unwrap();
    assert!(std::sync::Arc::ptr_eq(&u1, &u2));
    assert!(u1.is_empty());
}

#[test]
fn missing_policy_and_user_files_through_linked_parent_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target_empty");
    std::fs::create_dir_all(&target).unwrap();
    let link = temp.path().join("link_empty");
    #[cfg(windows)]
    let linked = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&target)
        .status()
        .unwrap()
        .success();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&target, &link).is_ok();
    assert!(linked, "creating directory link failed");

    let missing_policy = link.join("policy.json");
    assert!(!missing_policy.exists());
    let policy_err = super::policy_arc_at(Some(missing_policy.clone())).unwrap_err();
    assert!(
        format!("{policy_err:#}").contains("symlinks/reparse points"),
        "unexpected policy error: {policy_err:#}"
    );
    let plugin_err = super::plugin_policy_at(Some(missing_policy), "gpu-vulkan").unwrap_err();
    assert!(
        format!("{plugin_err:#}").contains("symlinks/reparse points"),
        "unexpected plugin policy error: {plugin_err:#}"
    );

    let missing_user = super::settings_file(&link, "memory");
    assert!(!missing_user.exists());
    let user_err = super::read_user_arc(&link, "memory").unwrap_err();
    assert!(
        format!("{user_err:#}").contains("symlinks/reparse points"),
        "unexpected user settings error: {user_err:#}"
    );
    assert!(super::product_settings_arc(&link, "memory").is_err());

    // Legitimate missing files in a real directory remain accepted and share the empty Arc.
    let real_policy = target.join("policy.json");
    let p1 = super::policy_arc_at(Some(real_policy.clone())).unwrap();
    let p2 = super::policy_arc_at(Some(real_policy)).unwrap();
    assert!(p1.is_empty());
    assert!(std::sync::Arc::ptr_eq(&p1, &p2));
    assert!(super::read_user_arc(&target, "memory").unwrap().is_empty());
}

#[test]
fn missing_policy_rejects_parent_swapped_for_link_after_warm_read() {
    let temp = tempfile::tempdir().unwrap();
    let sub = temp.path().join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let missing_policy = sub.join("policy.json");

    let first = super::policy_arc_at(Some(missing_policy.clone())).unwrap();
    let second = super::policy_arc_at(Some(missing_policy.clone())).unwrap();
    assert!(first.is_empty());
    assert!(std::sync::Arc::ptr_eq(&first, &second));

    let real_sub = temp.path().join("sub_real");
    std::fs::rename(&sub, &real_sub).unwrap();
    #[cfg(windows)]
    let linked = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&sub)
        .arg(&real_sub)
        .status()
        .unwrap()
        .success();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&real_sub, &sub).is_ok();
    assert!(linked, "creating directory link failed");

    let err = super::policy_arc_at(Some(missing_policy.clone())).unwrap_err();
    assert!(
        format!("{err:#}").contains("symlinks/reparse points"),
        "expected link rejection after parent swap, got: {err:#}"
    );
    let plugin_err = super::plugin_policy_at(Some(missing_policy), "gpu-vulkan").unwrap_err();
    assert!(
        format!("{plugin_err:#}").contains("symlinks/reparse points"),
        "expected link rejection for plugin policy after parent swap, got: {plugin_err:#}"
    );
}

#[cfg(windows)]
#[test]
fn validate_dir_option_rejects_verbatim_parent_dir() {
    let err = super::validate_dir_option("library.corpora_dir", r"\\?\C:\a\..\b").unwrap_err();
    assert!(
        format!("{err:#}").contains(".."),
        "expected parent-dir rejection, got: {err:#}"
    );
}

#[test]
fn warm_user_cache_still_refuses_a_file_turned_into_a_link() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path();
    let path = super::settings_file(state, "memory");
    std::fs::write(&path, r#"{"metrics": true}"#).unwrap();
    age(&path);
    let warm = private_policy_settings(state, "memory").unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &warm,
        &private_policy_settings(state, "memory").unwrap()
    ));

    let real = state.join("real.json");
    std::fs::rename(&path, &real).unwrap();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&real, &path).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&real, &path).is_ok();
    if linked {
        assert!(private_policy_settings(state, "memory").is_err());
    }
}

#[test]
fn policy_arc_cache_hit_is_shared_and_edit_replaces_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    std::fs::write(
        &path,
        r#"{"options":{"memory.resident":{"value":false,"reason":"x"}}}"#,
    )
    .unwrap();
    age(&path);
    let a = super::policy_at_arc(Some(path.clone())).unwrap();
    let b = super::policy_at_arc(Some(path.clone())).unwrap();
    assert!(std::sync::Arc::ptr_eq(&a, &b));
    std::fs::write(
        &path,
        r#"{"options":{"memory.resident":{"value":true,"reason":"changed"}}}"#,
    )
    .unwrap();
    let c = super::policy_at_arc(Some(path)).unwrap();
    assert!(!std::sync::Arc::ptr_eq(&a, &c));
    assert_eq!(c["memory.resident"]["value"], true);
}

#[test]
fn failed_policy_parse_evicts_the_cached_rule() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    let valid = r#"{"options":{"memory.resident":{"value":false,"reason":"x"}}}"#;
    let invalid = "x".repeat(valid.len());
    std::fs::write(&path, valid).unwrap();
    let mtime = age(&path);
    let cached = super::policy_at_arc(Some(path.clone())).unwrap();
    let warm = super::policy_at_arc(Some(path.clone())).unwrap();
    assert!(std::sync::Arc::ptr_eq(&cached, &warm));

    // Same length, so only the mtime tells the files apart.
    std::fs::write(&path, &invalid).unwrap();
    set_mtime(&path, mtime + std::time::Duration::from_secs(5));
    assert!(super::policy_at_arc(Some(path.clone())).is_err());

    // The invalid file now carries the stamp of the cached valid one. The error must not be masked.
    set_mtime(&path, mtime);
    assert!(super::policy_at_arc(Some(path)).is_err());
}

const POLICY_A: &str = r#"{"options":{"memory.recall_limit":{"value":3}}}"#;
const POLICY_B: &str = r#"{"options":{"memory.recall_limit":{"value":4}}}"#;
const USER_A: &str = r#"{"every_turns": 3}"#;
const USER_B: &str = r#"{"every_turns": 4}"#;

fn policy_limit(state: &std::path::Path) -> u64 {
    let policy = super::policy_at_arc(Some(state.join("policy.json"))).unwrap();
    policy["memory.recall_limit"]["value"].as_u64().unwrap()
}

fn user_turns(state: &std::path::Path) -> u64 {
    let user = super::read_user_arc(state, "memory").unwrap();
    user["every_turns"].as_u64().unwrap()
}

/// Read `first` dated `mtime()`, then overwrite it in place with `second`, same length and same mtime. Returns what the
/// second read saw. A run too slow to do the first read within the racy window of a fresh `mtime` starts again.
fn reread_after_same_stamp_write(
    file: &str,
    [first, second]: [&str; 2],
    mtime: fn() -> std::time::SystemTime,
    read: fn(&std::path::Path) -> u64,
) -> u64 {
    assert_eq!(first.len(), second.len());
    for _ in 0..100 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        std::fs::write(&path, first).unwrap();
        let stamped = mtime();
        set_mtime(&path, stamped);
        assert_eq!(read(dir.path()), 3);
        if stamped.elapsed().is_ok_and(|age| age >= super::RACY) {
            continue;
        }
        std::fs::write(&path, second).unwrap();
        set_mtime(&path, stamped);
        return read(dir.path());
    }
    panic!("no first read finished within the racy window");
}

#[test]
fn same_tick_equal_length_writes_are_never_served_stale() {
    let now: fn() -> std::time::SystemTime = std::time::SystemTime::now;
    let future: fn() -> std::time::SystemTime =
        || std::time::SystemTime::now() + std::time::Duration::from_secs(3_600);
    for (what, mtime) in [("now", now), ("future", future)] {
        let policy =
            reread_after_same_stamp_write("policy.json", [POLICY_A, POLICY_B], mtime, policy_limit);
        assert_eq!(policy, 4, "policy.json dated {what}");
        let user =
            reread_after_same_stamp_write("memory.json", [USER_A, USER_B], mtime, user_turns);
        assert_eq!(user, 4, "memory.json dated {what}");
    }
}

#[test]
fn files_older_than_the_racy_window_are_cached() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let policy = state.join("policy.json");
    let user = state.join("memory.json");
    std::fs::write(&policy, POLICY_A).unwrap();
    std::fs::write(&user, USER_A).unwrap();
    age(&policy);
    age(&user);
    let p = super::policy_at_arc(Some(policy.clone())).unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &p,
        &super::policy_at_arc(Some(policy)).unwrap()
    ));
    let u = super::read_user_arc(state, "memory").unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &u,
        &super::read_user_arc(state, "memory").unwrap()
    ));
}

/// A read slower than the racy window must not turn a racy stamp into a cacheable one.
#[test]
fn a_racy_stamp_stays_uncacheable_after_a_slow_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.json");
    std::fs::write(&path, USER_A).unwrap();
    // A stalled run can age one stamp past the window, so try again a bounded number of times.
    let stamp = (0..100)
        .map(|_| {
            set_mtime(&path, std::time::SystemTime::now());
            super::file_stamp(&path).unwrap()
        })
        .find(|stamp| !stamp.is_cacheable())
        .expect("a file dated now is racy");
    std::thread::sleep(super::RACY * 3);
    assert!(!stamp.is_cacheable());
    assert!(super::file_stamp(&path).unwrap().is_cacheable());
    assert!(super::FileStamp::missing().is_cacheable());
}

#[test]
fn policy_at_fails_closed_on_malformed_shape() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.json");

    for bad in [
        "[]",
        "null",
        "\"str\"",
        r#"{"options": []}"#,
        r#"{"options": null}"#,
        r#"{"memory.metrics": {"value": false}}"#,
    ] {
        std::fs::write(&policy_path, bad).unwrap();
        assert!(
            policy_at(Some(policy_path.clone())).is_err(),
            "expected Err for malformed policy: {bad}"
        );
    }

    for empty_ok in ["{}", r#"{"options": {}}"#] {
        std::fs::write(&policy_path, empty_ok).unwrap();
        assert!(
            policy_at(Some(policy_path.clone())).unwrap().is_empty(),
            "expected empty Ok for: {empty_ok}"
        );
    }

    std::fs::write(
        &policy_path,
        r#"{"options": {"memory.metrics": {"value": false, "reason": "managed"}}}"#,
    )
    .unwrap();
    let parsed = policy_at(Some(policy_path)).unwrap();
    assert_eq!(parsed["memory.metrics"]["value"], false);
    assert_eq!(parsed["memory.metrics"]["reason"], "managed");
}

#[test]
fn plugin_policy_exact_rule_overrides_wildcard_and_fails_closed() {
    use super::{PluginPolicyAction, plugin_policy_at};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    assert_eq!(
        plugin_policy_at(Some(path.clone()), "gpu-vulkan").unwrap(),
        None
    );
    assert!(plugin_policy_at(None, "gpu-vulkan").is_err());

    std::fs::write(
        &path,
        r#"{"options": {"memory.metrics": {"value": false}}, "plugins": {
            "*": {"action": "forbid", "reason": "managed machines prohibit side downloads"},
            "gpu-vulkan": {"action": "pre_approve", "reason": "approved GPU backend"}}}"#,
    )
    .unwrap();
    let exact = plugin_policy_at(Some(path.clone()), "gpu-vulkan")
        .unwrap()
        .unwrap();
    assert_eq!(exact.action, PluginPolicyAction::PreApprove);
    assert_eq!(exact.reason.as_deref(), Some("approved GPU backend"));
    let wild = plugin_policy_at(Some(path.clone()), "cpp-grammar")
        .unwrap()
        .unwrap();
    assert_eq!(wild.action, PluginPolicyAction::Forbid);
    // The options keep working beside a plugins section.
    assert_eq!(
        policy_at(Some(path.clone())).unwrap()["memory.metrics"]["value"],
        false
    );

    // A plugins-only policy forces no option.
    std::fs::write(&path, r#"{"plugins": {"x": {"action": "allow"}}}"#).unwrap();
    assert!(policy_at(Some(path.clone())).unwrap().is_empty());
    let allow = plugin_policy_at(Some(path.clone()), "x").unwrap().unwrap();
    assert_eq!(
        (allow.action, allow.reason),
        (PluginPolicyAction::Allow, None)
    );
    assert_eq!(plugin_policy_at(Some(path.clone()), "y").unwrap(), None);

    for bad in [
        "{not json",
        r#"{"plugins": []}"#,
        r#"{"plugins": {"x": "forbid"}}"#,
        r#"{"plugins": {"x": {}}}"#,
        r#"{"plugins": {"x": {"action": "block"}}}"#,
        r#"{"plugins": {"x": {"action": "allow", "reason": 3}}}"#,
        r#"{"options": {}, "plugins": {"*": {"action": null}}}"#,
    ] {
        std::fs::write(&path, bad).unwrap();
        assert!(plugin_policy_at(Some(path.clone()), "x").is_err(), "{bad}");
        if bad != "{not json" {
            assert!(policy_at(Some(path.clone())).is_err(), "{bad}");
        }
    }
}

#[test]
fn plugin_policy_at_validates_options_like_policy_at() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    for bad in [
        r#"{"options": [], "plugins": {"x": {"action": "allow"}}}"#,
        r#"{"options": {"memory.metrics": false}, "plugins": {"x": {"action": "allow"}}}"#,
        r#"{"options": {"memory.metrics": {"value": null}}, "plugins": {"x": {"action": "allow"}}}"#,
        r#"{"unknown": 1, "plugins": {"x": {"action": "allow"}}}"#,
    ] {
        std::fs::write(&path, bad).unwrap();
        assert!(policy_at(Some(path.clone())).is_err(), "{bad}");
        assert!(
            super::plugin_policy_at(Some(path.clone()), "x").is_err(),
            "plugin_policy_at must fail closed like policy_at: {bad}"
        );
    }
}

#[test]
fn policy_at_fails_closed_on_entry_without_value() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = dir.path().join("policy.json");

    for bad in [
        r#"{"options": {"memory.enabled": false}}"#,
        r#"{"options": {"memory.enabled": "off"}}"#,
        r#"{"options": {"memory.enabled": null}}"#,
        r#"{"options": {"memory.enabled": {"reason": "x"}}}"#,
        r#"{"options": {"memory.enabled": {"value": null}}}"#,
        r#"{"options": {"memory.metrics": {"value": false}, "memory.enabled": {}}}"#,
    ] {
        std::fs::write(&policy_path, bad).unwrap();
        let err = policy_at(Some(policy_path.clone())).unwrap_err();
        assert!(
            format!("{err:#}").contains("memory.enabled"),
            "error should name the option for: {bad}"
        );
    }

    std::fs::write(
        &policy_path,
        r#"{"options": {"memory.enabled": {"value": false, "reason": "r"}}}"#,
    )
    .unwrap();
    let opts = policy_at(Some(policy_path)).unwrap();
    assert_eq!(opts["memory.enabled"]["value"], false);
}

#[test]
fn policy_at_and_plugin_policy_at_reject_invalid_option_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");

    for (key, bad) in [
        ("memory.enabled", r#"{"value": "false"}"#),
        ("memory.enabled", r#"{"value": 0}"#),
        ("library.crawler_enabled", r#"{"value": "true"}"#),
        ("library.auto_docs", r#"{"value": 1}"#),
        ("memory.recall_limit", r#"{"value": 0}"#),
        ("memory.recall_limit", r#"{"value": 21}"#),
        ("memory.recall_limit", r#"{"value": -1}"#),
        ("memory.recall_limit", r#"{"value": 2.5}"#),
        ("memory.recall_limit", r#"{"value": "4"}"#),
        ("memory.lean_prose", r#"{"value": "verbose"}"#),
        ("memory.lean_prose", r#"{"value": true}"#),
        ("library.corpora_dir", r#"{"value": 123}"#),
    ] {
        std::fs::write(&path, format!(r#"{{"options": {{"{key}": {bad}}}}}"#)).unwrap();
        let err = policy_at(Some(path.clone())).unwrap_err();
        assert!(
            format!("{err:#}").contains(key),
            "policy_at error should mention {key} for {bad}: {err:#}"
        );
        let plugin_err = super::plugin_policy_at(Some(path.clone()), "x").unwrap_err();
        assert!(
            format!("{plugin_err:#}").contains(key),
            "plugin_policy_at error should mention {key} for {bad}: {plugin_err:#}"
        );
    }

    // Valid boundary values and uncatalogued non-null options stay accepted.
    let valid_dir = dir.path().join("corpora");
    let valid = serde_json::json!({
        "options": {
            "memory.enabled": {"value": false},
            "memory.recall_limit": {"value": 20},
            "memory.lean_prose": {"value": "ultra"},
            "library.corpora_dir": {"value": valid_dir.to_string_lossy()},
            "usage.lean_enabled": {"value": false},
        }
    });
    std::fs::write(&path, valid.to_string()).unwrap();
    let parsed = policy_at(Some(path.clone())).unwrap();
    assert_eq!(parsed["memory.enabled"]["value"], false);
    assert_eq!(parsed["memory.recall_limit"]["value"], 20);
    assert_eq!(parsed["memory.lean_prose"]["value"], "ultra");
    assert!(super::plugin_policy_at(Some(path), "x").is_ok());
}

#[test]
fn policy_bool_switch_and_product_settings_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let policy = dir.path().join("policy.json");

    // (d) Valid empty policy + missing/empty user settings -> defaults remain unchanged.
    std::fs::write(&policy, "{}").unwrap();
    assert!(super::policy_bool_switch_at(
        Some(policy.clone()),
        &state,
        "memory.enabled",
        true
    ));
    assert!(!super::policy_bool_switch_at(
        Some(policy.clone()),
        &state,
        "memory.metrics",
        false
    ));
    std::fs::write(state.join("memory.json"), "{}").unwrap();
    assert!(super::policy_bool_switch_at(
        Some(policy.clone()),
        &state,
        "memory.enabled",
        true
    ));

    // (a) Policy lock false + corrupt user settings -> false.
    std::fs::write(
        &policy,
        r#"{"options":{"memory.enabled":{"value":false},"library.crawler_enabled":{"value":false}}}"#,
    )
    .unwrap();
    std::fs::write(state.join("memory.json"), "{broken").unwrap();
    assert!(!super::policy_bool_switch_at(
        Some(policy.clone()),
        &state,
        "memory.enabled",
        true
    ));

    // (a) Policy lock false + symlinked user settings -> false.
    let real = dir.path().join("real.json");
    std::fs::write(&real, r#"{"crawler_enabled": true}"#).unwrap();
    let lib_path = state.join("library.json");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&real, &lib_path).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&real, &lib_path).is_ok();
    if linked {
        assert!(!super::policy_bool_switch_at(
            Some(policy.clone()),
            &state,
            "library.crawler_enabled",
            true
        ));
    }

    // (b) Malformed / unreadable / wrong-typed policy -> false (and product_settings surfaces policy error first).
    for bad in [
        "{not json",
        r#"{"options":{"memory.enabled":{"value":"false"}}}"#,
        r#"{"options":{"memory.enabled":{"value":0}}}"#,
    ] {
        std::fs::write(&policy, bad).unwrap();
        assert!(!super::policy_bool_switch_at(
            Some(policy.clone()),
            &state,
            "memory.enabled",
            true
        ));
        let err =
            super::product_settings_arc_at(Some(policy.clone()), &state, "memory").unwrap_err();
        assert!(
            format!("{err:#}").contains("company policy"),
            "expected policy error before user error for {bad}: {err:#}"
        );
    }
    assert!(!super::policy_bool_switch_at(
        None,
        &state,
        "memory.enabled",
        true
    ));

    // Valid empty policy + corrupt/symlinked user file -> false.
    std::fs::write(&policy, "{}").unwrap();
    assert!(!super::policy_bool_switch_at(
        Some(policy.clone()),
        &state,
        "memory.enabled",
        true
    ));
    if linked {
        assert!(!super::policy_bool_switch_at(
            Some(policy.clone()),
            &state,
            "library.crawler_enabled",
            true
        ));
    }

    // Valid empty policy + non-boolean user value -> false.
    std::fs::write(state.join("memory.json"), r#"{"enabled":"true"}"#).unwrap();
    assert!(!super::policy_bool_switch_at(
        Some(policy.clone()),
        &state,
        "memory.enabled",
        true
    ));

    // Policy lock true + corrupt user file -> true.
    std::fs::write(state.join("memory.json"), "{broken").unwrap();
    std::fs::write(&policy, r#"{"options":{"memory.enabled":{"value":true}}}"#).unwrap();
    assert!(super::policy_bool_switch_at(
        Some(policy),
        &state,
        "memory.enabled",
        true
    ));
}

#[test]
fn warm_cache_hits_return_identical_settings_and_reject_links() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let settings_path = super::settings_file(&state, "memory");
    std::fs::write(&settings_path, r#"{"metrics": true}"#).unwrap();
    age(&settings_path);

    let first = super::product_settings(&state, "memory").unwrap();
    let second = super::product_settings(&state, "memory").unwrap();
    assert_eq!(first, second);
    assert_eq!(second["metrics"], true);

    #[cfg(windows)]
    {
        let target = temp.path().join("target_state");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            super::settings_file(&target, "memory"),
            r#"{"metrics": false}"#,
        )
        .unwrap();
        let junc_state = temp.path().join("junc_state");
        let junc_str = junc_state.to_string_lossy().to_string();
        let target_str = target.to_string_lossy().to_string();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J", &junc_str, &target_str])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        assert!(super::product_settings(&junc_state, "memory").is_err());
    }

    #[cfg(unix)]
    {
        let target = temp.path().join("target_state");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            super::settings_file(&target, "memory"),
            r#"{"metrics": false}"#,
        )
        .unwrap();
        let link_state = temp.path().join("link_state");
        std::os::unix::fs::symlink(&target, &link_state).unwrap();
        assert!(super::product_settings(&link_state, "memory").is_err());
    }
}

#[test]
fn get_one_key_reads_only_that_keys_product_file() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    std::fs::write(state.join("memory.json"), r#"{"recall_limit": 9}"#).unwrap();
    // Every other product's file is unreadable.
    let others: std::collections::BTreeSet<&str> = catalogue()
        .iter()
        .filter_map(|o| o.key.split_once('.'))
        .map(|(product, _)| product)
        .filter(|product| *product != "memory")
        .collect();
    assert!(others.contains("library"));
    for product in &others {
        std::fs::write(state.join(format!("{product}.json")), "{broken").unwrap();
    }
    let one = get(state, Some("memory.recall_limit")).unwrap();
    assert_eq!(one["value"], 9);
    assert_eq!(one["source"], "user");
    // Nothing is masked: the broken files still fail their own keys and the full listing.
    assert!(get(state, Some("library.enabled")).is_err());
    assert!(get(state, None).is_err());
    assert!(get(state, Some("memory.nope")).is_err());
}

#[test]
fn get_one_key_equals_its_entry_in_the_full_listing() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    set(state, "memory.recall_limit", "9").unwrap();
    set(state, "library.embed_effort", "high").unwrap();
    let all = get(state, None).unwrap();
    let listed = all["options"].as_array().unwrap();
    assert_eq!(listed.len(), catalogue().len());
    for (o, entry) in catalogue().iter().zip(listed) {
        assert_eq!(&get(state, Some(o.key)).unwrap(), entry, "{}", o.key);
    }
}

#[test]
fn the_catalogue_is_built_once_and_spec_borrows_from_it() {
    assert!(std::ptr::eq(catalogue().as_ptr(), catalogue().as_ptr()));
    assert!(std::ptr::eq(
        spec("memory.enabled").unwrap(),
        &catalogue()[0]
    ));
    assert!(spec("memory.nope").is_none());
}

#[test]
fn effective_prefers_policy_value_and_reports_locked_and_reason() {
    let spec = spec("memory.recall_limit").unwrap();
    let mut user = serde_json::Map::new();
    user.insert("recall_limit".into(), serde_json::json!(9));

    let mut with_reason = serde_json::Map::new();
    with_reason.insert(
        "memory.recall_limit".into(),
        serde_json::json!({ "value": 4, "reason": "company baseline" }),
    );
    let forced = super::effective(spec, &with_reason, &user);
    assert_eq!(forced["value"], 4);
    assert_eq!(forced["source"], "policy");
    assert_eq!(forced["locked"], true);
    assert_eq!(forced["reason"], "company baseline");

    let mut without_reason = serde_json::Map::new();
    without_reason.insert(
        "memory.recall_limit".into(),
        serde_json::json!({ "value": 5 }),
    );
    let forced_plain = super::effective(spec, &without_reason, &user);
    assert_eq!(forced_plain["value"], 5);
    assert_eq!(forced_plain["source"], "policy");
    assert_eq!(forced_plain["locked"], true);
    assert!(forced_plain["reason"].is_null());
}

#[test]
fn config_validation_lean_choices_corpora_and_policy_locks() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();

    let all = get(&state, None).unwrap();
    let find_opt = |k: &str| {
        all["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["key"] == k)
            .unwrap()
            .clone()
    };
    let lean_rules = find_opt("memory.lean_rules");
    assert_eq!(lean_rules["value"], false);
    assert_eq!(lean_rules["default"], false);
    let lean_prose = find_opt("memory.lean_prose");
    assert_eq!(lean_prose["value"], "lite");
    assert_eq!(
        lean_prose["choices"],
        serde_json::json!(["off", "lite", "full", "ultra"])
    );
    let prose_lint = find_opt("memory.prose_lint");
    assert_eq!(prose_lint["value"], false);
    assert_eq!(prose_lint["default"], false);
    let prose_lint_against = find_opt("memory.prose_lint_against");
    assert_eq!(prose_lint_against["value"], false);
    assert_eq!(prose_lint_against["default"], false);

    let traversal = format!("{}/../escape", dir.path().display());
    for (k, v) in [
        ("memory.recall_limit", "99"),
        ("memory.enabled", "maybe"),
        ("memory.nope", "1"),
        ("memory.lean_prose", "verbose"),
        ("memory.prose_lint", "maybe"),
        ("memory.prose_lint_against", "yes"),
        ("library.corpora_dir", "relative/dir"),
        ("library.corpora_dir", traversal.as_str()),
    ] {
        assert!(set(&state, k, v).is_err(), "{k}={v}");
    }
    assert!(!state.join("memory.json").exists());

    assert_eq!(
        set(&state, "memory.lean_rules", "true").unwrap()["value"],
        true
    );
    assert_eq!(
        set(&state, "memory.prose_lint", "true").unwrap()["value"],
        true
    );
    assert_eq!(
        set(&state, "memory.prose_lint_against", "true").unwrap()["value"],
        true
    );
    assert_eq!(
        get(&state, Some("memory.prose_lint")).unwrap()["value"],
        true
    );
    assert_eq!(
        set(&state, "memory.prose_lint", "false").unwrap()["value"],
        false
    );
    for level in ["off", "lite", "full", "ultra"] {
        assert_eq!(
            set(&state, "memory.lean_prose", level).unwrap()["value"],
            level
        );
    }
    let custom = dir.path().join("custom-corpora");
    let set_custom = set(&state, "library.corpora_dir", custom.to_str().unwrap()).unwrap();
    assert_eq!(set_custom["value"], custom.to_str().unwrap());
    assert_eq!(
        get(&state, Some("library.corpora_dir")).unwrap()["value"],
        custom.to_str().unwrap()
    );
    assert_eq!(set(&state, "library.corpora_dir", "").unwrap()["value"], "");

    let policy_dir = dir.path().join("policy-corpora");
    let mut policy = serde_json::Map::new();
    policy.insert(
        "memory.lean_prose".into(),
        serde_json::json!({"value": "lite", "reason": "readable prose in team sessions"}),
    );
    policy.insert(
        "library.corpora_dir".into(),
        serde_json::json!({
            "value": policy_dir.to_str().unwrap(),
            "reason": "managed laptops store corpora in the company directory"
        }),
    );
    let user = serde_json::Map::new();
    let locked_prose = super::effective(spec("memory.lean_prose").unwrap(), &policy, &user);
    assert_eq!(locked_prose["value"], "lite");
    assert_eq!(locked_prose["locked"], true);
    assert!(
        locked_prose["reason"]
            .as_str()
            .unwrap()
            .contains("readable prose")
    );
    let locked_dir = super::effective(spec("library.corpora_dir").unwrap(), &policy, &user);
    assert_eq!(locked_dir["value"], policy_dir.to_str().unwrap());
    assert_eq!(locked_dir["locked"], true);
    assert!(
        locked_dir["reason"]
            .as_str()
            .unwrap()
            .contains("company directory")
    );
}
