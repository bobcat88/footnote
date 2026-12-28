#[cfg(test)]
mod hook_fast_path_tests {
    use super::super::*;

    #[test]
    fn matches_exactly_the_hook_forms() {
        let none: [&str; 0] = [];
        assert!(matches!(hook_fast_path(&none), Some(None)));
        assert!(matches!(
            hook_fast_path(&["lean"]),
            Some(Some(HookStep::Lean))
        ));
        #[cfg(feature = "memory")]
        assert!(matches!(
            hook_fast_path(&["embed"]),
            Some(Some(HookStep::Embed))
        ));
    }

    #[test]
    fn leaves_everything_else_to_clap() {
        for args in [
            &["--help"][..],
            &["-h"],
            &["--version"],
            &["-V"],
            &["lean", "extra"],
            &["lean", "--help"],
            &["Lean"],
            &["bogus"],
            &[""],
            &["--lean"],
        ] {
            assert!(hook_fast_path(args).is_none(), "{args:?}");
        }
    }

    #[test]
    fn cli_fast_path_handles_version_and_hooks_only() {
        assert!(matches!(
            cli_fast_path(&["--version"]),
            Some(FastPath::Version)
        ));
        assert!(matches!(cli_fast_path(&["-V"]), Some(FastPath::Version)));
        assert!(matches!(
            cli_fast_path(&["hook"]),
            Some(FastPath::Hook(None))
        ));
        assert!(matches!(
            cli_fast_path(&["hook", "lean"]),
            Some(FastPath::Hook(Some(HookStep::Lean)))
        ));
        for args in [
            &["--version", "extra"][..],
            &["-V", "--help"],
            &["status", "--version"],
            &["status", "--memory"],
            &["--help"],
        ] {
            assert!(cli_fast_path(args).is_none(), "{args:?}");
        }
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::super::*;

    /// Flags as letters: m memory, l lean, r remove-rtk, p add-to-path, d `--db` given.
    fn plan(flags: &str) -> InstallPlan {
        install_plan(InstallFlags {
            memory: flags.contains('m'),
            lean: flags.contains('l'),
            remove_rtk: flags.contains('r'),
            add_to_path: flags.contains('p'),
            has_db: flags.contains('d'),
        })
    }

    #[test]
    fn install_without_flags_registers_memory_and_lean() {
        assert_eq!(plan(""), InstallPlan::MemoryAndLean);
        // `--add-to-path` with no target flag is only the PATH entry.
        assert_eq!(plan("p"), InstallPlan::PathOnly);
    }

    #[test]
    fn install_single_flags_pick_one_step() {
        assert_eq!(plan("m"), InstallPlan::Memory);
        assert_eq!(plan("l"), InstallPlan::Lean);
        assert_eq!(plan("r"), InstallPlan::RemoveRtk);
        assert_eq!(plan("d"), InstallPlan::Database);
    }

    #[test]
    fn install_flag_pairs() {
        assert_eq!(plan("ml"), InstallPlan::MemoryAndLean);
        assert_eq!(plan("mlr"), InstallPlan::MemoryAndLean);
        // `--remove-rtk` with `--memory` is the memory step; the rtk removal is not run.
        assert_eq!(plan("mr"), InstallPlan::Memory);
        // Lean wins over `--remove-rtk`, which it applies itself.
        assert_eq!(plan("lr"), InstallPlan::Lean);
    }

    #[test]
    fn install_db_picks_the_corpus_unless_a_flag_narrows_it() {
        assert_eq!(plan("pd"), InstallPlan::Database);
        assert_eq!(plan("md"), InstallPlan::Memory);
        assert_eq!(plan("ld"), InstallPlan::Lean);
        assert_eq!(plan("rd"), InstallPlan::RemoveRtk);
        assert_eq!(plan("mld"), InstallPlan::MemoryAndLean);
    }

    #[test]
    fn install_add_to_path_only_stands_alone_without_other_flags() {
        for others in ["m", "l", "r", "d"] {
            assert_ne!(plan(&format!("{others}p")), InstallPlan::PathOnly);
        }
    }

    /// Parsing the full `Cli` needs the 8 MB stack the command thread gets (#265); a test thread has 2 MB.
    fn needs(args: &[&str]) -> bool {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn_scoped(scope, || {
                    let cli = Cli::try_parse_from(
                        std::iter::once("footnote").chain(args.iter().copied()),
                    )
                    .expect("valid arguments");
                    needs_db(&cli.command, cli.db.is_some())
                })
                .unwrap()
                .join()
                .unwrap()
        })
    }

    #[test]
    fn database_free_commands_skip_the_database() {
        for args in [
            &["status"][..],
            &["status", "--memory"],
            &["install"],
            &["usage"],
            &["config", "get"],
            &["options"],
            &["readiness"],
        ] {
            assert!(!needs(args), "{args:?}");
        }
    }

    #[test]
    fn database_commands_open_it() {
        for args in [
            &["--db", "x.db", "stats"][..],
            &["--db", "x.db", "search", "q"],
            &["--db", "x.db", "get", "1"],
        ] {
            assert!(needs(args), "{args:?}");
        }
    }

    #[cfg(feature = "library")]
    #[test]
    fn index_opens_the_database_only_when_one_is_given() {
        assert!(!needs(&["index", "docs"]));
        assert!(needs(&["--db", "x.db", "index", "docs"]));
    }
}

