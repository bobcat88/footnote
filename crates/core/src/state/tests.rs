use super::*;

#[cfg(windows)]
mod windows_acl_tests {
    use super::*;
    use crate::state::win_acl::open_handle_no_follow;

    /// The state directory and the secrets in it must be readable by the current
    /// user and SYSTEM only, whatever the parent directory's ACL grants.
    #[test]
    fn state_files_are_private_to_the_current_user() {
        let parent = std::env::temp_dir().join(format!("footnote-acl-{}", std::process::id()));
        let dir = parent.join("state");
        std::fs::create_dir_all(&parent).unwrap();
        ensure_private_dir(&dir).unwrap();
        let secret = dir.join("daemon.token");
        assert!(write_private(&secret, b"s".repeat(64).as_slice()).unwrap());
        let listing = std::process::Command::new("icacls")
            .arg(&secret)
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&listing.stdout).to_string();
        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        let listing = listing.to_lowercase();
        // Only the current user and SYSTEM may appear; no inherited group survives.
        assert!(
            listing.contains(&format!("\\{user}:")),
            "user missing: {listing}"
        );
        assert!(listing.contains("system:"), "SYSTEM missing: {listing}");
        // An elevated administrator (the CI runner) can take ownership of any file anyway, and Windows Server lists the
        // Administrators group on what it creates; for a normal user, administrators must not appear either.
        let elevated = std::process::Command::new("net")
            .arg("session")
            .output()
            .is_ok_and(|o| o.status.success());
        let mut broad = vec!["codexsandbox", "everyone", "users:", "authenticated"];
        if !elevated {
            broad.push("administrators");
        }
        for broad in broad {
            assert!(
                !listing.contains(broad),
                "{broad} can reach the secret: {listing}"
            );
        }
        std::fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn an_existing_folder_with_inherited_access_is_made_private() {
        let parent =
            std::env::temp_dir().join(format!("footnote-fix-parent-{}", std::process::id()));
        let dir = parent.join("child");
        std::fs::create_dir_all(&parent).unwrap();
        // Guarantee an inheritable ACE on the parent regardless of the runner's %TEMP% ACL.
        let grant = std::process::Command::new("icacls")
            .arg(&parent)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(grant.status.success(), "{grant:?}");
        std::fs::create_dir_all(&dir).unwrap(); // made outside Footnote: inherits the parent's access list
        let acl = |d: &Path| {
            let o = std::process::Command::new("icacls")
                .arg(d)
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).to_string()
        };
        assert!(acl(&dir).contains("(I)"), "{}", acl(&dir));
        fix_private_dir(&dir).unwrap();
        assert!(!acl(&dir).contains("(I)"), "{}", acl(&dir));
        assert!(!dir_needs_acl_restriction(&dir).unwrap());
        fix_private_dir(&dir).unwrap();
        std::fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn make_file_private_strips_inherited_aces_and_restricts_to_user_and_system() {
        let t = tempfile::tempdir().unwrap();
        let parent = t.path().join("loose-parent");
        std::fs::create_dir_all(&parent).unwrap();
        let grant = std::process::Command::new("icacls")
            .arg(&parent)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(grant.status.success(), "{grant:?}");
        let secret = parent.join("signing.key");
        std::fs::write(&secret, b"secret-key-material").unwrap();

        let acl = |p: &Path| {
            let o = std::process::Command::new("icacls")
                .arg(p)
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).to_lowercase()
        };
        let before = acl(&secret);
        assert!(before.contains("(i)"), "expected inherited ACEs: {before}");
        assert!(
            before.contains("everyone"),
            "expected Everyone ACE: {before}"
        );

