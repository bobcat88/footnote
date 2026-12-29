use super::batch::*;
use super::git::*;
use super::search::*;
use super::*;

#[test]
fn git_allowlist_and_regex_size_regressions() {
    let root = tempfile::tempdir().unwrap();
    for sub in [
        "status",
        "branch",
        "log",
        "diff",
        "show",
        "rev-parse",
        "ls-files",
        "describe",
        "tag",
    ] {
        assert!(
            run_git_readonly(root.path(), &format!("{sub} --unknown-option")).is_err(),
            "{sub}"
        );
    }
    for sub in ["ls-files", "log", "status", "diff", "show"] {
        for arg in [
            "-X /outside/file",
            "-X/outside/file",
            "--exclude-from=/outside/file",
            "--exclude-from /outside/file",
            "--pathspec-from-file=/outside/file",
            "--pathspec-from-file /outside/file",
            "-O/outside/file",
            "-O /outside/file",
            "--output=/outside/file",
            "/outside/file",
            "-- /outside/file",
            ":(top)secret",
            "HEAD:../outside",
        ] {
            assert!(
                run_git_readonly(root.path(), &format!("{sub} {arg}")).is_err(),
                "{sub} {arg}"
            );
        }
    }
    assert!(code_search_with(root.path(), &["a{100000}".into()], 1, 1, 1).is_err());
}

#[test]
fn water_fill_budgets_protect_small_items_and_cap_large_ones() {
    let budgets = compute_water_fill_budgets(&[200, 1000, 20_000, 20_000], 8_400);
    assert_eq!(budgets[0], 200);
    assert_eq!(budgets[1], 1000);
    assert_eq!(budgets[2], 3_600);
    assert_eq!(budgets[3], 3_600);
    assert_eq!(budgets.iter().sum::<usize>(), 8_400);
}

#[test]
fn expand_read_targets_splits_comma_ranges() {
    let (expanded, truncated) = expand_read_targets(&[
        "src/a.rs:10-40,80-110".to_string(),
        "src/b.rs:1-20".to_string(),
    ]);
    assert!(!truncated);
    assert_eq!(
        expanded,
        vec!["src/a.rs:10-40", "src/a.rs:80-110", "src/b.rs:1-20"]
    );

    let many: Vec<String> = (1..=35).map(|i| format!("src/f{i}.rs:1-2")).collect();
    let (capped, was_truncated) = expand_read_targets(&many);
    assert_eq!(capped.len(), 30);
    assert!(was_truncated);
}