#[cfg(test)]
mod window_read_tests {
    use super::super::*;

    fn parse_read_table(source: &str, const_name: &str) -> Vec<Vec<String>> {
        let marker = format!("const {const_name}: &[&[&str]] = &[");
        let start = source
            .find(&marker)
            .unwrap_or_else(|| panic!("missing {const_name}"));
        let body = &source[start + marker.len()..];
        let end = body.find("];").expect("unterminated read table");
        body[..end]
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                let inner = line.strip_prefix("&[")?.strip_suffix("],")?;
                let items = inner
                    .split(',')
                    .map(|part| part.trim().trim_matches('"').to_string())
                    .collect::<Vec<_>>();
                Some(items)
            })
            .collect()
    }

    #[test]
    fn window_reads_match_launcher_daemon_reads() {
        let launcher_src = include_str!("../../apps/launcher/src-tauri/src/daemon.rs");
        let launcher_reads = parse_read_table(launcher_src, "READS");
        let engine_reads: Vec<Vec<String>> = WINDOW_READS
            .iter()
            .map(|r| r.iter().map(|s| (*s).to_string()).collect())
            .collect();
        assert_eq!(engine_reads, launcher_reads);
    }

    #[test]
    fn status_memory_is_a_window_read_and_full_status_is_not() {
        let s = |a: &[&str]| a.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert!(is_window_read(&s(&["status", "--memory"])));
        assert!(!is_window_read(&s(&["status"])));
        assert!(!is_window_read(&s(&["status", "--other"])));
    }

    #[cfg(feature = "code")]
    #[test]
    fn linked_worktree_falls_back_to_main_root_code_db_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let main_repo = tmp.path().join("main-repo");
        let wt_git = main_repo.join(".git").join("worktrees").join("wt1");
        let wt_root = tmp.path().join("wt1");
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

        let main_db = super::super::code_db_in(&state, &main_repo).unwrap();
        std::fs::create_dir_all(main_db.parent().unwrap()).unwrap();
        std::fs::write(&main_db, b"main-db").unwrap();

        assert_eq!(
            super::super::worktree_main_root(&wt_root),
            Some(main_repo.clone())
        );
        assert_eq!(
            super::super::resolve_code_db_in(&state, &wt_root).unwrap(),
            main_db
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn linked_worktree_prefers_own_code_db_when_present() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let main_repo = tmp.path().join("main-repo");
        let wt_git = main_repo.join(".git").join("worktrees").join("wt1");
        let wt_root = tmp.path().join("wt1");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt_root).unwrap();
        std::fs::write(
            wt_root.join(".git"),
            "gitdir: ../main-repo/.git/worktrees/wt1\n",
        )
        .unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_git.join("gitdir"),
            format!("{}\n", wt_root.join(".git").display()),
        )
        .unwrap();

        let main_db = super::super::code_db_in(&state, &main_repo).unwrap();
        let wt_db = super::super::code_db_in(&state, &wt_root).unwrap();
        std::fs::create_dir_all(main_db.parent().unwrap()).unwrap();
        std::fs::write(&main_db, b"main-db").unwrap();
        std::fs::write(&wt_db, b"wt-db").unwrap();

        assert_eq!(
            super::super::resolve_code_db_in(&state, &wt_root).unwrap(),
            wt_db
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn regular_repo_has_no_worktree_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let repo = tmp.path().join("regular-repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();

        assert_eq!(super::super::worktree_main_root(&repo), None);
        let expected = super::super::code_db_in(&state, &repo).unwrap();
        assert_eq!(
            super::super::resolve_code_db_in(&state, &repo).unwrap(),
            expected
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn canonical_and_normalize_lexical_collapse_dot_and_parent_segments() {
        let tmp = tempfile::tempdir().unwrap();
        let x = tmp.path().join("x");
        let sub = tmp.path().join("a").join("b");
        std::fs::create_dir_all(&x).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        let expected = super::super::canonical(&x).unwrap();
        let via_parent =
            super::super::canonical(&tmp.path().join("a").join("..").join("x")).unwrap();
        let via_dots =
            super::super::canonical(&sub.join(".").join("..").join("..").join("x")).unwrap();
        assert_eq!(via_parent, expected);
        assert_eq!(via_dots, expected);
        assert!(!via_parent.components().any(|c| matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )));

        let collapsed = super::super::normalize_lexical(
            &tmp.path()
                .join("main-repo")
                .join(".git")
                .join("worktrees")
                .join("wt1")
                .join("..")
                .join(".."),
        );
        assert_eq!(collapsed, tmp.path().join("main-repo").join(".git"));
        assert_eq!(collapsed.file_name(), Some(std::ffi::OsStr::new(".git")));
    }

    #[cfg(feature = "code")]
    #[test]
    fn worktree_main_root_resolves_relative_commondir_and_parent_root() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        let wt_git = main_repo.join(".git").join("worktrees").join("wt1");
        let wt_root = tmp.path().join("wt1");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt_root).unwrap();
        std::fs::write(
            wt_root.join(".git"),
            "gitdir: ../main-repo/.git/worktrees/wt1\n",
        )
        .unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_git.join("gitdir"),
            format!("{}\n", wt_root.join(".git").display()),
        )
        .unwrap();

        let dotted_root = main_repo.join("..").join("wt1");
        let resolved = super::super::worktree_main_root(&dotted_root);
        assert_eq!(resolved, Some(super::super::canonical(&main_repo).unwrap()));
        assert!(!resolved.unwrap().components().any(|c| matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )));
    }

    #[cfg(all(feature = "code", windows))]
    #[test]
    fn code_db_in_normalizes_windows_casing_and_resolves_legacy_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let a = super::super::code_db_in(&state, Path::new(r"c:\Foo\Bar")).unwrap();
        let b = super::super::code_db_in(&state, Path::new(r"C:\foo\bar")).unwrap();
        let c = super::super::code_db_in(&state, Path::new("c:/Foo/Bar/")).unwrap();
        let d = super::super::code_db_in(&state, Path::new(r"\\?\C:\Foo\Bar")).unwrap();
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(a, d);

        let mixed_root = tmp.path().join("MixedCaseRepo");
        std::fs::create_dir_all(&mixed_root).unwrap();
        let norm_db = super::super::code_db_in(&state, &mixed_root).unwrap();
        let legacy_key = footnote_core::hash(
            super::super::canonical(&mixed_root)
                .unwrap()
                .to_string_lossy()
                .as_bytes(),
        );
        let legacy_db = state.join("code").join(format!("{}.db", &legacy_key[..16]));
        assert_ne!(norm_db, legacy_db);
        std::fs::create_dir_all(legacy_db.parent().unwrap()).unwrap();
        std::fs::write(&legacy_db, b"legacy").unwrap();
        assert_eq!(
            super::super::resolve_code_db_in(&state, &mixed_root).unwrap(),
            legacy_db
        );
    }

    #[cfg(feature = "code")]
    #[test]
    fn worktree_main_root_rejects_forged_commondir_and_missing_backpointer() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        std::fs::create_dir_all(main_repo.join(".git").join("worktrees").join("wt1")).unwrap();

        // 1. Forged `.git` pointing to a local `.gd` whose `commondir` points to `main_repo/.git`
        // (not under `main_repo/.git/worktrees/`).
        let forged_local = tmp.path().join("forged-local");
        let forged_gd = forged_local.join(".gd");
        std::fs::create_dir_all(&forged_gd).unwrap();
        std::fs::write(forged_local.join(".git"), "gitdir: ./.gd\n").unwrap();
        std::fs::write(
            forged_gd.join("commondir"),
            format!("{}\n", main_repo.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            forged_gd.join("gitdir"),
            format!("{}\n", forged_local.join(".git").display()),
        )
        .unwrap();
        assert_eq!(
            super::super::worktree_main_root(&forged_local),
            None,
            "git_dir outside <main_root>/.git/worktrees/ must be rejected"
        );

        // 2. `.git` points into `<main_root>/.git/worktrees/wt1`, but `wt1/gitdir` back-pointer
        // is missing or points elsewhere.
        let wt_git = main_repo.join(".git").join("worktrees").join("wt1");
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        let forged_no_back = tmp.path().join("forged-no-back");
        std::fs::create_dir_all(&forged_no_back).unwrap();
        std::fs::write(
            forged_no_back.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();
        assert_eq!(
            super::super::worktree_main_root(&forged_no_back),
            None,
            "missing <git_dir>/gitdir back-pointer must be rejected"
        );

        let other = tmp.path().join("other-wt");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();
        std::fs::write(
            wt_git.join("gitdir"),
            format!("{}\n", other.join(".git").display()),
        )
        .unwrap();
        assert_eq!(
            super::super::worktree_main_root(&forged_no_back),
            None,
            "mismatched <git_dir>/gitdir back-pointer must be rejected"
        );
        assert_eq!(
            super::super::worktree_main_root(&other),
            Some(main_repo.clone()),
            "legitimate worktree with matching back-pointer must succeed"
        );
    }
}