        make_file_private(&secret).unwrap();
        let after = acl(&secret);
        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        assert!(!after.contains("(i)"), "inherited ACE survived: {after}");
        assert!(!after.contains("everyone"), "Everyone survived: {after}");
        assert!(
            after.contains(&format!("\\{user}:")),
            "user missing: {after}"
        );
        assert!(after.contains("system:"), "SYSTEM missing: {after}");
    }

    #[test]
    fn create_private_file_new_sets_owner_only_acl_and_rejects_existing_or_links() {
        let t = tempfile::tempdir().unwrap();
        let parent = t.path().join("loose-parent");
        std::fs::create_dir_all(&parent).unwrap();
        let grant = std::process::Command::new("icacls")
            .arg(&parent)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(grant.status.success(), "{grant:?}");

        let secret = parent.join("atomic.key");
        let file = create_private_file_new(&secret).unwrap();
        drop(file);
        assert!(
            !dir_needs_acl_restriction(&secret).unwrap(),
            "expected atomic owner-only DACL without inherited ACEs"
        );

        let existing = create_private_file_new(&secret).unwrap_err();
        assert_eq!(
            existing
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::AlreadyExists)
        );

        let target = t.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = t.path().join("link");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
        assert!(create_private_file_new(&link.join("bad.key")).is_err());
    }

    #[test]
    fn ensure_private_dir_creates_nested_missing_ancestors_privately() {
        let t = tempfile::tempdir().unwrap();
        let nested = t.path().join("a").join("b").join("state");
        ensure_private_dir(&nested).unwrap();
        assert!(nested.is_dir());
        // Already-existing private directory fast-path succeeds.
        ensure_private_dir(&nested).unwrap();

        let out = std::process::Command::new("icacls")
            .arg(&nested)
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&out.stdout).to_lowercase();
        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        assert!(!listing.contains("(i)"), "inherited ACE present: {listing}");
        assert!(
            listing.contains(&format!("\\{user}:")),
            "user missing: {listing}"
        );
        assert!(listing.contains("system:"), "SYSTEM missing: {listing}");
    }

    #[test]
    fn creating_the_same_secret_twice_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("footnote-once-{}", std::process::id()));
        ensure_private_dir(&dir).unwrap();
        let path = dir.join("k");
        assert!(write_private(&path, b"first").unwrap());
        assert!(!write_private(&path, b"second").unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn icacls(path: &Path, args: &[&str]) {
        let out = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .output();
        assert!(
            out.as_ref().is_ok_and(|o| o.status.success()),
            "icacls {args:?}: {out:?}"
        );
    }

    #[test]
    fn dir_needs_acl_restriction_flags_non_inheriting_dir_aces() {
        let t = tempfile::tempdir().unwrap();
        let user = std::env::var("USERNAME").unwrap();

        // Directory entries that do not pass on to children (no OI/CI) leave new files unprotected.
        let flat = t.path().join("flat");
        ensure_private_dir(&flat).unwrap();
        icacls(&flat, &["/grant:r", &format!("{user}:F")]);
        assert!(
            dir_needs_acl_restriction(&flat).unwrap(),
            "directory ACE without OBJECT_INHERIT|CONTAINER_INHERIT must need repair"
        );
        fix_private_dir(&flat).unwrap();
        assert!(!dir_needs_acl_restriction(&flat).unwrap());
    }

    #[test]
    fn open_handle_no_follow_reports_kind_and_rejects_reparse_point() {
        use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;

        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("dir");
        std::fs::create_dir_all(&dir).unwrap();
        let file = t.path().join("file.txt");
        std::fs::write(&file, b"hello").unwrap();

        let (_dir_handle, is_dir) = open_handle_no_follow(&dir, None, READ_CONTROL).unwrap();
        assert!(is_dir);
        let (_file_handle, is_file_dir) = open_handle_no_follow(&file, None, READ_CONTROL).unwrap();
        assert!(!is_file_dir);

        assert!(open_handle_no_follow(&dir, Some(false), READ_CONTROL).is_err());
        assert!(open_handle_no_follow(&file, Some(true), READ_CONTROL).is_err());

        let link = t.path().join("link");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&dir)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
        let err = match open_handle_no_follow(&link, None, READ_CONTROL) {
            Ok(_) => panic!("expected junction to be rejected"),
            Err(e) => e,
        };
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "unexpected error: {err:#}"
        );
    }
}

#[cfg(unix)]
mod unix_tests {
    #[test]
    fn an_existing_loose_folder_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        std::fs::set_permissions(t.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        super::fix_private_dir(t.path()).unwrap();
        let mode = std::fs::metadata(t.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn create_private_dir_unix_tightens_existing_loose_dir_and_rejects_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let loose = t.path().join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        super::create_private_dir_unix(&loose).unwrap();
        let mode = std::fs::metadata(&loose).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        let link = t.path().join("link");
        std::os::unix::fs::symlink(&loose, &link).unwrap();
        assert!(super::create_private_dir_unix(&link).is_err());

        let file = t.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(super::create_private_dir_unix(&file).is_err());
    }

    #[test]
    fn make_file_private_tightens_regular_file_and_rejects_links_and_fifo() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("secret.key");
        std::fs::write(&file, b"secret").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        super::make_file_private(&file).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let link = t.path().join("link.key");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(super::make_file_private(&link).is_err());

        let fifo = t.path().join("pipe");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path inside our tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o644) }, 0);
        assert!(super::make_file_private(&fifo).is_err());
    }
}

