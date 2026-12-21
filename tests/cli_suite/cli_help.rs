fn run_help(args: &[&str]) -> String {
    let dir = crate::common::tmp();
    let output = crate::common::std_cmd(&dir.path().join("state"))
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

/// Thin CLI binary smoke check (full help metadata, parent-subcommand, and product-group
/// validation lives in `src/cli.rs` unit tests).
#[test]
fn top_level_and_subcommand_help_smoke() {
    let help = run_help(&["--help"]);
    assert!(help.contains("Commands:"), "missing Commands: in --help");
    assert!(
        help.contains("Setup & Status:"),
        "missing product groups in --help"
    );

    let sub = run_help(&["config", "--help"]);
    assert!(
        sub.contains("Commands:") && !sub.trim().is_empty(),
        "config --help missing Commands:\n{sub}"
    );
}