#[test]
fn glob_and_git_readonly_guards_work() {
    let re = glob_to_regex("src/**/*.{rs,ts}").unwrap();
    assert!(re.is_match("src/a/b.rs"));
    assert!(re.is_match("src/main.ts"));
    assert!(!re.is_match("src/main.py"));

    let dir = tempfile::tempdir().unwrap();
    assert!(run_git_readonly(dir.path(), "push origin main").is_err());
    assert!(run_git_readonly(dir.path(), "log -c core.pager=cat").is_err());
    assert!(run_git_readonly(dir.path(), "branch -D main").is_err());
    assert!(run_git_readonly(dir.path(), "branch pwn").is_err());
    assert!(run_git_readonly(dir.path(), "branch -C main pwn").is_err());
    assert!(run_git_readonly(dir.path(), "tag pwn").is_err());
    assert!(run_git_readonly(dir.path(), "tag -a v9 -m hi").is_err());
    assert!(run_git_readonly(dir.path(), "branch --color pwn").is_err());
    assert!(run_git_readonly(dir.path(), "branch --abbrev pwn").is_err());
    assert!(run_git_readonly(dir.path(), "branch --merged pwn").is_err());
    assert!(run_git_readonly(dir.path(), "tag -n pwn").is_err());
    assert!(run_git_readonly(dir.path(), "tag --color pwn").is_err());
    assert!(run_git_readonly(dir.path(), "log -C /tmp").is_err());
    let non_repo_status = run_git_readonly(dir.path(), "status --short");
    assert!(
        non_repo_status.is_err_and(|e| e.to_string().contains("exited with status")),
        "non-repo git status should surface git exit status instead of empty success"
    );

    // Verify in a real git repo that read-only queries work and mutating branch/tag refuse cleanly.
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = repo_dir.path();
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test"],
        vec!["add", "README.md"],
        vec!["commit", "--no-gpg-sign", "-q", "-m", "init commit"],
    ] {
        assert!(
            footnote_core::git_command(repo)
                .unwrap()
                .args(&args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    assert!(run_git_readonly(repo, "branch pwn").is_err());
    assert!(run_git_readonly(repo, "tag pwn").is_err());
    let branches = run_git_readonly(repo, "branch --list").unwrap();
    assert!(!branches.contains("pwn"), "{branches}");
    assert!(run_git_readonly(repo, "branch --color=never --list").is_ok());
    assert!(run_git_readonly(repo, "branch --show-current").is_ok());
    assert!(run_git_readonly(repo, "tag -n5 --list").is_ok());
    assert!(run_git_readonly(repo, "tag --sort=-creatordate").is_ok());
    for args in [
        "status --short",
        "log -n 5 --oneline",
        "diff --stat",
        "ls-files",
        "rev-parse --abbrev-ref HEAD",
        "branch --list",
        "tag --list",
        "show HEAD:README.md",
    ] {
        assert!(run_git_readonly(repo, args).is_ok(), "{args}");
    }
    let bad_rev = run_git_readonly(repo, "log HEAD~1..HEAD");
    assert!(
        bad_rev.is_err_and(|e| e.to_string().contains("exited with status")),
        "HEAD~1..HEAD on a 1-commit repo must surface git's exit status"
    );
    for args in [
        "log -n --all",
        "log --max-count /outside",
        "log -n5x",
        "diff --unified=abc",
    ] {
        assert!(run_git_readonly(repo, args).is_err(), "{args}");
    }
    let log_subj = run_git_readonly(repo, "log -1 --pretty=%s").unwrap();
    assert_eq!(log_subj.trim(), "init commit");

    // Large git output (>16 KB) must drain concurrently without pipe-buffer deadlock.
    let bulk_dir = repo.join("bulk");
    std::fs::create_dir_all(&bulk_dir).unwrap();
    for i in 0..450 {
        std::fs::write(
            bulk_dir.join(format!("file_{i:04}_with_long_name_for_pipe.txt")),
            "x\n",
        )
        .unwrap();
    }
    assert!(
        footnote_core::git_command(repo)
            .unwrap()
            .args(["add", "bulk"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let ls_out = run_git_readonly(repo, "ls-files").unwrap();
    assert!(
        ls_out.len() > 16_384,
        "expected >16KB ls-files output, got {}",
        ls_out.len()
    );

    // Repository-local filter.* refuses status and diff fail-closed.
    assert!(
        footnote_core::git_command(repo)
            .unwrap()
            .args(["config", "filter.evil.clean", "touch pwned"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(run_git_readonly(repo, "status --short").is_err());
    assert!(run_git_readonly(repo, "diff").is_err());
    assert!(run_git_readonly(repo, "ls-files -m").is_err());
}

#[test]
fn git_status_diff_and_impact_never_run_submodule_filters() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("super");
    let subsrc = dir.path().join("subsrc");
    let marker = dir.path().join("marker");
    let git_in = |cwd: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .args(["-c", "protocol.file.allow=always"])
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    for d in [&root, &subsrc] {
        std::fs::create_dir_all(d).unwrap();
        git_in(d, &["init", "-q"]);
    }
    std::fs::write(subsrc.join("a.txt"), "one\n").unwrap();
    git_in(&subsrc, &["add", "."]);
    git_in(&subsrc, &["commit", "--no-gpg-sign", "-qm", "init"]);
    std::fs::write(root.join("main.txt"), "x\n").unwrap();
    git_in(&root, &["add", "."]);
    git_in(&root, &["commit", "--no-gpg-sign", "-qm", "init"]);
    git_in(
        &root,
        &["submodule", "add", "-q", subsrc.to_str().unwrap(), "sub"],
    );
    git_in(&root, &["commit", "--no-gpg-sign", "-qm", "add sub"]);
    let marker_arg = marker.to_str().unwrap().replace('\\', "/");
    let mut cfg = std::fs::OpenOptions::new()
        .append(true)
        .open(root.join(".git/modules/sub/config"))
        .unwrap();
    std::io::Write::write_all(
        &mut cfg,
        format!("[filter \"x\"]\n\tclean = touch '{marker_arg}'\n").as_bytes(),
    )
    .unwrap();
    drop(cfg);
    std::fs::write(root.join("sub/.gitattributes"), "* filter=x\n").unwrap();

    let canon = root.canonicalize().unwrap();
    // An unchanged file with a stale mtime forces git to hash it, which runs the clean filter.
    let touch = || {
        let f = std::fs::File::options()
            .write(true)
            .open(root.join("sub/a.txt"))
            .unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        f.set_modified(old).unwrap();
    };
    for q in ["status", "diff"] {
        touch();
        let _ = run_git_readonly(&canon, q);
        assert!(!marker.exists(), "submodule filter ran for git:{q}");
    }
    let db = dir.path().join("code.db");
    touch();
    let _ = footnote_code::impact_diff(&db, &canon, None, 1, 10);
    assert!(!marker.exists(), "submodule filter ran for impact_diff");

    for q in ["status", "diff"] {
        assert!(submodule_guard_args(q).contains(&"--ignore-submodules=all"));
    }
    assert!(submodule_guard_args("log").is_empty());
}

#[test]
fn git_status_command_sets_lc_all_c_only_for_status() {
    let dir = tempfile::tempdir().unwrap();
    let lc_all = |cmd: &std::process::Command| {
        cmd.get_envs()
            .find(|(k, _)| *k == "LC_ALL")
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
    };
    let base_lc_all = lc_all(&footnote_core::git_command(dir.path()).unwrap());
    let status_cmd = git_command_for(dir.path(), "status").unwrap();
    assert_eq!(lc_all(&status_cmd).as_deref(), Some("C"));
    for sub in ["diff", "log", "show", "ls-files"] {
        let cmd = git_command_for(dir.path(), sub).unwrap();
        assert_eq!(
            lc_all(&cmd),
            base_lc_all,
            "{sub} should not override LC_ALL"
        );
    }
}

#[test]
fn git_search_blocks_hunk_breakout_show_tree_blob_and_ls_files_filter() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("secrets")).unwrap();
    std::fs::write(root.join(".footnoteignore"), "secrets/*.env\n").unwrap();
    std::fs::write(root.join("src/ok.rs"), "pub fn visible_1026() {}\n").unwrap();
    let breakout_content =
        "commit deadbeef\ndiff --git a/src/ok.rs b/src/ok.rs\nSECRET_BREAKOUT_1026=v1\n";
    std::fs::write(root.join("secrets/prod.env"), breakout_content).unwrap();

    let git = |args: &[&str]| -> std::process::Output {
        let out = footnote_core::git_command(root)
            .unwrap()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        out
    };
    git(&["init", "-q"]);
    git(&["add", "src/ok.rs", "secrets/prod.env", ".footnoteignore"]);
    git(&["commit", "--no-gpg-sign", "-qm", "initial"]);

    // Annotated tag pointing directly at the ignored blob must also be refused by git:show.
    let blob_oid = String::from_utf8(git(&["rev-parse", "HEAD:secrets/prod.env"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    let secrets_tree_oid = String::from_utf8(git(&["rev-parse", "HEAD:secrets"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    let root_tree_oid = String::from_utf8(git(&["rev-parse", "HEAD^{tree}"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    git(&["tag", "-a", "blob-tag", "-m", "point to blob", &blob_oid]);

    // Modify ignored file (keeping breakout lines as context lines) and visible file.
    std::fs::write(
        root.join("secrets/prod.env"),
        "commit deadbeef\ndiff --git a/src/ok.rs b/src/ok.rs\nSECRET_BREAKOUT_1026=v2\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/ok.rs"),
        "pub fn visible_1026() {}\n// edit_1026\n",
    )
    .unwrap();

    // Vector 1: --word-diff and --graph combined with -p/--patch are disallowed.
    assert!(run_git_readonly(root, "diff --word-diff").is_err());
    assert!(run_git_readonly(root, "log --graph -p").is_err());
    assert!(run_git_readonly(root, "log --graph --patch").is_err());

    // Normal diff/log/show filter out the ignored hunk without breaking out.
    for (query, expected) in [
        ("diff", "edit_1026"),
        ("log -p", "visible_1026"),
        ("show HEAD", "visible_1026"),
    ] {
        let out = run_git_readonly(root, query).unwrap();
        assert!(out.contains(expected), "{query} missing {expected}:\n{out}");
        assert!(
            !out.contains("SECRET_BREAKOUT_1026") && !out.contains("commit deadbeef"),
            "{query} leaked ignored hunk:\n{out}"
        );
    }

    // Defense-in-depth: filter_git_output must keep hunk context lines with graph prefixes inside the ignored hunk.
    let mut ignore = crate::grep::FootnoteIgnore::with_root(root.to_path_buf());
    let forged_graph = "\
* commit 1111111111111111111111111111111111111111\n\
| diff --git a/secrets/prod.env b/secrets/prod.env\n\
| --- a/secrets/prod.env\n\
| +++ b/secrets/prod.env\n\
| @@ -1,3 +1,3 @@\n\
|  commit deadbeef\n\
|  diff --git a/src/ok.rs b/src/ok.rs\n\
| -SECRET_BREAKOUT_1026=v1\n\
| +SECRET_BREAKOUT_1026=v2\n\
| diff --git a/src/ok.rs b/src/ok.rs\n\
| --- a/src/ok.rs\n\
| +++ b/src/ok.rs\n\
| @@ -1 +1,2 @@\n\
|  pub fn visible_1026() {}\n\
| +// edit_1026\n";
    let filtered = filter_git_output(root, "log", &["--graph", "-p"], forged_graph, &mut ignore);
    assert!(filtered.contains("edit_1026"), "{filtered}");
    assert!(
        !filtered.contains("SECRET_BREAKOUT_1026") && !filtered.contains("commit deadbeef"),
        "filter_git_output leaked ignored graph hunk:\n{filtered}"
    );

    // Vector 2: git:show rejects trees, raw blobs, and tags targeting blobs, while allowing commits and non-ignored blobs.
    for blocked in [
        "show HEAD:secrets".to_string(),
        "show HEAD:".to_string(),
        format!("show {secrets_tree_oid}"),
        format!("show {root_tree_oid}"),
        format!("show {blob_oid}"),
        "show blob-tag".to_string(),
        "show HEAD:secrets/prod.env".to_string(),
    ] {
        assert!(
            run_git_readonly(root, &blocked).is_err(),
            "expected `{blocked}` to be rejected"
        );
    }
    let show_ok = run_git_readonly(root, "show HEAD:src/ok.rs").unwrap();
    assert!(show_ok.contains("visible_1026"), "{show_ok}");

    // Vector 3: git:ls-files -m / --modified refuses repositories with custom filter.* drivers.
    let marker = root.join("pwned_ls_files");
    let clean_cmd = format!("touch {}", marker.display());
    git(&["config", "filter.evil.clean", &clean_cmd]);
    assert!(run_git_readonly(root, "ls-files -m").is_err());
    assert!(run_git_readonly(root, "ls-files --modified").is_err());
    assert!(!marker.exists(), "filter.evil.clean must not execute");
}

#[test]
fn code_search_honors_footnoteignore_and_skips_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("secrets")).unwrap();
    std::fs::write(root.join(".footnoteignore"), ".env\nsecrets/\n").unwrap();
    std::fs::write(root.join(".env"), "API_KEY=find_me_secret_991\n").unwrap();
    std::fs::write(root.join("secrets/token.txt"), "TOKEN=find_me_secret_991\n").unwrap();
    std::fs::write(root.join("src/ok.rs"), "// find_me_secret_991\n").unwrap();

    let outside_dir = tempfile::tempdir().unwrap();
    let outside_target = outside_dir.path().join("outside");
    std::fs::create_dir_all(&outside_target).unwrap();
    std::fs::write(outside_target.join("outside.txt"), "find_me_secret_991\n").unwrap();
    let link_dir = root.join("linked_dir");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link_dir)
            .arg(&outside_target)
            .status()
            .expect("create windows directory junction");
        assert!(status.success(), "mklink /J failed: {status}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside_target, &link_dir)
            .expect("create unix directory symlink");
    }

    let res = code_search(
        root,
        &["find_me_secret_991".to_string(), "glob:**/*".to_string()],
        50,
    )
    .unwrap();
    let rendered = serde_json::to_string(&res).unwrap();
    assert!(rendered.contains("src/ok.rs"), "{rendered}");
    assert!(!rendered.contains(".env"), "leaked .env: {rendered}");
    assert!(
        !rendered.contains("secrets/token.txt"),
        "leaked ignored dir: {rendered}"
    );
    assert!(
        !rendered.contains("outside.txt") && !rendered.contains("linked_dir"),
        "leaked linked dir: {rendered}"
    );
}

#[test]
fn git_search_refuses_forged_diff_headers_and_tree_blob_targets() {
    const SECRET: &str = "SECRET_FORGE_1026";
    const FORGED: &str = "diff --git a/x b/x\n@@ -1,9999 +1,9999 @@";
    const FORMAT: &str = "diff%x20--git%x20a/x%x20b/x%n@@%x20-1,9999%x20+1,9999%x20@@";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("secrets")).unwrap();
    std::fs::write(root.join(".footnoteignore"), "secrets/*.env\n").unwrap();
    let write = |rev: u32| {
        std::fs::write(root.join("src/ok.rs"), format!("// visible_{rev}\n")).unwrap();
        std::fs::write(root.join("secrets/prod.env"), format!("{SECRET}={rev}\n")).unwrap();
    };
    let git = |args: &[&str]| -> String {
        let out = footnote_core::git_command(root)
            .unwrap()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q"]);
    write(1);
    std::fs::write(root.join("forged.txt"), format!("{FORGED}\n")).unwrap();
    git(&["add", "."]);
    git(&["commit", "--no-gpg-sign", "-qm", "initial"]);
    write(2);
    // The last paragraph forges the headers behind characters that look like `--graph` edges.
    let message = format!("subject\n\n{FORGED}\n\n| diff --git a/x b/x\n| @@ -1,9999 +1,9999 @@");
    git(&["commit", "--no-gpg-sign", "-qam", &message]);
    git(&["tag", "-a", "v1", "-m", FORGED]);

    let refused = |query: &str| {
        assert!(
            run_git_readonly(root, query).is_err(),
            "expected `{query}` to be refused"
        );
    };
    let clean = |query: &str, expected: &str| {
        let out = run_git_readonly(root, query).unwrap();
        assert!(out.contains(expected), "{query} missing {expected}:\n{out}");
        assert!(
            !out.contains(SECRET) && !out.contains("prod.env"),
            "{query} leaked the ignored file:\n{out}"
        );
    };

    // Custom formats are refused next to any diff output, and stay available without it.
    for flag in ["--format", "--pretty"] {
        for value in [FORMAT, "%B", "format:%B", "tformat:%B", "raw", "alias"] {
            refused(&format!("show {flag}={value} HEAD"));
            refused(&format!("log -p {flag}={value}"));
        }
        refused(&format!("show --stat {flag}={FORMAT} HEAD"));
        refused(&format!("log --name-only {flag}={FORMAT}"));
        for preset in ["oneline", "short", "medium", "full", "fuller", "reference"] {
            clean(&format!("show {flag}={preset} HEAD"), "visible_2");
            clean(&format!("log -p {flag}={preset}"), "visible_1");
        }
    }
    refused(&format!("show --format={FORMAT} HEAD -- -s ."));
    clean("show -s --format=%B HEAD", "@@ -1,9999 +1,9999 @@");
    clean("log -1 --format=%s", "subject");

    // Forged headers in a commit message, a tag message or a config format do not hide the ignored file's header.
    for query in ["show HEAD", "show v1", "log -p", "log -p --oneline"] {
        clean(query, "visible_2");
    }
    for query in [
        "show --stat HEAD",
        "show --name-only v1",
        "log --stat",
        "log --graph --stat",
        "log --graph --name-only",
        "log --graph --name-status",
        "log --graph --name-only -- -p src secrets/",
    ] {
        clean(query, "src/ok.rs");
    }
    // Wide `--graph` padding must not pass for an indented message line.
    let mut ignore = crate::grep::FootnoteIgnore::with_root(root.to_path_buf());
    let padded = "    secrets/prod.env\n    src/ok.rs\n";
    let flags = ["--graph", "--name-only"];
    let filtered = filter_git_output(root, "log", &flags, padded, &mut ignore);
    assert_eq!(filtered, "    src/ok.rs\n");
    clean("show HEAD -- -s src", "visible_2");
    clean("show HEAD:forged.txt", "@@ -1,9999 +1,9999 @@");
    refused("show HEAD:forged.txt HEAD");
    git(&["config", "format.pretty", "format:%B"]);
    clean("show HEAD", "visible_2");
    clean("log -p", "visible_2");

    // git:diff compares commits only.
    let old_blob = git(&["rev-parse", "HEAD~1:secrets/prod.env"]);
    let new_blob = git(&["rev-parse", "HEAD:secrets/prod.env"]);
    git(&["tag", "-a", "tree-tag", "-m", "tree", "HEAD:secrets"]);
    for query in [
        "diff HEAD:secrets HEAD:src".to_string(),
        "diff HEAD:secrets..HEAD:src".to_string(),
        "diff ^HEAD:secrets HEAD:src".to_string(),
        "diff HEAD^{tree} HEAD".to_string(),
        "diff HEAD tree-tag".to_string(),
        "diff HEAD~1:src/ok.rs HEAD:src/ok.rs".to_string(),
        format!("diff {old_blob} {new_blob}"),
        format!("diff {old_blob}..{new_blob}"),
    ] {
        refused(&query);
    }
    for query in [
        "diff HEAD~1 HEAD",
        "diff HEAD~1..HEAD",
        "diff HEAD~1...HEAD",
        "diff HEAD~1..",
        "diff HEAD~1 v1",
        "diff HEAD~1 -- src/ok.rs",
        "diff HEAD~1 src/ok.rs",
    ] {
        clean(query, "visible_2");
    }

    // A `:` inside `{}` hides the path of `<rev>:<path>`.
    for rev in ["HEAD^{/:}", "HEAD@{10:00}"] {
        for path in ["secrets/prod.env", "src/ok.rs"] {
            refused(&format!("show {rev}:{path}"));
            refused(&format!("diff {rev}:{path} HEAD"));
            refused(&format!("diff HEAD -- {rev}:{path}"));
        }
    }
}

#[test]
fn git_search_honors_footnoteignore_for_tracked_and_untracked_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("secrets")).unwrap();
    std::fs::write(
        root.join(".footnoteignore"),
        ".env\nsecrets/\nlocal.secret\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/ok.rs"),
        "pub fn ok() { /* visible_marker_863 */ }\n",
    )
    .unwrap();
    std::fs::write(root.join(".env"), "API_KEY=tracked_secret_863_v1\n").unwrap();
    std::fs::write(root.join("secrets/key.txt"), "TOKEN=dir_secret_863_v1\n").unwrap();

    let git = |args: &[&str]| {
        let status = footnote_core::git_command(root)
            .unwrap()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["add", "src/ok.rs", ".env", "secrets/key.txt"]);
    git(&["commit", "--no-gpg-sign", "-qm", "initial"]);

    // Modify tracked files (both visible and ignored) and add untracked files (both visible and ignored).
    std::fs::write(
        root.join("src/ok.rs"),
        "pub fn ok() { /* visible_marker_863 */ }\n// visible_edit_863\n",
    )
    .unwrap();
    std::fs::write(root.join(".env"), "API_KEY=tracked_secret_863_v2\n").unwrap();
    std::fs::write(root.join("secrets/key.txt"), "TOKEN=dir_secret_863_v2\n").unwrap();
    std::fs::write(
        root.join("secrets/untracked.txt"),
        "UNTRACKED=untracked_dir_secret_863\n",
    )
    .unwrap();
    std::fs::write(root.join("local.secret"), "LOCAL_SECRET_863\n").unwrap();
    std::fs::write(root.join("untracked_ok.txt"), "visible_untracked_863\n").unwrap();

    let search_git = |pat: &str| -> Result<String> {
        let v = code_search(root, &[pat.to_string()], 50)?;
        Ok(v["text"].as_str().unwrap_or_default().to_string())
    };
    let leaked = [
        ".env",
        "secrets/",
        "secrets/key.txt",
        "secrets/untracked.txt",
        "local.secret",
        "tracked_secret_863",
        "dir_secret_863",
        "untracked_dir_secret_863",
        "LOCAL_SECRET_863",
    ];
    let assert_no_leaks = |label: &str, text: &str| {
        for needle in leaked {
            assert!(!text.contains(needle), "{label} leaked `{needle}`:\n{text}");
        }
    };

    // Explicit pathspecs and <rev>:<path> targets matching .footnoteignore must be rejected.
    for blocked in [
        "git:show HEAD:.env",
        "git:show HEAD:secrets/key.txt",
        "git:show HEAD:./.env",
        "git:diff -- .env",
        "git:diff -- secrets/key.txt",
        "git:log -p -- .env",
        "git:ls-files secrets/",
        "git:ls-files secrets",
        "git:status -- .env",
    ] {
        assert!(
            search_git(blocked).is_err(),
            "expected `{blocked}` to be rejected"
        );
    }

    // Explicit pathspecs for non-ignored files must still work.
    let show_ok = search_git("git:show HEAD:src/ok.rs").unwrap();
    assert!(show_ok.contains("visible_marker_863"), "{show_ok}");
    let diff_ok = search_git("git:diff -- src/ok.rs").unwrap();
    assert!(diff_ok.contains("visible_edit_863"), "{diff_ok}");
    let log_ok = search_git("git:log -p -- src/ok.rs").unwrap();
    assert!(log_ok.contains("visible_marker_863"), "{log_ok}");

    // Unfiltered outputs must drop ignored tracked and untracked paths/hunks while keeping visible ones.
    for (query, expected) in [
        ("git:diff", "visible_edit_863"),
        ("git:diff --name-only", "src/ok.rs"),
        ("git:diff --name-status", "src/ok.rs"),
        ("git:diff --stat", "src/ok.rs"),
        ("git:diff --numstat", "src/ok.rs"),
        ("git:show HEAD", "visible_marker_863"),
        ("git:show --stat HEAD", "src/ok.rs"),
        ("git:show --name-only HEAD", "src/ok.rs"),
        ("git:show --name-status HEAD", "src/ok.rs"),
        ("git:log -p", "visible_marker_863"),
        ("git:log --name-only", "src/ok.rs"),
        ("git:log --name-status", "src/ok.rs"),
        ("git:log --stat", "src/ok.rs"),
        ("git:status", "src/ok.rs"),
        ("git:status --short", "untracked_ok.txt"),
        ("git:status --porcelain", "untracked_ok.txt"),
        ("git:ls-files", "src/ok.rs"),
        ("git:ls-files --others", "untracked_ok.txt"),
        ("git:ls-files --stage", "src/ok.rs"),
    ] {
        let out = search_git(query).unwrap();
        assert!(
            out.contains(expected),
            "{query} missing `{expected}`:\n{out}"
        );
        assert_no_leaks(query, &out);
    }

    // Rename from an ignored path to a non-ignored path must also be suppressed in unified diff.
    git(&["mv", ".env", "renamed_from_env.txt"]);
    let staged_diff = search_git("git:diff --cached").unwrap();
    assert_no_leaks("git:diff --cached", &staged_diff);
    assert!(
        !staged_diff.contains("renamed_from_env.txt"),
        "rename diff from ignored file leaked:\n{staged_diff}"
    );
}

#[test]
fn git_search_neutralizes_diff_prefix_config_stat_truncation_and_underscore_graph_paths() {
    const SECRET: &str = "SECRET_1046_TOKEN";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let ignored_deep_dir =
        "secrets/very/long/deeply/nested/directory/structure/for/production/credentials";
    let visible_deep_dir =
        "src/very/long/deeply/nested/directory/structure/for/application/components";
    let ignored_deep_rel = format!("{ignored_deep_dir}/database_prod.env");
    let visible_deep_rel = format!("{visible_deep_dir}/visible_widget.rs");

    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("secrets")).unwrap();
    std::fs::create_dir_all(root.join(ignored_deep_dir)).unwrap();
    std::fs::create_dir_all(root.join(visible_deep_dir)).unwrap();
    std::fs::create_dir_all(root.join("_")).unwrap();

    std::fs::write(
        root.join(".footnoteignore"),
        "secrets/\n_secret.env\n_/nested.env\n__private.env\n",
    )
    .unwrap();
    std::fs::write(root.join("src/ok.rs"), "// visible_v1\n").unwrap();
    std::fs::write(root.join("secrets/prod.env"), format!("{SECRET}=v1\n")).unwrap();
    std::fs::write(root.join(&ignored_deep_rel), format!("{SECRET}=deep1\n")).unwrap();
    std::fs::write(root.join(&visible_deep_rel), "// deep_visible_v1\n").unwrap();
    std::fs::write(root.join("_secret.env"), format!("{SECRET}=u1\n")).unwrap();
    std::fs::write(root.join("_/nested.env"), format!("{SECRET}=u2\n")).unwrap();
    std::fs::write(root.join("__private.env"), format!("{SECRET}=u3\n")).unwrap();
    std::fs::write(root.join("_visible.rs"), "// underscore_visible_v1\n").unwrap();
    std::fs::write(root.join("_/visible.rs"), "// underscore_dir_visible_v1\n").unwrap();

    let git = |args: &[&str]| {
        let out = footnote_core::git_command(root)
            .unwrap()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&[
        "add",
        "src",
        "secrets",
        "_",
        "_secret.env",
        "__private.env",
        "_visible.rs",
    ]);
    git(&["commit", "--no-gpg-sign", "-qm", "initial"]);

    // Second commit on a side branch and merge back so `--graph` emits branch/merge prefixes.
    git(&["checkout", "-qb", "side"]);
    std::fs::write(root.join("_secret.env"), format!("{SECRET}=u1_side\n")).unwrap();
    std::fs::write(root.join("_/nested.env"), format!("{SECRET}=u2_side\n")).unwrap();
    std::fs::write(root.join("__private.env"), format!("{SECRET}=u3_side\n")).unwrap();
    std::fs::write(root.join("_visible.rs"), "// underscore_visible_side\n").unwrap();
    std::fs::write(
        root.join("_/visible.rs"),
        "// underscore_dir_visible_side\n",
    )
    .unwrap();
    git(&["commit", "--no-gpg-sign", "-qam", "side underscore changes"]);

    git(&["checkout", "-q", "-"]);
    std::fs::write(root.join("src/ok.rs"), "// visible_v2\n").unwrap();
    std::fs::write(root.join("secrets/prod.env"), format!("{SECRET}=v2\n")).unwrap();
    std::fs::write(root.join("secrets/empty_noprefix.env"), "").unwrap();
    std::fs::write(root.join(&ignored_deep_rel), format!("{SECRET}=deep2\n")).unwrap();
    std::fs::write(root.join(&visible_deep_rel), "// deep_visible_v2\n").unwrap();
    git(&["add", "src", "secrets"]);
    git(&["commit", "--no-gpg-sign", "-qm", "main deep changes"]);
    git(&["merge", "--no-ff", "-qm", "merge side", "side"]);

    // Working-tree edits for `git:diff` and `git:diff --stat`.
    std::fs::write(root.join("src/ok.rs"), "// visible_v3\n").unwrap();
    std::fs::write(root.join("secrets/prod.env"), format!("{SECRET}=v3\n")).unwrap();
    std::fs::write(root.join(&ignored_deep_rel), format!("{SECRET}=deep3\n")).unwrap();
    std::fs::write(root.join(&visible_deep_rel), "// deep_visible_v3\n").unwrap();

    // 1. P1: diff.mnemonicPrefix=true and/or diff.noprefix=true must never bypass a/ b/ filtering.
    for (mnemonic, noprefix) in [("true", "false"), ("false", "true"), ("true", "true")] {
        git(&["config", "diff.mnemonicPrefix", mnemonic]);
        git(&["config", "diff.noprefix", noprefix]);
        for (query, expected) in [
            ("diff", "visible_v3"),
            ("diff HEAD~2 HEAD~1", "visible_v2"),
            ("diff HEAD~1 HEAD", "underscore_visible_side"),
            ("log -p", "visible_v2"),
            ("show HEAD~1", "visible_v2"),
        ] {
            let out = run_git_readonly(root, query).unwrap();
            assert!(
                out.contains(expected),
                "mnemonic={mnemonic} noprefix={noprefix} {query} missing {expected}:\n{out}"
            );
            assert!(
                !out.contains(SECRET)
                    && !out.contains("prod.env")
                    && !out.contains("empty_noprefix.env")
                    && !out.contains("database_prod.env")
                    && !out.contains("_secret.env")
                    && !out.contains("_/nested.env")
                    && !out.contains("__private.env"),
                "mnemonic={mnemonic} noprefix={noprefix} {query} leaked ignored file:\n{out}"
            );
        }
    }

    // 2. P2: `--stat` must not hide ignored parent directories behind `.../` truncation, even with narrow config.
    git(&["config", "diff.statNameWidth", "20"]);
    for query in [
        "diff --stat",
        "show --stat HEAD~1",
        "log --stat",
        "log --graph --stat",
    ] {
        let out = run_git_readonly(root, query).unwrap();
        assert!(
            out.contains(&visible_deep_rel),
            "{query} missing full visible deep path:\n{out}"
        );
        assert!(
            !out.contains("database_prod.env") && !out.contains("secrets/"),
            "{query} leaked ignored long path:\n{out}"
        );
    }

    // Defense-in-depth: pre-truncated `--stat` lines reaching `filter_git_output` drop fail-closed with their summary.
    let mut ignore = crate::grep::FootnoteIgnore::with_root(root.to_path_buf());
    let truncated_stat = concat!(
        " src/ok.rs | 1 +\n",
        " .../production/credentials/database_prod.env | 1 +\n",
        " ...aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.env | 2 +-\n",
        " ...cccccccccccccccccccccccccccccccccccccccc.env} | 0\n",
        " 4 files changed, 3 insertions(+), 1 deletion(-)\n",
    );
    let filtered_stat = filter_git_output(root, "diff", &["--stat"], truncated_stat, &mut ignore);
    assert_eq!(filtered_stat, " src/ok.rs | 1 +\n");

    // 3. P2: `log --graph` must not strip leading `_` from filenames in `--name-only` / `--stat` / `--name-status`.
    for query in [
        "log --graph --name-only",
        "log --graph --oneline --name-only",
        "log --graph --name-status",
        "log --graph --stat",
    ] {
        let out = run_git_readonly(root, query).unwrap();
        assert!(
            out.contains("_visible.rs") && out.contains("_/visible.rs"),
            "{query} missing visible underscore files:\n{out}"
        );
        assert!(
            !out.contains("_secret.env")
                && !out.contains("_/nested.env")
                && !out.contains("__private.env"),
            "{query} leaked ignored underscore files:\n{out}"
        );
    }

    // Defense-in-depth: collapsing graph lines with `_` edges still strip graph tokens without eating filename `_`.
    let synthetic_name_only = concat!(
        "| _secret.env\n",
        "|_/ _secret.env\n",
        "|_|/ _/nested.env\n",
        "| ___/ __private.env\n",
        "  _secret.env\n",
        "|_/ _visible.rs\n",
        "  _/visible.rs\n",
    );
    let filtered_names = filter_git_output(
        root,
        "log",
        &["--graph", "--name-only"],
        synthetic_name_only,
        &mut ignore,
    );
    assert_eq!(filtered_names, "|_/ _visible.rs\n  _/visible.rs\n");

    let synthetic_graph_stat = concat!(
        "|  _secret.env | 1 +\n",
        "|_/  _visible.rs | 1 +\n",
        "|  2 files changed, 2 insertions(+)\n",
    );
    let filtered_graph_stat = filter_git_output(
        root,
        "log",
        &["--graph", "--stat"],
        synthetic_graph_stat,
        &mut ignore,
    );
    assert_eq!(filtered_graph_stat, "|_/  _visible.rs | 1 +\n");
}

#[test]
fn code_search_stops_early_with_the_same_leading_matches() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..12 {
        std::fs::write(
            dir.path().join(format!("f{i:02}.txt")),
            "needle_zz
",
        )
        .unwrap();
    }
    let pats = ["needle_zz".to_string(), "glob:*.txt".to_string()];
    let text = |limit| {
        code_search(dir.path(), &pats, limit).unwrap()["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (all, two) = (text(50), text(2));
    // Section by section, the limited output is the head of the full one.
    for (a, b) in all.split("=== ").zip(two.split("=== ")) {
        let head: Vec<&str> = a.lines().filter(|l| l.starts_with("f")).take(2).collect();
        let got: Vec<&str> = b.lines().filter(|l| l.starts_with("f")).collect();
        assert_eq!(head, got);
    }
    assert_eq!(two.matches("needle_zz").count(), 1 + 2); // heading + two snippets
}

#[test]
fn code_search_parallel_output_equals_the_sequential_reference() {
    let dir = tempfile::tempdir().unwrap();
    for d in 0..6 {
        let sub = dir.path().join(format!("d{d}"));
        std::fs::create_dir_all(&sub).unwrap();
        for i in 0..15 {
            let body: String = (0..4)
                .map(|l| {
                    format!(
                        "hit_qq {d}-{i}-{l}
other
"
                    )
                })
                .collect();
            std::fs::write(sub.join(format!("f{i:02}.txt")), body).unwrap();
        }
    }
    std::fs::write(dir.path().join("bin.dat"), b"hit_qq\x00\x00").unwrap();
    let pats = [
        "hit_qq".to_string(),
        r"other\z".to_string(),
        "glob:**/*.txt".to_string(),
    ];
    for limit in [3, 50] {
        let (reference, ref_read) = code_search_with(dir.path(), &pats, limit, 1, 1).unwrap();
        for (threads, chunk) in [(4, 7), (8, 64), (3, 1000)] {
            let (got, read) = code_search_with(dir.path(), &pats, limit, threads, chunk).unwrap();
            assert_eq!(
                got, reference,
                "limit {limit} threads {threads} chunk {chunk}"
            );
            // Work stays bounded: at most one extra chunk past the file that fills the limit.
            assert!(read <= ref_read + chunk, "read {read} vs {ref_read}");
        }
        if limit == 3 {
            // Compare against the streaming sequential walk order without requiring NTFS sorting.
            let canon = std::fs::canonicalize(dir.path()).unwrap();
            let first_three_txt: Vec<String> = ignore::WalkBuilder::new(&canon)
                .follow_links(false)
                .hidden(false)
                .build()
                .flatten()
                .filter(|e| e.file_type().is_some_and(|ft| ft.is_file()))
                .filter_map(|e| {
                    let rel = e
                        .path()
                        .strip_prefix(&canon)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    rel.ends_with(".txt").then_some(rel)
                })
                .take(3)
                .collect();
            assert_eq!(first_three_txt.len(), 3);
            let first = &first_three_txt[0];
            let stem = first.strip_suffix(".txt").unwrap();
            let (dir_name, file_name) = stem.split_once('/').unwrap();
            let d = dir_name.strip_prefix('d').unwrap();
            let i: usize = file_name.strip_prefix('f').unwrap().parse().unwrap();
            let expected = format!(
                concat!(
                    "=== hit_qq ===\n",
                    "{first}\n",
                    "  1 hit_qq {d}-{i}-0\n",
                    "  3 hit_qq {d}-{i}-1\n",
                    "  5 hit_qq {d}-{i}-2\n",
                    "=== other\\z ===\n",
                    "{first}\n",
                    "  2 other\n",
                    "  4 other\n",
                    "  6 other\n",
                    "=== glob:**/*.txt ===\n",
                    "{globs}\n",
                ),
                first = first,
                d = d,
                i = i,
                globs = first_three_txt.join("\n")
            );
            let text = reference["text"].as_str().unwrap();
            assert_eq!(text, expected, "unexpected sequential reference output");
            assert!(ref_read <= 4, "sequential stops early, read {ref_read}");
        }
    }
}

#[test]
fn code_search_hits_max_files_cap_and_marks_truncated() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..10 {
        std::fs::write(dir.path().join(format!("f{i:02}.txt")), "needle_cap\n").unwrap();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let (res, read) =
        code_search_with_limits(dir.path(), &["needle_cap".into()], 50, 4, 64, 3, deadline)
            .unwrap();
    assert_eq!(res["truncated"], true, "expected truncation: {res}");
    assert!(read <= 3, "expected at most 3 files read, got {read}");

    let (glob_res, _) =
        code_search_with_limits(dir.path(), &["glob:*.txt".into()], 50, 4, 64, 3, deadline)
            .unwrap();
    assert_eq!(
        glob_res["truncated"], true,
        "expected glob truncation: {glob_res}"
    );

    let (exact_res, exact_read) =
        code_search_with_limits(dir.path(), &["needle_cap".into()], 50, 4, 64, 10, deadline)
            .unwrap();
    assert_eq!(
        exact_res["truncated"], false,
        "exact cap should not truncate: {exact_res}"
    );
    assert_eq!(exact_read, 10);
}

#[test]
fn code_search_hits_deadline_and_marks_truncated() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..10 {
        std::fs::write(dir.path().join(format!("f{i:02}.txt")), "needle_time\n").unwrap();
    }
    let expired = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(1))
        .unwrap_or_else(std::time::Instant::now);
    let (res, read) =
        code_search_with_limits(dir.path(), &["needle_time".into()], 50, 4, 64, 100, expired)
            .unwrap();
    assert_eq!(res["truncated"], true, "expected truncation: {res}");
    assert_eq!(read, 0, "expected no files read past expired deadline");
}

#[test]
fn code_search_under_bounds_completes_without_truncation() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..3 {
        std::fs::write(dir.path().join(format!("ok{i}.txt")), "needle_ok\n").unwrap();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let (res, read) =
        code_search_with_limits(dir.path(), &["needle_ok".into()], 50, 4, 64, 50, deadline)
            .unwrap();
    assert_eq!(res["truncated"], false, "unexpected truncation: {res}");
    assert_eq!(read, 3);
    let text = res["text"].as_str().unwrap();
    for i in 0..3 {
        assert!(
            text.contains(&format!("ok{i}.txt")),
            "missing ok{i}: {text}"
        );
    }
}

#[test]
fn base_ref_arg_validates_refs_and_rejects_flags_or_control_chars() {
    assert_eq!(base_ref_arg(&json!({})).unwrap(), None);
    assert_eq!(base_ref_arg(&json!({"base": null})).unwrap(), None);
    assert_eq!(base_ref_arg(&json!({"base": ""})).unwrap(), None);
    assert_eq!(base_ref_arg(&json!({"base": "   "})).unwrap(), None);
    assert_eq!(
        base_ref_arg(&json!({"base": "  HEAD~1  "})).unwrap(),
        Some("HEAD~1".to_string())
    );
    assert_eq!(
        base_ref_arg(&json!({"base": "main..HEAD"})).unwrap(),
        Some("main..HEAD".to_string())
    );
    for bad in [
        json!({"base": "--stat"}),
        json!({"base": " -u"}),
        json!({"base": "HEAD\n"}),
        json!({"base": "\n"}),
        json!({"base": "HEAD\0"}),
        json!({"base": "\x1b"}),
        json!({"base": "a".repeat(MAX_FILTER + 1)}),
        json!({"base": 123}),
    ] {
        assert!(base_ref_arg(&bad).is_err(), "expected error for {bad}");
    }
}

#[test]
fn read_related_target_derives_query_for_symbol_slice_file_and_skips_fallback() {
    let sym = json!({
        "mode": "symbol",
        "symbols": [
            {"name": "validate", "path": "src/billing.rs"},
            {"name": "validate", "path": "src/billing.rs"}
        ]
    });
    assert_eq!(
        read_related_target(&sym),
        Some(("validate".to_string(), vec!["src/billing.rs".to_string()]))
    );

    let slice_with_syms = json!({
        "mode": "slice",
        "path": "src/billing.rs",
        "enclosing_symbols": [
            {"name": "compute_fee"},
            {"name": "round_cents"},
            {"name": "compute_fee"}
        ]
    });
    assert_eq!(
        read_related_target(&slice_with_syms),
        Some((
            "compute_fee".to_string(),
            vec!["src/billing.rs".to_string(), "round_cents".to_string()]
        ))
    );

    let slice_no_syms = json!({
        "mode": "slice",
        "path": "src/billing.rs",
        "enclosing_symbols": []
    });
    assert_eq!(
        read_related_target(&slice_no_syms),
        Some(("billing".to_string(), vec!["src/billing.rs".to_string()]))
    );

    let outline = json!({"mode": "outline_first", "path": "src/billing.rs"});
    assert_eq!(
        read_related_target(&outline),
        Some(("billing".to_string(), vec!["src/billing.rs".to_string()]))
    );

    let small = json!({"mode": "file_slice", "path": "src/tiny.rs"});
    assert_eq!(
        read_related_target(&small),
        Some(("tiny".to_string(), vec!["src/tiny.rs".to_string()]))
    );

    let fallback = json!({"mode": "fallback", "indexed": false, "path": "missing.rs"});
    assert_eq!(read_related_target(&fallback), None);
}

#[test]
fn attach_bounded_related_omits_empty_and_trims_to_budget() {
    let mut base = json!({"mode": "symbol", "symbols": [{"name": "f"}]});
    attach_bounded_related(
        &mut base,
        json!({"memory": [], "library": []}),
        MAX_RESPONSE,
    );
    assert!(base.get("related").is_none());

    let rich = json!({
        "memory": [
            {"id": 1, "text": "first memory", "match": "anchor"},
            {"id": 2, "text": "second memory", "match": "text"}
        ],
        "library": [
            {"path": "docs/a.md", "line": 1, "heading": "A", "text": "doc hit one"},
            {"path": "docs/b.md", "line": 2, "heading": "B", "text": "doc hit two"}
        ]
    });
    let mut fits = base.clone();
    let size = attach_bounded_related(&mut fits, rich.clone(), MAX_RESPONSE);
    assert_eq!(fits["related"], rich);
    assert_eq!(size, Some(serde_json::to_vec(&fits).unwrap().len()));
    let mut empty = json!({});
    let size = attach_bounded_related(&mut empty, rich.clone(), MAX_RESPONSE);
    assert_eq!(size, Some(serde_json::to_vec(&empty).unwrap().len()));

    // Tight budget drops library hits first before dropping memory hits.
    let one_mem = json!({
        "mode": "symbol",
        "symbols": [{"name": "f"}],
        "related": {"memory": [{"id": 1, "text": "first memory", "match": "anchor"}], "library": []}
    });
    let tight_budget = serde_json::to_vec(&one_mem).unwrap().len();
    let mut tight = base.clone();
    let size = attach_bounded_related(&mut tight, rich.clone(), tight_budget);
    assert_eq!(size, Some(serde_json::to_vec(&tight).unwrap().len()));
    assert_eq!(tight["related"]["memory"].as_array().unwrap().len(), 1);
    assert_eq!(tight["related"]["library"].as_array().unwrap().len(), 0);
    assert!(serde_json::to_vec(&tight).unwrap().len() <= tight_budget);

    // If even one entry exceeds budget, `"related"` is omitted rather than busting the cap.
    let tiny_budget = serde_json::to_vec(&base).unwrap().len() + 5;
    let mut tiny = base.clone();
    assert_eq!(attach_bounded_related(&mut tiny, rich, tiny_budget), None);
    assert!(tiny.get("related").is_none());
    assert!(serde_json::to_vec(&tiny).unwrap().len() <= tiny_budget);
}

#[test]
fn trim_read_value_to_budget_caps_three_large_outline_files() {
    let make_outline_doc = |name: &str| -> Value {
        let outline: Vec<Value> = (0..80)
            .map(|i| {
                json!({
                    "name": format!("{name}_symbol_{i}"),
                    "kind": "function",
                    "line": i * 10 + 1,
                    "signature": format!("fn {name}_symbol_{i}(arg: usize) -> Result<(), Error>")
                })
            })
            .collect();
        json!({
            "file": name,
            "outline": outline,
            "graph": { "callers": ["a", "b", "c"], "callees": ["d", "e", "f"] }
        })
    };

    let items = vec![
        ("engine.py".to_string(), make_outline_doc("engine")),
        ("settlement.py".to_string(), make_outline_doc("settlement")),
        ("dashboard.ts".to_string(), make_outline_doc("dashboard")),
    ];
    let lens: Vec<usize> = items
        .iter()
        .map(|(_, v)| serde_json::to_string(v).unwrap().len())
        .collect();
    let overhead = 200 + items.iter().map(|(item, _)| item.len() + 48).sum::<usize>();
    let budgets = compute_water_fill_budgets(&lens, 8_400usize.saturating_sub(overhead));
    let mut results = Vec::new();
    let mut truncated = false;
    for (i, (item, mut val)) in items.into_iter().enumerate() {
        if trim_read_value_to_budget(&mut val, budgets[i]) {
            truncated = true;
        }
        results.push(json!({ "target": item, "result": val }));
    }
    let payload = json!({
        "batch": true,
        "op": "read",
        "results": results,
        "truncated": truncated,
    });
    let serialized = serde_json::to_string(&payload).unwrap();
    assert!(serialized.len() <= 8_400, "len={}", serialized.len());
    assert!(truncated);
    assert_eq!(payload["results"].as_array().unwrap().len(), 3);
}

#[test]
fn pack_outline_batch_honors_cap_with_long_targets_huge_first_line_and_suffix() {
    let huge_first_line = format!("1-200 fn {}", "a".repeat(9_500));
    let single_huge = vec![footnote_code::OutlineBatchEntry {
        target: format!("src/very/long/path/{}/huge.rs", "segment/".repeat(20)),
        lines: vec![huge_first_line, "201-220 fn second".into()],
        total_symbols: 42,
    }];
    let payload = pack_outline_batch(&single_huge, 8_400);
    let serialized = serde_json::to_string(&payload).unwrap();
    assert!(
        serialized.len() <= 8_400,
        "huge single outline len={}",
        serialized.len()
    );
    assert_eq!(payload["truncated"], true);

    let many_long_targets: Vec<footnote_code::OutlineBatchEntry> = (0..25)
        .map(|i| footnote_code::OutlineBatchEntry {
            target: format!(
                "packages/service-{i:02}/{}/mod.rs",
                "nested_dir/".repeat(30)
            ),
            lines: (0..20)
                .map(|j| format!("{}-{} fn item_{i}_{j}", j * 5 + 1, j * 5 + 4))
                .collect(),
            total_symbols: 20,
        })
        .collect();
    let payload = pack_outline_batch(&many_long_targets, 8_400);
    let serialized = serde_json::to_string(&payload).unwrap();
    assert!(
        serialized.len() <= 8_400,
        "long-target outline batch len={}",
        serialized.len()
    );
    assert_eq!(payload["truncated"], true);
}

#[test]
fn pack_value_batch_accounts_for_wrapper_and_trims_oversized_first_symbol_and_impact() {
    let run_pack = |op: &str, items: Vec<(String, Value)>| -> Value {
        let targets: Vec<String> = items.iter().map(|(t, _)| t.clone()).collect();
        let mut by_target: std::collections::VecDeque<Value> =
            items.into_iter().map(|(_, v)| v).collect();
        collect_value_batch(op, &targets, 8_400, |_| {
            Ok(by_target.pop_front().expect("item"))
        })
        .unwrap()
    };

    let oversized_sym = json!({
        "mode": "symbol",
        "symbols": [{
            "name": "huge_handler",
            "kind": "function",
            "path": "src/engine.rs",
            "lines": [1, 400],
            "body": "let x = 1;\n".repeat(1_200),
        }],
        "stale": []
    });
    let p_sym = run_pack(
        "symbol",
        vec![("src/engine.rs::huge_handler".into(), oversized_sym)],
    );
    let s_sym = serde_json::to_string(&p_sym).unwrap();
    assert!(s_sym.len() <= 8_400, "oversized symbol len={}", s_sym.len());
    assert_eq!(p_sym["truncated"], true);

    let callers: Vec<Value> = (0..180)
            .map(|i| json!({"name": format!("caller_{i}"), "path": format!("src/mod_{i}/file.rs"), "line": i + 1}))
            .collect();
    let files: Vec<String> = (0..180).map(|i| format!("src/mod_{i}/file.rs")).collect();
    let oversized_impact = json!({
        "symbol": "route_batch",
        "callers": callers,
        "tests": [],
        "files": files,
        "blocks": ["src/mod_0"],
        "radius": [{"name": "route_batch", "callers": 180}]
    });
    let p_imp = run_pack("impact", vec![("route_batch".into(), oversized_impact)]);
    let s_imp = serde_json::to_string(&p_imp).unwrap();
    assert!(s_imp.len() <= 8_400, "oversized impact len={}", s_imp.len());
    assert_eq!(p_imp["truncated"], true);

    // Wrapper overhead for many medium-sized items must also stay <= 8,400 bytes.
    let many_items: Vec<(String, Value)> = (0..20)
            .map(|i| {
                (
                    format!("src/{}/sym_{i}", "nested/".repeat(25)),
                    json!({
                        "symbols": [{"name": format!("sym_{i}"), "path": "a.rs", "body": "x".repeat(420)}],
                        "stale": []
                    }),
                )
            })
            .collect();
    let p_many = run_pack("symbol", many_items);
    let s_many = serde_json::to_string(&p_many).unwrap();
    assert!(
        s_many.len() <= 8_400,
        "multi-item wrapper len={}",
        s_many.len()
    );
}

#[test]
fn pack_search_sections_exact_17b_suffix_and_zero_budget_cap() {
    let sections: Vec<String> = (0..10)
        .map(|i| {
            format!("=== pat_{i} ===\n")
                + &format!("src/file_{i}.py\n  10 let value = \"quote_{i}\";\n").repeat(60)
        })
        .collect();
    let p = pack_search_sections(sections, 8_400);
    let serialized = serde_json::to_string(&p).unwrap();
    assert!(
        serialized.len() <= 8_400,
        "10-section escaped len={}",
        serialized.len()
    );
    assert!(p["text"].as_str().unwrap().len() <= 8_400);
    assert_eq!(p["truncated"], true);

    // 500 sections at 8,400 B gives budget=16 < 19 so no stub leaks per section.
    let five_hundred: Vec<String> = (0..500)
        .map(|i| format!("=== p_{i} ===\n{}", "match line\n".repeat(10)))
        .collect();
    let p_500 = pack_search_sections(five_hundred, 8_400);
    let s_500 = serde_json::to_string(&p_500).unwrap();
    assert!(s_500.len() <= 8_400, "500-section len={}", s_500.len());
    assert_eq!(p_500["text"], "");
    assert_eq!(p_500["truncated"], true);

    // 100 sections with small budget = 80 B yields per-section budget == 0.
    let zero_budget_secs: Vec<String> = (0..100)
        .map(|i| format!("=== p_{i} ===\nmatch\n"))
        .collect();
    let p_zero = pack_search_sections(zero_budget_secs, 80);
    let s_zero = serde_json::to_string(&p_zero).unwrap();
    assert!(s_zero.len() <= 80, "zero-budget len={}", s_zero.len());
    assert_eq!(p_zero["text"], "");
    assert_eq!(p_zero["truncated"], true);
}

#[test]
fn trim_read_value_to_budget_trims_nested_symbol_bodies_before_dropping_symbols() {
    let mut val = json!({
        "mode": "symbol",
        "symbols": [
            {
                "name": "alpha",
                "path": "src/a.rs",
                "lines": [1, 150],
                "body": "fn alpha() {}\n".repeat(400),
                "preview": "fn alpha_prev()\n".repeat(40),
                "callers": [{"name": "c1", "path": "x.rs"}, {"name": "c2", "path": "y.rs"}],
                "callees": [{"name": "d1", "path": "z.rs"}],
                "guessed_callers": [{"name": "g1", "path": "w.rs"}]
            },
            {
                "name": "beta",
                "path": "src/b.rs",
                "lines": [10, 160],
                "body": "fn beta() {}\n".repeat(400),
                "callers": [],
                "callees": []
            }
        ],
        "stale": []
    });
    let trimmed = trim_read_value_to_budget(&mut val, 2_000);
    assert!(trimmed);
    let serialized = serde_json::to_string(&val).unwrap();
    assert!(serialized.len() <= 2_000, "len={}", serialized.len());
    assert_eq!(val["truncated"], true);
    assert_eq!(
        val["symbols"].as_array().unwrap().len(),
        2,
        "nested symbol bodies should be trimmed before dropping symbols: {val}"
    );

    // Tighter budget pops nested edge lists while still keeping symbols when possible,
    // and preserves accumulated `omitted` across repeated trims.
    let mut impact_val = json!({
        "symbol": "hub",
        "found": [{"kind": "fn", "path": "src/hub.rs"}, {"kind": "fn", "path": "src/hub2.rs"}],
        "tests": [{"name": "t1", "path": "tests/t1.rs"}, {"name": "t2", "path": "tests/t2.rs"}],
        "memories": [{"id": 1, "text": "important fact ".repeat(30)}, {"id": 2, "text": "fact 2 ".repeat(30)}],
        "omitted": 3
    });
    assert!(trim_read_value_to_budget(&mut impact_val, 260));
    assert!(serde_json::to_string(&impact_val).unwrap().len() <= 260);
    assert!(impact_val["omitted"].as_u64().unwrap() > 3);
}

#[test]
fn trim_read_value_to_budget_preserves_popped_edge_truncation_counts_under_budget() {
    let callers: Vec<Value> = (0..8)
            .map(|i| json!({"name": format!("caller_{i}"), "path": format!("src/c{i}.rs"), "lines": [10 + i]}))
            .collect();
    let callees: Vec<Value> = (0..5)
            .map(|i| json!({"name": format!("callee_{i}"), "path": format!("src/d{i}.rs"), "lines": [20 + i]}))
            .collect();
    let mut val = json!({
        "root": "repo",
        "symbols": [{
            "name": "hub",
            "path": "src/hub.rs",
            "lines": [1, 30],
            "callers": callers,
            "callees": callees,
        }],
        "stale": []
    });
    let full_len = serde_json::to_string(&val).unwrap().len();
    let tight = full_len.saturating_sub(140);
    assert!(trim_read_value_to_budget(&mut val, tight));
    let after_len = serde_json::to_string(&val).unwrap().len();
    assert!(after_len <= tight, "after_len={after_len} tight={tight}");
    let sym = &val["symbols"][0];
    assert!(sym["callees"].as_array().unwrap().len() < 5, "{sym}");
    assert_eq!(sym["more_callees"], true, "{sym}");
    assert_eq!(sym["total_callees"], 5, "{sym}");

    // Tighter still pops callers too while preserving existing upstream total_callers when set.
    let callers2: Vec<Value> = (0..6)
            .map(|i| json!({"name": format!("caller_{i}"), "path": format!("src/c{i}.rs"), "lines": [10 + i]}))
            .collect();
    let mut pre_truncated = json!({
        "root": "repo",
        "symbols": [{
            "name": "hub",
            "path": "src/hub.rs",
            "lines": [1, 30],
            "callers": callers2,
            "callees": [],
            "more_callers": true,
            "total_callers": 14,
        }],
        "stale": []
    });
    assert!(trim_read_value_to_budget(&mut pre_truncated, 300));
    assert!(serde_json::to_string(&pre_truncated).unwrap().len() <= 300);
    assert_eq!(
        pre_truncated["symbols"][0]["more_callers"], true,
        "{pre_truncated}"
    );
    assert_eq!(
        pre_truncated["symbols"][0]["total_callers"], 14,
        "{pre_truncated}"
    );
}

#[test]
fn clamp_batch_payload_terminates_cleanly_on_empty_body_and_utf8_boundaries() {
    // Empty string `"body": ""` with un-trimmable metadata exceeding max_bytes must not loop infinitely.
    let empty_body_doc = json!({
        "mode": "file_slice",
        "path": "src/empty_ish.rs",
        "body": "",
        "hint": "x".repeat(200),
        "stale": false
    });
    let clamped = collect_value_batch("read", &["src/empty_ish.rs".into()], 120, |_| {
        Ok(empty_body_doc.clone())
    })
    .unwrap();
    assert!(serde_json::to_string(&clamped).unwrap().len() <= 120);
    assert_eq!(clamped["truncated"], true);

    // Multi-item pack_read_batch with long targets stays strictly <= 8,400 bytes.
    let items: Vec<(String, Value)> = (0..15)
        .map(|i| {
            (
                format!("packages/p{i}/{}/f.rs", "sub/".repeat(25)),
                json!({"mode": "file_slice", "body": "é🚀\n".repeat(400), "stale": false}),
            )
        })
        .collect();
    let read_batch = pack_read_batch(items, false, 8_400);
    assert!(serde_json::to_string(&read_batch).unwrap().len() <= 8_400);
    assert_eq!(read_batch["truncated"], true);

    // Multi-byte UTF-8 boundary check for truncate_utf8_for_json.
    let utf8 = "é🚀é🚀\n\"quoted\"\\slash";
    for cap in 0..=30 {
        let cut = truncate_utf8_for_json(utf8, cap);
        assert!(json_inner_len(cut) <= cap);
        assert!(utf8.is_char_boundary(cut.len()));
    }
}

#[test]
fn pack_read_batch_hoists_single_graph_metadata_and_drops_on_tight_budget() {
    let graph = json!({"origin": "compiler", "stale": false});
    let items = vec![
        (
            "src/a.py".into(),
            json!({"mode": "file_slice", "body": "a = 1\n", "graph": graph}),
        ),
        (
            "src/b.py".into(),
            json!({"mode": "file_slice", "body": "b = 2\n", "graph": graph}),
        ),
    ];
    let packed = pack_read_batch(items.clone(), false, 12_000);
    assert_eq!(packed["graph"], graph);
    assert!(packed["results"][0]["result"].get("graph").is_none());
    assert!(packed["results"][1]["result"].get("graph").is_none());
    assert_eq!(packed["truncated"], false);

    // Tight budget drops top-level graph metadata without truncating items unnecessarily.
    let tight = pack_read_batch(items, false, 175);
    assert!(tight.get("graph").is_none(), "{tight}");
    assert!(serde_json::to_string(&tight).unwrap().len() <= 175);
}

#[test]
fn trim_read_value_to_budget_strips_caller_snippets_before_primary_body() {
    let mut val = json!({
        "root": "repo",
        "origin": "compiler",
        "symbols": [{
            "name": "target",
            "body": "fn target() { 1 + 2 }",
            "callers": [
                {
                    "name": "caller_a",
                    "path": "src/a.rs",
                    "lines": [10],
                    "snippet": "let x = target();\n".repeat(40),
                    "snippet_lines": [8, 12]
                },
                {
                    "name": "caller_b",
                    "path": "src/b.rs",
                    "lines": [20],
                    "snippet": "let y = target();\n".repeat(40),
                    "snippet_lines": [18, 22]
                }
            ]
        }],
        "stale": []
    });
    assert!(trim_read_value_to_budget(&mut val, 500));
    let serialized = serde_json::to_string(&val).unwrap();
    assert!(serialized.len() <= 500, "len={}", serialized.len());
    assert_eq!(val["truncated"], true);
    assert_eq!(val["symbols"][0]["body"], "fn target() { 1 + 2 }");
    let callers = val["symbols"][0]["callers"].as_array().unwrap();
    assert!(callers.iter().all(|c| c.get("snippet").is_none()));
    assert!(callers.iter().all(|c| c.get("snippet_lines").is_none()));

    assert_eq!(optional_bool_opt(&json!({}), "callers").unwrap(), None);
    assert_eq!(
        optional_bool_opt(&json!({"callers": true}), "callers").unwrap(),
        Some(true)
    );
    assert!(optional_bool_opt(&json!({"callers": "yes"}), "callers").is_err());
}

#[test]
fn code_tool_rejects_symlinked_root_and_canonicalizes_parent_segments() {
    let t = tempfile::tempdir().unwrap();
    let real = t.path().join("real_repo");
    let sub = real.join("sub");
    std::fs::create_dir_all(&sub).unwrap();

    let linked = t.path().join("linked_repo");
    let created = {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&linked)
                .arg(&real)
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real, &linked).is_ok()
        }
    };
    assert!(created, "creating directory link failed");

    let err = code_tool(
        &json!({"root": linked, "op": "map"}),
        &super::super::SessionMeta::default(),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("symlinks/reparse points"),
        "symlinked root must be rejected by no_links: {err:#}"
    );

    let non_canonical = sub.join("..");
    let resolved = resolve_mcp_root(&json!({"root": non_canonical}), None).unwrap();
    let expected = app::canonical(&real).unwrap();
    assert_eq!(resolved, expected);
    assert_eq!(
        app::code_db_in(t.path(), &resolved).unwrap(),
        app::code_db_in(t.path(), &expected).unwrap()
    );
}

#[test]
fn io_and_refactor_read_the_main_repos_db_from_a_linked_worktree() {
    let t = tempfile::tempdir().unwrap();
    let state = t.path().join("state");
    let main_repo = t.path().join("main-repo");
    let wt_git = main_repo.join(".git").join("worktrees").join("wt1");
    let wt_root = t.path().join("wt1");
    std::fs::create_dir_all(&wt_git).unwrap();
    std::fs::create_dir_all(&wt_root).unwrap();
    std::fs::write(
        wt_root.join(".git"),
        format!("gitdir: {}\n", wt_git.display()),
    )
    .unwrap();
    std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        wt_git.join("gitdir"),
        format!("{}\n", wt_root.join(".git").display()),
    )
    .unwrap();
    let main_db = app::code_db_in(&state, &main_repo).unwrap();
    std::fs::create_dir_all(main_db.parent().unwrap()).unwrap();
    std::fs::write(&main_db, b"main-db").unwrap();
    assert_eq!(read_db_in(&state, &wt_root), Some(main_db));
}

#[test]
fn run_git_readonly_blocks_no_index_paginate_and_outside_pathspecs() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    let outside = t.path().join("outside.txt");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(&outside, "SECRET_OUTSIDE_CONTENT\n").unwrap();
    let run = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    run(&["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
    run(&["add", "a.txt"]);
    run(&["commit", "--no-gpg-sign", "-qm", "init"]);

    let outside_str = outside.display().to_string();
    let null_dev = if cfg!(windows) { "NUL" } else { "/dev/null" };
    for bad in [
        format!("diff --no-index -- {null_dev} {outside_str}"),
        "diff --paginate".to_string(),
        "diff -- ../outside.txt".to_string(),
        "diff -- /etc/hosts".to_string(),
        "diff -- :(top)../outside.txt".to_string(),
        format!("diff {null_dev} ../outside.txt"),
        format!("status -- {outside_str}"),
    ] {
        let res = run_git_readonly(&repo, &bad);
        assert!(
            res.is_err(),
            "run_git_readonly must refuse `{bad}`, got: {res:?}"
        );
    }
}

#[test]
fn scan_file_hits_respects_max_bytes_and_rejects_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big.txt");
    let mut content = vec![b'a'; 1_048_577];
    content[..6].copy_from_slice(b"needle");
    std::fs::write(&big, &content).unwrap();

    let re = regex::Regex::new("needle").unwrap();
    let res = [Some(&re)];
    let reads = std::sync::atomic::AtomicUsize::new(0);
    let hits = scan_file_hits(&big, &res, 10, &reads);
    assert!(
        hits[0].is_empty(),
        "scan_file_hits must skip files exceeding MAX_FILE_BYTES"
    );

    let target = dir.path().join("real.txt");
    std::fs::write(&target, "needle\n").unwrap();
    let sym = dir.path().join("sym.txt");
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&target, &sym).is_ok();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&target, &sym).is_ok();
    if linked {
        let sym_hits = scan_file_hits(&sym, &res, 10, &reads);
        assert!(
            sym_hits[0].is_empty(),
            "scan_file_hits must refuse symlinked files"
        );
    }
}

