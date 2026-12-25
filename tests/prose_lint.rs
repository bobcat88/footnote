//! `footnote prose-lint` end to end (#985).
use assert_cmd::Command;
use serde_json::Value;
use std::{fs, path::Path};

mod common;

/// `prose-lint <args>` in `dir`, with the user's config folder inside it.
fn prose(dir: &Path) -> Command {
    let mut c = common::cli_cmd(dir);
    c.current_dir(dir)
        .env("APPDATA", dir.join("config"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("HOME", dir)
        .arg("prose-lint");
    c
}

fn run(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let out = prose(dir).args(args).output().unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".git")).unwrap();
    for (name, text) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

#[test]
fn check_reports_and_exits_by_severity() {
    let dir = project(&[
        ("warn.md", "We delve into it.\n"),
        ("fail.md", "I hope this helps.\n"),
        ("clean.md", "The loader parses the file.\n"),
    ]);
    let (code, out, _) = run(dir.path(), &["check", "warn.md"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("P2-ai-word") && out.contains("warn.md:1"),
        "{out}"
    );
    let (code, out, _) = run(dir.path(), &["check", "fail.md", "clean.md"]);
    assert_eq!(code, 1, "{out}");
    let (code, _, err) = run(dir.path(), &["check", "missing.md"]);
    assert_eq!(code, 2);
    assert!(err.contains("missing.md"), "{err}");
    let (code, _, err) = run(dir.path(), &["check", "warn.md", "--profile", "nope"]);
    assert_eq!(code, 2);
    assert!(err.contains("changelog"), "{err}");
}

#[test]
fn json_and_sarif_are_deterministic_over_a_folder() {
    let dir = project(&[
        ("docs/b.md", "We delve into \"it\" in order to win.\n"),
        ("docs/a.md", "Great question!\n"),
        ("docs/.hidden.md", "We delve.\n"),
        ("docs/code.rs", "// We delve.\n"),
    ]);
    let (code, first, _) = run(dir.path(), &["check", "docs", "--json"]);
    assert_eq!(code, 1);
    assert_eq!(run(dir.path(), &["check", "docs", "--json"]).1, first);
    let findings: Value = serde_json::from_str(&first).unwrap();
    let ids: Vec<&str> = findings
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["P1-chatbot", "P2-ai-word", "P3-filler"]);
    let (_, sarif, _) = run(dir.path(), &["check", "docs", "--sarif"]);
    let sarif: Value = serde_json::from_str(&sarif).unwrap();
    assert_eq!(sarif["version"], "2.1.0");
    assert_eq!(sarif["runs"][0]["results"].as_array().unwrap().len(), 3);
}

#[test]
fn tables_quotes_and_technical_terms_stay_quiet() {
    let dir = project(&[(
        "quiet.md",
        "| Term | Note |\n|---|---|\n| delve \u{2014} leverage | pivotal |\n\n\
         > We leverage a seamless tapestry.\n\nThe leverage ratio is 3.\n",
    )]);
    let (code, out, _) = run(dir.path(), &["check", "quiet.md", "--json"]);
    assert_eq!((code, out.as_str()), (0, "[]\n"));
}

#[test]
fn against_flags_dropped_facts() {
    let dir = project(&[
        (
            "old.md",
            "Recall takes 8 ms. Run `footnote status --deep`. It does not retry. See https://example.org/x.\n",
        ),
        ("new.md", "Recall is fast. It retries.\n"),
        (
            "kept.md",
            "Recall takes 8 ms. It does not retry. Run `footnote status --deep`: https://example.org/x.\n",
        ),
    ]);
    let (code, out, _) = run(dir.path(), &["check", "new.md", "--against", "old.md"]);
    assert_eq!(code, 1, "{out}");
    for id in [
        "D1-number",
        "D2-code",
        "D3-url",
        "D4-identifier",
        "D5-negation",
    ] {
        assert!(out.contains(id), "{id} missing: {out}");
    }
    let (code, out, _) = run(dir.path(), &["check", "kept.md", "--against", "old.md"]);
    assert_eq!(code, 0, "{out}");
    let (code, _, _) = run(
        dir.path(),
        &["check", "new.md", "kept.md", "--against", "old.md"],
    );
    assert_eq!(code, 2);
}

#[test]
fn brief_and_explain() {
    let dir = project(&[]);
    let (code, out, _) = run(dir.path(), &["brief", "--profile", "readme"]);
    assert_eq!(code, 0);
    assert!(out.contains("readme profile"), "{out}");
    let (code, out, _) = run(dir.path(), &["explain", "P6"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("P6-dash ") && out.contains("P6-dash-density"),
        "{out}"
    );
    assert_eq!(run(dir.path(), &["explain", "P99"]).0, 2);
}

const PACK: &str = r#"schema = 1
name = "team"

[[rule]]
id = "T1-circle"
severity = "fail"
verb = "state-directly"
message = "meeting talk"
phrases = ["circle|circling back"]
positive = ["Let us circle back."]
negative = ["The circle is round."]
"#;

#[test]
fn packs_are_tested_and_configured_by_the_repository() {
    let dir = project(&[
        ("rules/team.toml", PACK),
        (
            "bad.toml",
            &PACK.replace("Let us circle back.", "Nothing here."),
        ),
        ("doc.md", "We are circling back.\n"),
    ]);
    let (code, out, _) = run(dir.path(), &["pack", "test", "rules/team.toml"]);
    assert_eq!(code, 0, "{out}");
    let (code, _, err) = run(dir.path(), &["pack", "test", "bad.toml"]);
    assert_eq!(code, 2);
    assert!(err.contains("positive fixture 1"), "{err}");
    assert_eq!(run(dir.path(), &["check", "doc.md"]).0, 0);

    let config = dir.path().join(".prose-lint.toml");
    fs::write(&config, "schema = 1\npacks = [\"rules/team.toml\"]\n").unwrap();
    let (code, out, _) = run(dir.path(), &["check", "doc.md"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("T1-circle"), "{out}");
    assert_eq!(run(dir.path(), &["check", "doc.md", "--no-config"]).0, 0);

    fs::write(&config, "schema = 1\npacks = [\"../team.toml\"]\n").unwrap();
    assert_eq!(run(dir.path(), &["check", "doc.md"]).0, 2);
    fs::write(&config, "schema = 9\n").unwrap();
    assert_eq!(run(dir.path(), &["check", "doc.md"]).0, 2);
}

#[test]
fn user_config_applies() {
    let dir = project(&[("doc.md", "We delve into it.\n")]);
    let folder = "config/footnote";
    fs::create_dir_all(dir.path().join(folder)).unwrap();
    fs::write(
        dir.path().join(folder).join("prose-lint.toml"),
        "schema = 1\ndisable = [\"P2\"]\n",
    )
    .unwrap();
    let (code, out, _) = run(dir.path(), &["check", "doc.md", "--json"]);
    assert_eq!((code, out.as_str()), (0, "[]\n"));
}
