use super::*;
use clap::CommandFactory;
use std::collections::{BTreeMap, BTreeSet};

/// Parsing or rendering the full `Cli` needs an 8 MB stack (#265); a test thread has 2 MB.
fn with_large_stack<F, R>(f: F) -> R
where
    F: FnOnce() -> R + Send,
    R: Send,
{
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn_scoped(scope, f)
            .unwrap()
            .join()
            .unwrap()
    })
}

fn parse(args: &[&str]) -> std::result::Result<Cli, clap::Error> {
    let owned: Vec<String> = std::iter::once("footnote")
        .chain(args.iter().copied())
        .map(str::to_string)
        .collect();
    with_large_stack(move || Cli::try_parse_from(owned))
}

fn parse_commands(help: &str) -> Vec<(String, String)> {
    let mut in_commands = false;
    let mut entries: Vec<(String, String)> = Vec::new();
    for line in help.lines() {
        if !in_commands {
            if line.trim() == "Commands:" {
                in_commands = true;
            }
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        if !line.starts_with(' ') {
            break;
        }
        if line.starts_with("  ") && !line.starts_with("   ") {
            let trimmed = line.trim_start();
            let mut split = trimmed.splitn(2, char::is_whitespace);
            let name = split.next().unwrap_or("").to_string();
            let desc = split.next().unwrap_or("").trim().to_string();
            if !name.is_empty() {
                entries.push((name, desc));
            }
        } else if let Some(last) = entries.last_mut() {
            let cont = line.trim();
            if !cont.is_empty() {
                if !last.1.is_empty() {
                    last.1.push(' ');
                }
                last.1.push_str(cont);
            }
        }
    }
    assert!(in_commands, "missing Commands: section in help:\n{help}");
    assert!(!entries.is_empty(), "empty Commands: section:\n{help}");
    entries
}

#[test]
fn help_metadata_descriptions_groups_and_parent_subcommands() {
    with_large_stack(|| {
        let mut root = Cli::command();
        let help = root.render_help().to_string();

        let commands_start = help
            .find("Commands:\n")
            .or_else(|| help.find("Commands:\r\n"))
            .expect("missing Commands: section in --help");
        let options_start = help[commands_start..]
            .find("\nOptions:")
            .map(|i| commands_start + i)
            .expect("missing Options: section in --help");
        let commands_block = &help[commands_start..options_start];

        let parsed = parse_commands(&help);
        for (name, desc) in &parsed {
            assert!(
                !desc.is_empty(),
                "command {name:?} has no description in --help"
            );
        }
        assert!(
            !help.contains("Register this corpus as an MCP server in every detected agent."),
            "stale duplicate install description should not appear in --help"
        );
        assert!(
            !commands_block.contains("(#"),
            "Commands: block should not contain internal (#...) issue tags:\n{commands_block}"
        );
        for group in [
            "Setup & Status:",
            "Library:",
            "Memory:",
            "Code:",
            "Lean & Usage:",
            "Advanced / Internal:",
        ] {
            assert!(
                help.contains(group),
                "missing product group header {group:?} in after_help"
            );
        }

        let top_commands: BTreeMap<String, String> = parsed.iter().cloned().collect();
        let mut key_cmds = vec![
            "corpora", "models", "config", "gpu", "plugins", "install", "jobs", "audit",
        ];
        let mut parents = vec![
            "config", "models", "gpu", "plugins", "jobs", "audit", "corpora",
        ];
        if cfg!(feature = "library") {
            key_cmds.extend(["docs", "skills"]);
            parents.extend(["docs", "skills"]);
        }
        if cfg!(feature = "memory") {
            key_cmds.extend(["projects", "memory-clean"]);
            parents.push("projects");
        }
        if cfg!(feature = "code") {
            key_cmds.extend(["code-index", "stack"]);
            parents.push("stack");
        }

        for cmd_name in key_cmds {
            let mut sub = root
                .find_subcommand(cmd_name)
                .unwrap_or_else(|| panic!("missing subcommand {cmd_name:?}"))
                .clone();
            let out = sub.render_help().to_string();
            assert!(
                !out.trim().is_empty(),
                "{cmd_name} --help produced empty output"
            );
        }

        for parent in parents {
            let desc = top_commands
                .get(parent)
                .unwrap_or_else(|| panic!("missing parent command {parent:?} in --help"));
            let open = desc.rfind('(').unwrap_or_else(|| {
                panic!("{parent} description missing subcommand list: {desc:?}")
            });
            let close = desc[open + 1..]
                .find(')')
                .map(|i| open + 1 + i)
                .unwrap_or_else(|| panic!("{parent} description has unclosed '(': {desc:?}"));
            let listed: Vec<&str> = desc[open + 1..close]
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            assert!(
                !listed.is_empty(),
                "{parent} subcommand list is empty: {desc:?}"
            );

            let mut sub = root.find_subcommand(parent).unwrap().clone();
            let sub_help = sub.render_help().to_string();
            let real_subs: BTreeSet<String> = parse_commands(&sub_help)
                .into_iter()
                .map(|(name, _)| name)
                .filter(|name| name != "help")
                .collect();
            for name in listed {
                assert!(
                    real_subs.contains(name),
                    "{parent} --help summary lists {name:?}, which is not in `footnote {parent} --help` ({real_subs:?})"
                );
            }
        }

        #[cfg(all(feature = "library", feature = "memory", feature = "code"))]
        {
            let visible_cmds: BTreeSet<String> = parsed
                .into_iter()
                .map(|(name, _)| name)
                .filter(|name| name != "help")
                .collect();
            let groups_start = help
                .find("Product groups:")
                .expect("missing Product groups: section in --help");
            let mut group_vec = Vec::new();
            for line in help[groups_start..].lines().skip(1) {
                if line.trim().is_empty() {
                    continue;
                }
                let Some((_, rest)) = line.split_once(':') else {
                    continue;
                };
                for item in rest.split(',') {
                    let trimmed = item.trim();
                    if let Some(cmd) = trimmed.split_whitespace().next() {
                        group_vec.push(cmd.to_string());
                    }
                }
            }
            let group_cmds: BTreeSet<String> = group_vec.iter().cloned().collect();
            assert_eq!(
                group_vec.len(),
                group_cmds.len(),
                "duplicate command found in Product groups: {group_vec:?}"
            );
            assert_eq!(
                group_cmds, visible_cmds,
                "Product groups mismatch visible top-level commands"
            );
        }
    });
}

#[test]
fn output_search_flag_conflicts() {
    assert!(parse(&["output", "h-0123456789ab", "--search", "x", "--grep", "y"]).is_err());
    assert!(parse(&["output", "h-0123456789ab", "--regex"]).is_err());
}

#[cfg(feature = "memory")]
#[test]
fn memory_clean_merge_flag_conflicts() {
    assert!(parse(&["memory-clean", "--approve", "all"]).is_err());
    assert!(parse(&["memory-clean", "--merge", "--scheduled"]).is_err());
    assert!(parse(&["memory-clean", "--merge", "--approve", "all", "--dry-run"]).is_err());
}

#[cfg(feature = "code")]
#[test]
fn code_index_deep_flag_conflicts() {
    assert!(parse(&["code-index", ".", "--yes"]).is_err());
    assert!(parse(&["code-index", ".", "--deep", "--yes", "--no-install"]).is_err());
}

#[cfg(feature = "code")]
#[test]
fn code_unsafe_parses_default_and_root() {
    let cli = parse(&["code-unsafe"]).expect("code-unsafe without --root");
    assert!(matches!(cli.command, Action::CodeUnsafe { root: None }));

    let cli = parse(&["code-unsafe", "--root", "/tmp/c-proj"]).expect("code-unsafe --root");
    match cli.command {
        Action::CodeUnsafe { root } => {
            assert_eq!(root, Some(PathBuf::from("/tmp/c-proj")));
        }
        _ => panic!("expected Action::CodeUnsafe"),
    }
}

#[cfg(feature = "code")]
#[test]
fn code_audit_parses_defaults_and_thresholds() {
    let cli = parse(&["code-audit"]).expect("code-audit without options");
    match cli.command {
        Action::CodeAudit {
            root,
            min_function_tokens,
            min_block_tokens,
            min_block_lines,
            max_complexity,
            base,
            include_tests,
        } => {
            assert_eq!(root, None);
            assert_eq!(min_function_tokens, 25);
            assert_eq!(min_block_tokens, 50);
            assert_eq!(min_block_lines, 5);
            assert_eq!(max_complexity, 25);
            assert_eq!(base, None);
            assert!(!include_tests);
        }
        _ => panic!("expected Action::CodeAudit"),
    }

    let cli = parse(&[
        "code-audit",
        "--root",
        "/tmp/proj",
        "--min-function-tokens",
        "30",
        "--max-complexity",
        "12",
        "--base",
        "origin/main",
        "--include-tests",
    ])
    .expect("code-audit with options");
    match cli.command {
        Action::CodeAudit {
            root,
            min_function_tokens,
            max_complexity,
            base,
            include_tests,
            ..
        } => {
            assert_eq!(root, Some(PathBuf::from("/tmp/proj")));
            assert_eq!(min_function_tokens, 30);
            assert_eq!(max_complexity, 12);
            assert_eq!(base.as_deref(), Some("origin/main"));
            assert!(include_tests);
        }
        _ => panic!("expected Action::CodeAudit"),
    }
}

#[cfg(feature = "code")]
#[test]
fn code_boundaries_parses_default_root_and_migrated() {
    let cli = parse(&["code-boundaries"]).expect("code-boundaries without flags");
    assert!(matches!(
        cli.command,
        Action::CodeBoundaries {
            root: None,
            ref migrated
        } if migrated.is_empty()
    ));

    let cli = parse(&[
        "code-boundaries",
        "--root",
        "/tmp/c-proj",
        "--migrated",
        "src/a.c",
        "--migrated",
        "src/b.c",
    ])
    .expect("code-boundaries with --root and --migrated");
    match cli.command {
        Action::CodeBoundaries { root, migrated } => {
            assert_eq!(root, Some(PathBuf::from("/tmp/c-proj")));
            assert_eq!(migrated, vec!["src/a.c", "src/b.c"]);
        }
        _ => panic!("expected Action::CodeBoundaries"),
    }
}

#[test]
fn run_max_bytes_parses_with_a_floor() {
    let cli = parse(&["run", "--max-bytes", "8800", "--", "ls"]).expect("run --max-bytes");
    assert!(matches!(
        cli.command,
        Action::Run {
            max_bytes: Some(8800),
            ..
        }
    ));
    assert!(parse(&["run", "--max-bytes", "511", "--", "ls"]).is_err());
    assert!(parse(&["run", "--max-bytes", "lots", "--", "ls"]).is_err());
}

#[test]
fn search_strict_hybrid_flag_parses_defaults_and_combinations() {
    let default_cli = parse(&["search", "wal checkpoint"]).expect("default search");
    assert!(matches!(
        default_cli.command,
        Action::Search {
            strict_hybrid: false,
            mode: None,
            ..
        }
    ));

    let strict_cli = parse(&[
        "search",
        "wal checkpoint",
        "--mode",
        "hybrid",
        "--strict-hybrid",
        "--model",
        "models/minilm",
    ])
    .expect("strict hybrid search");
    match strict_cli.command {
        Action::Search {
            query,
            mode,
            model,
            strict_hybrid,
            ..
        } => {
            assert_eq!(query.as_deref(), Some("wal checkpoint"));
            assert_eq!(mode.as_deref(), Some("hybrid"));
            assert_eq!(model, vec![PathBuf::from("models/minilm")]);
            assert!(strict_hybrid);
        }
        _ => panic!("expected Action::Search"),
    }

    let lexical_strict = parse(&["search", "wal", "--mode", "lexical", "--strict-hybrid"])
        .expect("clap accepts combination; app rejects at runtime");
    assert!(matches!(
        lexical_strict.command,
        Action::Search {
            strict_hybrid: true,
            mode: Some(ref m),
            ..
        } if m == "lexical"
    ));
}

#[test]
fn search_batch_flag_parses_and_rejects_conflicts() {
    let cli = parse(&["search", "--batch", "-"]).expect("search --batch -");
    assert!(cli.db.is_none());
    assert!(matches!(
        cli.command,
        Action::Search {
            query: None,
            batch: Some(ref src),
            ..
        } if src == "-"
    ));

    // Invalid --batch values and missing query without --batch.
    assert!(parse(&["search", "--batch", "requests.jsonl"]).is_err());
    assert!(parse(&["search", "--batch", ""]).is_err());
    assert!(parse(&["search"]).is_err());

    // Positional query and every per-query flag conflict with --batch.
    for args in [
        &["search", "--batch", "-", "wal"][..],
        &["search", "--batch", "-", "--mode", "hybrid"][..],
        &["search", "--batch", "-", "--mode", "lexical"][..],
        &["search", "--batch", "-", "--model", "models/minilm"][..],
        &["search", "--batch", "-", "--limit", "5"][..],
        &["search", "--batch", "-", "--limit", "8"][..],
        &["search", "--batch", "-", "--technology", "sqlite"][..],
        &["search", "--batch", "-", "--project", "footnote"][..],
        &["search", "--batch", "-", "--tested-version", "1.0"][..],
        &["search", "--batch", "-", "--status", "validated"][..],
        &["search", "--batch", "-", "--per-source", "2"][..],
        &["search", "--batch", "-", "--strict-hybrid"][..],
        &["search", "--batch", "-", "--db", "a.db"][..],
    ] {
        assert!(parse(args).is_err(), "expected clap error for {args:?}");
    }

    // Top-level --db parses on Cli and is rejected by search_batch::validate_cli.
    let with_db = parse(&["--db", "a.db", "search", "--batch", "-"])
        .expect("top-level --db parses on Cli before batch CLI validation");
    match &with_db.command {
        Action::Search {
            batch: Some(src), ..
        } => {
            let err = crate::app::search_batch::validate_cli(with_db.db.as_deref(), src)
                .expect_err("top-level --db must be rejected with --batch");
            assert!(err.to_string().contains("--db"), "{err:#}");
        }
        _ => panic!("expected Action::Search with --batch"),
    }
}

#[cfg(feature = "memory")]
#[test]
fn memory_recall_min_rerank_logit_parses_negative_and_requires_reranker() {
    let default_cli = parse(&["memory-recall", "wal"]).expect("default memory-recall parses");
    match default_cli.command {
        Action::MemoryRecall {
            min_rerank_logit, ..
        } => assert_eq!(min_rerank_logit, None),
        _ => panic!("expected Action::MemoryRecall"),
    }

    let neg = parse(&[
        "memory-recall",
        "wal",
        "--model",
        "models/bekko",
        "--reranker",
        "mmarco-mminilm-l12",
        "--min-rerank-logit",
        "-3.60",
    ])
    .expect("--min-rerank-logit -3.60 must parse cleanly");
    match neg.command {
        Action::MemoryRecall {
            reranker,
            min_rerank_logit,
            ..
        } => {
            assert_eq!(reranker.as_deref(), Some("mmarco-mminilm-l12"));
            assert_eq!(min_rerank_logit, Some(-3.60_f32));
        }
        _ => panic!("expected Action::MemoryRecall"),
    }

    let err = parse(&["memory-recall", "wal", "--min-rerank-logit", "-3.60"])
        .err()
        .expect("--min-rerank-logit without --reranker must fail");
    let rendered = err.to_string();
    assert!(rendered.contains("--reranker"), "{rendered}");
}