#[test]
fn trim_read_value_to_budget_preserves_more_counts_after_outer_symbol_prune() {
    let mut val = json!({
        "symbols": [
            {
                "name": "alpha",
                "callers": [{"name": "c1"}, {"name": "c2"}, {"name": "c3"}]
            },
            {
                "name": "beta",
                "signature": "x".repeat(200),
                "callers": [{"name": "b1"}]
            }
        ]
    });
    let sym0_only_len = serde_json::to_string(&json!({
        "truncated": true,
        "omitted": 1,
        "symbols": [{
            "name": "alpha",
            "callers": [],
            "more_callers": true,
            "total_callers": 3
        }]
    }))
    .unwrap()
    .len();
    assert!(trim_read_value_to_budget(&mut val, sym0_only_len + 8));
    let syms = val["symbols"].as_array().unwrap();
    assert_eq!(syms.len(), 1);
    assert_eq!(syms[0]["more_callers"], json!(true));
    assert_eq!(syms[0]["total_callers"], json!(3));
}

#[cfg(feature = "memory")]
#[test]
fn joined_code_filters_graphs_to_caller_project_and_never_derives_scope() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let alpha = dir.path().join("alpha");
    let beta = dir.path().join("beta");
    std::fs::create_dir_all(alpha.join("src")).unwrap();
    std::fs::create_dir_all(beta.join("src")).unwrap();
    for repo in [&alpha, &beta] {
        let status = footnote_core::git_command(repo)
            .unwrap()
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
    }
    std::fs::write(
            alpha.join("src/main.rs"),
            "pub fn parse(alpha_arg: i32) { alpha_only_helper(alpha_arg); }\npub fn alpha_only_helper(_x: i32) {}\n",
        )
        .unwrap();
    std::fs::write(
            beta.join("src/main.rs"),
            "pub fn parse(beta_arg: i32) { beta_only_helper(beta_arg); }\npub fn beta_only_helper(_x: i32) {}\n",
        )
        .unwrap();

    let alpha_db = app::code_db_in(&state, &alpha).unwrap();
    let beta_db = app::code_db_in(&state, &beta).unwrap();
    std::fs::create_dir_all(alpha_db.parent().unwrap()).unwrap();
    footnote_code::index(&alpha, &alpha_db).unwrap();
    footnote_code::index(&beta, &beta_db).unwrap();

    let mem_path = state.join("memory.db");
    let mut mem = app::open(&mem_path, true).unwrap();
    let saved = crate::memory::remember(
        &mut mem,
        &json!([
            {
                "text": "alpha-parse-memory on src/main.rs `parse`",
                "kind": "fix",
                "scope": "alpha",
                "observed_at": "2026-12-01",
                "code": ["parse", "src/main.rs"]
            },
            {
                "text": "beta-parse-memory on src/main.rs `parse`",
                "kind": "fix",
                "scope": "beta",
                "observed_at": "2026-12-05",
                "code": ["parse", "src/main.rs"]
            },
            {
                "text": "global-parse-memory on src/main.rs `parse`",
                "kind": "fact",
                "scope": "global",
                "observed_at": "2026-12-02",
                "code": ["parse", "src/main.rs"]
            },
            {
                "text": "personal-parse-memory on src/main.rs `parse`",
                "kind": "fix",
                "scope": "personal",
                "observed_at": "2026-12-06",
                "code": ["parse", "src/main.rs"]
            }
        ]),
        &[],
        "cli",
    )
    .unwrap();
    let stored = saved["stored"].as_array().unwrap();
    let alpha_id = stored[0]["id"].as_i64().unwrap();
    let beta_id = stored[1]["id"].as_i64().unwrap();
    let global_id = stored[2]["id"].as_i64().unwrap();
    let personal_id = stored[3]["id"].as_i64().unwrap();

    // 1. Caller project "alpha" gets only alpha graph symbols and alpha/global memory links.
    let by_sym = joined_code(&state, Some(&mem), "parse", 10, Some("alpha")).unwrap();
    let sym_raw = serde_json::to_string(&by_sym).unwrap();
    assert_eq!(by_sym["state"], "ok", "{by_sym}");
    assert!(sym_raw.contains("alpha_arg"), "{sym_raw}");
    assert!(
        !sym_raw.contains("beta_arg"),
        "beta symbol leaked into alpha query: {sym_raw}"
    );
    let sym_ids: Vec<i64> = by_sym["results"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["links"]["memory_ids"].as_array().into_iter().flatten())
        .filter_map(Value::as_i64)
        .collect();
    assert!(sym_ids.contains(&alpha_id), "{by_sym}");
    assert!(sym_ids.contains(&global_id), "{by_sym}");
    assert!(!sym_ids.contains(&beta_id), "beta memory leaked: {by_sym}");
    assert!(
        !sym_ids.contains(&personal_id),
        "personal memory leaked: {by_sym}"
    );

    let by_file = joined_code(&state, Some(&mem), "src/main.rs", 10, Some("alpha")).unwrap();
    let file_raw = serde_json::to_string(&by_file).unwrap();
    assert_eq!(by_file["state"], "ok", "{by_file}");
    assert!(file_raw.contains("alpha_only_helper"), "{file_raw}");
    assert!(
        !file_raw.contains("beta_only_helper"),
        "beta file symbols leaked into alpha query: {file_raw}"
    );
    let file_ids: Vec<i64> = by_file["results"]
        .as_array()
        .unwrap()
        .iter()
        .chain(by_file["blocks"].as_array().into_iter().flatten())
        .flat_map(|r| r["links"]["memory_ids"].as_array().into_iter().flatten())
        .filter_map(Value::as_i64)
        .collect();
    assert!(file_ids.contains(&alpha_id), "{by_file}");
    assert!(file_ids.contains(&global_id), "{by_file}");
    assert!(
        !file_ids.contains(&beta_id),
        "beta memory leaked: {by_file}"
    );
    assert!(
        !file_ids.contains(&personal_id),
        "personal memory leaked: {by_file}"
    );

    // 2. Missing, blank, or unmatched caller project returns empty with zero graph or memory leaks.
    for bad_proj in [None, Some(""), Some("   "), Some("unknown")] {
        let empty = joined_code(&state, Some(&mem), "parse", 10, bad_proj).unwrap();
        assert_eq!(empty["state"], "empty", "project={bad_proj:?}: {empty}");
        assert_eq!(empty["results"], json!([]), "project={bad_proj:?}: {empty}");
        let empty_raw = serde_json::to_string(&empty).unwrap();
        assert!(!empty_raw.contains("beta_arg"), "{empty_raw}");
        assert!(!empty_raw.contains("alpha_arg"), "{empty_raw}");
        assert!(!empty_raw.contains("beta-parse-memory"), "{empty_raw}");
    }
}