mod append_tests {
    #[test]
    fn lines_from_writers_at_the_same_moment_never_interleave() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("log.jsonl");
        let workers: Vec<_> = (0..16)
            .map(|w| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..200 {
                        let line = serde_json::json!({"worker": w, "i": i, "pad": "x".repeat(200)})
                            .to_string();
                        super::append_line(&path, &line).unwrap(); // a fresh handle each time, like separate processes
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 16 * 200);
        assert!(
            text.lines()
                .all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok())
        );
    }

    #[test]
    fn capped_log_rotates_to_old_past_the_cap() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("usage").join("lean.jsonl");
        let old = t.path().join("usage").join("lean.jsonl.old");
        let line = "x".repeat(10);
        // 11 bytes per line: two lines (22 bytes) stay under a 25-byte cap, and the folder is created on demand.
        super::append_line_capped(&path, &line, 25).unwrap();
        super::append_line_capped(&path, &line, 25).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
        assert!(!old.exists());
        // The third line lands at 33 bytes, past the cap; the fourth rotates those three lines to `.old`.
        super::append_line_capped(&path, &line, 25).unwrap();
        super::append_line_capped(&path, "new", 25).unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap().lines().count(), 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
    }

    #[cfg(unix)]
    #[test]
    fn capped_log_refuses_links() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("target.jsonl");
        std::fs::write(&target, "").unwrap();
        let link = t.path().join("lean.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(super::append_line_capped(&link, "row", super::LOG_CAP).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
        // A link planted at the `.old` name blocks the rotation instead of being followed.
        let real = t.path().join("real.jsonl");
        std::fs::write(&real, "x".repeat(40)).unwrap();
        std::os::unix::fs::symlink(&target, t.path().join("real.jsonl.old")).unwrap();
        assert!(super::append_line_capped(&real, "row", 10).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
    }

    #[cfg(windows)]
    #[test]
    fn capped_log_refuses_links() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let junction = t.path().join("junction");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed");
        assert!(
            super::append_line_capped(&junction.join("lean.jsonl"), "row", super::LOG_CAP).is_err()
        );
        assert!(!target.join("lean.jsonl").exists());
    }

    #[test]
    fn append_line_capped_concurrent_rotation_preserves_history_and_private_dir() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("usage");
        let path = dir.join("lean.jsonl");
        let old = dir.join("lean.jsonl.old");
        let workers: Vec<_> = (0..8)
            .map(|w| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..25 {
                        let line = format!(r#"{{"w":{w},"i":{i},"pad":"{}"}}"#, "x".repeat(60));
                        super::append_line_capped(&path, &line, 512).unwrap();
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        assert!(path.exists());
        assert!(old.exists(), "expected rotation to create .old");
        let old_lines = std::fs::read_to_string(&old).unwrap();
        assert!(
            old_lines.lines().count() >= 4,
            "concurrent rotation overwrote .old with too few lines: {}",
            old_lines.lines().count()
        );
        #[cfg(windows)]
        assert!(
            !super::dir_needs_acl_restriction(&dir).unwrap(),
            "parent dir created by append_line_capped should have private ACL"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }
}

mod write_private_tests {
    use super::*;

    #[test]
    fn write_private_concurrent_writers_never_collide_or_leak_temp_files() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path().join("state");
        ensure_private_dir(&state).unwrap();
        let shared_target = state.join("daemon.token");
        let workers: Vec<_> = (0..12)
            .map(|i| {
                let shared_target = shared_target.clone();
                let per_thread = state.join(format!("key-{i}.secret"));
                std::thread::spawn(move || {
                    let payload = format!("secret-{i:02}-{}", "x".repeat(32));
                    write_private(&shared_target, payload.as_bytes()).unwrap();
                    assert!(write_private(&per_thread, payload.as_bytes()).unwrap());
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        let shared = std::fs::read_to_string(&shared_target).unwrap();
        assert!(shared.starts_with("secret-"), "{shared}");
        let entries: Vec<_> = std::fs::read_dir(&state)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !entries.iter().any(|n| n.contains(".tmp")),
            "leftover temp files: {entries:?}"
        );
    }

    #[test]
    fn write_private_rejects_links_and_cleans_up_temp_on_hard_link_error() {
        let t = tempfile::tempdir().unwrap();
        let real_dir = t.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let link_dir = t.path().join("linked");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link_dir)
                    .arg(&real_dir)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok()
            }
        };
        assert!(linked, "creating directory link failed");
        assert!(write_private(&link_dir.join("daemon.token"), b"abc").is_err());
        assert!(!real_dir.join("daemon.token").exists());

        // When `hard_link` fails (`AlreadyExists`), the temp file is still cleaned up.
        let existing = real_dir.join("existing.secret");
        assert!(write_private(&existing, b"first").unwrap());
        assert!(!write_private(&existing, b"second").unwrap());
        assert_eq!(std::fs::read(&existing).unwrap(), b"first");
        let leftovers: Vec<_> = std::fs::read_dir(&real_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec!["existing.secret".to_string()]);
    }

    #[test]
    fn token_file_is_read_bounded_and_only_as_a_regular_file() {
        let t = tempfile::tempdir().unwrap();
        let ok = t.path().join("ok.token");
        std::fs::write(&ok, "a".repeat(64)).unwrap();
        assert_eq!(read_token_file(&ok).unwrap(), "a".repeat(64));

        let big = t.path().join("big.token");
        std::fs::write(&big, "a".repeat(MAX_TOKEN_BYTES as usize + 1)).unwrap();
        let err = read_token_file(&big).unwrap_err();
        assert!(format!("{err:#}").contains("larger than"), "{err:#}");

        let dir = t.path().join("dir.token");
        std::fs::create_dir(&dir).unwrap();
        assert!(read_token_file(&dir).is_err());

        let real = t.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("x.token"), "a".repeat(64)).unwrap();
        let link = t.path().join("link");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real, &link).is_ok();
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .is_ok_and(|o| o.status.success());
        if linked {
            let err = read_token_file(&link.join("x.token")).unwrap_err();
            assert!(
                format!("{err:#}").contains("symlinks/reparse points"),
                "{err:#}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_private_lazy_tightens_an_existing_loose_file_by_handle() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("k");
        std::fs::write(&path, b"x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!write_private(&path, b"y").unwrap());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn write_private_fast_path_skips_generator_and_still_rejects_links() {
        let t = tempfile::tempdir().unwrap();
        let real_dir = t.path().join("real");
        ensure_private_dir(&real_dir).unwrap();
        let existing = real_dir.join("daemon.token");
        assert!(write_private(&existing, b"first").unwrap());

        // Existing regular file returns Ok(false) without invoking the payload generator or leaving temp files.
        let created = write_private_lazy(&existing, || {
            panic!("payload generator must not run when file already exists")
        })
        .unwrap();
        assert!(!created);
        assert!(!write_private(&existing, b"second").unwrap());
        assert_eq!(std::fs::read(&existing).unwrap(), b"first");
        let entries: Vec<_> = std::fs::read_dir(&real_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["daemon.token".to_string()]);

        // Symlinks/junctions to an already-existing regular file must still be rejected before the fast path.
        let link_dir = t.path().join("linked");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link_dir)
                    .arg(&real_dir)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok()
            }
        };
        assert!(linked, "creating directory link failed");
        assert!(write_private(&link_dir.join("daemon.token"), b"third").is_err());
        assert_eq!(std::fs::read(&existing).unwrap(), b"first");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
            let created = write_private_lazy(&existing, || {
                panic!("payload generator must not run on unix chmod fast path")
            })
            .unwrap();
            assert!(!created);
            let mode = std::fs::metadata(&existing).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn ensure_private_dir_secures_all_missing_ancestors() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a");
        let b = a.join("b");
        let leaf = b.join("state");
        ensure_private_dir(&leaf).unwrap();

        for dir in [&a, &b, &leaf] {
            assert!(dir.is_dir(), "{} should exist", dir.display());
            #[cfg(windows)]
            assert!(
                !dir_needs_acl_restriction(dir).unwrap(),
                "{} should have private owner-only ACL",
                dir.display()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(dir).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700, "{} should be 0700", dir.display());
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn write_private_secures_and_tightens_inside_loose_parent_dir() {
        let t = tempfile::tempdir().unwrap();
        let loose_dir = t.path().join("loose");
        std::fs::create_dir_all(&loose_dir).unwrap();
        let grant = std::process::Command::new("icacls")
            .arg(&loose_dir)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(
            grant.status.success(),
            "icacls grant failed: {}",
            String::from_utf8_lossy(&grant.stderr)
        );

        let secret = loose_dir.join("daemon.token");
        assert!(write_private(&secret, b"tok1").unwrap());
        assert!(
            !dir_needs_acl_restriction(&secret).unwrap(),
            "newly created secret file must have owner-only ACL even in loose parent"
        );

        // Pre-existing loose file is tightened by write_private_lazy fast path.
        let pre_existing = loose_dir.join("audit.key");
        std::fs::write(&pre_existing, b"key1").unwrap();
        assert!(
            dir_needs_acl_restriction(&pre_existing).unwrap(),
            "pre-existing file in loose parent should initially need restriction"
        );
        let created = write_private_lazy(&pre_existing, || {
            panic!("payload generator must not run when file already exists")
        })
        .unwrap();
        assert!(!created);
        assert!(
            !dir_needs_acl_restriction(&pre_existing).unwrap(),
            "pre-existing loose secret file must be tightened"
        );
    }

    #[test]
    fn fix_private_dir_rejects_links() {
        let t = tempfile::tempdir().unwrap();
        let real_dir = t.path().join("real");
        ensure_private_dir(&real_dir).unwrap();
        let link_dir = t.path().join("link");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link_dir)
                    .arg(&real_dir)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok()
            }
        };
        assert!(linked, "creating directory link failed");
        assert!(fix_private_dir(&link_dir).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn fix_private_dir_tightens_protected_dacl_with_explicit_non_owner_ace() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("protected_loose");
        ensure_private_dir(&dir).unwrap();
        assert!(!dir_needs_acl_restriction(&dir).unwrap());

        let inh = std::process::Command::new("icacls")
            .arg(&dir)
            .arg("/inheritance:d")
            .output()
            .unwrap();
        assert!(inh.status.success());
        let grant = std::process::Command::new("icacls")
            .arg(&dir)
            .args(["/grant", "*S-1-1-0:R"])
            .output()
            .unwrap();
        assert!(grant.status.success());

        assert!(
            dir_needs_acl_restriction(&dir).unwrap(),
            "protected DACL with explicit Everyone ACE must be detected"
        );
        fix_private_dir(&dir).unwrap();
        assert!(
            !dir_needs_acl_restriction(&dir).unwrap(),
            "fix_private_dir must remove explicit Everyone ACE"
        );
    }

    #[test]
    fn state_dir_ignores_empty_footnote_state_dir() {
        let got = state_dir_with(|k| match k {
            "FOOTNOTE_STATE_DIR" => Some(std::ffi::OsString::from("")),
            "LOCALAPPDATA" => Some(std::ffi::OsString::from("/local")),
            "XDG_STATE_HOME" => Some(std::ffi::OsString::from("/xdg")),
            _ => None,
        })
        .unwrap();
        let expected = if cfg!(windows) {
            PathBuf::from("/local").join("footnote")
        } else {
            PathBuf::from("/xdg").join("footnote")
        };
        assert_eq!(got, expected);
    }

    #[test]
    fn state_dir_preserves_nonempty_explicit_override() {
        let got = state_dir_with(|k| match k {
            "FOOTNOTE_STATE_DIR" => Some(std::ffi::OsString::from("/explicit")),
            "LOCALAPPDATA" | "XDG_STATE_HOME" => Some(std::ffi::OsString::from("/fallback")),
            _ => None,
        })
        .unwrap();
        assert_eq!(got, PathBuf::from("/explicit"));
    }

    #[test]
    fn state_dir_ignores_empty_platform_env_vars() {
        let err = state_dir_with(|k| match k {
            "FOOTNOTE_STATE_DIR" | "LOCALAPPDATA" | "XDG_STATE_HOME" | "HOME" => {
                Some(std::ffi::OsString::from(""))
            }
            _ => None,
        });
        assert!(err.is_err());

        if !cfg!(windows) {
            let got = state_dir_with(|k| match k {
                "XDG_STATE_HOME" => Some(std::ffi::OsString::from("")),
                "HOME" => Some(std::ffi::OsString::from("/home/user")),
                _ => None,
            })
            .unwrap();
            assert_eq!(got, PathBuf::from("/home/user/.local/state/footnote"));
        }
    }

    #[test]
    fn append_line_refuses_links() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("target");
        std::fs::create_dir_all(&target_dir).unwrap();
        let link_dir = dir.path().join("link");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &link_dir.to_string_lossy(),
                    &target_dir.to_string_lossy(),
                ])
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target_dir, &link_dir).unwrap();
        }
        let err = append_line(&link_dir.join("log.jsonl"), "hello").unwrap_err();
        assert!(
            err.to_string().contains("link") || err.to_string().contains("junction"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn load_or_create_key_accepts_raw_32_byte_non_utf8_key() {
        let t = tempfile::tempdir().unwrap();
        let key_file = t.path().join("audit.key");
        let raw_key = [0xff_u8; 32];
        std::fs::write(&key_file, raw_key).unwrap();
        let loaded = load_or_create_key_at(&key_file).unwrap();
        assert_eq!(loaded, key_file);
        assert_eq!(std::fs::read(&key_file).unwrap(), raw_key);
    }

    #[cfg(windows)]
    #[test]
    fn windows_sharing_and_lock_errors_are_retried() {
        assert!(is_windows_sharing_or_lock_error(
            &std::io::Error::from_raw_os_error(32)
        ));
        assert!(is_windows_sharing_or_lock_error(
            &std::io::Error::from_raw_os_error(33)
        ));
        assert!(is_windows_sharing_or_lock_error(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied"
        )));
    }

    #[test]
    fn make_file_private_and_ensure_private_dir_reject_links_and_parent_dir() {
        let t = tempfile::tempdir().unwrap();
        let real_dir = t.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let secret = real_dir.join("secret.key");
        std::fs::write(&secret, b"secret").unwrap();

        assert!(
            ensure_private_dir(&real_dir.join("sub").join("..").join("state")).is_err(),
            "ensure_private_dir must reject ParentDir"
        );
        assert!(
            make_file_private(&real_dir.join("sub").join("..").join("secret.key")).is_err(),
            "make_file_private must reject ParentDir"
        );

        let link_dir = t.path().join("link");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link_dir)
                    .arg(&real_dir)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok()
            }
        };
        assert!(linked, "creating directory link failed");
        assert!(
            ensure_private_dir(&link_dir).is_err(),
            "ensure_private_dir must reject existing link"
        );
        assert!(
            make_file_private(&link_dir.join("secret.key")).is_err(),
            "make_file_private must reject path through link"
        );
    }

    #[test]
    fn override_dirs_fallback_precedence_and_sibling_gpu() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let rt = tmp.path().join("shared-runtime");
        let plugins_named = tmp.path().join("other").join("plugins");
        let plugins_custom = tmp.path().join("custom-plugins");
        let models = tmp.path().join("shared-models");

        // Unset or empty falls back cleanly to <state>/*.
        let empty_env = |k: &str| match k {
            ENV_RUNTIME_DIR | ENV_PLUGINS_DIR | ENV_MODELS_DIR => Some(std::ffi::OsString::new()),
            _ => None,
        };
        assert_eq!(runtime_dir_with(empty_env), None);
        assert_eq!(plugins_dir_with(&state, empty_env), state.join("plugins"));
        assert_eq!(gpu_dir_with(&state, empty_env), state.join("gpu"));
        assert_eq!(models_dir_with(&state, empty_env), state.join("models"));
        assert!(active_plugins_override_vars_with(empty_env).is_empty());

        // FOOTNOTE_RUNTIME_DIR covers both plugins/ and gpu/.
        let rt_env = |k: &str| match k {
            ENV_RUNTIME_DIR => Some(rt.as_os_str().to_os_string()),
            _ => None,
        };
        assert_eq!(runtime_dir_with(rt_env), Some(rt.clone()));
        assert_eq!(plugins_dir_with(&state, rt_env), rt.join("plugins"));
        assert_eq!(gpu_dir_with(&state, rt_env), rt.join("gpu"));
        assert_eq!(models_dir_with(&state, rt_env), state.join("models"));
        assert_eq!(
            active_plugins_override_vars_with(rt_env),
            vec![ENV_RUNTIME_DIR]
        );

        // FOOTNOTE_PLUGINS_DIR takes precedence over FOOTNOTE_RUNTIME_DIR/plugins, while gpu stays on FOOTNOTE_RUNTIME_DIR/gpu.
        let both_env = |k: &str| match k {
            ENV_RUNTIME_DIR => Some(rt.as_os_str().to_os_string()),
            ENV_PLUGINS_DIR => Some(plugins_named.as_os_str().to_os_string()),
            ENV_MODELS_DIR => Some(models.as_os_str().to_os_string()),
            _ => None,
        };
        assert_eq!(plugins_dir_with(&state, both_env), plugins_named);
        assert_eq!(gpu_dir_with(&state, both_env), rt.join("gpu"));
        assert_eq!(models_dir_with(&state, both_env), models);
        assert_eq!(
            active_plugins_override_vars_with(both_env),
            vec![ENV_PLUGINS_DIR, ENV_RUNTIME_DIR]
        );

        // When FOOTNOTE_RUNTIME_DIR is unset and FOOTNOTE_PLUGINS_DIR ends in `plugins`, gpu resolves sibling `../gpu`.
        let plugins_only_named = |k: &str| match k {
            ENV_PLUGINS_DIR => Some(plugins_named.as_os_str().to_os_string()),
            _ => None,
        };
        assert_eq!(plugins_dir_with(&state, plugins_only_named), plugins_named);
        assert_eq!(
            gpu_dir_with(&state, plugins_only_named),
            tmp.path().join("other").join("gpu")
        );

        // When FOOTNOTE_PLUGINS_DIR has another folder name, gpu stays on <state>/gpu.
        let plugins_only_custom = |k: &str| match k {
            ENV_PLUGINS_DIR => Some(plugins_custom.as_os_str().to_os_string()),
            _ => None,
        };
        assert_eq!(
            plugins_dir_with(&state, plugins_only_custom),
            plugins_custom
        );
        assert_eq!(gpu_dir_with(&state, plugins_only_custom), state.join("gpu"));
    }

    #[test]
    fn override_dirs_ignore_relative_parent_traversal_and_unc_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let valid_rt = tmp.path().join("valid-runtime");

        let invalid_values = [
            "relative/plugins",
            "./plugins",
            "../plugins",
            r"\\server\share\plugins",
            "//server/share/plugins",
            r"\\?\UNC\server\share\plugins",
            r"\\.\C:\plugins",
            r"\??\C:\plugins",
            "bad\0path",
        ];
        for bad in invalid_values {
            let env = |k: &str| match k {
                ENV_RUNTIME_DIR | ENV_PLUGINS_DIR | ENV_MODELS_DIR => {
                    Some(std::ffi::OsString::from(bad))
                }
                _ => None,
            };
            assert_eq!(
                runtime_dir_with(env),
                None,
                "invalid runtime override must be ignored: {bad:?}"
            );
            assert_eq!(
                plugins_dir_with(&state, env),
                state.join("plugins"),
                "invalid plugins override must fall back: {bad:?}"
            );
            assert_eq!(
                gpu_dir_with(&state, env),
                state.join("gpu"),
                "invalid gpu override must fall back: {bad:?}"
            );
            assert_eq!(
                models_dir_with(&state, env),
                state.join("models"),
                "invalid models override must fall back: {bad:?}"
            );
            assert!(active_plugins_override_vars_with(env).is_empty());
        }

        // Absolute path containing `..` is also rejected.
        let with_parent = tmp.path().join("a").join("..").join("plugins");
        let parent_env = |k: &str| match k {
            ENV_PLUGINS_DIR => Some(with_parent.as_os_str().to_os_string()),
            ENV_RUNTIME_DIR => Some(valid_rt.as_os_str().to_os_string()),
            _ => None,
        };
        assert_eq!(
            plugins_dir_with(&state, parent_env),
            valid_rt.join("plugins"),
            "invalid FOOTNOTE_PLUGINS_DIR should be ignored so valid FOOTNOTE_RUNTIME_DIR still applies"
        );
    }

    #[test]
    fn gpu_sibling_override_refuses_linked_plugins_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let real_plugins = tmp.path().join("real-plugins");
        let link_root = tmp.path().join("link-root");
        std::fs::create_dir_all(&real_plugins).unwrap();
        std::fs::create_dir_all(&link_root).unwrap();
        std::fs::create_dir_all(link_root.join("gpu")).unwrap();
        let link_plugins = link_root.join("plugins");
        #[cfg(windows)]
        {
            let ok = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_plugins)
                .arg(&real_plugins)
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_plugins, &link_plugins).unwrap();
        }
        let env = |k: &str| match k {
            ENV_PLUGINS_DIR => Some(link_plugins.as_os_str().to_os_string()),
            _ => None,
        };
        assert_eq!(
            gpu_dir_with(&state, env),
            state.join("gpu"),
            "sibling ../gpu must not resolve from a linked FOOTNOTE_PLUGINS_DIR"
        );
    }

    #[test]
    fn retention_days_default_to_sixty_and_clamp_to_the_range() {
        for (value, days) in [
            (None, 60),
            (Some("45"), 45),
            (Some(" 52 "), 52),
            (Some("60"), 60),
            (Some("10"), 45),
            (Some("365"), 60),
            (Some("soon"), 60),
        ] {
            assert_eq!(super::retention_days_from(value), days, "{value:?}");
        }
    }

    #[test]
    fn prune_rotated_log_drops_rows_past_retention() {
        use super::DAY_MS;
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("metrics.jsonl");
        let old = t.path().join("metrics.jsonl.old");
        let now = 1_000 * DAY_MS;
        let row = |age: u64| format!("{{\"t\":{}}}\n", now - age);
        let prune = || super::prune_rotated_log(&log, now, 60 * DAY_MS).unwrap();
        prune();
        assert!(!old.exists());

        // Within a day of slack the file is left alone, so it is not rewritten on every start.
        let slack = row(61 * DAY_MS) + &row(DAY_MS);
        std::fs::write(&old, &slack).unwrap();
        prune();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), slack);

        let kept = row(60 * DAY_MS) + &row(59 * DAY_MS);
        std::fs::write(&old, row(61 * DAY_MS + 1) + &row(60 * DAY_MS + 1) + &kept).unwrap();
        std::fs::write(&log, row(90 * DAY_MS)).unwrap();
        prune();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), kept);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), row(90 * DAY_MS));

        std::fs::write(&old, row(90 * DAY_MS) + &row(80 * DAY_MS)).unwrap();
        prune();
        assert!(!old.exists(), "a fully expired archive is removed");
    }

    #[test]
    fn prune_rotated_log_rejects_linked_old_and_handles_overlong_first_line() {
        use super::DAY_MS;
        let t = tempfile::tempdir().unwrap();
        let log = t.path().join("metrics.jsonl");
        let old = t.path().join("metrics.jsonl.old");
        let now = 1_000 * DAY_MS;

        // Overlong first line followed by a fresh row: drops the overlong line and keeps the fresh row.
        let overlong = "x".repeat(super::MAX_PRUNE_ROW_BYTES + 128) + "\n";
        let fresh = format!("{{\"t\":{}}}\n", now - DAY_MS);
        std::fs::write(&old, format!("{overlong}{fresh}")).unwrap();
        super::prune_rotated_log(&log, now, 60 * DAY_MS).unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), fresh);

        // File with only an overlong line is removed.
        std::fs::write(&old, &overlong).unwrap();
        super::prune_rotated_log(&log, now, 60 * DAY_MS).unwrap();
        assert!(
            !old.exists(),
            "archive with only an overlong row is removed"
        );

        // Linked parent directory for `.old` is rejected without following links.
        let target = t.path().join("target_dir");
        std::fs::create_dir_all(&target).unwrap();
        let target_old = target.join("metrics.jsonl.old");
        std::fs::write(&target_old, row_str(now - 90 * DAY_MS)).unwrap();
        let link = t.path().join("link_dir");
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
        let err =
            super::prune_rotated_log(&link.join("metrics.jsonl"), now, 60 * DAY_MS).unwrap_err();
        assert!(
            err.to_string().contains("symlinks/reparse points"),
            "unexpected link error: {err}"
        );
        assert!(target_old.exists(), "target archive must remain untouched");

        // Leaf symlink (including dangling) is rejected where the OS allows creating one.
        let leaf_log = t.path().join("leaf.jsonl");
        let leaf_old = t.path().join("leaf.jsonl.old");
        let missing_target = t.path().join("does-not-exist.old");
        #[cfg(windows)]
        let leaf_linked = std::os::windows::fs::symlink_file(&missing_target, &leaf_old).is_ok();
        #[cfg(unix)]
        let leaf_linked = std::os::unix::fs::symlink(&missing_target, &leaf_old).is_ok();
        if leaf_linked {
            let err = super::prune_rotated_log(&leaf_log, now, 60 * DAY_MS).unwrap_err();
            assert!(
                err.to_string().contains("symlinks/reparse points"),
                "unexpected leaf link error: {err}"
            );
        }

        // Concurrent prune calls on an expired archive both succeed without TOCTOU NotFound errors.
        let race_log = t.path().join("race.jsonl");
        let race_old = t.path().join("race.jsonl.old");
        std::fs::write(&race_old, row_str(now - 90 * DAY_MS)).unwrap();
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let p = race_log.clone();
                std::thread::spawn(move || super::prune_rotated_log(&p, now, 60 * DAY_MS))
            })
            .collect();
        for w in workers {
            w.join().unwrap().unwrap();
        }
        assert!(!race_old.exists());

        fn row_str(t: u64) -> String {
            format!("{{\"t\":{t}}}\n")
        }
    }

    #[cfg(windows)]
    #[test]
    fn reject_parent_dir_and_override_reject_verbatim_parent_dir() {
        let verbatim = Path::new(r"\\?\C:\a\..\b");
        assert!(super::has_parent_dir(verbatim));
        assert!(super::reject_parent_dir(verbatim).is_err());
        let env = |k: &str| match k {
            ENV_PLUGINS_DIR | ENV_RUNTIME_DIR | ENV_MODELS_DIR => {
                Some(std::ffi::OsString::from(r"\\?\C:\a\..\b"))
            }
            _ => None,
        };
        assert_eq!(runtime_dir_with(env), None);
        assert_eq!(plugins_override_with(env), None);
        assert_eq!(models_override_with(env), None);
    }
}

