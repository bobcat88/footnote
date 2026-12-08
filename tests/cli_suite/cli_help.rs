use std::collections::BTreeSet;
use std::process::Command;

fn footnote_bin() -> &'static str {
    env!("CARGO_BIN_EXE_footnote")
}

fn run_help(args: &[&str]) -> String {
    let output = Command::new(footnote_bin())
        .args(args)
        .output()
        .expect("failed to execute footnote");
    assert!(
        output.status.success(),
        "footnote {:?} failed with status {}: {}",
        args,
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("help output is not valid UTF-8")
}

/// Parse clap's `Commands:` block into `(command_name, full_description)` pairs.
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
    assert!(
        !entries.is_empty(),
        "empty Commands: section in help:\n{help}"
    );
    entries
}

#[test]
fn top_level_help_has_descriptions_groups_and_no_issue_tags() {
    let help = run_help(&["--help"]);

    let commands_start = help
        .find("Commands:\n")
        .or_else(|| help.find("Commands:\r\n"))
        .expect("missing Commands: section in --help");
    let options_start = help[commands_start..]
        .find("\nOptions:")
        .map(|i| commands_start + i)
        .expect("missing Options: section in --help");
    let commands_block = &help[commands_start..options_start];

    for (name, desc) in parse_commands(&help) {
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
}

#[test]
fn key_subcommands_help_exit_zero() {
    let mut cmds = vec![
        "corpora", "models", "config", "gpu", "plugins", "install", "jobs", "audit",
    ];
    if cfg!(feature = "library") {
        cmds.extend(["docs", "skills"]);
    }
    if cfg!(feature = "memory") {
        cmds.extend(["projects", "memory-clean"]);
    }
    if cfg!(feature = "code") {
        cmds.extend(["code-index", "stack"]);
    }

    for cmd in cmds {
        let out = run_help(&[cmd, "--help"]);
        assert!(!out.trim().is_empty(), "{cmd} --help produced empty output");
    }
}

#[test]
fn parent_command_subcommands_in_help_are_real() {
    let help = run_help(&["--help"]);
    let top_commands: std::collections::BTreeMap<String, String> =
        parse_commands(&help).into_iter().collect();

    let mut parents = vec![
        "config", "models", "gpu", "plugins", "jobs", "audit", "corpora",
    ];
    if cfg!(feature = "library") {
        parents.extend(["docs", "skills"]);
    }
    if cfg!(feature = "memory") {
        parents.push("projects");
    }
    if cfg!(feature = "code") {
        parents.push("stack");
    }

    for parent in parents {
        let desc = top_commands
            .get(parent)
            .unwrap_or_else(|| panic!("missing parent command {parent:?} in --help"));
        let open = desc
            .rfind('(')
            .unwrap_or_else(|| panic!("{parent} description missing subcommand list: {desc:?}"));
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

        let sub_help = run_help(&[parent, "--help"]);
        let real_subs: BTreeSet<String> = parse_commands(&sub_help)
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| name != "help")
            .collect();

        for sub in listed {
            assert!(
                real_subs.contains(sub),
                "{parent} --help summary lists {sub:?}, which is not in `footnote {parent} --help` ({real_subs:?})"
            );
        }
    }
}

#[cfg(all(feature = "library", feature = "memory", feature = "code"))]
#[test]
fn product_groups_cover_all_visible_commands() {
    let help = run_help(&["--help"]);
    let visible_cmds: BTreeSet<String> = parse_commands(&help)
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