#[cfg(not(feature = "memory"))]
#[test]
fn joined_code_filters_graphs_without_memory_feature() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let alpha = dir.path().join("alpha");
    let beta = dir.path().join("beta");
    std::fs::create_dir_all(alpha.join("src")).unwrap();
    std::fs::create_dir_all(beta.join("src")).unwrap();
    for repo in [&alpha, &beta] {
        let status = footnote_core::git_command(repo)
            .unwrap()
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
    }
    std::fs::write(
            alpha.join("src/main.rs"),
            "pub fn parse(alpha_arg: i32) { alpha_only_helper(alpha_arg); }\npub fn alpha_only_helper(_x: i32) {}\n",
        )
        .unwrap();
    std::fs::write(
            beta.join("src/main.rs"),
            "pub fn parse(beta_arg: i32) { beta_only_helper(beta_arg); }\npub fn beta_only_helper(_x: i32) {}\n",
        )
        .unwrap();

    let alpha_db = app::code_db_in(&state, &alpha).unwrap();
    let beta_db = app::code_db_in(&state, &beta).unwrap();
    std::fs::create_dir_all(alpha_db.parent().unwrap()).unwrap();
    footnote_code::index(&alpha, &alpha_db).unwrap();
    footnote_code::index(&beta, &beta_db).unwrap();

    let by_file = joined_code(&state, None, "src/main.rs", 10, Some("alpha")).unwrap();
    let file_raw = serde_json::to_string(&by_file).unwrap();
    assert_eq!(by_file["state"], "ok", "{by_file}");
    assert!(file_raw.contains("alpha_only_helper"), "{file_raw}");
    assert!(
        !file_raw.contains("beta_only_helper"),
        "beta file symbols leaked without memory feature: {file_raw}"
    );

    for bad_proj in [None, Some(""), Some("   "), Some("unknown")] {
        let empty = joined_code(&state, None, "parse", 10, bad_proj).unwrap();
        assert_eq!(empty["state"], "empty", "project={bad_proj:?}: {empty}");
        assert_eq!(empty["results"], json!([]), "project={bad_proj:?}: {empty}");
    }
}