mod open_hardening_tests {
    use std::path::Path;

    /// A file symlink where the machine allows one; `false` means the case cannot be set up here.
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

    /// A folder link: a junction on Windows (no privilege needed), a symlink elsewhere.
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(made.status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
    }

    /// The link appearing after `no_links` passed: the open itself must not follow it.
    #[test]
    fn the_append_open_never_follows_a_link() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("target.log");
        std::fs::write(&target, "keep\n").unwrap();
        let link = t.path().join("link.log");
        if !link_file(&target, &link) {
            eprintln!("skipped: file symlinks need a privilege this machine does not grant");
            return;
        }
        assert!(super::append_line_unchecked(&link, "row").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep\n");
    }

    #[test]
    fn lock_and_record_opens_refuse_links() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let dir = t.path().join("dir-link");
        link_dir(&target, &dir);
        // Both as an ancestor and as the final component.
        for path in [dir.join("a"), dir.clone()] {
            assert!(super::open_lock_file(&path).is_err());
            assert!(super::append_record(&path, &1).is_err());
            assert!(super::append_line(&path, "row").is_err());
        }
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);

        let file = t.path().join("file");
        std::fs::write(&file, "keep").unwrap();
        let link = t.path().join("file-link");
        if link_file(&file, &link) {
            assert!(super::open_lock_file(&link).is_err());
            assert!(super::append_record(&link, &1).is_err());
            assert!(super::append_line(&link, "row").is_err());
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
        }
    }

    #[test]
    fn a_new_private_folder_is_owner_only_and_never_adopts_an_existing_one() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("private");
        super::create_private_dir_new(&dir).unwrap();
        #[cfg(windows)]
        assert!(!super::dir_needs_acl_restriction(&dir).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let err = super::create_private_dir_new(&dir).unwrap_err();
        let io = err.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(io.kind(), std::io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn hardened_opens_still_create_fresh_files_and_keep_existing_ones() {
        let t = tempfile::tempdir().unwrap();
        let lock = t.path().join("fresh.lock");
        drop(super::open_lock_file(&lock).unwrap());
        std::fs::write(&lock, "kept").unwrap();
        drop(super::open_lock_file(&lock).unwrap());
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "kept");

        let log = t.path().join("fresh.log");
        super::append_line(&log, "one").unwrap();
        super::append_line(&log, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "one\ntwo\n");

        let records = t.path().join("fresh.jsonl");
        super::append_record(&records, &1).unwrap();
        super::append_record(&records, &2).unwrap();
        assert_eq!(std::fs::read_to_string(&records).unwrap(), "1\n2\n");
    }
}