#[cfg(all(test, feature = "code"))]
mod cpp_detect_tests {
    use super::super::*;

    #[test]
    fn code_index_reports_skipped_cpp_files_and_hint_when_lang_cpp_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("main.cpp"), "int main() { return 0; }\n").unwrap();
        std::fs::write(project.join("util.hpp"), "struct Helper {};\n").unwrap();
        std::fs::write(project.join("lib.rs"), "pub fn ok() {}\n").unwrap();

        let out = code_index_command_in(&state, &project, false, false, true, false).unwrap();
        assert_eq!(out["skipped_cpp_files"], 2);
        assert_eq!(
            out["cpp_module_hint"],
            "footnote plugins install lang-cpp --yes"
        );
        assert!(!footnote_code::plugin_path_in(&state).exists());
    }

    #[test]
    fn code_index_omits_cpp_hint_when_no_cpp_files_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("lib.rs"), "pub fn ok() {}\n").unwrap();

        let out = code_index_command_in(&state, &project, false, false, true, false).unwrap();
        assert!(out.get("skipped_cpp_files").is_none(), "{out}");
        assert!(out.get("cpp_module_hint").is_none(), "{out}");
    }

    #[test]
    fn code_index_omits_cpp_hint_when_lang_cpp_is_installed() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("main.cpp"), "int main() { return 0; }\n").unwrap();
        let plugin = footnote_code::plugin_path_in(&state);
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(&plugin, b"fake-lang-cpp").unwrap();

        let out = code_index_command_in(&state, &project, false, false, true, false).unwrap();
        assert!(out.get("skipped_cpp_files").is_none(), "{out}");
        assert!(out.get("cpp_module_hint").is_none(), "{out}");
    }
}