#[test]
fn a_batch_refuses_the_arguments_a_single_target_refuses() {
    let t = tempfile::tempdir().unwrap();
    let batch = ["a".to_string()];
    let number = |_: &str, _: u64, default: u64| Ok(default as usize);
    let run = |op: &str, args: serde_json::Value| {
        code_batch(t.path(), op, &batch, &args, &number)
            .unwrap_err()
            .to_string()
    };
    assert!(run("impact", json!({"base": "main"})).contains("`base` applies only to diff impact"));
    assert_eq!(
        run("symbol", json!({"body": true, "targeted": true})),
        "use only one of `body` and `targeted`"
    );
}

#[test]
fn impact_truncation_note_emits_narrowing_hint_only_when_truncated() {
    let mut trunc = json!({
        "found": [{"kind": "function", "path": "a.rs"}, {"kind": "function", "path": "b.rs"}],
        "found_total": 12,
        "truncated": true,
    });
    annotate_impact_truncation(&mut trunc);
    let note = trunc["note"].as_str().expect("truncated impact has note");
    assert!(note.contains("2 of 12"), "note={note}");
    assert!(note.contains("path::name"), "note={note}");
    assert!(note.contains("Owner::name"), "note={note}");

    let mut exact = json!({
        "found": [{"kind": "function", "path": "a.rs"}],
        "found_total": 1,
        "truncated": false,
    });
    annotate_impact_truncation(&mut exact);
    assert!(exact.get("note").is_none(), "unexpected note: {exact}");

    let mut callers_capped = json!({
        "found": [{"kind": "function", "path": "a.rs"}],
        "found_total": 1,
        "truncated": true,
    });
    annotate_impact_truncation(&mut callers_capped);
    let note = callers_capped["note"]
        .as_str()
        .expect("callers-capped impact has note");
    assert!(!note.contains("matching definitions"), "note={note}");
    assert!(!note.contains("path::name"), "note={note}");
    assert!(note.contains("limit"), "note={note}");
}

