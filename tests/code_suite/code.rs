use assert_cmd::Command;
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

fn footnote(state: &Path, args: &[&str]) -> Value {
    run(state, args, true)
}

/// A query that must see the graph as it was indexed, so an edit made since shows as `stale`. By default a query syncs the
/// graph first (#416), and a clean check is trusted for only 5 s: on a loaded machine the gap between the index and the
/// edit passes that, the query syncs the edit away, and `stale` comes back empty (#461).
fn footnote_frozen(state: &Path, args: &[&str]) -> Value {
    run(state, args, false)
}

fn run(state: &Path, args: &[&str], autosync: bool) -> Value {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    if !autosync {
        cmd.env("FOOTNOTE_CODE_AUTOSYNC", "0");
    }
    let out = cmd
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        // A pre-push hook sets GIT_DIR and GIT_WORK_TREE; rust-analyzer would inherit them and read the wrong repo.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(args)
        .timeout(Duration::from_secs(300))
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

fn has_rust_analyzer() -> bool {
    std::process::Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn targeted_lookup_preserves_candidates_and_points_to_full_context() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let definition =
        "def quote(x):\n    a = x\n    b = a\n    c = b\n    d = c\n    e = d\n    return e\n";
    fs::write(repo.join("base.py"), definition).unwrap();
    fs::write(repo.join("other.py"), "def quote(x):\n    return 2 * x\n").unwrap();
    for file in ["a", "b", "c"] {
        fs::write(
            repo.join(format!("{file}.py")),
            format!("from base import quote\n\ndef {file}(x):\n    return quote(x)\n"),
        )
        .unwrap();
    }
    let root = repo.to_str().unwrap();
    footnote(&state, &["code-index", root]);
    let lookup = |extra: &[&str]| {
        let mut args = vec!["code", "quote", "--root", root];
        args.extend_from_slice(extra);
        footnote_frozen(&state, &args)
    };
    let current = lookup(&[]);
    let targeted = lookup(&["--targeted"]);
    let base = &targeted["symbols"][0];
    assert_eq!(targeted["symbols"].as_array().unwrap().len(), 2);
    assert_ne!(base["qualified"], targeted["symbols"][1]["qualified"]);
    assert_eq!(base["path"], "base.py");
    assert_eq!(base["lines"], json!([1, 7]));
    assert_eq!(base["preview"].as_str().unwrap().lines().count(), 6);
    assert_eq!(base["callers"].as_array().unwrap().len(), 2);
    assert_eq!(base["more_callers"], true);
    assert_eq!(
        base["callers"][0],
        json!({"name": "a", "path": "a.py", "line": 4})
    );
    assert_eq!(
        current["symbols"][0]["callers"].as_array().unwrap().len(),
        3
    );
    assert!(current["symbols"][0].get("more_callers").is_none());
    assert!(current["symbols"][0].get("total_callers").is_none());
    let capped = lookup(&["--limit", "2"]);
    assert_eq!(capped["symbols"][0]["callers"].as_array().unwrap().len(), 2);
    assert_eq!(capped["symbols"][0]["more_callers"], true);
    assert_eq!(capped["symbols"][0]["total_callers"], 3);
    assert_eq!(base["total_callers"], 3);
    assert!(targeted["expand"].as_str().unwrap().contains("inclusive"));
    fs::write(repo.join("base.py"), format!("# changed\n{definition}")).unwrap();
    let stale = lookup(&["--targeted"]);
    assert_eq!(stale["stale"], json!(["base.py"]));
    assert!(stale["symbols"][0].get("preview").is_none());
}

/// A two-function project: the graph must say `helper` is called by `run` on line 2, and flag the file once it changes.
#[test]
fn callers_and_callees_come_from_the_compiler_index() {
    if !has_rust_analyzer() {
        eprintln!("rust-analyzer not installed: skipped");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (state, project) = (dir.path().join("state"), dir.path().join("demo"));
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib = "pub fn run() -> u32 {\n    helper() + 1\n}\n\nfn helper() -> u32 {\n    41\n}\n";
    fs::write(project.join("src/lib.rs"), lib).unwrap();
    // A script in another language: the parser adds it beside the compiler's Rust, graded esolved.
    fs::write(
        project.join("tool.py"),
        "def main():
    step()

def step():
    pass
",
    )
    .unwrap();
    let root = project.to_str().unwrap();

    let built = footnote(&state, &["code-index", "--deep", "--no-install", root]);
    assert!(built["symbols"].as_u64().unwrap() >= 2, "{built}");
    assert_eq!(
        (built["origin"].as_str(), built["also_parsed"].as_u64()),
        (Some("compiler"), Some(1)),
        "{built}"
    );
    let step = footnote(&state, &["code", "step", "--root", root]);
    assert_eq!(step["symbols"][0]["callers"][0]["name"], "main", "{step}");

    let found = footnote(&state, &["code", "helper", "--root", root]);
    let helper = &found["symbols"][0];
    assert_eq!(helper["signature"], "fn helper() -> u32", "{found}");
    assert_eq!(helper["lines"], serde_json::json!([5, 7]), "{found}");
    assert_eq!(helper["callers"][0]["name"], "run", "{found}");
    assert_eq!(
        helper["callers"][0]["lines"],
        serde_json::json!([2]),
        "{found}"
    );
    assert_eq!(
        footnote(&state, &["code", "run", "--root", root])["symbols"][0]["callees"][0]["name"],
        "helper"
    );
    assert_eq!(found["stale"], serde_json::json!([]));

    // Batch all 13 MCP calls over a single `serve --mcp` stream (#211, #240, #345, #532).
    let stranger = dir.path().join("stranger");
    fs::create_dir_all(&stranger).unwrap();
    let bound_cases = [
        (serde_json::json!({"op": "map", "depth": 6}), "depth"),
        (
            serde_json::json!({"op": "impact", "target": "helper", "depth": 7}),
            "depth",
        ),
        (
            serde_json::json!({"target": "helper", "limit": 101}),
            "limit",
        ),
        (serde_json::json!({"op": "outline"}), "target"),
        (
            serde_json::json!({"op": "callers", "target": "helper"}),
            "op",
        ),
        (serde_json::json!({"name": "helper"}), "name"),
    ];
    let mut calls: Vec<(i64, &str, Value)> = vec![
        (
            1,
            "footnote_code",
            json!({"target": "helper", "root": stranger.to_str().unwrap()}),
        ),
        (
            2,
            "footnote_code",
            json!({"target": "helper", "root": root}),
        ),
        (
            3,
            "footnote_code",
            json!({"op": "map", "depth": 1, "root": root}),
        ),
        (
            4,
            "footnote_code",
            json!({"target": "helper", "root": root, "body": true}),
        ),
        (
            5,
            "footnote_code",
            json!({"target": "helper", "root": root, "targeted": true}),
        ),
        (
            6,
            "footnote_code",
            json!({"op": "outline", "target": "src/lib.rs", "root": root}),
        ),
        (
            7,
            "footnote_code",
            json!({"op": "impact", "target": "helper", "root": root}),
        ),
    ];
    for (i, (args, _)) in bound_cases.iter().enumerate() {
        let mut a = args.clone();
        a["root"] = root.into();
        calls.push(((8 + i) as i64, "footnote_code", a));
    }
    let kb = state.join("kb.db");
    let replies = crate::common::mcp_batch(&state, Some(&kb), None, &calls);
    let text_of = |r: &Value| -> Value {
        serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    // An unindexed, unregistered folder is still refused (#211).
    assert!(
        replies[0]
            .to_string()
            .contains("not a project Footnote knows"),
        "{}",
        replies[0]
    );
    // A project indexed by `footnote code-index` works over MCP directly without requiring the Memory hook (#345).
    let text = text_of(&replies[1]);
    assert_eq!(
        text["symbols"][0]["callers"][0]["name"], "run",
        "{}",
        replies[1]
    );
    // Reading less (#240): one symbol's own lines, a file's outline, and the architecture map (#345).
    let map = text_of(&replies[2]);
    assert!(map["blocks"].is_array(), "{map}");
    let body = text_of(&replies[3]);
    assert_eq!(
        body["symbols"][0]["body"], "fn helper() -> u32 {\n    41\n}",
        "{body}"
    );
    let targeted = text_of(&replies[4]);
    assert_eq!(
        targeted["symbols"][0]["preview"],
        body["symbols"][0]["body"]
    );
    assert_eq!(targeted["symbols"][0]["callers"][0]["line"], 2);
    let outline = text_of(&replies[5]);
    let names: Vec<&str> = outline["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(names, ["run", "helper"], "{outline}");
    assert_ne!(replies[6]["result"]["isError"], true, "{}", replies[6]);

    // The bounds the listed schema no longer states (#532) are refused by the server, naming the argument.
    for (r, (args, field_name)) in replies[7..].iter().zip(&bound_cases) {
        assert_eq!(r["result"]["isError"], true, "{args}: {r}");
        assert!(r.to_string().contains(field_name), "{args}: {r}");
    }

    // Qualified symbol lookup (`lib::helper`) works in `footnote find` (#345).
    let qfind = footnote(&state, &["find", "lib::helper"]);
    let qcode = qfind["products"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["product"] == "code")
        .unwrap();
    assert_eq!(qcode["state"], "ok", "{qfind}");
    // `footnote status` reports all three precise indexers (#345).
    let st = footnote(&state, &["status"]);
    assert!(
        st["products"]["code"]["indexers"]["rust_analyzer"].is_boolean(),
        "{st}"
    );
    assert!(
        st["products"]["code"]["indexers"]["scip_typescript"].is_boolean(),
        "{st}"
    );
    assert!(
        st["products"]["code"]["indexers"]["scip_python"].is_boolean(),
        "{st}"
    );

    fs::write(project.join("src/lib.rs"), format!("{lib}// edited\n")).unwrap();
    assert_eq!(
        footnote_frozen(&state, &["code", "helper", "--root", root])["stale"],
        serde_json::json!(["src/lib.rs"])
    );
}

/// Two crates and one package outside the indexed folder: the map gives each crate as a block, the link from `b` to `a`
/// counted in references, `ext` as an outside package used by `b`, and indexing leaves clean crates free of `target/` or `Cargo.lock`.
#[test]
fn the_architecture_map_counts_blocks_links_and_outside_packages() {
    if !has_rust_analyzer() {
        eprintln!("rust-analyzer not installed: skipped");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (state, root_path, ext) = (
        dir.path().join("state"),
        dir.path().join("ws"),
        dir.path().join("ext"),
    );
    let file = |p: &Path, text: &str| {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    };
    let manifest = |name: &str, deps: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\n{deps}"
        )
    };
    file(
        &root_path.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n",
    );
    file(&root_path.join("crates/a/Cargo.toml"), &manifest("a", ""));
    file(
        &root_path.join("crates/a/src/lib.rs"),
        "pub fn base() -> u8 {\n    1\n}\n",
    );
    file(
        &root_path.join("crates/b/Cargo.toml"),
        &manifest(
            "b",
            "a = { path = \"../a\" }\next = { path = \"../../../ext\" }\n",
        ),
    );
    file(
        &root_path.join("crates/b/src/lib.rs"),
        "pub fn top() -> u8 {\n    a::base() + a::base() + ext::call()\n}\n",
    );
    file(&ext.join("Cargo.toml"), &manifest("ext", ""));
    file(&ext.join("src/lib.rs"), "pub fn call() -> u8 {\n    7\n}\n");
    let root = root_path.to_str().unwrap();

    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_RESOLVER_LOCKFILE_PATH")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(["code-index", "--deep", "--no-install", root])
        .timeout(Duration::from_secs(300))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "code-index failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let built: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(built["origin"], "compiler", "{built}");
    assert_eq!(built["indexer"], "rust-analyzer scip", "{built}");
    for unexpected in [
        root_path.join("target"),
        root_path.join("Cargo.lock"),
        root_path.join("crates/a/target"),
        root_path.join("crates/a/Cargo.lock"),
        root_path.join("crates/b/target"),
        root_path.join("crates/b/Cargo.lock"),
    ] {
        assert!(
            !unexpected.exists(),
            "unexpected artifact created in clean workspace: {}",
            unexpected.display()
        );
    }

    let map = footnote(&state, &["code-map", "--root", root]);
    let names: Vec<&str> = map["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"crates/a") && names.contains(&"crates/b"),
        "{map}"
    );
    assert_eq!(
        map["links"],
        serde_json::json!([{"from": "crates/b", "to": "crates/a", "references": 2,
            "symbols": [{"name": "base", "references": 2}], "other_symbols": 0}]),
        "{map}"
    );
    let ext = &map["outside"][0];
    assert_eq!(
        (ext["package"].as_str(), ext["references"].as_i64()),
        (Some("ext"), Some(1)),
        "{map}"
    );
    assert_eq!(ext["used_by"], serde_json::json!(["crates/b"]), "{map}");
}

/// `--block` (#504): the files of one block, each its own block, with the exact names its links use and each file's own
/// description; the block level reads the manifest's description.
#[test]
fn a_block_opens_into_its_files_with_link_names() {
    let dir = tempfile::tempdir().unwrap();
    let (state, root) = (dir.path().join("state"), dir.path().join("ws"));
    let file = |p: &str, text: &str| {
        let p = root.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    };
    file(
        "Cargo.toml",
        "[package]\nname = \"ws\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndescription = \"A test crate\"\n",
    );
    file(
        "src/lib.rs",
        "mod util;\npub fn top() -> u8 {\n    util::help() + util::help()\n}\n",
    );
    file(
        "src/util.rs",
        "//! Small helpers. More text here.\npub fn help() -> u8 {\n    1\n}\n",
    );
    file("other/x.rs", "pub fn x() {}\n");
    let root = root.to_str().unwrap();

    footnote(&state, &["code-index", root]);
    let map = footnote(&state, &["code-map", "--root", root, "--block", "src"]);
    let blocks = map["blocks"].as_array().unwrap();
    let mut names: Vec<&str> = blocks.iter().map(|b| b["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["src/lib.rs", "src/util.rs"], "{map}");
    assert_eq!(map["block"], "src", "{map}");
    let link = &map["links"][0];
    assert_eq!(
        (&link["from"], &link["to"], &link["symbols"][0]["name"]),
        (&json!("src/lib.rs"), &json!("src/util.rs"), &json!("help")),
        "{map}"
    );
    let util = blocks.iter().find(|b| b["name"] == "src/util.rs").unwrap();
    assert_eq!(
        (&util["description"], &util["lines"]),
        (&json!("Small helpers."), &json!(4)),
        "{map}"
    );
    let top = footnote(&state, &["code-map", "--root", root]);
    let src = top["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "src")
        .unwrap();
    assert_eq!(
        (&src["description"], &src["described_in"]),
        (&json!("A test crate"), &json!("Cargo.toml")),
        "{top}"
    );
}

/// A Tauri-style app: TypeScript at the top, Rust in `src-tauri`. The Rust must still get its compiler graph (#218), with paths
/// relative to the project's top folder.
#[test]
fn rust_in_a_subfolder_gets_the_compiler_index() {
    if !has_rust_analyzer() {
        eprintln!("rust-analyzer not installed: skipped");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (state, app) = (dir.path().join("state"), dir.path().join("app"));
    fs::create_dir_all(app.join("src-tauri/src")).unwrap();
    fs::write(app.join("tsconfig.json"), "{}").unwrap();
    fs::write(app.join("main.ts"), "export function hello() {}\n").unwrap();
    fs::write(
        app.join("src-tauri/Cargo.toml"),
        "[package]\nname = \"shell\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        app.join("src-tauri/src/lib.rs"),
        "pub fn run() -> u32 {\n    helper()\n}\n\nfn helper() -> u32 {\n    1\n}\n",
    )
    .unwrap();
    let root = app.to_str().unwrap();
    let built = footnote(&state, &["code-index", "--deep", "--no-install", root]);
    assert_eq!(built["origin"], "compiler", "{built}");
    let rust = built["roots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["root"] == "src-tauri")
        .unwrap_or_else(|| panic!("{built}"));
    assert_eq!(rust["indexer"], "rust-analyzer scip", "{built}");
    let found = footnote(&state, &["code", "helper", "--root", root]);
    let helper = &found["symbols"][0];
    assert_eq!(helper["path"], "src-tauri/src/lib.rs", "{found}");
    assert_eq!(helper["callers"][0]["name"], "run", "{found}");
}

/// Without rust-analyzer on PATH, indexing says how to install it instead of a raw "program not found".
#[test]
fn a_missing_indexer_falls_back_to_the_parser_and_says_how_to_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("demo");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(project.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(
        project.join("src/main.rs"),
        "fn main() {\n    greet();\n}\n\nfn greet() {}\n",
    )
    .unwrap();
    let state = dir.path().join("state");
    let run = |args: &[&str]| {
        Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
            .env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_POLICY_FILE", dir.path().join("no-policy.json"))
            .env("PATH", dir.path().join("empty"))
            .args(args)
            .output()
            .unwrap()
    };
    let out = run(&["code-index", project.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (v["indexer"].as_str(), v["origin"].as_str()),
        (Some("tree-sitter"), Some("resolved"))
    );
    assert!(
        v["upgrade"]
            .as_str()
            .unwrap()
            .contains("rustup component add rust-analyzer"),
        "{v}"
    );
    let out = run(&["code", "greet", "--root", project.to_str().unwrap()]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["origin"], "resolved");
    assert_eq!(v["symbols"][0]["callers"][0]["name"], "main", "{v}");
    let out = run(&["code-impact", "greet", "--root", project.to_str().unwrap()]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (
            v["callers"][0]["name"].as_str(),
            v["callers"][0]["level"].as_u64()
        ),
        (Some("main"), Some(1)),
        "{v}"
    );
    assert_eq!(v["counts"]["resolved_links"], 1, "{v}");
}

/// Windows Application Control blocks rust-analyzer's build scripts (os error 4551) in every Rust root alike: the indexer is
/// tried in the first root only, so one blocked index raises one system alert, and the parser still builds the graph.
#[cfg(unix)]
#[test]
fn an_indexer_blocked_in_one_root_is_not_run_again_in_the_next() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("two-roots");
    for sub in ["app", "tool"] {
        fs::create_dir_all(project.join(sub).join("src")).unwrap();
        fs::write(
            project.join(sub).join("Cargo.toml"),
            format!("[package]\nname = \"{sub}\"\n"),
        )
        .unwrap();
        fs::write(project.join(sub).join("src/main.rs"), "fn main() {}\n").unwrap();
    }
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let runs = dir.path().join("runs.log");
    let fake = bin.join("rust-analyzer");
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho run >> '{}'\necho 'An Application Control policy has blocked this file. (os error 4551)' >&2\nexit 1\n",
            runs.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", dir.path().join("state"))
        .env("FOOTNOTE_POLICY_FILE", dir.path().join("no-policy.json"))
        .env("PATH", &bin)
        .args([
            "code-index",
            "--deep",
            "--no-install",
            project.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["indexer"], "tree-sitter", "{v}");
    assert!(
        v["upgrade"].as_str().unwrap().contains("os error 4551"),
        "{v}"
    );
    assert_eq!(fs::read_to_string(&runs).unwrap(), "run\n", "{v}");
}

#[test]
fn impact_walks_callers_level_by_level_and_lists_tests_apart() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("deep");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(project.join("tests")).unwrap();
    fs::write(
        project.join("src/main.rs"),
        "fn main() {\n    greet();\n}\n\nfn greet() {\n    helper();\n}\n\nfn helper() {}\n",
    )
    .unwrap();
    fs::write(project.join("Cargo.toml"), "[package]\nname = \"deep\"\n").unwrap();
    // An integration test reaches the crate by its name, as real Rust tests do.
    fs::write(
        project.join("tests/it.rs"),
        "use deep::helper;\n\nfn test_helper() {\n    helper();\n}\n",
    )
    .unwrap();
    let state = dir.path().join("state");
    let run = |args: &[&str]| -> serde_json::Value {
        let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
            .env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_POLICY_FILE", dir.path().join("no-policy.json"))
            .env("PATH", dir.path().join("empty"))
            .args(args)
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let root = project.to_str().unwrap();
    run(&["code-index", root]);
    let names = |v: &serde_json::Value, k: &str| -> Vec<(String, u64)> {
        v[k].as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["name"].as_str().unwrap().to_string(),
                    c["level"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let v = run(&["code-impact", "helper", "--root", root]);
    assert_eq!(
        names(&v, "callers"),
        [("greet".to_string(), 1), ("main".to_string(), 2)],
        "{v}"
    );
    assert_eq!(names(&v, "tests"), [("test_helper".to_string(), 1)], "{v}");
    assert_eq!(v["counts"]["files"], 2, "{v}");
    let one = run(&["code-impact", "helper", "--root", root, "--depth", "1"]);
    assert_eq!(names(&one, "callers"), [("greet".to_string(), 1)], "{one}");
}

/// Two integration tests, each with its own `fn run`: rust-analyzer names both `demo 0.1.0 run().`, and each must keep its
/// own caller (#197), not have every call pinned to the first file.
#[test]
fn integration_test_helpers_with_one_name_keep_their_own_callers() {
    if !has_rust_analyzer() {
        eprintln!("rust-analyzer not installed: skipped");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (state, project) = (dir.path().join("state"), dir.path().join("demo"));
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(project.join("tests")).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        project.join("src/lib.rs"),
        "pub fn api() -> u32 {\n    1\n}\n",
    )
    .unwrap();
    for t in ["first", "second"] {
        fs::write(
            project.join(format!("tests/{t}.rs")),
            // Called through a `let`: rust-analyzer records no reference inside macro arguments (`assert_eq!(run(), 1)`).
            format!("fn run() -> u32 {{\n    demo::api()\n}}\n\n#[test]\nfn {t}() {{\n    let v = run();\n    assert_eq!(v, 1);\n}}\n"),
        )
        .unwrap();
    }
    // A third test calls its helper only inside `assert_eq!`, which rust-analyzer's index leaves out: the parser fills it.
    fs::write(
        project.join("tests/third.rs"),
        "fn run() -> u32 {\n    demo::api()\n}\n\n#[test]\nfn third() {\n    assert_eq!(run(), 1);\n}\n",
    )
    .unwrap();
    let root = project.to_str().unwrap();
    footnote(&state, &["code-index", "--deep", "--no-install", root]);
    let found = footnote(&state, &["code", "run", "--root", root]);
    let mut pairs: Vec<(String, String)> = found["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["path"].as_str().unwrap_or_default().replace('\\', "/"),
                s["callers"][0]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        [
            ("tests/first.rs".to_string(), "first".to_string()),
            ("tests/second.rs".to_string(), "second".to_string()),
            ("tests/third.rs".to_string(), "third".to_string())
        ],
        "{found}"
    );
}

/// Lower tiers and the unresolved-call report: a call on an untyped value is unlinked by default (and reported with the
/// definitions to grep); with `FOOTNOTE_CODE_GUESSES=1` it is also listed apart as a guess, and the default links do not change.
#[test]
fn unresolved_calls_are_reported_and_guesses_stay_apart() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("requirements.txt"), "").unwrap();
    fs::write(
        project.join("store.py"),
        "class Store:\n    def save(self):\n        return 1\n",
    )
    .unwrap();
    fs::write(
        project.join("app.py"),
        "def run(store):\n    store.save()\n    print(1)\n",
    )
    .unwrap();
    let root = project.to_str().unwrap();
    let go = |guesses: bool, state: &Path, args: &[&str]| -> Value {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env("FOOTNOTE_STATE_DIR", state)
            .env("FOOTNOTE_POLICY_FILE", dir.path().join("no-policy.json"))
            .env("PATH", dir.path().join("empty"))
            .args(args);
        if guesses {
            c.env("FOOTNOTE_CODE_GUESSES", "1");
        }
        serde_json::from_slice(&c.output().unwrap().stdout).unwrap()
    };
    let plain = dir.path().join("plain");
    go(false, &plain, &["code-index", root]);
    let save = go(false, &plain, &["code", "save", "--root", root]);
    assert_eq!(
        save["symbols"][0]["callers"],
        serde_json::json!([]),
        "{save}"
    );
    assert!(
        save["symbols"][0].get("guessed_callers").is_none(),
        "{save}"
    );
    let miss = go(false, &plain, &["code-unresolved", "run", "--root", root]);
    let calls = miss["unresolved"].as_array().unwrap();
    let find = |n: &str| {
        calls
            .iter()
            .find(|c| c["name"] == n)
            .unwrap_or_else(|| panic!("{miss}"))
    };
    assert_eq!(
        find("save")["candidates"],
        serde_json::json!(["store.py:2"]),
        "{miss}"
    );
    assert_eq!(find("print")["candidates"], serde_json::json!([]), "{miss}");

    // Same fixture over MCP `footnote_code(op="unresolved")` for symbol, file, and missing-target error.
    let kb = plain.join("kb.db");
    let replies = crate::common::mcp_batch(
        &plain,
        Some(&kb),
        None,
        &[
            (
                1,
                "footnote_code",
                json!({"op": "unresolved", "target": "run", "root": root}),
            ),
            (
                2,
                "footnote_code",
                json!({"op": "unresolved", "target": "app.py", "root": root}),
            ),
            (
                3,
                "footnote_code",
                json!({"op": "unresolved", "root": root}),
            ),
        ],
    );
    for (idx, label) in [(0, "run"), (1, "app.py")] {
        assert_ne!(
            replies[idx]["result"]["isError"],
            json!(true),
            "{label} failed: {}",
            replies[idx]
        );
        let body: Value = serde_json::from_str(
            replies[idx]["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["target"], label, "{body}");
        assert_eq!(body["origin"], "resolved", "{body}");
        assert_eq!(body["total"], 2, "{body}");
        let calls = body["unresolved"].as_array().unwrap();
        let find = |n: &str| {
            calls
                .iter()
                .find(|c| c["name"] == n)
                .unwrap_or_else(|| panic!("{body}"))
        };
        assert_eq!(find("save")["in"], "run", "{body}");
        assert_eq!(find("save")["line"], 2, "{body}");
        assert_eq!(find("save")["candidates"], json!(["store.py:2"]), "{body}");
        assert_eq!(find("print")["candidates"], json!([]), "{body}");
    }
    assert_eq!(
        replies[2]["result"]["isError"],
        json!(true),
        "missing target must error: {}",
        replies[2]
    );

    let tiered = dir.path().join("tiered");
    go(true, &tiered, &["code-index", root]);
    let save = go(true, &tiered, &["code", "save", "--root", root]);
    assert_eq!(
        save["symbols"][0]["callers"],
        serde_json::json!([]),
        "{save}"
    );
    assert_eq!(
        save["symbols"][0]["guessed_callers"][0]["name"], "run",
        "{save}"
    );
    assert_eq!(
        save["symbols"][0]["guessed_callers"][0]["rule"], "guess_receiver_name",
        "{save}"
    );
}

/// Opt-in overlay: an index that already exists (here from rust-analyzer, run by the test) is read as the compiler graph with no
/// indexer on PATH; without the variable the same project falls back to the parser.
#[test]
fn an_existing_scip_index_is_the_compiler_graph_when_asked() {
    if !has_rust_analyzer() {
        eprintln!("rust-analyzer not installed: skipped");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("demo");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        project.join("src/lib.rs"),
        "pub fn run() -> u32 {\n    helper()\n}\n\nfn helper() -> u32 {\n    1\n}\n",
    )
    .unwrap();
    let index = dir.path().join("ready.scip");
    let made = std::process::Command::new("rust-analyzer")
        .args(["scip"])
        .arg(&project)
        .arg("--output")
        .arg(&index)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let run = |scip: bool| -> Value {
        let mut c = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        c.env(
            "FOOTNOTE_STATE_DIR",
            dir.path().join(format!("state{scip}")),
        )
        .env("FOOTNOTE_POLICY_FILE", dir.path().join("no-policy.json"))
        .env("PATH", dir.path().join("empty"))
        .args([
            "code-index",
            "--deep",
            "--no-install",
            project.to_str().unwrap(),
        ]);
        if scip {
            c.env("FOOTNOTE_CODE_SCIP", &index);
        }
        serde_json::from_slice(&c.output().unwrap().stdout).unwrap()
    };
    let with = run(true);
    assert_eq!(
        (with["origin"].as_str(), with["indexer"].as_str()),
        (Some("compiler"), Some("existing SCIP index")),
        "{with}"
    );
    assert_eq!(run(false)["origin"], "resolved");
}

#[test]
fn scip_java_overlay_via_footnote_code_scip_indexes_and_merges_java() {
    fn pb_bytes(field_num: u8, bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![(field_num << 3) | 2];
        let mut n = bytes.len();
        loop {
            let b = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
        out.extend_from_slice(bytes);
        out
    }
    fn pb_varint(field_num: u8, val: u8) -> Vec<u8> {
        vec![field_num << 3, val]
    }
    fn pb_occ(range: &[u8], sym: &str, roles: u8, enclosing: Option<&[u8]>) -> Vec<u8> {
        let mut o = pb_bytes(1, range);
        o.extend(pb_bytes(2, sym.as_bytes()));
        if roles != 0 {
            o.extend(pb_varint(3, roles));
        }
        if let Some(enc) = enclosing {
            o.extend(pb_bytes(7, enc));
        }
        o
    }
    fn pb_sym(sym: &str, display: &str, sig: &str) -> Vec<u8> {
        let mut s = pb_bytes(1, sym.as_bytes());
        s.extend(pb_bytes(6, display.as_bytes()));
        s.extend(pb_bytes(7, &pb_bytes(5, sig.as_bytes())));
        s
    }

    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("java_proj");
    fs::create_dir_all(project.join("src/main/java/com/example")).unwrap();
    fs::write(
        project.join("src/main/java/com/example/Greeter.java"),
        "package com.example;\npublic class Greeter {\n    public String greet(String name) {\n        return \"hi \" + name;\n    }\n}\n",
    )
    .unwrap();
    fs::write(
        project.join("src/main/java/com/example/App.java"),
        "package com.example;\npublic class App {\n    public String run(Greeter g) {\n        return g.greet(\"world\");\n    }\n}\n",
    )
    .unwrap();
    // Extra.java is intentionally omitted from the SCIP file so tree-sitter fills it as `also_parsed`.
    fs::write(
        project.join("src/main/java/com/example/Extra.java"),
        "package com.example;\npublic class Extra {\n    public int ping() { return 1; }\n}\n",
    )
    .unwrap();

    let sym_greeter = "semanticdb maven com.example/demo 1.0.0 com/example/Greeter#";
    let sym_greet =
        "semanticdb maven com.example/demo 1.0.0 com/example/Greeter#greet(Ljava/lang/String;).";
    let sym_run =
        "semanticdb maven com.example/demo 1.0.0 com/example/App#run(Lcom/example/Greeter;).";

    let mut doc_greeter = pb_bytes(1, b"src/main/java/com/example/Greeter.java");
    doc_greeter.extend(pb_bytes(
        2,
        &pb_occ(&[1, 13, 20], sym_greeter, 1, Some(&[1, 0, 5, 1])),
    ));
    doc_greeter.extend(pb_bytes(
        2,
        &pb_occ(&[2, 18, 23], sym_greet, 1, Some(&[2, 4, 4, 5])),
    ));
    doc_greeter.extend(pb_bytes(
        3,
        &pb_sym(sym_greeter, "Greeter", "public class Greeter"),
    ));
    doc_greeter.extend(pb_bytes(
        3,
        &pb_sym(sym_greet, "greet", "public String greet(String name)"),
    ));

    let mut doc_app = pb_bytes(1, b"src/main/java/com/example/App.java");
    doc_app.extend(pb_bytes(
        2,
        &pb_occ(&[2, 18, 21], sym_run, 1, Some(&[2, 4, 4, 5])),
    ));
    doc_app.extend(pb_bytes(2, &pb_occ(&[3, 17, 22], sym_greet, 0, None)));
    doc_app.extend(pb_bytes(
        3,
        &pb_sym(sym_run, "run", "public String run(Greeter g)"),
    ));

    let mut scip_bytes = pb_bytes(2, &doc_greeter);
    scip_bytes.extend(pb_bytes(2, &doc_app));
    let scip_path = dir.path().join("java.scip");
    fs::write(&scip_path, &scip_bytes).unwrap();

    let state = dir.path().join("state");
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", dir.path().join("no-policy.json"))
        .env("PATH", dir.path().join("empty"))
        .env("FOOTNOTE_CODE_SCIP", &scip_path)
        .args([
            "code-index",
            "--deep",
            "--no-install",
            project.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let indexed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(indexed["origin"], "compiler", "{indexed}");
    assert_eq!(indexed["indexer"], "existing SCIP index", "{indexed}");
    assert_eq!(indexed["also_parsed"], 1, "{indexed}");
    assert_eq!(indexed["files"], 3, "{indexed}");

    let lookup = footnote(
        &state,
        &["code", "greet", "--root", project.to_str().unwrap()],
    );
    assert_eq!(lookup["origin"], "compiler", "{lookup}");
    assert_eq!(lookup["symbols"][0]["name"], "greet", "{lookup}");
    assert_eq!(
        lookup["symbols"][0]["callers"][0]["name"], "run",
        "{lookup}"
    );
    assert_eq!(
        lookup["symbols"][0]["callers"][0]["path"], "src/main/java/com/example/App.java",
        "{lookup}"
    );
    let extra = footnote(
        &state,
        &["code", "ping", "--root", project.to_str().unwrap()],
    );
    assert_eq!(extra["symbols"][0]["name"], "ping", "{extra}");

    // A missing FOOTNOTE_CODE_SCIP file must fail rather than silently falling back.
    let bad = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", dir.path().join("state-bad"))
        .env("FOOTNOTE_POLICY_FILE", dir.path().join("no-policy.json"))
        .env("FOOTNOTE_CODE_SCIP", dir.path().join("missing.scip"))
        .args([
            "code-index",
            "--deep",
            "--no-install",
            project.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success(), "missing SCIP file must fail");
    let bad_out = format!(
        "{}{}",
        String::from_utf8_lossy(&bad.stdout),
        String::from_utf8_lossy(&bad.stderr)
    );
    assert!(bad_out.contains("FOOTNOTE_CODE_SCIP"), "{bad_out}");
}

/// `@overload` signatures are one function: an imported name with three definitions in one file is linked (rule `import`),
/// while the same shape from two different files stays unlinked.
#[test]
fn overloaded_definitions_in_one_file_are_one_symbol() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("requirements.txt"), "").unwrap();
    fs::write(
        project.join("globals.py"),
        "from typing import overload

@overload
def current(a: int) -> int: ...
@overload
def current(a: str) -> str: ...
def current(a):
    return a
",
    )
    .unwrap();
    fs::write(
        project.join("app.py"),
        "from .globals import current

def run():
    return current(1)
",
    )
    .unwrap();
    let rules = dir.path().join("rules.tsv");
    let out = std::process::Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", dir.path().join("state"))
        .env("FOOTNOTE_POLICY_FILE", dir.path().join("no-policy.json"))
        .env("FOOTNOTE_CODE_RULES", &rules)
        .env("PATH", dir.path().join("empty"))
        .args([
            "code-index",
            "--deep",
            "--no-install",
            project.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let tsv = fs::read_to_string(&rules).unwrap();
    assert!(tsv.contains("app.py	4	current	globals.py	import"), "{tsv}");
}

/// Graph-first and capped reads (#240, #405, #645, #549): large/medium indexed files get an outline first,
/// large unindexed files get capped with paging guidance, and slices/small/named/exempt files pass through.
#[test]
fn a_large_whole_file_read_gets_outline_or_cap_and_exemptions_pass() {
    let dir = tempfile::tempdir().unwrap();
    let (state, project) = (dir.path().join("state"), dir.path().join("demo"));
    fs::create_dir_all(&project).unwrap();
    let rows = |n: usize| (1..=n).map(|i| format!("row {i}\n")).collect::<String>();
    let big = format!(
        "def main():\n    step()\n{}\ndef step():\n    pass\n",
        "# filler\n".repeat(2500)
    );
    let mid_heavy = format!(
        "def mid_entry():\n    mid_helper()\n{}\ndef mid_helper():\n    pass\n",
        "# detailed documentation comment line padding past six kilobytes\n".repeat(210)
    );
    assert!(mid_heavy.len() > 6 * 1024 && mid_heavy.lines().count() < 500);
    let mid_light = format!("def light_only():\n    pass\n{}", "# x\n".repeat(250));
    assert!(mid_light.len() < 6 * 1024 && mid_light.lines().count() < 500);

    fs::write(project.join("big.py"), big).unwrap();
    fs::write(project.join("small.py"), "def tiny():\n    pass\n").unwrap();
    fs::write(project.join("mid_heavy.py"), mid_heavy).unwrap();
    fs::write(project.join("mid_light.py"), mid_light).unwrap();
    fs::write(project.join("run.log"), rows(2500)).unwrap();
    fs::write(project.join("named.log"), rows(2500)).unwrap();
    fs::write(project.join("short.log"), rows(100)).unwrap();
    fs::write(project.join("shot.png"), rows(2500)).unwrap();

    let root = project.to_str().unwrap();
    footnote(&state, &["code-index", root]);

    let transcript = dir.path().join("session.jsonl");
    fs::write(
        &transcript,
        json!({"type": "user", "message": {"role": "user", "content": "why does named.log fail?"}})
            .to_string(),
    )
    .unwrap();
    let hook = |input: Value| {
        let event = json!({"hook_event_name": "PreToolUse", "tool_name": "Read", "cwd": root,
            "transcript_path": transcript, "tool_input": input});
        let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
            .env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
            .args(["hook", "lean"])
            .write_stdin(event.to_string())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let path = |f: &str| project.join(f).to_string_lossy().into_owned();
    let denied = |out: &str| -> String {
        let v: Value = serde_json::from_str(out).unwrap();
        assert_eq!(
            v["hookSpecificOutput"]["permissionDecision"], "deny",
            "{out}"
        );
        v["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .to_string()
    };

    // Indexed large & medium-heavy files get outline (never unindexed cap).
    let outline = denied(&hook(json!({"file_path": path("big.py")})));
    assert!(
        outline.contains("big.py has 2505 lines")
            && outline.contains("function main")
            && outline.contains("function step")
            && outline.contains("outline")
            && !outline.contains("code graph does not index"),
        "{outline}"
    );
    let mid_reason = denied(&hook(json!({"file_path": path("mid_heavy.py")})));
    assert!(
        mid_reason.contains("function mid_entry") && mid_reason.contains("outline"),
        "{mid_reason}"
    );

    // Large unindexed file gets read cap without content lines.
    let capped = denied(&hook(json!({"file_path": path("run.log")})));
    assert!(
        capped.contains("2500 lines")
            && !capped.contains("row 1")
            && !capped.contains("row 2500")
            && capped.contains("offset and limit")
            && capped.contains("Grep"),
        "{capped}"
    );

    // Slices, small/light indexed files, user-named files, short logs, and exempt extensions pass through.
    for pass_input in [
        json!({"file_path": path("big.py"), "limit": 2000}),
        json!({"file_path": path("small.py")}),
        json!({"file_path": path("mid_light.py")}),
        json!({"file_path": path("run.log"), "limit": 100}),
        json!({"file_path": path("run.log"), "offset": 10}),
        json!({"file_path": path("named.log")}),
        json!({"file_path": path("short.log")}),
        json!({"file_path": path("shot.png")}),
    ] {
        assert_eq!(hook(pass_input.clone()), "", "should pass: {pass_input}");
    }
}

/// Issue #85: `footnote impact --diff [BASE]` maps git hunks to enclosing symbols, lists external callers
/// outside the diff, and surfaces anchored `locked` decisions and `fix` memories while strictly isolating
/// foreign-project and `personal` records.
#[test]
fn impact_diff_maps_working_tree_and_base_ref_with_anchored_memory_isolation() {
    let git = |cwd: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("diffproj");
    fs::create_dir_all(repo.join("tests")).unwrap();

    fs::write(
        repo.join("core.py"),
        "def helper(x):\n    return x + 1\n\ndef internal_wrap(x):\n    return helper(x)\n\ndef untouched_sibling(x):\n    return helper(x)\n",
    )
    .unwrap();
    fs::write(
        repo.join("api.py"),
        "from core import internal_wrap\n\ndef endpoint(x):\n    return internal_wrap(x)\n",
    )
    .unwrap();
    fs::write(
        repo.join("tests/test_api.py"),
        "from api import endpoint\n\ndef test_endpoint():\n    return endpoint(1)\n",
    )
    .unwrap();

    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test User"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "initial"]);

    let root = repo.to_str().unwrap();
    footnote(&state, &["code-index", root]);

    #[cfg(feature = "memory")]
    {
        fs::create_dir_all(&state).unwrap();
        let mem_db = state.join("memory.db");
        let memories = json!([
            {
                "text": "Locked rule: core.py helper must stay pure and deterministic.",
                "kind": "preference",
                "scope": "diffproj",
                "observed_at": "2026-11-24",
                "tags": ["locked"],
                "code": ["core.py"]
            },
            {
                "text": "Past fix: helper overflowed on negative inputs before clamping.",
                "kind": "fix",
                "scope": "global",
                "observed_at": "2026-11-23",
                "tags": ["bugfix"],
                "code": ["helper"]
            },
            {
                "text": "Foreign project locked rule that must not leak into diffproj.",
                "kind": "preference",
                "scope": "otherproj",
                "observed_at": "2026-11-25",
                "tags": ["locked"],
                "code": ["core.py", "helper"]
            },
            {
                "text": "Private personal note anchored to core.py that must NEVER leak.",
                "kind": "fix",
                "scope": "personal",
                "observed_at": "2026-11-25",
                "tags": ["locked"],
                "code": ["core.py", "helper"]
            }
        ]);
        let rem = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
            .env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
            .args(["--db", mem_db.to_str().unwrap(), "remember"])
            .write_stdin(memories.to_string())
            .output()
            .unwrap();
        assert!(
            rem.status.success(),
            "remember failed: {}{}",
            String::from_utf8_lossy(&rem.stdout),
            String::from_utf8_lossy(&rem.stderr)
        );
    }

    // 1. Clean working tree -> empty diff blast radius (CLI + batched MCP omitted target & target="diff").
    let clean = footnote(&state, &["impact", "--diff", "--root", root]);
    assert_eq!(clean["mode"], "diff", "{clean}");
    assert_eq!(clean["changed_files"], json!([]), "{clean}");
    assert_eq!(clean["changed_symbols"], json!([]), "{clean}");
    assert_eq!(clean["callers"], json!([]), "{clean}");
    assert_eq!(clean["tests"], json!([]), "{clean}");
    let mem_db = state.join("memory.db");
    let mcp_clean = crate::common::mcp_batch(
        &state,
        Some(&mem_db),
        None,
        &[
            (1, "footnote_code", json!({"op": "impact", "root": root})),
            (
                2,
                "footnote_code",
                json!({"op": "impact", "target": "diff", "root": root}),
            ),
        ],
    );
    for r in &mcp_clean {
        assert_eq!(r["result"]["isError"], false, "{r}");
        let v: Value =
            serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(v["mode"], "diff", "{v}");
        assert_eq!(v["changed_files"], json!([]), "{v}");
        assert_eq!(v["changed_symbols"], json!([]), "{v}");
    }

    // 2. Uncommitted working-tree edits (without re-indexing!) + untracked file.
    //    Insert extra lines in `helper` so `internal_wrap` shifts downward in the working tree:
    //    stale-aware mapping must still resolve both `helper` and `internal_wrap` accurately.
    fs::write(
        repo.join("core.py"),
        "def helper(x):\n    y = x + 1\n    z = y + 1\n    return z\n\ndef internal_wrap(x):\n    return helper(x) + 2\n\ndef untouched_sibling(x):\n    return helper(x)\n",
    )
    .unwrap();
    fs::write(repo.join("scratch.py"), "def tmp():\n    pass\n").unwrap();

    let wt = footnote_frozen(&state, &["impact", "--diff", "--root", root]);
    assert_eq!(wt["mode"], "diff", "{wt}");
    assert!(wt["base"].is_null(), "{wt}");
    assert_eq!(wt["untracked_files"], json!(["scratch.py"]), "{wt}");
    assert_eq!(wt["stale"], json!(["core.py"]), "{wt}");

    let syms: Vec<&str> = wt["changed_symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(syms, vec!["helper", "internal_wrap"], "{wt}");

    let callers: Vec<(&str, u64)> = wt["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["level"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        callers,
        vec![("endpoint", 1), ("untouched_sibling", 1)],
        "{wt}"
    );
    let tests: Vec<(&str, u64)> = wt["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["level"].as_u64().unwrap()))
        .collect();
    assert_eq!(tests, vec![("test_endpoint", 2)], "{wt}");

    #[cfg(feature = "memory")]
    {
        let locked = wt["locked_decisions"].as_array().unwrap();
        assert_eq!(locked.len(), 1, "{wt}");
        assert!(
            locked[0]["text"]
                .as_str()
                .unwrap()
                .contains("core.py helper must stay pure"),
            "{wt}"
        );
        let fixes = wt["fixes"].as_array().unwrap();
        assert_eq!(fixes.len(), 1, "{wt}");
        assert!(
            fixes[0]["text"]
                .as_str()
                .unwrap()
                .contains("helper overflowed"),
            "{wt}"
        );
        let dumped = wt.to_string();
        assert!(
            !dumped.contains("NEVER leak"),
            "personal memory leaked: {wt}"
        );
        assert!(
            !dumped.contains("Foreign project"),
            "foreign scope leaked: {wt}"
        );
    }

    // MCP working-tree diff + single-symbol impact parity (same diffproj fixture, autosync off via mcp_batch).
    {
        let mcp_wt = crate::common::mcp_batch(
            &state,
            Some(&mem_db),
            None,
            &[
                (1, "footnote_code", json!({"op": "impact", "root": root})),
                (
                    2,
                    "footnote_code",
                    json!({"op": "impact", "target": "helper", "root": root}),
                ),
            ],
        );
        assert_eq!(mcp_wt[0]["result"]["isError"], false, "{}", mcp_wt[0]);
        let mv: Value =
            serde_json::from_str(mcp_wt[0]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(mv["mode"], "diff", "{mv}");
        assert_eq!(mv["untracked_files"], json!(["scratch.py"]), "{mv}");
        let msyms: Vec<&str> = mv["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(msyms, vec!["helper", "internal_wrap"], "{mv}");
        #[cfg(feature = "memory")]
        {
            assert_eq!(mv["locked_decisions"].as_array().unwrap().len(), 1, "{mv}");
            assert_eq!(mv["fixes"].as_array().unwrap().len(), 1, "{mv}");
            assert_eq!(mv["memories"].as_array().unwrap().len(), 2, "{mv}");
            assert!(!mv.to_string().contains("NEVER leak"), "{mv}");
        }
        assert_eq!(mcp_wt[1]["result"]["isError"], false, "{}", mcp_wt[1]);
        let single: Value =
            serde_json::from_str(mcp_wt[1]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert!(single.get("mode").is_none(), "{single}");
        assert!(
            single["callers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == "internal_wrap"),
            "{single}"
        );
    }

    // 3. Commit the change, remove untracked file, re-index, and run explicit base-ref diff (`HEAD~1` and `HEAD~1..HEAD`).
    fs::remove_file(repo.join("scratch.py")).unwrap();
    git(&repo, &["add", "core.py"]);
    git(&repo, &["commit", "-m", "update helper and internal_wrap"]);
    footnote(&state, &["code-index", root]);

    for base_arg in ["HEAD~1", "HEAD~1..HEAD"] {
        let rev = footnote(&state, &["code-impact", "--diff", base_arg, "--root", root]);
        assert_eq!(rev["mode"], "diff", "{rev}");
        assert_eq!(rev["base"], base_arg, "{rev}");
        assert_eq!(rev["stale"], json!([]), "{rev}");
        assert_eq!(rev["untracked_files"], json!([]), "{rev}");
        let rev_syms: Vec<&str> = rev["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(rev_syms, vec!["helper", "internal_wrap"], "{rev}");
        let rev_callers: Vec<&str> = rev["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(rev_callers, vec!["endpoint", "untouched_sibling"], "{rev}");
        #[cfg(feature = "memory")]
        {
            assert_eq!(rev["counts"]["locked_decisions"], 1, "{rev}");
            assert_eq!(rev["counts"]["fixes"], 1, "{rev}");
            assert!(!rev.to_string().contains("NEVER leak"), "{rev}");
        }
    }

    // MCP base-ref diff + invalid parameter / bad-ref error checks (extra invalid-ref unit matrix in src/mcp/code.rs).
    {
        let mcp_rev = crate::common::mcp_batch(
            &state,
            Some(&mem_db),
            None,
            &[
                (
                    1,
                    "footnote_code",
                    json!({"op": "impact", "base": "HEAD~1", "root": root}),
                ),
                (
                    2,
                    "footnote_code",
                    json!({"op": "impact", "target": "diff", "base": "HEAD~1..HEAD", "root": root}),
                ),
                (
                    3,
                    "footnote_code",
                    json!({"op": "impact", "base": "--stat", "root": root}),
                ),
                (
                    4,
                    "footnote_code",
                    json!({"op": "impact", "target": "helper", "base": "HEAD~1", "root": root}),
                ),
                (
                    5,
                    "footnote_code",
                    json!({"op": "read", "target": "helper", "base": "HEAD~1", "root": root}),
                ),
            ],
        );
        for ok_r in &mcp_rev[..2] {
            assert_eq!(ok_r["result"]["isError"], false, "{ok_r}");
            let rv: Value =
                serde_json::from_str(ok_r["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(rv["mode"], "diff", "{rv}");
            assert_eq!(rv["stale"], json!([]), "{rv}");
            let rsyms: Vec<&str> = rv["changed_symbols"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["name"].as_str().unwrap())
                .collect();
            assert_eq!(rsyms, vec!["helper", "internal_wrap"], "{rv}");
        }
        for err_r in &mcp_rev[2..] {
            assert_eq!(err_r["result"]["isError"], true, "{err_r}");
        }
    }

    // 4. Error cases: non-git folder, mutual exclusivity, missing target, invalid base ref.
    let non_git = dir.path().join("plain");
    fs::create_dir_all(&non_git).unwrap();
    fs::write(non_git.join("a.py"), "def f():\n    pass\n").unwrap();
    footnote(&state, &["code-index", non_git.to_str().unwrap()]);
    let run_raw = |args: &[&str]| {
        Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
            .env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(args)
            .output()
            .unwrap()
    };

    let not_git = run_raw(&["impact", "--diff", "--root", non_git.to_str().unwrap()]);
    assert!(!not_git.status.success(), "{not_git:?}");
    assert!(
        String::from_utf8_lossy(&not_git.stdout).contains("not a git repository"),
        "{}",
        String::from_utf8_lossy(&not_git.stdout)
    );

    let conflict = run_raw(&["impact", "helper", "--diff", "--root", root]);
    assert!(!conflict.status.success(), "name + --diff must fail");

    let missing = run_raw(&["impact", "--root", root]);
    assert!(
        !missing.status.success(),
        "missing name and --diff must fail"
    );

    let bad_ref = run_raw(&["impact", "--diff", "nonexistent-ref-999", "--root", root]);
    assert!(!bad_ref.status.success(), "bad base ref must fail");
}

#[test]
fn polyglot_code_map_emits_language_breakdown_and_cross_language_bridges() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("polyglot");
    let write = |rel: &str, body: &str| {
        let p = repo.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    };

    write(
        "crates/pyext/Cargo.toml",
        "[package]\nname = \"pyext\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        "crates/pyext/src/lib.rs",
        r#"
#[pyfunction]
#[pyo3(name = "fast_score")]
fn fast_score_impl(x: i32) -> i32 { x * 2 }

#[pymodule]
fn pyext(_m: &Bound<'_, PyModule>) -> PyResult<()> {
    Ok(())
}
"#,
    );
    write(
        "src-tauri/Cargo.toml",
        "[package]\nname = \"desktop\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        "src-tauri/src/lib.rs",
        r#"
#[tauri::command]
pub async fn sync_orders() -> Result<(), String> {
    let _q = "INSERT INTO orders (id) VALUES (1)";
    let _r = router.route("/v1/orders", post(sync_orders));
    Ok(())
}
"#,
    );
    write(
        "pyapp/worker.py",
        r#"
from pyext import fast_score

def process():
    q = "SELECT id FROM orders"
    return fast_score(1)

def summarize():
    return 0
"#,
    );
    write(
        "pyapp/helper.ts",
        "export function helper_note(): string { return 'mixed'; }\n",
    );
    write(
        "frontend/app.ts",
        r#"
export async function triggerSync() {
  await invoke<void>("sync_orders");
  await fetch("/v1/orders");
}
"#,
    );

    let run = |args: &[&str]| -> Value {
        let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
            .env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
            .env("PATH", dir.path().join("empty"))
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(args)
            .timeout(Duration::from_secs(120))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "footnote failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let root = repo.to_str().unwrap();
    let idx = run(&["code-index", root]);
    assert_eq!(idx["origin"], "resolved", "{idx}");

    let map = run(&["code-map", "--root", root]);
    assert_eq!(map, run(&["code-map", "--root", root]));

    let blocks = map["blocks"].as_array().unwrap();
    let block = |name: &str| {
        blocks
            .iter()
            .find(|b| b["name"] == name)
            .unwrap_or_else(|| panic!("missing block {name}: {map}"))
    };
    assert_eq!(block("crates/pyext")["language"], "rust");
    assert_eq!(block("src-tauri/src")["language"], "rust");
    assert_eq!(block("frontend")["language"], "typescript");
    let pyapp_langs = block("pyapp")["languages"].as_array().unwrap();
    assert_eq!(pyapp_langs.len(), 2, "{pyapp_langs:?}");
    assert_eq!(block("pyapp")["language"], "python");

    // Cross-language bridges stay separate from intra-language `links`.
    assert_eq!(map["links"], json!([]), "{map}");
    let bridges = map["bridges"].as_array().unwrap();
    let find_bridge = |from: &str, to: &str, kind: &str| {
        bridges
            .iter()
            .find(|b| b["from"] == from && b["to"] == to && b["kind"] == kind)
            .unwrap_or_else(|| panic!("missing bridge {from} -> {to} ({kind}): {map}"))
    };

    let pyo3 = find_bridge("pyapp", "crates/pyext", "pyo3");
    assert_eq!(pyo3["origin"], "static_bridge");
    assert_eq!(pyo3["items"], json!(["pyext.fast_score"]));
    assert!(
        pyo3["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e.as_str().unwrap().starts_with("pyapp/worker.py:")),
        "{pyo3}"
    );

    let tauri = find_bridge("frontend", "src-tauri/src", "tauri_ipc");
    assert_eq!(tauri["items"], json!(["sync_orders"]));

    let http = find_bridge("frontend", "src-tauri/src", "http_route");
    assert_eq!(http["items"], json!(["POST /v1/orders"]));

    let sql = find_bridge("src-tauri/src", "pyapp", "sql_table");
    assert_eq!(sql["items"], json!(["orders"]));
}

#[test]
fn code_impact_surfaces_js_null_caller_tests_and_inline_rust_tests() {
    let git = |cwd: &Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let mcp_impact = |state: &Path, args: Value| -> Value {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "footnote_code", "arguments": args}
        });
        let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
            .env("FOOTNOTE_STATE_DIR", state)
            .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
            .env("FOOTNOTE_NO_LIVE_FETCH", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args([
                "--db",
                state.join("kb.db").to_str().unwrap(),
                "serve",
                "--mcp",
            ])
            .write_stdin(format!("{call}\n"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let resp: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_ne!(resp["result"]["isError"], true, "{resp}");
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    // 1. JS project with anonymous `test("...", () => helper())` callbacks (`caller_id IS NULL`).
    {
        let dir = tempfile::tempdir().unwrap();
        let (state, repo) = (dir.path().join("state"), dir.path().join("js_repo"));
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(
            repo.join("src/math.js"),
            "export function helper(x) {\n  return x + 1;\n}\n",
        )
        .unwrap();
        fs::write(
            repo.join("foo.test.js"),
            "import { test } from 'node:test';\nimport { helper } from './src/math.js';\n\ntest('direct helper', () => {\n  helper(1);\n});\n",
        )
        .unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["config", "user.name", "Test User"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "initial"]);

        let root = repo.to_str().unwrap();
        let idx = footnote(&state, &["code-index", root]);
        assert_eq!(idx["origin"], "resolved", "{idx}");

        let assert_js_test = |v: &Value| {
            let tests = v["tests"].as_array().unwrap();
            assert!(
                tests.iter().any(|t| {
                    t["path"] == "foo.test.js" && t["name"] == "<top-level>" && t["kind"] == "file"
                }),
                "{v}"
            );
        };

        assert_js_test(&footnote(
            &state,
            &["code-impact", "helper", "--root", root],
        ));
        assert_js_test(&mcp_impact(
            &state,
            json!({"op": "impact", "target": "helper", "root": root}),
        ));

        fs::write(
            repo.join("src/math.js"),
            "export function helper(x) {\n  return x + 2;\n}\n",
        )
        .unwrap();
        assert_js_test(&footnote(
            &state,
            &["code-impact", "--diff", "--root", root],
        ));
        assert_js_test(&mcp_impact(&state, json!({"op": "impact", "root": root})));
    }

    // 2. Rust crate with inline `#[cfg(test)] mod tests { #[test] fn helper_works() { ... } }`
    //    and top-level `#[test] fn standalone_check()` (neither named `test_*`), under both
    //    `base_ts` (`resolved`) and `rust-analyzer scip` (`compiler`).
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("rust_repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(repo.join("src/lib.rs"), "pub mod foo;\npub mod bar;\n").unwrap();
    fs::write(
        repo.join("src/foo.rs"),
        r#"pub fn helper() -> u32 {
    1
}

#[test]
fn standalone_check() {
    let _ = helper();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_works() {
        let _ = helper();
    }
}
"#,
    )
    .unwrap();
    fs::write(
        repo.join("src/bar.rs"),
        "pub fn run() -> u32 {\n    crate::foo::helper()\n}\n",
    )
    .unwrap();
    let root = repo.to_str().unwrap();

    let assert_rust_impact = |v: &Value| {
        let tests: Vec<&str> = v["tests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(
            tests.contains(&"helper_works") && tests.contains(&"standalone_check"),
            "expected inline #[test] callers in .tests: {v}"
        );
        let callers: Vec<&str> = v["callers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["name"].as_str())
            .collect();
        assert!(
            callers.contains(&"run"),
            "expected bar::run in .callers: {v}"
        );
        assert!(
            !callers.contains(&"helper_works") && !callers.contains(&"standalone_check"),
            "tests must not remain in .callers: {v}"
        );
    };

    // 2a. tree-sitter (`base_ts` / `resolved`)
    let ts_state = dir.path().join("ts_state");
    let ts_idx_out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &ts_state)
        .env("FOOTNOTE_POLICY_FILE", ts_state.join("no-policy.json"))
        .env("PATH", dir.path().join("empty"))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(["code-index", root])
        .output()
        .unwrap();
    assert!(ts_idx_out.status.success(), "{ts_idx_out:?}");
    let ts_idx: Value = serde_json::from_slice(&ts_idx_out.stdout).unwrap();
    assert_eq!(ts_idx["origin"], "resolved", "{ts_idx}");
    assert_rust_impact(&footnote(
        &ts_state,
        &["code-impact", "helper", "--root", root],
    ));
    assert_rust_impact(&mcp_impact(
        &ts_state,
        json!({"op": "impact", "target": "helper", "root": root}),
    ));

    // 2b. rust-analyzer (`compiler`)
    if has_rust_analyzer() {
        let scip_state = dir.path().join("scip_state");
        let scip_idx = footnote(&scip_state, &["code-index", "--deep", "--no-install", root]);
        assert_eq!(scip_idx["origin"], "compiler", "{scip_idx}");
        assert_rust_impact(&footnote(
            &scip_state,
            &["code-impact", "helper", "--root", root],
        ));
        assert_rust_impact(&mcp_impact(
            &scip_state,
            json!({"op": "impact", "target": "helper", "root": root}),
        ));
    }
}

#[test]
fn code_refactor_out_refuses_linked_parents_and_dangling_targets() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let outside = dir.path().join("outside");
    let state = dir.path().join("state");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(&outside).unwrap();
    let plan = dir.path().join("plan.json");
    fs::write(
        &plan,
        json!({
            "version": footnote_code::REFACTOR_PLAN_VERSION,
            "root": repo,
            "kind": "rename",
            "target": "old",
            "to": "new",
            "safe": true,
            "conflicts": [],
            "files": [],
            "summary": "test plan"
        })
        .to_string(),
    )
    .unwrap();

    let link_directory = |target: &Path, link: &Path| {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        Command::new(footnote_core::windows_system_executable("cmd.exe").unwrap())
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .assert()
            .success();
    };
    let linked = repo.join("linked");
    link_directory(&outside, &linked);
    let missing = outside.join("missing");
    let dangling = repo.join("dangling.json");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&missing, &dangling).unwrap();
    #[cfg(windows)]
    if std::os::windows::fs::symlink_file(&missing, &dangling).is_err() {
        // Junctions work on Windows hosts where file symlink creation is restricted.
        fs::create_dir(&missing).unwrap();
        link_directory(&missing, &dangling);
        fs::remove_dir(&missing).unwrap();
    }

    let save = |path: &Path| {
        footnote(
            &state,
            &[
                "code-refactor",
                "--plan",
                plan.to_str().unwrap(),
                "--out",
                path.to_str().unwrap(),
            ],
        )
    };
    let linked_result = save(&linked.join("new/plan.json"));
    let dangling_result = save(&dangling);
    for response in [linked_result, dangling_result] {
        assert!(
            response["error"]
                .as_str()
                .is_some_and(|error| error.contains("refusing symlink/reparse point")),
            "{response}"
        );
    }
    assert!(!outside.join("new").exists());
    assert!(!missing.exists());
    let regular = repo.join("exports/plan.json");
    assert_eq!(save(&regular)["safe"], true);
    assert!(regular.is_file());
}

#[test]
fn code_refactor_cli_plans_validates_preconditions_rolls_back_and_applies_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("crate_demo");
    fs::create_dir_all(repo.join("src")).unwrap();

    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"cli_refactor_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    let orig_util = "pub fn helper() -> u32 { 21 }\n";
    let orig_extra = "pub fn extra_val() -> u32 { 21 }\n";
    let orig_lib = concat!(
        "pub mod util;\n",
        "pub mod extra;\n",
        "use crate::util::helper;\n",
        "pub fn run() -> u32 { helper() + crate::extra::extra_val() }\n",
    );
    let orig_main = "fn main() { println!(\"{}\", cli_refactor_demo::run()); }\n";
    fs::write(repo.join("src/util.rs"), orig_util).unwrap();
    fs::write(repo.join("src/extra.rs"), orig_extra).unwrap();
    fs::write(repo.join("src/lib.rs"), orig_lib).unwrap();
    fs::write(repo.join("src/main.rs"), orig_main).unwrap();

    let root = repo.to_str().unwrap();
    let idx_out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("FOOTNOTE_CODE_PARSER", "1")
        .args(["code-index", root])
        .output()
        .unwrap();
    assert!(idx_out.status.success(), "{idx_out:?}");
    let idx: Value = serde_json::from_slice(&idx_out.stdout).unwrap();
    assert_eq!(idx["files"], 4, "{idx}");

    // 1. Dry-run `--out` writes plan JSON cleanly without altering workspace files.
    let plan_file = dir.path().join("rename_plan.json");
    let dry = footnote(
        &state,
        &[
            "code-refactor",
            "--rename",
            "helper",
            "--to",
            "compute_half",
            "--root",
            root,
            "--dry-run",
            "--out",
            plan_file.to_str().unwrap(),
        ],
    );
    assert_eq!(dry["safe"], true, "{dry}");
    assert!(plan_file.is_file());
    assert_eq!(
        fs::read_to_string(repo.join("src/util.rs")).unwrap(),
        orig_util
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/lib.rs")).unwrap(),
        orig_lib
    );

    // 2. Stale SHA-256 causes `--plan ... --apply` to fail with zero disk changes.
    let mut stale_json: Value =
        serde_json::from_str(&fs::read_to_string(&plan_file).unwrap()).unwrap();
    stale_json["files"][0]["sha256"] = json!("0".repeat(64));
    let stale_plan = dir.path().join("stale_plan.json");
    fs::write(
        &stale_plan,
        serde_json::to_string_pretty(&stale_json).unwrap(),
    )
    .unwrap();
    let stale_out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .args([
            "code-refactor",
            "--plan",
            stale_plan.to_str().unwrap(),
            "--apply",
        ])
        .output()
        .unwrap();
    assert!(
        !stale_out.status.success(),
        "stale plan apply must fail: {}",
        String::from_utf8_lossy(&stale_out.stdout)
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/util.rs")).unwrap(),
        orig_util
    );
    assert_eq!(
        fs::read_to_string(repo.join("src/lib.rs")).unwrap(),
        orig_lib
    );

    // 3. Apply valid saved plan via stdin `--plan - --apply`, then verify DB update + `cargo check`.
    let plan_bytes = fs::read(&plan_file).unwrap();
    let applied_out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .args(["code-refactor", "--plan", "-", "--apply"])
        .write_stdin(plan_bytes)
        .output()
        .unwrap();
    assert!(
        applied_out.status.success(),
        "apply failed: {}",
        String::from_utf8_lossy(&applied_out.stderr)
    );
    let applied: Value = serde_json::from_slice(&applied_out.stdout).unwrap();
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["reindexed"], true);

    let lookup_new = footnote(&state, &["code", "compute_half", "--root", root]);
    assert!(
        !lookup_new["symbols"].as_array().unwrap().is_empty(),
        "re-indexed graph should find compute_half: {lookup_new}"
    );

    // 4. Direct CLI `--move` + `--apply`, followed by `--dissolve` + `--apply`, both green in `cargo check`.
    let moved = footnote(
        &state,
        &[
            "code-refactor",
            "--move",
            "src/util.rs",
            "--to",
            "src/math/calc.rs",
            "--root",
            root,
            "--apply",
        ],
    );
    assert_eq!(moved["ok"], true, "{moved}");
    assert!(!repo.join("src/util.rs").exists());
    assert!(repo.join("src/math/calc.rs").is_file());
    assert!(repo.join("src/math/mod.rs").is_file());

    let check_move = Command::new("cargo")
        .args(["check", "--offline"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        check_move.status.success(),
        "cargo check failed after CLI move:\n{}",
        String::from_utf8_lossy(&check_move.stderr)
    );

    let dissolved = footnote(
        &state,
        &[
            "code-refactor",
            "--dissolve",
            "src/extra.rs",
            "--to",
            "src/lib.rs",
            "--root",
            root,
            "--apply",
        ],
    );
    assert_eq!(dissolved["ok"], true, "{dissolved}");
    assert!(!repo.join("src/extra.rs").exists());

    let check_dissolve = Command::new("cargo")
        .args(["check", "--offline"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        check_dissolve.status.success(),
        "cargo check failed after CLI dissolve:\n{}",
        String::from_utf8_lossy(&check_dissolve.stderr)
    );
}

fn test_scip_varint(mut n: usize) -> Vec<u8> {
    let mut v = vec![];
    while n >= 0x80 {
        v.push((n & 0x7f) as u8 | 0x80);
        n >>= 7;
    }
    v.push(n as u8);
    v
}

fn test_scip_field(n: u8, bytes: &[u8]) -> Vec<u8> {
    let mut v = vec![n << 3 | 2];
    v.extend(test_scip_varint(bytes.len()));
    v.extend_from_slice(bytes);
    v
}

fn mock_ts_scip_index() -> Vec<u8> {
    let (f, g) = (
        "scip-typescript npm demo 1.0.0 src/`a.ts`/f().",
        "scip-typescript npm demo 1.0.0 src/`a.ts`/g().",
    );
    let occ = |range: &[u8], sym: &str, roles: u8, enc: Option<&[u8]>| {
        let mut o = test_scip_field(1, range);
        o.extend(test_scip_field(2, sym.as_bytes()));
        if roles != 0 {
            o.extend([3 << 3, roles]);
        }
        if let Some(e) = enc {
            o.extend(test_scip_field(7, e));
        }
        test_scip_field(2, &o)
    };
    let mut doc = test_scip_field(1, b"src/a.ts");
    doc.extend(occ(&[0, 9, 10], f, 1, Some(&[0, 0, 0, 15])));
    doc.extend(occ(&[1, 9, 10], g, 1, Some(&[1, 0, 1, 22])));
    doc.extend(occ(&[1, 15, 16], f, 0, None));
    test_scip_field(2, &doc)
}

#[test]
fn default_code_index_returns_fast_and_upgrades_precisely_in_background() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let project = dir.path().join("demo");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(project.join("tsconfig.json"), "{}").unwrap();
    fs::write(
        project.join("src/a.ts"),
        "function f() {}\nfunction g() { f(); }\n",
    )
    .unwrap();
    let scip_path = dir.path().join("mock.scip");
    fs::write(&scip_path, mock_ts_scip_index()).unwrap();

    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let marker = dir.path().join("indexer.done");
    if cfg!(windows) {
        fs::write(
            bin.join("scip-typescript.cmd"),
            format!(
                "@echo off\r\nif \"%1\"==\"--version\" (echo 0.0.0& exit /b 0)\r\nping -n 4 127.0.0.1 >nul\r\ncopy /y \"%FAKE_SCIP%\" \"%4\" >nul\r\necho done > \"{}\"\r\n",
                marker.display()
            ),
        )
        .unwrap();
    } else {
        let sh = bin.join("scip-typescript");
        fs::write(
            &sh,
            format!(
                "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 0.0.0; exit 0; }}\nsleep 3\nPATH=\"/usr/bin:/bin:$PATH\" cp \"$FAKE_SCIP\" \"$4\"\nprintf done > \"{}\"\n",
                marker.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    let root = project.to_str().unwrap();
    let test_path = if cfg!(windows) {
        let sys32 = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
            .join("System32");
        std::env::join_paths([bin.as_path(), sys32.as_path()]).unwrap()
    } else {
        bin.as_os_str().to_owned()
    };
    let t0 = std::time::Instant::now();
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    cmd.env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("PATH", &test_path)
        .env("FAKE_SCIP", &scip_path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(["code-index", root]);
    let fast_out = cmd.output().unwrap();
    let elapsed = t0.elapsed();
    assert!(
        fast_out.status.success(),
        "{}",
        String::from_utf8_lossy(&fast_out.stderr)
    );
    let fast: Value = serde_json::from_slice(&fast_out.stdout).unwrap();
    assert_eq!(fast["origin"], "resolved", "{fast}");
    assert_eq!(fast["precise_upgrade"], "background", "{fast}");
    assert!(
        elapsed < Duration::from_secs(2),
        "cold code-index waited on background indexer: {elapsed:?}"
    );

    // Queries succeed immediately while the background indexer sleeps.
    let immediate = footnote(&state, &["code", "f", "--root", root]);
    assert_eq!(immediate["origin"], "resolved", "{immediate}");
    assert_eq!(
        immediate["symbols"][0]["callers"][0]["name"], "g",
        "{immediate}"
    );

    // Wait for detached `--precise-upgrade` to promote the graph to `compiler`.
    let db_path = std::path::PathBuf::from(fast["db"].as_str().unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let upgraded = loop {
        if marker.is_file() {
            let v = footnote(&state, &["code", "f", "--root", root]);
            if v["origin"] == "compiler" {
                break v;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for background precise upgrade (marker={})",
            marker.is_file()
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(upgraded["origin"], "compiler", "{upgraded}");
    assert_eq!(
        upgraded["symbols"][0]["callers"][0]["name"], "g",
        "{upgraded}"
    );

    // Re-running plain `code-index` on a warm compiler graph preserves `origin == "compiler"`.
    let mut warm_cmd = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
    warm_cmd
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("PATH", &test_path)
        .env("FAKE_SCIP", &scip_path)
        .args(["code-index", root]);
    let warm_out = warm_cmd.output().unwrap();
    assert!(warm_out.status.success());
    let warm: Value = serde_json::from_slice(&warm_out.stdout).unwrap();
    assert_eq!(warm["origin"], "compiler", "{warm}");
    assert_eq!(warm["precise_upgrade"], "up_to_date", "{warm}");

    // Ensure no background `--precise-upgrade` still holds locks/handles inside tempdir before drop.
    let plock = footnote_code::sync::precise_lock_path(&db_path);
    let unlock_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while footnote_code::sync::updating(&db_path)
        || (plock.is_file()
            && std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&plock)
                .is_ok_and(|f| f.try_lock().is_err()))
    {
        if std::time::Instant::now() >= unlock_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn mock_ts_single_def_scip(path: &[u8], sym: &str) -> Vec<u8> {
    let mut occ = test_scip_field(1, &[0, 16, 21]);
    occ.extend(test_scip_field(2, sym.as_bytes()));
    occ.extend([3 << 3, 1]);
    occ.extend(test_scip_field(7, &[0, 0, 0, 26]));
    let mut doc = test_scip_field(1, path);
    doc.extend(test_scip_field(2, &occ));
    test_scip_field(2, &doc)
}

#[test]
fn upgrade_precise_preserves_concurrent_edits_as_reparsed() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("tsconfig.json"), "{}").unwrap();
    fs::write(repo.join("src/a.ts"), "export function alpha() {}\n").unwrap();
    fs::write(repo.join("src/b.ts"), "export function beta_old() {}\n").unwrap();

    let fake_scip = dir.path().join("mock.scip");
    let mut scip_bytes = mock_ts_single_def_scip(
        b"src/a.ts",
        "scip-typescript npm demo 1.0.0 src/`a.ts`/alpha().",
    );
    scip_bytes.extend(mock_ts_single_def_scip(
        b"src/b.ts",
        "scip-typescript npm demo 1.0.0 src/`b.ts`/beta_old().",
    ));
    fs::write(&fake_scip, &scip_bytes).unwrap();

    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    if cfg!(windows) {
        fs::write(
            bin.join("scip-typescript.cmd"),
            "@echo off\r\nif \"%1\"==\"--version\" (echo 0.0.0& exit /b 0)\r\ncopy /y \"%FAKE_SCIP%\" \"%4\" >nul\r\n",
        )
        .unwrap();
    } else {
        let sh = bin.join("scip-typescript");
        fs::write(
            &sh,
            "#!/bin/sh\n[ \"$1\" = --version ] && { echo 0.0.0; exit 0; }\nPATH=\"/usr/bin:/bin:$PATH\" cp \"$FAKE_SCIP\" \"$4\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let test_path = if cfg!(windows) {
        let sys32 = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
            .join("System32");
        std::env::join_paths([bin.as_path(), sys32.as_path()]).unwrap()
    } else {
        bin.as_os_str().to_owned()
    };

    let root = repo.to_str().unwrap();
    // Pass 1: fast parser graph via CLI (`FOOTNOTE_CODE_PARSER=1` isolates Pass 1 cleanly).
    let pass1_out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("FOOTNOTE_CODE_PARSER", "1")
        .args(["code-index", root])
        .output()
        .unwrap();
    assert!(pass1_out.status.success(), "{pass1_out:?}");
    let pass1: Value = serde_json::from_slice(&pass1_out.stdout).unwrap();
    assert_eq!(pass1["origin"], "resolved", "{pass1}");
    let db_path = std::path::PathBuf::from(pass1["db"].as_str().unwrap());

    // Edit `src/b.ts` while Pass 2 (`--precise-upgrade`) has not yet committed.
    fs::write(repo.join("src/b.ts"), "export function beta_new() {}\n").unwrap();

    let pass2_out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", &state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .env("PATH", &test_path)
        .env("FAKE_SCIP", &fake_scip)
        .args(["code-index", "--precise-upgrade", root])
        .output()
        .unwrap();
    assert!(pass2_out.status.success(), "{pass2_out:?}");
    let upgraded: Value = serde_json::from_slice(&pass2_out.stdout).unwrap();
    assert_eq!(upgraded["origin"], "compiler", "{upgraded}");
    assert_eq!(upgraded["precise_upgrade"], "done", "{upgraded}");

    let fresh = footnote_code::sync::check(&db_path).unwrap();
    assert_eq!(fresh.reparsed, vec!["src/b.ts"], "{fresh:?}");

    let b_new = footnote(&state, &["code", "beta_new", "--root", root]);
    assert_eq!(b_new["origin"], "compiler", "{b_new}");
    assert_eq!(b_new["symbols"][0]["name"], "beta_new", "{b_new}");

    let b_old = footnote(&state, &["code", "beta_old", "--root", root]);
    assert!(
        b_old["symbols"].as_array().unwrap().is_empty(),
        "stale SCIP symbol must not overwrite concurrent edit: {b_old}"
    );
}

#[test]
fn code_index_reuses_shared_facts_cache_across_checkouts() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    fs::create_dir_all(&state).unwrap();

    let repo_a = dir.path().join("repo-a");
    let repo_b = dir.path().join("repo-b");
    let repo_c = dir.path().join("repo-c");
    for repo in [&repo_a, &repo_b, &repo_c] {
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(
            repo.join("src/util.py"),
            "def greet(name: str) -> str:\n    return f'hi {name}'\n",
        )
        .unwrap();
        fs::write(
            repo.join("src/app.py"),
            "from src.util import greet\n\ndef run() -> str:\n    return greet('world')\n",
        )
        .unwrap();
    }

    let run_index = |repo: &Path, extra_env: &[(&str, &str)]| -> Value {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("footnote"));
        cmd.env("FOOTNOTE_STATE_DIR", &state)
            .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
            .env("FOOTNOTE_CODE_PARSER", "1");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let out = cmd
            .args(["code-index", repo.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let idx_a = run_index(&repo_a, &[]);
    assert!(idx_a.get("facts_cache_hits").is_none(), "{idx_a}");
    assert!(
        state.join("code").join("shared.facts-cache").is_file(),
        "shared.facts-cache should be created beside graph dbs"
    );

    let idx_b = run_index(&repo_b, &[]);
    assert_eq!(idx_b["facts_cache_hits"], 2, "{idx_b}");

    // Opt-out bypasses L2 cache cleanly even when shared.facts-cache is populated.
    let idx_c = run_index(&repo_c, &[("FOOTNOTE_CODE_NO_GLOBAL_CACHE", "1")]);
    assert!(idx_c.get("facts_cache_hits").is_none(), "{idx_c}");

    let query_a = footnote(
        &state,
        &["code", "greet", "--root", repo_a.to_str().unwrap()],
    );
    let query_b = footnote(
        &state,
        &["code", "greet", "--root", repo_b.to_str().unwrap()],
    );
    assert_eq!(query_a["symbols"].as_array().unwrap().len(), 1, "{query_a}");
    assert_eq!(
        query_a["symbols"][0]["callers"].as_array().unwrap().len(),
        query_b["symbols"][0]["callers"].as_array().unwrap().len(),
        "L2 cache hit must yield identical callers: {query_a} vs {query_b}"
    );
}

#[test]
fn default_lookup_reports_truncation_and_puts_cross_file_callers_first() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("a_def.py"),
        "def helper(x):\n    return x + 1\n\ndef local_a(x):\n    return helper(x)\n\ndef local_b(x):\n    return helper(x)\n",
    )
    .unwrap();
    fs::write(
        repo.join("z_ext.py"),
        "from a_def import helper\n\ndef ext(x):\n    return helper(x)\n",
    )
    .unwrap();
    let root = repo.to_str().unwrap();
    footnote(&state, &["code-index", root]);

    let full = footnote_frozen(&state, &["code", "helper", "--root", root, "--limit", "10"]);
    let full_sym = &full["symbols"][0];
    assert!(full_sym.get("more_callers").is_none(), "{full}");
    assert!(full_sym.get("total_callers").is_none(), "{full}");
    let full_paths: Vec<&str> = full_sym["callers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["path"].as_str())
        .collect();
    assert_eq!(
        full_paths,
        vec!["z_ext.py", "a_def.py", "a_def.py"],
        "{full}"
    );

    let capped = footnote_frozen(&state, &["code", "helper", "--root", root, "--limit", "2"]);
    let cap_sym = &capped["symbols"][0];
    assert_eq!(cap_sym["more_callers"], true, "{capped}");
    assert_eq!(cap_sym["total_callers"], 3, "{capped}");
    let cap_paths: Vec<&str> = cap_sym["callers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["path"].as_str())
        .collect();
    assert_eq!(cap_paths, vec!["z_ext.py", "a_def.py"], "{capped}");
}
