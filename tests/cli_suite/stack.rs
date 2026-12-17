use assert_cmd::Command;
use serde_json::Value;
use std::{fs, path::Path, time::Duration};

fn footnote(state: &Path, args: &[&str]) -> Value {
    let out = Command::new(assert_cmd::cargo::cargo_bin!("footnote"))
        .env("FOOTNOTE_STATE_DIR", state)
        .env("FOOTNOTE_POLICY_FILE", state.join("no-policy.json"))
        .args(args)
        .timeout(Duration::from_secs(120))
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
}

fn lib<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["libraries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["name"] == name)
        .unwrap_or_else(|| panic!("{name} in {v}"))
}

/// Manifests win, lockfiles pin versions, reruns diff only changes, and an empty folder asks one question
/// and persists `--library` answers with source `user`.
#[test]
fn manifests_diff_and_empty_folder_answer() {
    let dir = tempfile::tempdir().unwrap();
    let (state, empty, p) = (
        dir.path().join("state"),
        dir.path().join("empty"),
        dir.path().join("app"),
    );
    fs::create_dir_all(&empty).unwrap();
    fs::create_dir_all(&p).unwrap();

    // 1. Empty folder asks one short question without creating memory.db; `--library` records source `user`.
    let empty_root = empty.to_str().unwrap();
    let ask = footnote(&state, &["stack", empty_root]);
    assert_eq!(ask["status"], "needs_answer", "{ask}");
    assert!(
        ask["question"].as_str().unwrap().len() < 200
            && ask["libraries"].as_array().unwrap().is_empty()
    );
    assert!(!state.join("memory.db").exists());
    let told = footnote(
        &state,
        &["stack", empty_root, "--library", "pypi:flask@3.0.0"],
    );
    let flask = lib(&told, "flask");
    assert_eq!(
        (&flask["source"], &flask["version"], &flask["exact"]),
        (&"user".into(), &"3.0.0".into(), &true.into())
    );
    assert_eq!(told["recorded"], true);

    // 2. Multi-ecosystem manifests win over bare imports, lockfiles pin versions, reruns emit diffs.
    fs::write(
        p.join("Cargo.toml"),
        "[package]\nname = \"app\"\n[dependencies]\nserde = \"1\"\nanyhow = \"1\"\n",
    )
    .unwrap();
    fs::write(
        p.join("Cargo.lock"),
        "[[package]]\nname = \"serde\"\nversion = \"1.0.229\"\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        p.join("package.json"),
        r#"{"dependencies": {"react": "^18.2.0"}}"#,
    )
    .unwrap();
    fs::write(
        p.join("requirements.txt"),
        "flask==3.0.0\n# comment\n-r other.txt\n",
    )
    .unwrap();
    fs::write(
        p.join("go.mod"),
        "module app\nrequire github.com/gin-gonic/gin v1.9.1\n",
    )
    .unwrap();
    // An import with no manifest entry is not used while manifests exist.
    fs::write(p.join("x.py"), "import numpy\n").unwrap();
    let root = p.to_str().unwrap();

    let first = footnote(&state, &["stack", root]);
    assert_eq!(
        (first["status"].as_str(), first["recorded"].as_bool()),
        (Some("detected"), Some(true)),
        "{first}"
    );
    let serde = lib(&first, "serde");
    assert_eq!(
        (&serde["version"], &serde["exact"], &serde["source"]),
        (&"1.0.229".into(), &true.into(), &"manifest".into())
    );
    assert_eq!(lib(&first, "anyhow")["exact"], false);
    assert_eq!(
        (
            &lib(&first, "react")["ecosystem"],
            &lib(&first, "react")["version"]
        ),
        (&"npm".into(), &"^18.2.0".into())
    );
    assert_eq!(lib(&first, "flask")["version"], "3.0.0");
    assert_eq!(lib(&first, "github.com/gin-gonic/gin")["ecosystem"], "go");
    assert!(
        first["libraries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|l| l["name"] != "numpy"),
        "{first}"
    );

    let same = footnote(&state, &["stack", root]);
    assert_eq!(same["status"], "unchanged", "{same}");
    assert!(
        same.get("libraries").is_none() && same["recorded"] == false,
        "{same}"
    );

    fs::write(
        p.join("Cargo.toml"),
        "[package]\nname = \"app\"\n[dependencies]\nserde = \"1\"\nurl = \"2\"\n",
    )
    .unwrap();
    let next = footnote(&state, &["stack", root]);
    assert_eq!(
        (next["status"].as_str(), next["recorded"].as_bool()),
        (Some("changed"), Some(true)),
        "{next}"
    );
    assert_eq!(next["changes"]["added"][0]["name"], "url", "{next}");
    assert_eq!(next["changes"]["removed"][0]["name"], "anyhow", "{next}");
    assert!(next.get("libraries").is_none(), "{next}");
    assert_eq!(footnote(&state, &["stack", root])["status"], "unchanged");
}

/// Imports only (flask + requests): `stack` suggests requirements.txt; `write` previews without `--yes`,
/// writes with `--yes`, maps import names to packages, skips Cargo.toml, and never overwrites existing files.
#[test]
fn write_preview_applies_with_yes_and_preserves_existing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, p) = (dir.path().join("state"), dir.path().join("app"));
    fs::create_dir_all(&p).unwrap();
    fs::write(
        p.join("app.py"),
        "import flask\nimport requests\nimport yaml\nfrom PIL import Image\nimport cv2\nimport os\n",
    )
    .unwrap();
    let root = p.to_str().unwrap();
    let s = footnote(&state, &["stack", root]);
    assert_eq!(s["suggestion"][0]["file"], "requirements.txt");
    assert!(
        s["suggestion"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("reproducible")
    );

    let shown = footnote(&state, &["stack", "write", root]);
    assert_eq!(shown["written"], false);
    assert_eq!(shown["files"][0]["status"], "preview");
    let content = shown["files"][0]["content"].as_str().unwrap();
    for pkg in ["flask", "requests", "pyyaml", "pillow", "opencv-python"] {
        assert!(content.lines().any(|l| l == pkg), "{pkg} in {content}");
    }
    assert!(
        !p.join("requirements.txt").exists(),
        "no write without --yes"
    );

    let done = footnote(&state, &["stack", "write", root, "--yes"]);
    assert_eq!(done["written"], true);
    assert_eq!(
        fs::read_to_string(p.join("requirements.txt")).unwrap(),
        content
    );

    // An existing file is never overwritten, and Cargo.toml is skipped with a note.
    fs::write(p.join("requirements.txt"), "# mine\n").unwrap();
    fs::write(p.join("main.rs"), "use serde::Serialize;\nfn main() {}\n").unwrap();
    let again = footnote(&state, &["stack", "write", root, "--yes"]);
    assert_eq!(again["written"], false);
    let status = |f: &str| {
        again["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["file"] == f)
            .map(|x| x["status"].clone())
    };
    assert_eq!(status("Cargo.toml"), Some("skipped".into()));
    assert_eq!(status("requirements.txt"), Some("exists".into()));
    assert_eq!(
        fs::read_to_string(p.join("requirements.txt")).unwrap(),
        "# mine\n"
    );
}