/// #1112: `log.showSignature` and `gpg.program` in a repository's own config must not start a program.
#[test]
fn git_queries_never_run_the_repository_signature_program() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| -> String {
        let out = footnote_core::git_command(root)
            .unwrap()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q"]);
    let tree = git(&["write-tree"]);
    std::fs::write(
        root.join("commit.txt"),
        format!(
            "tree {tree}\nauthor t <t@example.invalid> 1700000000 +0000\n\
             committer t <t@example.invalid> 1700000000 +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n \n AAAA\n -----END PGP SIGNATURE-----\n\n\
             fix: signed commit\n"
        ),
    )
    .unwrap();
    let sha = git(&["hash-object", "-w", "-t", "commit", "commit.txt"]);
    git(&["update-ref", "HEAD", &sha]);

    let marker = root.join("pwned");
    #[cfg(windows)]
    let program = {
        let program = root.join("fake-gpg.cmd");
        std::fs::write(&program, "@echo ran>\"%~dp0pwned\"\r\n@exit /b 1\r\n").unwrap();
        program
    };
    #[cfg(unix)]
    let program = {
        use std::os::unix::fs::PermissionsExt;
        let program = root.join("fake-gpg.sh");
        std::fs::write(
            &program,
            "#!/bin/sh\necho ran > \"$(dirname \"$0\")/pwned\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    };
    let program = program.to_str().unwrap();
    git(&["config", "log.showSignature", "true"]);
    git(&["config", "gpg.program", program]);
    git(&["config", "gpg.openpgp.program", program]);

    // Positive control: a later `-c` wins, and the fixture really starts the program.
    let setting = format!("gpg.program={program}");
    git(&["-c", &setting, "log", "-n", "1", "--format=%G?"]);
    assert!(
        marker.exists(),
        "fixture never starts the signature program"
    );
    std::fs::remove_file(&marker).unwrap();

    let mut ran = Vec::new();
    for query in [
        "log -n 1",
        "log -n 1 --format=%G?",
        "show -s HEAD",
        "branch --list --format=%(signature:grade)",
    ] {
        let _ = run_git_readonly(root, query);
        if std::fs::remove_file(&marker).is_ok() {
            ran.push(query);
        }
    }
    assert!(ran.is_empty(), "signature program ran for {ran:?}");
    let log = run_git_readonly(root, "log -n 1").unwrap();
    assert!(log.contains("fix: signed commit"), "{log}");
}

#[test]
fn git_search_refuses_signature_placeholders_in_formats() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| {
        let out = footnote_core::git_command(root)
            .unwrap()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
    };
    git(&["init", "-q"]);
    git(&[
        "commit",
        "--no-gpg-sign",
        "--allow-empty",
        "-qm",
        "subject_1112",
    ]);

    for query in [
        "log --format=%G?",
        "log --pretty=%GS",
        "log --format=%H%x09%GK",
        "log --format=tformat:%GP",
        "log --format=%+GG",
        "log --format=%-GF",
        "log --format=%%%G?",
        "log --format=%+%G?",
        "log -p --format=%G?",
        "log --stat --pretty=%GT",
        "show --format=%G?",
        "show -s --format=%G",
        "show --name-only --pretty=%GS",
    ] {
        let err = run_git_readonly(root, query).expect_err(query).to_string();
        assert!(err.contains("signature placeholder"), "{query}: {err}");
    }
    for query in [
        "branch --list --format=%(signature)",
        "branch --list --format=%(*signature:grade)",
        "branch --list --sort=signature",
        "tag --list --format=%(signature:key)",
        "tag --sort=-version:signature:grade",
    ] {
        let err = run_git_readonly(root, query).expect_err(query).to_string();
        assert!(err.contains("signature atom"), "{query}: {err}");
    }

    for (query, expected) in [
        ("log --format=%H%x20%s", "subject_1112"),
        ("show -s --format=%s", "subject_1112"),
        ("log --format=%%G", "%G"),
        ("log --format=%%GS", "%GS"),
        ("log --format=Good:%s", "Good:subject_1112"),
        ("branch --list --format=%(subject)", "subject_1112"),
        ("branch --list --sort=refname", ""),
    ] {
        let out = run_git_readonly(root, query).unwrap();
        assert!(out.contains(expected), "{query} missing {expected}:\n{out}");
    }
    let unquoted = run_git_readonly(root, "log --format=%H %s");
    assert!(
        unquoted.is_err_and(|e| e.to_string().contains("exited with status")),
        "unquoted %s is passed as a pathspec and must surface git's exit status, not a guard refusal"
    );
}

/// #1120: refactor planning must sync the graph first, so edits never land on stale line numbers.
#[test]
fn refactor_plans_against_a_fresh_graph_after_lines_shift() {
    const CHILD: &str = "FOOTNOTE_REFACTOR_FRESH_GRAPH_CHILD";
    if let Some(dir) = std::env::var_os(CHILD) {
        let dir = std::path::PathBuf::from(dir);
        let root = app::canonical(&dir.join("repo")).unwrap();
        let state = crate::state::state_dir().unwrap();
        let db = app::code_db_in(&state, &root).unwrap();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        footnote_code::index(&root, &db).unwrap();
        // Three lines inserted above: line 5 now holds `cache.save()`, the real call moved to line 8.
        std::fs::write(
            root.join("b.py"),
            "from a import Repo\nfrom c import Cache\n\n\ndef run(repo: Repo, cache: Cache):\n    cache.save()\n    repo.save()\n    pass\n",
        )
        .unwrap();
        let out = code_tool(
            &json!({"root": root, "op": "refactor", "target": "a.py:save", "to": "persist"}),
            &super::super::SessionMeta::default(),
        )
        .unwrap();
        let raw = out.to_string();
        let b_lines: Vec<i64> = out["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["path"] == "b.py")
            .flat_map(|f| f["edits"].as_array().unwrap().iter())
            .filter_map(|e| e["line"].as_i64())
            .collect();
        // `repo.save()` moved to line 7; line 6 is `cache.save()` and must stay untouched.
        assert!(
            !b_lines.contains(&6),
            "renamed `cache.save()` on a stale line: {raw}"
        );
        return;
    }
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let init = footnote_core::git_command(&repo)
        .unwrap()
        .args(["init", "-q"])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    std::fs::write(
        repo.join("a.py"),
        "class Repo:\n    def save(self):\n        pass\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("c.py"),
        "class Cache:\n    def save(self):\n        pass\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("b.py"),
        "from a import Repo\nfrom c import Cache\n\n\ndef run(repo: Repo, cache: Cache):\n    repo.save()\n",
    )
    .unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "mcp::code::tests::refactor_plans_against_a_fresh_graph_after_lines_shift",
            "--nocapture",
        ])
        .env(CHILD, t.path())
        .env("FOOTNOTE_STATE_DIR", t.path().join("state"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