#[cfg(test)]
mod rerank_skip_tests {
    use super::super::*;

    #[test]
    fn rerank_library_results_skips_lexical_and_fallback_and_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("library.db"), true).unwrap();
        let cfg = footnote_search::rerank::RerankConfig {
            model_dir: dir.path().join("missing-reranker"),
            pool: 10,
            weight: None,
        };
        for (mode, fallback) in [
            ("lexical_bm25", false),
            ("lexical_fts5", false),
            ("hybrid_cc", true),
        ] {
            let mut out = json!({
                "mode": mode,
                "lexical_fallback": fallback,
                "results": [
                    {"id": 1, "heading": "h1", "text": "t1"},
                    {"id": 2, "heading": "h2", "text": "t2"},
                    {"id": 3, "heading": "h3", "text": "t3"}
                ]
            });
            rerank_library_results(&c, &mut out, "query", 2, &cfg).unwrap();
            assert_eq!(
                out["results"].as_array().unwrap().len(),
                2,
                "{mode}/{fallback}"
            );
            assert!(out.get("reranker").is_none(), "{out}");
        }
    }

    fn scored(scores: &[f64]) -> Vec<Value> {
        scores.iter().map(|s| json!({"fusion_score": s})).collect()
    }

    fn scores(out: &Value, key: &str) -> Vec<f64> {
        let hits = out[key].as_array().unwrap();
        hits.iter()
            .map(|h| h["fusion_score"].as_f64().unwrap())
            .collect()
    }

    fn rerank_to_three(out: &mut Value) {
        let dir = tempfile::tempdir().unwrap();
        let c = open(&dir.path().join("library.db"), true).unwrap();
        let cfg = footnote_search::rerank::RerankConfig {
            model_dir: dir.path().join("missing-reranker"),
            pool: 10,
            weight: None,
        };
        rerank_library_results(&c, out, "query", 3, &cfg).unwrap();
    }

    #[test]
    fn rerank_library_results_caps_records_with_chunks_on_lexical_fallback() {
        for (mode, fallback) in [("hybrid_cc", true), ("lexical_fts5", false)] {
            let mut out = json!({
                "mode": mode,
                "lexical_fallback": fallback,
                "results": scored(&[0.8, 0.5, 0.3]),
                "records": scored(&[0.9, 0.7, 0.1]),
            });
            rerank_to_three(&mut out);
            assert_eq!(scores(&out, "results"), [0.8], "{mode}/{fallback}");
            assert_eq!(scores(&out, "records"), [0.9, 0.7], "{mode}/{fallback}");
        }
    }

    #[test]
    fn records_within_limit_counts_records_in_the_combined_top() {
        let results = scored(&[0.8, 0.5, 0.3]);
        let records = scored(&[0.9, 0.5, 0.1]);
        let none: &[Value] = &[];
        // A tie goes to the chunk.
        assert_eq!(records_within_limit(&results, &records, 3), 1);
        assert_eq!(records_within_limit(&results, &records, 4), 2);
        // One list running short leaves its places to the other.
        assert_eq!(records_within_limit(&results[..1], &records, 3), 2);
        assert_eq!(records_within_limit(&results, &records[..1], 3), 1);
        assert_eq!(records_within_limit(&results, none, 3), 0);
    }

    #[test]
    fn rerank_library_results_caps_records_on_reranked_path() {
        // No chunk hits, so the reranked path runs without loading a model.
        let mut out = json!({
            "mode": "hybrid_cc",
            "lexical_fallback": false,
            "results": [],
            "records": scored(&[0.9, 0.7, 0.5, 0.3, 0.1]),
        });
        rerank_to_three(&mut out);
        assert_eq!(scores(&out, "records"), [0.9, 0.7, 0.5]);
        assert!(out.get("reranker").is_some(), "{out}");
    }
}
