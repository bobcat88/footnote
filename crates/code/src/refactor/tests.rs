use super::cycle::check_import_cycle_after_rewrite;
use super::graph::MAX_AST_DEPTH;
use super::imports::rewrite_workspace_imports;
use super::transfer::{TransferOutputs, TransferSpec};
#[allow(unused_imports)]
use super::*;
use crate::ts::ast_depth_exceeds;
use std::process::Command;

pub(super) fn write_file(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, text).unwrap();
}

pub(super) fn fixture_plan(root: &Path, files: Vec<FilePlan>) -> RefactorPlan {
    RefactorPlan {
        version: REFACTOR_PLAN_VERSION,
        kind: RefactorKind::Move,
        root: root.display().to_string(),
        target: "old.rs".into(),
        to: "src/new.rs".into(),
        safe: true,
        conflicts: vec![],
        files,
        summary: "refactor apply fixture".into(),
    }
}

pub(super) fn fixture_file(root: &Path, path: &str, action: FileAction) -> FilePlan {
    let original = "fn original() {}\r\n";
    let (sha256, content) = if action == FileAction::Create {
        (String::new(), Some(original.into()))
    } else {
        write_file(root, path, original);
        (read_live_file(root, path).unwrap().guarded.sha256, None)
    };
    let edits = if action == FileAction::Edit {
        vec![TextEdit {
            start_byte: 3,
            end_byte: 11,
            line: 1,
            old_text: "original".into(),
            new_text: "changed".into(),
        }]
    } else {
        vec![]
    };
    FilePlan {
        path: path.into(),
        sha256,
        action,
        edits,
        content,
    }
}

#[test]
fn apply_refuses_git_metadata_and_footnoteignore_paths_for_every_action() {
    for path in [
        ".git/hooks/pre-commit",
        ".git/config",
        ".GIT/config",
        "sub/.git/config",
        ".env",
        "secrets/key.rs",
    ] {
        for action in [FileAction::Create, FileAction::Edit, FileAction::Delete] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            write_file(root, ".footnoteignore", ".env\nsecrets/\n");
            let original = "fn original() {}\r\n";
            let before = (action != FileAction::Create).then(|| {
                write_file(root, path, original);
                original.as_bytes().to_vec()
            });
            // Hash by hand: `read_live_file` itself now refuses these paths.
            let plan = fixture_plan(
                root,
                vec![FilePlan {
                    path: path.into(),
                    sha256: footnote_core::hash(original.as_bytes()),
                    action,
                    edits: if action == FileAction::Edit {
                        vec![TextEdit {
                            start_byte: 3,
                            end_byte: 11,
                            line: 1,
                            old_text: "original".into(),
                            new_text: "changed".into(),
                        }]
                    } else {
                        vec![]
                    },
                    content: (action == FileAction::Create).then(|| original.into()),
                }],
            );

            let err = apply_plan(root, None, &plan).unwrap_err().to_string();
            assert!(
                err.contains("path_excluded") || err.contains("excluded"),
                "{action:?} {path}: {err}"
            );
            match before {
                Some(bytes) => assert_eq!(fs::read(root.join(path)).unwrap(), bytes),
                None => assert!(!root.join(path).exists(), "{path} was created"),
            }
        }
    }
}

#[test]
fn apply_refuses_oversized_create_content() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut file = fixture_file(root, "src/big.rs", FileAction::Create);
    file.content = Some("a".repeat(crate::read::MAX_SOURCE_FILE_BYTES as usize + 1));
    let plan = fixture_plan(root, vec![file]);
    let err = apply_plan(root, None, &plan).unwrap_err().to_string();
    assert!(err.contains("exceeds"), "{err}");
    assert!(!root.join("src/big.rs").exists());
}

#[test]
fn rename_rejects_invalid_identifiers_and_keywords() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "src/lib.rs", "pub fn helper() -> u32 { 1 }\n");
    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    for bad in ["", "123abc", "foo-bar", "foo::bar", "fn", "match", "_"] {
        let plan = plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "helper", bad).unwrap();
        assert!(!plan.safe, "expected `{bad}` to be rejected: {:?}", plan);
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.kind == "invalid_identifier"),
            "expected invalid_identifier conflict for `{bad}`: {:?}",
            plan.conflicts
        );
        assert!(plan.files.is_empty());
    }
}

#[test]
fn rename_reports_deeply_nested_source_as_conflict() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/lib.js",
        "export function helper() { return 1; }\n",
    );
    let nested = |depth: usize| {
        format!(
            "import {{ helper }} from \"./lib.js\";\nexport const x = {}helper(){};\n",
            "(".repeat(depth),
            ")".repeat(depth)
        )
    };
    // Index a shallow copy (the indexer is not under test), then swap in the hostile file.
    write_file(t.path(), "src/evil.js", &nested(1));
    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    // Just under the cap: the recursive walkers must finish on a default 2 MiB test thread.
    write_file(t.path(), "src/evil.js", &nested(MAX_AST_DEPTH - 8));
    let plan = plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "helper", "calc").unwrap();
    assert!(
        plan.conflicts
            .iter()
            .all(|c| c.kind != "parse_depth_exceeded"),
        "{:?}",
        plan.conflicts
    );
    assert!(plan.files.iter().any(|f| f.path == "src/evil.js"));

    // Far over the cap: a blocked plan, not a stack overflow.
    write_file(t.path(), "src/evil.js", &nested(200_000));
    let plan = plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "helper", "calc").unwrap();
    assert!(!plan.safe);
    assert!(plan.files.is_empty());
    assert!(
        plan.conflicts
            .iter()
            .any(|c| c.kind == "parse_depth_exceeded" && c.path.as_deref() == Some("src/evil.js")),
        "{:?}",
        plan.conflicts
    );
}

#[test]
fn ast_depth_check_counts_levels_iteratively() {
    let mut parser = Parser::new();
    parser.set_language(&CodeLang::Js.ts_language()).unwrap();
    // program > expression_statement > number
    let tree = parser.parse("1;", None).unwrap();
    assert!(!ast_depth_exceeds(tree.root_node(), 2));
    assert!(ast_depth_exceeds(tree.root_node(), 1));
}

#[test]
fn rename_catches_top_level_and_local_scope_collisions() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/lib.rs",
        "pub fn alpha() -> u32 { 1 }\npub fn beta() -> u32 { alpha() }\n",
    );
    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    let top_coll =
        plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "alpha", "beta").unwrap();
    assert!(!top_coll.safe);
    assert!(
        top_coll
            .conflicts
            .iter()
            .any(|c| c.kind == "name_collision")
    );

    // Local shadow capture inside caller:
    let t2 = tempfile::tempdir().unwrap();
    write_file(
        t2.path(),
        "src/lib.rs",
        "pub fn alpha() -> u32 { 1 }\npub fn run() -> u32 { let shadow = 2; alpha() + shadow }\n",
    );
    let db2 = t2.path().join("code.db");
    crate::index(t2.path(), &db2).unwrap();
    let shadow_coll = plan_refactor(
        Some(&db2),
        t2.path(),
        RefactorKind::Rename,
        "alpha",
        "shadow",
    )
    .unwrap();
    assert!(!shadow_coll.safe);
    assert!(
        shadow_coll
            .conflicts
            .iter()
            .any(|c| c.kind == "name_collision")
    );
}

#[test]
fn rename_preserves_comments_strings_and_partial_identifiers() {
    let t = tempfile::tempdir().unwrap();
    let src = r#"// helper should stay in comments
pub fn helper() -> u32 { 42 }
pub fn helper_extended() -> u32 { helper() + 1 }
pub fn label() -> &'static str { "helper" }
"#;
    write_file(t.path(), "src/lib.rs", src);
    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    let plan = plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Rename,
        "helper",
        "compute",
    )
    .unwrap();
    assert!(plan.safe, "unexpected conflicts: {:?}", plan.conflicts);
    let report = apply_plan(t.path(), Some(&db), &plan).unwrap();
    assert!(report.reindexed);

    let after = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
    assert!(after.contains("// helper should stay in comments"));
    assert!(after.contains("pub fn compute() -> u32 { 42 }"));
    assert!(after.contains("pub fn helper_extended() -> u32 { compute() + 1 }"));
    assert!(after.contains("\"helper\""));
}

#[test]
fn apply_plan_leaves_graph_synced_after_move() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/a.rs",
        "pub fn alpha() -> u32 { 1 }
",
    );
    write_file(
        t.path(),
        "src/b.rs",
        "pub fn beta() -> u32 { 2 }
",
    );
    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    let plan = plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Move,
        "src/a.rs",
        "src/moved/a.rs",
    )
    .unwrap();
    assert!(plan.safe, "conflicts: {:?}", plan.conflicts);
    let report = apply_plan(t.path(), Some(&db), &plan).unwrap();
    assert!(report.reindexed);
    assert!(t.path().join("src/moved/a.rs").is_file());
    assert!(!t.path().join("src/a.rs").exists());

    // The sync inside apply_plan caught the created and deleted files: nothing is left to do.
    let again = crate::sync::sync(t.path(), &db).unwrap();
    // (`stamps refreshed`: only a file time moved within the same second; no content differs.)
    let state = again["sync"].as_str().unwrap_or_default();
    assert!(
        state == "nothing changed" || state == "stamps refreshed",
        "{again}"
    );
}

#[test]
fn move_rejects_path_escape_and_destination_collision() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "src/a.rs", "pub fn f() {}\n");
    write_file(t.path(), "src/b.rs", "pub fn g() {}\n");

    for escape in [
        "../outside.rs",
        "/etc/passwd",
        "C:\\Windows\\foo.rs",
        "src/../../x.rs",
    ] {
        let plan = plan_refactor(None, t.path(), RefactorKind::Move, "src/a.rs", escape).unwrap();
        assert!(!plan.safe, "expected escape rejected: {escape}");
        assert!(
            plan.conflicts.iter().any(|c| c.kind == "path_outside_root"),
            "{:?}",
            plan.conflicts
        );
    }

    let exists = plan_refactor(None, t.path(), RefactorKind::Move, "src/a.rs", "src/b.rs").unwrap();
    assert!(!exists.safe);
    assert!(
        exists
            .conflicts
            .iter()
            .any(|c| c.kind == "destination_exists")
    );
}

#[test]
fn move_detects_pub_super_visibility_boundary_conflict() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "Cargo.toml",
        "[package]\nname = \"vis_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_file(t.path(), "src/lib.rs", "pub mod sub;\npub mod other;\n");
    write_file(
        t.path(),
        "src/sub/mod.rs",
        "pub mod secret;\npub fn call_secret() { secret::hidden(); }\n",
    );
    write_file(t.path(), "src/sub/secret.rs", "pub(super) fn hidden() {}\n");
    write_file(t.path(), "src/other/mod.rs", "");

    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    let plan = plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Move,
        "src/sub/secret.rs",
        "src/other/secret.rs",
    )
    .unwrap();
    assert!(!plan.safe);
    assert!(
        plan.conflicts
            .iter()
            .any(|c| c.kind == "visibility_conflict"),
        "expected visibility conflict: {:?}",
        plan.conflicts
    );
}

#[test]
fn cycle_check_and_import_rewrite_share_one_read_and_parse_per_file() {
    let t = tempfile::tempdir().unwrap();
    let files: Vec<String> = ["src/a.rs", "src/b.rs", "src/c.rs", "tools/x.py", "web/y.ts"]
        .iter()
        .map(|f| f.to_string())
        .collect();
    for f in &files {
        write_file(
            t.path(),
            f,
            "// fixture
",
        );
    }
    let canon_root = fs::canonicalize(t.path()).unwrap();
    let mut cache = PlanFileCache::default();
    let mut conflicts = Vec::new();
    let tsconfigs = TsConfigMap::default();
    let py_ctx = PyWorkspaceCtx::new(&files);
    let spec = TransferSpec {
        from_norm: "src/a.rs",
        to_norm: "src/d.rs",
        old_mod: None,
        new_mod: None,
        crates: &[],
        tsconfigs: &tsconfigs,
        py_ctx: &py_ctx,
        is_dissolve: false,
    };
    check_import_cycle_after_rewrite(t.path(), &mut cache, &files, &spec, &mut conflicts);
    assert_eq!((cache.reads, cache.parses), (files.len(), files.len()));
    let mut edits = BTreeMap::new();
    let mut shas = HashMap::new();
    rewrite_workspace_imports(
        t.path(),
        &mut cache,
        &canon_root,
        &files,
        &spec,
        &mut TransferOutputs {
            edits_by_file: &mut edits,
            shas: &mut shas,
            conflicts: &mut conflicts,
        },
    )
    .unwrap();
    // The second pass hit the cache: no further read or parse, and one parser per language.
    assert_eq!((cache.reads, cache.parses), (files.len(), files.len()));
    assert_eq!(cache.parsers.len(), 3);
    assert!(conflicts.is_empty());
}

#[test]
fn move_and_dissolve_detect_import_cycles() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "pkg/__init__.py", "");
    write_file(
        t.path(),
        "pkg/a.py",
        "from pkg.b import f\ndef g(): return f()\n",
    );
    write_file(
        t.path(),
        "pkg/b.py",
        "from pkg.a import g\ndef f(): return 1\n",
    );

    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "pkg/a.py",
        "pkg/a_moved.py",
    )
    .unwrap();
    assert!(!plan.safe);
    assert!(
        plan.conflicts.iter().any(|c| c.kind == "import_cycle"),
        "expected import_cycle: {:?}",
        plan.conflicts
    );

    // 3-node cycle formed on dissolve: c -> a -> b -> c when dissolving c into b.
    let t2 = tempfile::tempdir().unwrap();
    write_file(t2.path(), "pkg/__init__.py", "");
    write_file(
        t2.path(),
        "pkg/a.py",
        "from pkg.b import fb\ndef fa(): return fb()\n",
    );
    write_file(t2.path(), "pkg/b.py", "def fb(): return 1\n");
    write_file(
        t2.path(),
        "pkg/c.py",
        "from pkg.a import fa\ndef fc(): return fa()\n",
    );
    let dis = plan_refactor(
        None,
        t2.path(),
        RefactorKind::Dissolve,
        "pkg/c.py",
        "pkg/b.py",
    )
    .unwrap();
    assert!(!dis.safe);
    assert!(
        dis.conflicts.iter().any(|c| c.kind == "import_cycle"),
        "expected import_cycle on dissolve: {:?}",
        dis.conflicts
    );
}

#[test]
fn apply_rejects_stale_sha256_with_zero_disk_changes() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/lib.rs",
        "pub fn alpha() -> u32 { 1 }\npub fn use_it() -> u32 { alpha() }\n",
    );
    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    let plan = plan_refactor(Some(&db), t.path(), RefactorKind::Rename, "alpha", "beta").unwrap();
    assert!(plan.safe);

    // Mutate file on disk after planning.
    let modified_disk = "pub fn alpha() -> u32 { 99 }\npub fn use_it() -> u32 { alpha() }\n";
    write_file(t.path(), "src/lib.rs", modified_disk);

    let err = apply_plan(t.path(), Some(&db), &plan).unwrap_err();
    assert!(
        err.to_string().contains("SHA-256 mismatch"),
        "unexpected error: {err:#}"
    );
    assert_eq!(
        fs::read_to_string(t.path().join("src/lib.rs")).unwrap(),
        modified_disk
    );
}

#[test]
fn round_trip_rust_rename_and_module_move_passes_cargo_check() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "Cargo.toml",
        "[package]\nname = \"refactor_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_file(
        t.path(),
        "src/lib.rs",
        "pub mod util;\nuse crate::util::helper;\npub fn run() -> u32 { helper() + crate::util::helper() }\n",
    );
    write_file(
        t.path(),
        "src/util.rs",
        "// helper doc\npub fn helper() -> u32 { 42 }\n",
    );
    write_file(
        t.path(),
        "src/main.rs",
        "fn main() { println!(\"{}\", refactor_demo::run()); }\n",
    );

    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    // 1. Rename symbol `helper` -> `compute_answer`.
    let rename_plan = plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Rename,
        "helper",
        "compute_answer",
    )
    .unwrap();
    assert!(
        rename_plan.safe,
        "rename conflicts: {:?}",
        rename_plan.conflicts
    );
    let r1 = apply_plan(t.path(), Some(&db), &rename_plan).unwrap();
    assert!(r1.reindexed);

    let check1 = Command::new("cargo")
        .args(["check", "--offline"])
        .current_dir(t.path())
        .output()
        .unwrap();
    assert!(
        check1.status.success(),
        "cargo check after rename failed:\n{}",
        String::from_utf8_lossy(&check1.stderr)
    );

    // 2. Move module `src/util.rs` -> `src/core/calc.rs`.
    let move_plan = plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Move,
        "src/util.rs",
        "src/core/calc.rs",
    )
    .unwrap();
    assert!(move_plan.safe, "move conflicts: {:?}", move_plan.conflicts);
    let r2 = apply_plan(t.path(), Some(&db), &move_plan).unwrap();
    assert!(r2.reindexed);
    assert!(!t.path().join("src/util.rs").exists());
    assert!(t.path().join("src/core/calc.rs").is_file());
    assert!(t.path().join("src/core/mod.rs").is_file());

    let check2 = Command::new("cargo")
        .args(["check", "--offline"])
        .current_dir(t.path())
        .output()
        .unwrap();
    assert!(
        check2.status.success(),
        "cargo check after move failed:\n{}",
        String::from_utf8_lossy(&check2.stderr)
    );
}

#[test]
fn dissolve_merges_rust_module_into_target_and_detects_collisions() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "Cargo.toml",
        "[package]\nname = \"dissolve_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_file(
        t.path(),
        "src/lib.rs",
        "pub mod extra;\nuse crate::extra::part;\npub fn base() -> u32 { part() + 1 }\n",
    );
    write_file(t.path(), "src/extra.rs", "pub fn part() -> u32 { 41 }\n");

    let dis = plan_refactor(
        None,
        t.path(),
        RefactorKind::Dissolve,
        "src/extra.rs",
        "src/lib.rs",
    )
    .unwrap();
    assert!(
        dis.safe,
        "unexpected dissolve conflicts: {:?}",
        dis.conflicts
    );
    let rep = apply_plan(t.path(), None, &dis).unwrap();
    assert_eq!(rep.deleted, vec!["src/extra.rs"]);
    assert!(!t.path().join("src/extra.rs").exists());

    let chk = Command::new("cargo")
        .args(["check", "--offline"])
        .current_dir(t.path())
        .output()
        .unwrap();
    assert!(
        chk.status.success(),
        "cargo check failed after dissolve:\n{}",
        String::from_utf8_lossy(&chk.stderr)
    );

    // Collision check when both files define `dup`:
    let t2 = tempfile::tempdir().unwrap();
    write_file(t2.path(), "src/lib.rs", "pub mod a;\npub fn dup() {}\n");
    write_file(t2.path(), "src/a.rs", "pub fn dup() {}\n");
    let coll = plan_refactor(
        None,
        t2.path(),
        RefactorKind::Dissolve,
        "src/a.rs",
        "src/lib.rs",
    )
    .unwrap();
    assert!(!coll.safe);
    assert!(coll.conflicts.iter().any(|c| c.kind == "name_collision"));
}

fn rust_move_fixture(lib: &str, sub_mod: &str) -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "Cargo.toml",
        "[package]\nname = \"move_attrs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_file(t.path(), "src/lib.rs", lib);
    write_file(t.path(), "src/fixtures.rs", "pub fn f() {}\n");
    write_file(t.path(), "src/other.rs", "pub fn o() {}\n");
    write_file(t.path(), "src/sub/mod.rs", sub_mod);
    t
}

#[test]
fn rust_move_takes_outer_attributes_along_and_leaves_neighbours() {
    let t = rust_move_fixture(
        "pub mod sub;\n/// fixtures\n#[cfg(test)]\nmod fixtures;\npub mod other;\n",
        "pub mod x;\n",
    );
    write_file(t.path(), "src/sub/x.rs", "");
    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "src/fixtures.rs",
        "src/sub/fixtures.rs",
    )
    .unwrap();
    assert!(plan.safe, "{:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();
    let lib = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
    assert_eq!(lib, "pub mod sub;\npub mod other;\n");
    let sub = fs::read_to_string(t.path().join("src/sub/mod.rs")).unwrap();
    assert_eq!(
        sub,
        "pub mod x;\n/// fixtures\n#[cfg(test)]\nmod fixtures;\n"
    );
}

#[test]
fn rust_dissolve_removes_the_attributes_of_the_dissolved_mod() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "Cargo.toml",
        "[package]\nname = \"dissolve_attrs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_file(
        t.path(),
        "src/lib.rs",
        "/// extra\nmod extra;\npub mod other;\n",
    );
    write_file(t.path(), "src/extra.rs", "pub fn part() {}\n");
    write_file(t.path(), "src/other.rs", "pub fn o() {}\n");
    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Dissolve,
        "src/extra.rs",
        "src/other.rs",
    )
    .unwrap();
    assert!(plan.safe, "{:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();
    let lib = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
    assert_eq!(lib, "pub mod other;\n");
}

#[test]
fn rust_dissolve_blocks_a_cfg_gated_mod() {
    for attr in [
        "#[cfg(test)]",
        "#[cfg(feature = \"y\")]",
        "#[allow(dead_code)]",
    ] {
        let t = tempfile::tempdir().unwrap();
        write_file(
            t.path(),
            "Cargo.toml",
            "[package]\nname = \"dissolve_cfg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        let lib = format!("/// docs\n{attr}\nmod extra;\npub mod other;\n");
        write_file(t.path(), "src/lib.rs", &lib);
        write_file(t.path(), "src/extra.rs", "pub fn part() {}\n");
        write_file(t.path(), "src/other.rs", "pub fn o() {}\n");
        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Dissolve,
            "src/extra.rs",
            "src/other.rs",
        )
        .unwrap();
        assert!(!plan.safe, "{attr} must block the dissolve");
        let c = plan
            .conflicts
            .iter()
            .find(|c| c.kind == "mod_attribute")
            .unwrap_or_else(|| panic!("{attr}: {:?}", plan.conflicts));
        assert!(c.detail.contains(attr), "{}", c.detail);
        assert_eq!(c.path.as_deref(), Some("src/lib.rs"));
        assert!(plan.files.is_empty());
    }
}

#[test]
fn rust_move_blocks_a_path_attribute() {
    let t = rust_move_fixture(
        "pub mod sub;\n#[path = \"fixtures.rs\"]\nmod fixtures;\npub mod other;\n",
        "pub mod x;\n",
    );
    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "src/fixtures.rs",
        "src/sub/fixtures.rs",
    )
    .unwrap();
    assert!(!plan.safe);
    assert!(plan.conflicts.iter().any(|c| c.kind == "path_attribute"));
}

#[test]
fn rust_move_inserts_mod_after_inner_attributes_and_bom() {
    for (head, bom) in [
        ("//! docs\n#![forbid(unsafe_code)]\n", ""),
        ("//! docs\n#![forbid(unsafe_code)]\n", "\u{feff}"),
        ("", "\u{feff}"),
    ] {
        let t = rust_move_fixture(
            "pub mod sub;\nmod fixtures;\n",
            &format!("{bom}{head}pub fn g() {{}}\n"),
        );
        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Move,
            "src/fixtures.rs",
            "src/sub/fixtures.rs",
        )
        .unwrap();
        assert!(plan.safe, "{:?}", plan.conflicts);
        apply_plan(t.path(), None, &plan).unwrap();
        let sub = fs::read_to_string(t.path().join("src/sub/mod.rs")).unwrap();
        assert_eq!(
            sub,
            format!("{bom}{head}mod fixtures;\npub fn g() {{}}\n"),
            "head {head:?} bom {bom:?}"
        );
    }
}

#[test]
fn typescript_rename_and_move_rewrites_imports_and_skips_strings() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/helper.ts",
        "// keep formatId in comment\nexport function formatId(id: string): string { return id; }\nexport const note = \"formatId\";\n",
    );
    write_file(
        t.path(),
        "src/app.ts",
        "import { formatId } from './helper';\nexport function run(x: string): string { return formatId(x); }\n",
    );

    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    let rename = plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Rename,
        "formatId",
        "normalizeId",
    )
    .unwrap();
    assert!(rename.safe, "{:?}", rename.conflicts);
    apply_plan(t.path(), Some(&db), &rename).unwrap();

    let h = fs::read_to_string(t.path().join("src/helper.ts")).unwrap();
    let a = fs::read_to_string(t.path().join("src/app.ts")).unwrap();
    assert!(h.contains("// keep formatId in comment"));
    assert!(h.contains("export function normalizeId("));
    assert!(h.contains("\"formatId\""));
    assert!(a.contains("import { normalizeId } from './helper';"));
    assert!(a.contains("return normalizeId(x);"));

    let mv = plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Move,
        "src/helper.ts",
        "src/shared/id.ts",
    )
    .unwrap();
    assert!(mv.safe, "{:?}", mv.conflicts);
    apply_plan(t.path(), Some(&db), &mv).unwrap();
    assert!(!t.path().join("src/helper.ts").exists());
    assert!(t.path().join("src/shared/id.ts").is_file());
    let a2 = fs::read_to_string(t.path().join("src/app.ts")).unwrap();
    assert!(
        a2.contains("from './shared/id'"),
        "expected rewritten relative import in app.ts:\n{a2}"
    );
}

#[test]
fn typescript_move_rewrites_reexports_in_importers_and_moved_file() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/lib/util.ts",
        "export * from './base';\nexport function util(): number { return 1; }\n",
    );
    write_file(t.path(), "src/lib/base.ts", "export const base = 1;\n");
    write_file(
        t.path(),
        "src/index.ts",
        "export * from './lib/util';\nexport { util as u } from \"./lib/util\";\nexport const note = \"./lib/util\";\n",
    );

    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    let mv = plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Move,
        "src/lib/util.ts",
        "src/core/util.ts",
    )
    .unwrap();
    assert!(mv.safe, "{:?}", mv.conflicts);
    apply_plan(t.path(), Some(&db), &mv).unwrap();

    let idx = fs::read_to_string(t.path().join("src/index.ts")).unwrap();
    assert!(idx.contains("export * from './core/util';"), "{idx}");
    assert!(
        idx.contains("export { util as u } from \"./core/util\";"),
        "{idx}"
    );
    assert!(idx.contains("export const note = \"./lib/util\";"), "{idx}");
    let moved = fs::read_to_string(t.path().join("src/core/util.ts")).unwrap();
    assert!(moved.contains("export * from '../lib/base';"), "{moved}");
}

#[test]
fn typescript_dissolve_rewrites_and_drops_reexports() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/a.ts",
        "export * from './b';\nexport const a = 1;\n",
    );
    write_file(t.path(), "src/b.ts", "export const b = 2;\n");
    write_file(t.path(), "src/index.ts", "export * from './a';\n");

    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Dissolve,
        "src/a.ts",
        "src/b.ts",
    )
    .unwrap();
    assert!(plan.safe, "{:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();

    let b = fs::read_to_string(t.path().join("src/b.ts")).unwrap();
    assert!(!b.contains("from './b'"), "self re-export kept:\n{b}");
    assert!(b.contains("export const a = 1;"), "{b}");
    let idx = fs::read_to_string(t.path().join("src/index.ts")).unwrap();
    assert!(idx.contains("export * from './b';"), "{idx}");
}

#[test]
fn typescript_move_matches_js_extension_specifiers_and_keeps_them() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "src/a.ts", "export const foo = 1;\n");
    write_file(
        t.path(),
        "src/app.ts",
        "import { foo } from \"./a.js\";\nimport { foo as f2 } from './a.ts';\nimport { foo as f3 } from './a';\nexport const all = [foo, f2, f3];\n",
    );
    write_file(
        t.path(),
        "src/index.ts",
        "export * from \"./a\";\nexport * from './a.js';\nexport { foo } from \"./a\";\nexport { foo as g } from './a.js';\nexport * as ns from \"./a.js\";\nexport const note = \"./a.js\";\n",
    );

    let mv = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "src/a.ts",
        "src/lib/a.ts",
    )
    .unwrap();
    assert!(mv.safe, "{:?}", mv.conflicts);
    apply_plan(t.path(), None, &mv).unwrap();

    let app = fs::read_to_string(t.path().join("src/app.ts")).unwrap();
    assert!(app.contains("import { foo } from \"./lib/a.js\";"), "{app}");
    assert!(
        app.contains("import { foo as f2 } from './lib/a.ts';"),
        "{app}"
    );
    assert!(
        app.contains("import { foo as f3 } from './lib/a';"),
        "{app}"
    );
    let idx = fs::read_to_string(t.path().join("src/index.ts")).unwrap();
    assert!(idx.contains("export * from \"./lib/a\";"), "{idx}");
    assert!(idx.contains("export * from './lib/a.js';"), "{idx}");
    assert!(idx.contains("export { foo } from \"./lib/a\";"), "{idx}");
    assert!(
        idx.contains("export { foo as g } from './lib/a.js';"),
        "{idx}"
    );
    assert!(idx.contains("export * as ns from \"./lib/a.js\";"), "{idx}");
    assert!(idx.contains("export const note = \"./a.js\";"), "{idx}");
}

#[test]
fn typescript_dissolve_rewrites_js_extension_importers() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "src/a.ts", "export const a = 1;\n");
    write_file(t.path(), "src/b.ts", "export const b = 2;\n");
    write_file(
        t.path(),
        "src/index.ts",
        "export * from \"./a.js\";\nexport { a } from './a';\n",
    );

    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Dissolve,
        "src/a.ts",
        "src/b.ts",
    )
    .unwrap();
    assert!(plan.safe, "{:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();

    let idx = fs::read_to_string(t.path().join("src/index.ts")).unwrap();
    assert!(idx.contains("export * from \"./b.js\";"), "{idx}");
    assert!(idx.contains("export { a } from './b';"), "{idx}");
}

#[test]
fn typescript_rename_updates_js_extension_import_of_symbol() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/helper.ts",
        "export function formatId(id: string): string { return id; }\n",
    );
    write_file(
        t.path(),
        "src/app.ts",
        "import { formatId } from './helper.js';\nexport const run = (x: string): string => formatId(x);\n",
    );
    let db = t.path().join("code.db");
    crate::index(t.path(), &db).unwrap();

    let rename = plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Rename,
        "formatId",
        "normalizeId",
    )
    .unwrap();
    assert!(rename.safe, "{:?}", rename.conflicts);
    apply_plan(t.path(), Some(&db), &rename).unwrap();
    let app = fs::read_to_string(t.path().join("src/app.ts")).unwrap();
    assert!(
        app.contains("import { normalizeId } from './helper.js';"),
        "{app}"
    );
    assert!(app.contains("=> normalizeId(x)"), "{app}");
}

#[test]
fn typescript_move_and_dissolve_report_dynamic_imports_of_the_file() {
    for kind in [RefactorKind::Move, RefactorKind::Dissolve] {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "src/a.ts", "export const a = 1;\n");
        write_file(t.path(), "src/b.ts", "export const b = 2;\n");
        write_file(
            t.path(),
            "src/lazy.ts",
            "export const load = () => import(\"./a\");\nexport const cjs = () => require('./a.js');\nexport const other = () => import('./b');\n",
        );
        write_file(
            t.path(),
            "src/fine.ts",
            "export const ok = () => import(`./${name}`);\nexport const n = () => import('./c');\n",
        );
        let to = if kind == RefactorKind::Move {
            "src/lib/a.ts"
        } else {
            "src/b.ts"
        };
        let plan = plan_refactor(None, t.path(), kind, "src/a.ts", to).unwrap();
        assert!(!plan.safe, "{kind:?}: {:?}", plan.files);
        let dynamic: Vec<&RefactorConflict> = plan
            .conflicts
            .iter()
            .filter(|c| c.kind == "dynamic_import")
            .collect();
        assert_eq!(dynamic.len(), 2, "{kind:?}: {:?}", plan.conflicts);
        assert!(
            dynamic
                .iter()
                .all(|c| c.path.as_deref() == Some("src/lazy.ts"))
        );
        assert!(t.path().join("src/a.ts").is_file());
    }
}

#[test]
fn typescript_move_rewrites_literal_dynamic_imports_in_the_moved_file() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "src/lib/x.ts", "export const x = 1;\n");
    write_file(
        t.path(),
        "src/lib/a.ts",
        "export const load = () => import(\"./x\");\nexport const cjs = () => require('./x.js');\nexport const note = \"./x\";\n",
    );
    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "src/lib/a.ts",
        "src/core/a.ts",
    )
    .unwrap();
    assert!(plan.safe, "{:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();
    let moved = fs::read_to_string(t.path().join("src/core/a.ts")).unwrap();
    assert!(moved.contains("import(\"../lib/x\")"), "{moved}");
    assert!(moved.contains("require('../lib/x.js')"), "{moved}");
    assert!(moved.contains("note = \"./x\""), "{moved}");
}

#[test]
fn typescript_move_reports_non_literal_dynamic_imports_in_the_moved_file() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/lib/a.ts",
        "export const a = (n: string) => import(`./${n}`);\nexport const b = (p: string) => require(p);\n",
    );
    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "src/lib/a.ts",
        "src/core/a.ts",
    )
    .unwrap();
    assert!(!plan.safe);
    let dynamic: Vec<&RefactorConflict> = plan
        .conflicts
        .iter()
        .filter(|c| c.kind == "dynamic_import")
        .collect();
    assert_eq!(dynamic.len(), 2, "{:?}", plan.conflicts);
    assert!(
        dynamic
            .iter()
            .all(|c| c.path.as_deref() == Some("src/lib/a.ts"))
    );
    assert!(t.path().join("src/lib/a.ts").is_file());

    // Staying in the same folder leaves the specifiers valid, so nothing is reported.
    let same_dir = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "src/lib/a.ts",
        "src/lib/b.ts",
    )
    .unwrap();
    assert!(same_dir.safe, "{:?}", same_dir.conflicts);
}

#[test]
fn typescript_rename_updates_reexports_and_keeps_the_public_name() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/a.ts",
        "export function foo() { return 1; }\n",
    );
    write_file(
        t.path(),
        "src/barrel.ts",
        "export { foo } from \"./a\";\nexport * from \"./a\";\n",
    );
    write_file(
        t.path(),
        "src/aliased.ts",
        "export { foo as bar } from './a';\n",
    );
    let plan = plan_refactor(None, t.path(), RefactorKind::Rename, "foo", "renamed").unwrap();
    assert!(plan.safe, "{:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();
    let a = fs::read_to_string(t.path().join("src/a.ts")).unwrap();
    assert!(a.contains("function renamed()"), "{a}");
    let barrel = fs::read_to_string(t.path().join("src/barrel.ts")).unwrap();
    assert_eq!(
        barrel,
        "export { renamed as foo } from \"./a\";\nexport * from \"./a\";\n"
    );
    let aliased = fs::read_to_string(t.path().join("src/aliased.ts")).unwrap();
    assert_eq!(aliased, "export { renamed as bar } from './a';\n");
}

#[test]
fn round_trip_json_preserves_plan() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "src/lib.rs", "pub fn alpha() -> u32 { 1 }\n");
    let plan = plan_refactor(None, t.path(), RefactorKind::Rename, "alpha", "omega").unwrap();
    assert!(plan.safe);
    let json_val = plan.to_json();
    let parsed = RefactorPlan::from_json(&json_val).unwrap();
    assert_eq!(plan, parsed);
}

#[test]
fn apply_plan_reindex_failure_reports_reindexed_false() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "src/lib.rs", "pub fn alpha() -> u32 { 1 }\n");
    let bad_db = t.path().join("not-a-sqlite-db.db");
    fs::write(&bad_db, b"corrupt database header").unwrap();
    // Occupy the graph lock path with a directory so `crate::sync::sync` fails
    // deterministically on POSIX (where chmod 0444 on a file in a writable
    // directory still permits atomic rename, and under root) and Windows.
    fs::create_dir(crate::sync::lock_path(&bad_db)).unwrap();

    let plan = plan_refactor(None, t.path(), RefactorKind::Rename, "alpha", "omega").unwrap();
    assert!(plan.safe);

    let report = apply_plan(t.path(), Some(&bad_db), &plan).unwrap();
    assert!(report.ok);
    assert!(!report.reindexed);
    assert_eq!(report.applied_files, 1);

    let on_disk = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
    assert!(on_disk.contains("pub fn omega()"), "{on_disk}");
}

#[test]
fn validate_non_overlapping_edits_rejects_inverted_span() {
    let inverted = vec![TextEdit {
        start_byte: 10,
        end_byte: 4,
        line: 1,
        old_text: "foo".to_string(),
        new_text: "bar".to_string(),
    }];
    let err = validate_non_overlapping_edits("src/lib.rs", &inverted).unwrap_err();
    assert!(
        err.to_string().contains("inverted edit span"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn issue_754_rust_rename_updates_qualified_paths_and_turbofish_generics() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        t.path(),
        "src/helper.rs",
        "pub struct Helper;\nimpl Helper {\n    pub const CONST: usize = 1;\n    pub fn new() -> Self { Self }\n}\npub enum MyEnum { Variant }\n",
    );
    write_file(
        t.path(),
        "src/lib.rs",
        "pub mod helper;\nuse crate::helper::{Helper, MyEnum};\npub fn use_all() -> usize {\n    let _a = Helper::new();\n    let _b = crate::helper::Helper::CONST;\n    let _v: Vec<Helper> = Vec::<Helper>::new();\n    let _e = MyEnum::Variant;\n    Helper::CONST\n}\n",
    );

    let plan = plan_refactor(None, t.path(), RefactorKind::Rename, "Helper", "Gadget").unwrap();
    assert!(plan.safe, "{:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();

    let lib = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
    assert!(lib.contains("Gadget::new()"), "{lib}");
    assert!(lib.contains("crate::helper::Gadget::CONST"), "{lib}");
    assert!(lib.contains("Vec<Gadget> = Vec::<Gadget>::new()"), "{lib}");
    assert!(lib.contains("Gadget::CONST"), "{lib}");

    let enum_plan =
        plan_refactor(None, t.path(), RefactorKind::Rename, "MyEnum", "Choice").unwrap();
    assert!(enum_plan.safe, "{:?}", enum_plan.conflicts);
    apply_plan(t.path(), None, &enum_plan).unwrap();
    let lib2 = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
    assert!(lib2.contains("Choice::Variant"), "{lib2}");
}

#[test]
fn issue_754_rust_cross_crate_same_module_name_does_not_collide() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "crates/a/Cargo.toml",
        "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        t.path(),
        "crates/a/src/lib.rs",
        "pub mod util;\npub fn call_a() { crate::util::helper(); }\n",
    );
    write_file(t.path(), "crates/a/src/util.rs", "pub fn helper() {}\n");

    write_file(
        t.path(),
        "crates/b/Cargo.toml",
        "[package]\nname = \"crate_b\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        t.path(),
        "crates/b/src/lib.rs",
        "pub mod util;\npub fn call_b() { crate::util::helper(); }\n",
    );
    write_file(t.path(), "crates/b/src/util.rs", "pub fn helper() {}\n");

    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Rename,
        "crates/a/src/util.rs::helper",
        "assist",
    )
    .unwrap();
    assert!(plan.safe, "{:?}", plan.conflicts);
    assert!(
        plan.files.iter().all(|f| f.path.starts_with("crates/a/")),
        "rename leaked into crate_b: {:?}",
        plan.files
    );

    let mv = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "crates/a/src/util.rs",
        "crates/a/src/helpers.rs",
    )
    .unwrap();
    assert!(mv.safe, "{:?}", mv.conflicts);
    assert!(
        mv.files.iter().all(|f| f.path.starts_with("crates/a/")),
        "move leaked into crate_b: {:?}",
        mv.files
    );
}

#[test]
fn issue_754_inner_block_does_not_leak_shadow_and_handles_scope_constructs() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/lib.rs",
        "fn helper() {}\nfn f(opt: Option<i32>, items: Vec<i32>) {\n    {\n        let y = 1;\n        let _ = y;\n    }\n    helper();\n    match opt {\n        Some(z) => { let _ = z; }\n        None => helper(),\n    }\n    if let Some(w) = opt {\n        let _ = w;\n    }\n    helper();\n    for k in items {\n        let _ = k;\n    }\n    helper();\n}\n",
    );
    // `y` is in an inner block, so renaming `helper` to `y` must succeed without false collision.
    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Rename,
        "src/lib.rs::helper",
        "y",
    )
    .unwrap();
    assert!(
        plan.safe,
        "false inner-block shadow collision: {:?}",
        plan.conflicts
    );

    // JS: `let y` in inner block does not leak; `var v` hoists; `catch (c)` & `{ s }` shadow.
    let tjs = tempfile::tempdir().unwrap();
    write_file(
        tjs.path(),
        "src/a.js",
        "export function helper() {}\nexport function run(obj) {\n  if (obj) { let y = 1; }\n  helper();\n  if (obj) { var hoisted = 1; }\n  try { helper(); } catch (caught) { helper(); }\n  const { sh } = obj;\n  helper();\n}\n",
    );
    let js_ok = plan_refactor(
        None,
        tjs.path(),
        RefactorKind::Rename,
        "src/a.js::helper",
        "y",
    )
    .unwrap();
    assert!(
        js_ok.safe,
        "JS inner block `let` leaked: {:?}",
        js_ok.conflicts
    );

    let js_var = plan_refactor(
        None,
        tjs.path(),
        RefactorKind::Rename,
        "src/a.js::helper",
        "hoisted",
    )
    .unwrap();
    assert!(!js_var.safe, "JS `var` hoisting should collide");

    let js_sh = plan_refactor(
        None,
        tjs.path(),
        RefactorKind::Rename,
        "src/a.js::helper",
        "sh",
    )
    .unwrap();
    assert!(
        !js_sh.safe,
        "JS shorthand destructuring `{{ sh }}` should collide"
    );

    // Python comprehension variable does not leak to outer scope.
    let tpy = tempfile::tempdir().unwrap();
    write_file(
        tpy.path(),
        "mod.py",
        "def helper():\n    return 1\ndef run(items):\n    vals = [y for y in items]\n    return helper() + len(vals)\n",
    );
    let py_ok = plan_refactor(
        None,
        tpy.path(),
        RefactorKind::Rename,
        "mod.py::helper",
        "y",
    )
    .unwrap();
    assert!(
        py_ok.safe,
        "Python comprehension var leaked: {:?}",
        py_ok.conflicts
    );
}

#[test]
fn issue_754_rust_move_splits_grouped_use_and_dissolve_preserves_bom_eol_and_relative_imports() {
    // 1. Grouped `use crate::a::{foo, other};` split on move.
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        t.path(),
        "src/lib.rs",
        "pub mod a;\npub mod b;\npub mod wild;\nuse crate::a::{foo, other};\npub fn run() { foo::ping(); other::pong(); }\n",
    );
    write_file(
        t.path(),
        "src/wild.rs",
        "use crate::a::{foo::*, other};\npub fn call() { ping(); other::pong(); }\n",
    );
    write_file(t.path(), "src/a/mod.rs", "pub mod foo;\npub mod other;\n");
    write_file(t.path(), "src/a/foo.rs", "pub fn ping() {}\n");
    write_file(t.path(), "src/a/other.rs", "pub fn pong() {}\n");
    write_file(t.path(), "src/b/mod.rs", "");

    let mv = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "src/a/foo.rs",
        "src/b/foo.rs",
    )
    .unwrap();
    assert!(mv.safe, "{:?}", mv.conflicts);
    apply_plan(t.path(), None, &mv).unwrap();
    let lib = fs::read_to_string(t.path().join("src/lib.rs")).unwrap();
    assert!(
        !lib.contains("crate::a::{crate::b::foo"),
        "corrupted grouped use: {lib}"
    );
    assert!(lib.contains("crate::b::foo"), "{lib}");
    assert!(lib.contains("other"), "{lib}");
    let wild = fs::read_to_string(t.path().join("src/wild.rs")).unwrap();
    assert!(
        !wild.contains("crate::a::{crate::b::foo"),
        "corrupted grouped wildcard use: {wild}"
    );
    assert!(wild.contains("use crate::b::foo::*;"), "{wild}");
    assert!(wild.contains("other"), "{wild}");

    // 2. Dissolve: BOM, CRLF/LF, super::, partial grouped use, and nested fn not colliding in has_non_import_def.
    let td = tempfile::tempdir().unwrap();
    write_file(
        td.path(),
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        td.path(),
        "src/lib.rs",
        "pub mod a;\r\npub mod other;\r\nuse crate::{a::from_fn, other::other_fn};\r\npub fn helper() {}\r\npub fn call() { from_fn(); other_fn(); }\r\n",
    );
    write_file(
        td.path(),
        "src/a.rs",
        "\u{feff}use crate::lib_unused;\npub fn from_fn() {\n    fn helper() {}\n    super::helper();\n}\n",
    );
    write_file(td.path(), "src/other.rs", "pub fn other_fn() {}\n");

    let dis = plan_refactor(
        None,
        td.path(),
        RefactorKind::Dissolve,
        "src/a.rs",
        "src/lib.rs",
    )
    .unwrap();
    assert!(dis.safe, "dissolve failed: {:?}", dis.conflicts);
    apply_plan(td.path(), None, &dis).unwrap();
    let lib_after = fs::read_to_string(td.path().join("src/lib.rs")).unwrap();
    assert!(
        !lib_after.contains('\u{feff}'),
        "BOM injected mid-file: {lib_after:?}"
    );
    assert!(
        !lib_after.contains("a::from_fn"),
        "dangling partial grouped use: {lib_after}"
    );
    assert!(lib_after.contains("other::other_fn"), "{lib_after}");

    // 3. `#[path]` and inline `mod` collision on move.
    let tp = tempfile::tempdir().unwrap();
    write_file(
        tp.path(),
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    write_file(tp.path(), "src/lib.rs", "#[path = \"a.rs\"]\nmod a;\n");
    write_file(tp.path(), "src/a.rs", "pub fn f() {}\n");
    let path_conflict = plan_refactor(
        None,
        tp.path(),
        RefactorKind::Move,
        "src/a.rs",
        "src/sub/b.rs",
    )
    .unwrap();
    assert!(!path_conflict.safe, "expected path_attribute conflict");

    let ti = tempfile::tempdir().unwrap();
    write_file(
        ti.path(),
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    write_file(ti.path(), "src/lib.rs", "pub mod a;\npub mod sub;\n");
    write_file(ti.path(), "src/a.rs", "pub fn f() {}\n");
    write_file(ti.path(), "src/sub/mod.rs", "pub mod b {}\n");
    let inline_conflict = plan_refactor(
        None,
        ti.path(),
        RefactorKind::Move,
        "src/a.rs",
        "src/sub/b.rs",
    )
    .unwrap();
    assert!(
        !inline_conflict.safe,
        "expected inline mod collision conflict"
    );
}

#[test]
fn issue_754_python_go_ts_import_and_overload_regressions() {
    // 1. Python `__init__.py` resolution & dotted `import pkg.helper_mod` body refs & cycle check.
    let tpy = tempfile::tempdir().unwrap();
    write_file(
        tpy.path(),
        "pkg/__init__.py",
        "def init_fn():\n    return 1\n",
    );
    write_file(
        tpy.path(),
        "pkg/helper_mod.py",
        "def run():\n    return 2\n",
    );
    write_file(
        tpy.path(),
        "app.py",
        "from pkg import init_fn\nimport pkg.helper_mod\n\ndef main():\n    return init_fn() + pkg.helper_mod.run()\n",
    );
    let mv_py = plan_refactor(
        None,
        tpy.path(),
        RefactorKind::Move,
        "pkg/helper_mod.py",
        "pkg/worker.py",
    )
    .unwrap();
    assert!(mv_py.safe, "{:?}", mv_py.conflicts);
    apply_plan(tpy.path(), None, &mv_py).unwrap();
    let app_after = fs::read_to_string(tpy.path().join("app.py")).unwrap();
    assert!(
        app_after.contains("pkg.worker.run()"),
        "missed dotted body ref: {app_after}"
    );

    let ren_init = plan_refactor(
        None,
        tpy.path(),
        RefactorKind::Rename,
        "pkg/__init__.py::init_fn",
        "boot_fn",
    )
    .unwrap();
    assert!(ren_init.safe, "{:?}", ren_init.conflicts);
    apply_plan(tpy.path(), None, &ren_init).unwrap();
    let app_after2 = fs::read_to_string(tpy.path().join("app.py")).unwrap();
    assert!(
        app_after2.contains("boot_fn()"),
        "missed __init__.py import ref: {app_after2}"
    );

    // 2. Go sibling-file package refs.
    let tgo = tempfile::tempdir().unwrap();
    write_file(
        tgo.path(),
        "pkg/a.go",
        "package pkg\n\nfunc Helper() int { return 1 }\n",
    );
    write_file(
        tgo.path(),
        "pkg/b.go",
        "package pkg\n\nfunc Caller() int { return Helper() }\n",
    );
    let ren_go = plan_refactor(
        None,
        tgo.path(),
        RefactorKind::Rename,
        "pkg/a.go::Helper",
        "Assist",
    )
    .unwrap();
    assert!(ren_go.safe, "{:?}", ren_go.conflicts);
    apply_plan(tgo.path(), None, &ren_go).unwrap();
    let b_go = fs::read_to_string(tgo.path().join("pkg/b.go")).unwrap();
    assert!(
        b_go.contains("return Assist()"),
        "missed Go sibling ref: {b_go}"
    );

    // 3. TS & Python `@overload` defs should not fail with `ambiguous_symbol`.
    let tts = tempfile::tempdir().unwrap();
    write_file(
        tts.path(),
        "src/over.ts",
        "export function fmt(a: string): string;\nexport function fmt(a: number): string;\nexport function fmt(a: unknown): string { return String(a); }\nexport const x = fmt(1);\n",
    );
    let ren_ts = plan_refactor(None, tts.path(), RefactorKind::Rename, "fmt", "formatVal").unwrap();
    assert!(ren_ts.safe, "TS overload failed: {:?}", ren_ts.conflicts);
    apply_plan(tts.path(), None, &ren_ts).unwrap();
    let over_ts = fs::read_to_string(tts.path().join("src/over.ts")).unwrap();
    assert!(
        !over_ts.contains("function fmt("),
        "missed TS overload decl: {over_ts}"
    );
    assert!(over_ts.contains("formatVal(1)"), "{over_ts}");

    // 4. Python `@overload` defs should not fail with `ambiguous_symbol`.
    let tpy_over = tempfile::tempdir().unwrap();
    write_file(
        tpy_over.path(),
        "over.py",
        "from typing import overload\n\n@overload\ndef fmt(a: str) -> str: ...\n@overload\ndef fmt(a: int) -> str: ...\ndef fmt(a):\n    return str(a)\n\nx = fmt(1)\n",
    );
    let ren_py_over = plan_refactor(
        None,
        tpy_over.path(),
        RefactorKind::Rename,
        "fmt",
        "format_val",
    )
    .unwrap();
    assert!(
        ren_py_over.safe,
        "Python overload failed: {:?}",
        ren_py_over.conflicts
    );
    apply_plan(tpy_over.path(), None, &ren_py_over).unwrap();
    let over_py = fs::read_to_string(tpy_over.path().join("over.py")).unwrap();
    assert!(
        !over_py.contains("def fmt("),
        "missed Python overload decl: {over_py}"
    );
    assert!(over_py.contains("format_val(1)"), "{over_py}");

    // 5. Python `from . import mod` cycle detection.
    let tcyc = tempfile::tempdir().unwrap();
    write_file(tcyc.path(), "pkg/__init__.py", "");
    write_file(tcyc.path(), "pkg/a.py", "from . import b\n");
    write_file(tcyc.path(), "pkg/b.py", "import pkg.c\n");
    write_file(tcyc.path(), "pkg/c.py", "x = 1\n");
    let cyc = plan_refactor(
        None,
        tcyc.path(),
        RefactorKind::Dissolve,
        "pkg/c.py",
        "pkg/a.py",
    )
    .unwrap();
    assert!(
        !cyc.safe && cyc.conflicts.iter().any(|c| c.kind == "import_cycle"),
        "expected import_cycle via `from . import b`: {:?}",
        cyc.conflicts
    );
}

#[test]
fn issue_383_deep_ast_and_cyclic_tsconfig_through_index_parser_and_cli() {
    // 1. Deeply nested expressions across languages must not stack-overflow through index_parser.
    let depth = MAX_AST_DEPTH + 40;
    let cases = [
        (
            "deep.rs",
            format!(
                "pub fn f() -> i32 {{ {}1{} }}\n",
                "(".repeat(depth),
                ")".repeat(depth)
            ),
        ),
        (
            "deep.py",
            format!(
                "def f():\n    return {}1{}\n",
                "(".repeat(depth),
                ")".repeat(depth)
            ),
        ),
        (
            "deep.ts",
            format!(
                "export const x = {}1{};\n",
                "(".repeat(depth),
                ")".repeat(depth)
            ),
        ),
        (
            "deep.java",
            format!(
                "class A {{ int f() {{ return {}1{}; }} }}\n",
                "(".repeat(depth),
                ")".repeat(depth)
            ),
        ),
        (
            "deep.cpp",
            format!(
                "int f() {{ return {}1{}; }}\n",
                "(".repeat(depth),
                ")".repeat(depth)
            ),
        ),
    ];
    let t = tempfile::tempdir().unwrap();
    for (name, body) in &cases {
        write_file(t.path(), name, body);
    }
    let db = t.path().join("code.db");
    // Must terminate cleanly without stack overflow across all 5 languages.
    let _indexed = crate::index_parser(t.path(), &db).unwrap();

    // 2. Cyclic tsconfig.json extends must terminate cleanly during refactor planning.
    write_file(
        t.path(),
        "tsconfig.json",
        r#"{"extends": "./tsconfig.b.json"}"#,
    );
    write_file(
        t.path(),
        "tsconfig.b.json",
        r#"{"extends": "./tsconfig.json"}"#,
    );
    write_file(
        t.path(),
        "src/a.ts",
        "export function helper() { return 1; }\n",
    );
    write_file(
        t.path(),
        "src/b.ts",
        "import { helper } from './a';\nexport const v = helper();\n",
    );
    let _ = crate::index_parser(t.path(), &db).unwrap();
    let plan = plan_refactor(
        Some(&db),
        t.path(),
        RefactorKind::Rename,
        "helper",
        "renamed",
    )
    .unwrap();
    assert!(
        plan.conflicts
            .iter()
            .any(|c| c.kind == "parse_depth_exceeded")
            || plan.safe,
        "cyclic tsconfig must not crash or hang: {:?}",
        plan.conflicts
    );
}

#[test]
fn issue_1041_python_from_pkg_and_relative_import_module_move() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "pkg/__init__.py", "");
    write_file(t.path(), "pkg/old.py", "def f():\n    return 1\n");
    write_file(
        t.path(),
        "pkg/sibling.py",
        "from . import old\nfrom . import old as alias_old\n\ndef run():\n    return old.f() + alias_old.f()\n",
    );
    write_file(
        t.path(),
        "app.py",
        "from pkg import old\nfrom pkg import old as m\n\ndef main():\n    return old.f() + m.f()\n",
    );

    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "pkg/old.py",
        "pkg/new_mod.py",
    )
    .unwrap();
    assert!(plan.safe, "expected safe Python move: {:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();

    let app = fs::read_to_string(t.path().join("app.py")).unwrap();
    assert!(
        app.contains("from pkg import new_mod as old"),
        "expected `from pkg import old` rewrite: {app}"
    );
    assert!(
        app.contains("from pkg import new_mod as m"),
        "expected aliased `from pkg import old as m` rewrite: {app}"
    );

    let sib = fs::read_to_string(t.path().join("pkg/sibling.py")).unwrap();
    assert!(
        sib.contains("from . import new_mod as old"),
        "expected `from . import old` rewrite: {sib}"
    );
    assert!(
        sib.contains("from . import new_mod as alias_old"),
        "expected `from . import old as alias_old` rewrite: {sib}"
    );
}

#[test]
fn issue_1041_python_from_pkg_import_old_rename_symbol() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "pkg/__init__.py", "");
    write_file(t.path(), "pkg/old.py", "def f():\n    return 1\n");
    write_file(
        t.path(),
        "pkg/sib.py",
        "from . import old\n\ndef run_sib():\n    return old.f()\n",
    );
    write_file(
        t.path(),
        "app.py",
        "from pkg import old\nfrom pkg import old as m\n\ndef main():\n    return old.f() + m.f()\n\ndef shadowed(old):\n    return old.f()\n",
    );

    let plan = plan_refactor(None, t.path(), RefactorKind::Rename, "pkg/old.py::f", "g").unwrap();
    assert!(plan.safe, "expected safe rename: {:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();

    let old_src = fs::read_to_string(t.path().join("pkg/old.py")).unwrap();
    assert!(old_src.contains("def g():"), "{old_src}");

    let app = fs::read_to_string(t.path().join("app.py")).unwrap();
    assert!(app.contains("return old.g() + m.g()"), "{app}");
    assert!(
        app.contains("def shadowed(old):\n    return old.f()"),
        "shadowed local `old` must not be renamed: {app}"
    );

    let sib = fs::read_to_string(t.path().join("pkg/sib.py")).unwrap();
    assert!(sib.contains("return old.g()"), "{sib}");
}

#[test]
fn issue_1041_python_src_layout_move_and_rename() {
    // 1. `src/` layout move with `from pkg.old import f`, `import pkg.old`, and `from pkg import old`.
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "src/pkg/__init__.py", "");
    write_file(t.path(), "src/pkg/old.py", "def f():\n    return 7\n");
    write_file(
        t.path(),
        "tests/test_app.py",
        "from pkg.old import f\nimport pkg.old\nfrom pkg import old\n\ndef test_all():\n    return f() + pkg.old.f() + old.f()\n",
    );

    let mv = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "src/pkg/old.py",
        "src/pkg/renamed.py",
    )
    .unwrap();
    assert!(
        mv.safe,
        "expected safe src/-layout move: {:?}",
        mv.conflicts
    );
    apply_plan(t.path(), None, &mv).unwrap();

    let test_app = fs::read_to_string(t.path().join("tests/test_app.py")).unwrap();
    assert!(
        test_app.contains("from pkg.renamed import f"),
        "missed src/ layout `from pkg.old import f`: {test_app}"
    );
    assert!(
        test_app.contains("import pkg.renamed"),
        "missed src/ layout `import pkg.old`: {test_app}"
    );
    assert!(
        test_app.contains("pkg.renamed.f()"),
        "missed src/ layout dotted body ref: {test_app}"
    );
    assert!(
        test_app.contains("from pkg import renamed as old"),
        "missed src/ layout `from pkg import old`: {test_app}"
    );

    // 2. `src/` layout rename `f` -> `g` with `from pkg.old import f; f()` and `from pkg import old; old.f()`.
    let t2 = tempfile::tempdir().unwrap();
    write_file(t2.path(), "src/pkg/__init__.py", "");
    write_file(t2.path(), "src/pkg/old.py", "def f():\n    return 7\n");
    write_file(
        t2.path(),
        "tests/test_direct.py",
        "from pkg.old import f\n\ndef test_direct():\n    return f()\n",
    );
    write_file(
        t2.path(),
        "tests/test_mod.py",
        "from pkg import old\n\ndef test_mod():\n    return old.f()\n",
    );

    let ren = plan_refactor(
        None,
        t2.path(),
        RefactorKind::Rename,
        "src/pkg/old.py::f",
        "g",
    )
    .unwrap();
    assert!(
        ren.safe,
        "expected safe src/-layout rename: {:?}",
        ren.conflicts
    );
    apply_plan(t2.path(), None, &ren).unwrap();

    let direct = fs::read_to_string(t2.path().join("tests/test_direct.py")).unwrap();
    assert!(direct.contains("from pkg.old import g"), "{direct}");
    assert!(direct.contains("return g()"), "{direct}");
    let mod_ref = fs::read_to_string(t2.path().join("tests/test_mod.py")).unwrap();
    assert!(mod_ref.contains("return old.g()"), "{mod_ref}");

    // 3. Parent of top `__init__.py` chain (non-`src` custom root like `python/pkg/`).
    let t3 = tempfile::tempdir().unwrap();
    write_file(t3.path(), "python/pkg/__init__.py", "");
    write_file(t3.path(), "python/pkg/old.py", "def f():\n    return 9\n");
    write_file(t3.path(), "app.py", "from pkg.old import f\n\nval = f()\n");
    let mv3 = plan_refactor(
        None,
        t3.path(),
        RefactorKind::Move,
        "python/pkg/old.py",
        "python/pkg/new_mod.py",
    )
    .unwrap();
    assert!(
        mv3.safe,
        "expected safe custom-root move: {:?}",
        mv3.conflicts
    );
    apply_plan(t3.path(), None, &mv3).unwrap();
    let app3 = fs::read_to_string(t3.path().join("app.py")).unwrap();
    assert!(app3.contains("from pkg.new_mod import f"), "{app3}");
}

#[test]
fn issue_1041_python_fail_closed_on_ambiguous_or_unrewritable_imports() {
    // 1. Ambiguous source roots: both `pkg/old.py` and `src/pkg/old.py` exist.
    let t1 = tempfile::tempdir().unwrap();
    write_file(t1.path(), "pkg/__init__.py", "");
    write_file(t1.path(), "pkg/old.py", "def f():\n    return 1\n");
    write_file(t1.path(), "src/pkg/__init__.py", "");
    write_file(t1.path(), "src/pkg/old.py", "def f():\n    return 2\n");
    write_file(t1.path(), "app.py", "from pkg.old import f\nval = f()\n");

    let mv_ambig = plan_refactor(
        None,
        t1.path(),
        RefactorKind::Move,
        "src/pkg/old.py",
        "src/pkg/new_mod.py",
    )
    .unwrap();
    assert!(!mv_ambig.safe, "ambiguous source roots must fail closed");
    assert!(
        mv_ambig
            .conflicts
            .iter()
            .any(|c| c.kind == "ambiguous_import"),
        "{:?}",
        mv_ambig.conflicts
    );

    let ren_ambig = plan_refactor(
        None,
        t1.path(),
        RefactorKind::Rename,
        "src/pkg/old.py::f",
        "g",
    )
    .unwrap();
    assert!(
        !ren_ambig.safe,
        "ambiguous source roots must fail closed on rename"
    );

    // 2. Moving `src/pkg/old.py` outside `src/` when imported via `from pkg.old import f`.
    let t2 = tempfile::tempdir().unwrap();
    write_file(t2.path(), "src/pkg/__init__.py", "");
    write_file(t2.path(), "src/pkg/old.py", "def f():\n    return 1\n");
    write_file(
        t2.path(),
        "tests/test_app.py",
        "from pkg.old import f\nval = f()\n",
    );
    let mv_out = plan_refactor(
        None,
        t2.path(),
        RefactorKind::Move,
        "src/pkg/old.py",
        "outside/new_mod.py",
    )
    .unwrap();
    assert!(
        !mv_out.safe,
        "moving out of src/ source root must fail closed"
    );

    // 3. Multi-item `from pkg import old, other` moved across packages.
    let t3 = tempfile::tempdir().unwrap();
    write_file(t3.path(), "pkg/__init__.py", "");
    write_file(t3.path(), "pkg/old.py", "def f():\n    return 1\n");
    write_file(t3.path(), "pkg/other.py", "def h():\n    return 2\n");
    write_file(t3.path(), "dest/__init__.py", "");
    write_file(
        t3.path(),
        "app.py",
        "from pkg import old, other\nval = old.f() + other.h()\n",
    );
    let mv_multi = plan_refactor(
        None,
        t3.path(),
        RefactorKind::Move,
        "pkg/old.py",
        "dest/new_mod.py",
    )
    .unwrap();
    assert!(
        !mv_multi.safe,
        "multi-item cross-package `from pkg import old, other` must fail closed"
    );

    // 4. Relative `from . import old` escaping top-level package.
    let t4 = tempfile::tempdir().unwrap();
    write_file(t4.path(), "pkg/__init__.py", "");
    write_file(t4.path(), "pkg/old.py", "def f():\n    return 1\n");
    write_file(
        t4.path(),
        "pkg/app.py",
        "from . import old\nval = old.f()\n",
    );
    let mv_rel_esc = plan_refactor(
        None,
        t4.path(),
        RefactorKind::Move,
        "pkg/old.py",
        "other/new_mod.py",
    )
    .unwrap();
    assert!(
        !mv_rel_esc.safe,
        "relative import escaping top-level package must fail closed"
    );
}

#[test]
fn issue_1202_python_move_rewrites_relative_imports() {
    // 1. Moving `pkg/a.py` -> `pkg/sub/a.py` rewrites `from .b import x` and `from . import b`.
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "pkg/__init__.py", "");
    write_file(t.path(), "pkg/sub/__init__.py", "");
    write_file(t.path(), "pkg/b.py", "x = 1\n");
    write_file(
        t.path(),
        "pkg/a.py",
        "from .b import x\nfrom . import b\n\ndef run():\n    return x + b.x\n",
    );

    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "pkg/a.py",
        "pkg/sub/a.py",
    )
    .unwrap();
    assert!(plan.safe, "expected safe Python move: {:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();

    let moved = fs::read_to_string(t.path().join("pkg/sub/a.py")).unwrap();
    assert!(moved.contains("from ..b import x"), "{moved}");
    assert!(moved.contains("from .. import b"), "{moved}");

    // 2. Moving out of the package is blocked with `unrewritable_import`.
    let t_out = tempfile::tempdir().unwrap();
    write_file(t_out.path(), "pkg/__init__.py", "");
    write_file(t_out.path(), "other/__init__.py", "");
    write_file(t_out.path(), "pkg/b.py", "x = 1\n");
    write_file(
        t_out.path(),
        "pkg/a.py",
        "from .b import x\n\ndef run():\n    return x\n",
    );
    let mv_out = plan_refactor(
        None,
        t_out.path(),
        RefactorKind::Move,
        "pkg/a.py",
        "other/a.py",
    )
    .unwrap();
    assert!(!mv_out.safe, "move leaving package must be blocked");
    assert!(
        mv_out
            .conflicts
            .iter()
            .any(|c| c.kind == "unrewritable_import"),
        "{:?}",
        mv_out.conflicts
    );

    // 3. Moving into a non-package subfolder (no `__init__.py`) is blocked with `unrewritable_import`.
    let t_non_pkg = tempfile::tempdir().unwrap();
    write_file(t_non_pkg.path(), "pkg/__init__.py", "");
    write_file(t_non_pkg.path(), "pkg/b.py", "x = 1\n");
    write_file(
        t_non_pkg.path(),
        "pkg/a.py",
        "from .b import x\n\ndef run():\n    return x\n",
    );
    let mv_non_pkg = plan_refactor(
        None,
        t_non_pkg.path(),
        RefactorKind::Move,
        "pkg/a.py",
        "pkg/sub/a.py",
    )
    .unwrap();
    assert!(
        !mv_non_pkg.safe,
        "move into non-package folder must be blocked"
    );
    assert!(
        mv_non_pkg
            .conflicts
            .iter()
            .any(|c| c.kind == "unrewritable_import"),
        "{:?}",
        mv_non_pkg.conflicts
    );

    // 4. Same-folder move leaves relative imports unchanged.
    let t_same = tempfile::tempdir().unwrap();
    write_file(t_same.path(), "pkg/__init__.py", "");
    write_file(t_same.path(), "pkg/b.py", "x = 1\n");
    let src = "from .b import x\nfrom . import b\n\ndef run():\n    return x + b.x\n";
    write_file(t_same.path(), "pkg/a.py", src);
    let mv_same = plan_refactor(
        None,
        t_same.path(),
        RefactorKind::Move,
        "pkg/a.py",
        "pkg/a_moved.py",
    )
    .unwrap();
    assert!(
        mv_same.safe,
        "expected safe same-folder move: {:?}",
        mv_same.conflicts
    );
    apply_plan(t_same.path(), None, &mv_same).unwrap();
    let same_moved = fs::read_to_string(t_same.path().join("pkg/a_moved.py")).unwrap();
    assert_eq!(same_moved, src);
}

#[test]
fn issue_1202_namespace_package_rename_rewrites_relative_importer() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "ns/a.py", "x = 1\n");
    write_file(
        t.path(),
        "ns/b.py",
        "from .a import x\n\ndef run():\n    return x\n",
    );

    let plan = plan_refactor(None, t.path(), RefactorKind::Move, "ns/a.py", "ns/c.py").unwrap();
    assert!(
        plan.safe,
        "expected safe namespace package rename: {:?}",
        plan.conflicts
    );
    apply_plan(t.path(), None, &plan).unwrap();

    let importer = fs::read_to_string(t.path().join("ns/b.py")).unwrap();
    assert!(importer.contains("from .c import x"), "{importer}");
}

#[test]
fn issue_1041_typescript_path_alias_move_rename_and_extends() {
    // 1. Direct tsconfig.json `paths: {"@/*": ["src/*"]}`: move, dissolve, and rename.
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "tsconfig.json",
        "{\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@/*\": [\"src/*\"]\n    }\n  }\n}\n",
    );
    write_file(
        t.path(),
        "src/lib/old.ts",
        "export function f(): number { return 1; }\n",
    );
    write_file(
        t.path(),
        "src/app.ts",
        "import { f } from \"@/lib/old\";\nimport * as oldNs from '@/lib/old.js';\nexport const v = f() + oldNs.f();\n",
    );

    let ren = plan_refactor(
        None,
        t.path(),
        RefactorKind::Rename,
        "src/lib/old.ts::f",
        "g",
    )
    .unwrap();
    assert!(ren.safe, "TS alias rename failed: {:?}", ren.conflicts);
    apply_plan(t.path(), None, &ren).unwrap();
    let app_ren = fs::read_to_string(t.path().join("src/app.ts")).unwrap();
    assert!(
        app_ren.contains("import { g } from \"@/lib/old\";"),
        "{app_ren}"
    );
    assert!(
        app_ren.contains("export const v = g() + oldNs.g();"),
        "{app_ren}"
    );

    let mv = plan_refactor(
        None,
        t.path(),
        RefactorKind::Move,
        "src/lib/old.ts",
        "src/utils/fresh.ts",
    )
    .unwrap();
    assert!(mv.safe, "TS alias move failed: {:?}", mv.conflicts);
    apply_plan(t.path(), None, &mv).unwrap();
    let app_mv = fs::read_to_string(t.path().join("src/app.ts")).unwrap();
    assert!(
        app_mv.contains("import { g } from \"@/utils/fresh\";"),
        "{app_mv}"
    );
    assert!(
        app_mv.contains("import * as oldNs from '@/utils/fresh.js';"),
        "{app_mv}"
    );

    // 2. Alias inherited through `extends`.
    let te = tempfile::tempdir().unwrap();
    write_file(
        te.path(),
        "tsconfig.base.json",
        "{\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": {\n      \"@/*\": [\"src/*\"]\n    }\n  }\n}\n",
    );
    write_file(
        te.path(),
        "tsconfig.json",
        "{ \"extends\": \"./tsconfig.base.json\" }\n",
    );
    write_file(
        te.path(),
        "src/lib/old.ts",
        "export function f(): number { return 42; }\n",
    );
    write_file(
        te.path(),
        "src/consumer.ts",
        "import { f } from \"@/lib/old\";\nexport const out = f();\n",
    );

    let ren_ext = plan_refactor(
        None,
        te.path(),
        RefactorKind::Rename,
        "src/lib/old.ts::f",
        "compute",
    )
    .unwrap();
    assert!(
        ren_ext.safe,
        "TS inherited alias rename failed: {:?}",
        ren_ext.conflicts
    );
    apply_plan(te.path(), None, &ren_ext).unwrap();
    let cons1 = fs::read_to_string(te.path().join("src/consumer.ts")).unwrap();
    assert!(
        cons1.contains("import { compute } from \"@/lib/old\";"),
        "{cons1}"
    );
    assert!(cons1.contains("export const out = compute();"), "{cons1}");

    let mv_ext = plan_refactor(
        None,
        te.path(),
        RefactorKind::Move,
        "src/lib/old.ts",
        "src/lib/next.ts",
    )
    .unwrap();
    assert!(
        mv_ext.safe,
        "TS inherited alias move failed: {:?}",
        mv_ext.conflicts
    );
    apply_plan(te.path(), None, &mv_ext).unwrap();
    let cons2 = fs::read_to_string(te.path().join("src/consumer.ts")).unwrap();
    assert!(
        cons2.contains("import { compute } from \"@/lib/next\";"),
        "{cons2}"
    );

    // 3. Dissolve through alias strips self-import via alias and rewrites callers.
    let td = tempfile::tempdir().unwrap();
    write_file(
        td.path(),
        "tsconfig.json",
        "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@/*\": [\"src/*\"] } } }\n",
    );
    write_file(
        td.path(),
        "src/lib/old.ts",
        "import { base } from \"@/lib/target\";\nexport const a = base + 1;\n",
    );
    write_file(td.path(), "src/lib/target.ts", "export const base = 10;\n");
    write_file(
        td.path(),
        "src/app.ts",
        "import { a } from \"@/lib/old\";\nexport const v = a;\n",
    );
    let dis = plan_refactor(
        None,
        td.path(),
        RefactorKind::Dissolve,
        "src/lib/old.ts",
        "src/lib/target.ts",
    )
    .unwrap();
    assert!(dis.safe, "TS alias dissolve failed: {:?}", dis.conflicts);
    apply_plan(td.path(), None, &dis).unwrap();
    let target_after = fs::read_to_string(td.path().join("src/lib/target.ts")).unwrap();
    assert!(
        !target_after.contains("@/lib/target"),
        "self-import via alias should be stripped: {target_after}"
    );
    let app_dis = fs::read_to_string(td.path().join("src/app.ts")).unwrap();
    assert!(
        app_dis.contains("import { a } from \"@/lib/target\";"),
        "{app_dis}"
    );
}

#[test]
fn issue_1041_typescript_alias_fail_closed_cases() {
    // 1. Multi-target ambiguity: both `src/lib/old.ts` and `alt/lib/old.ts` exist.
    let t1 = tempfile::tempdir().unwrap();
    write_file(
        t1.path(),
        "tsconfig.json",
        "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@/*\": [\"src/*\", \"alt/*\"] } } }\n",
    );
    write_file(
        t1.path(),
        "src/lib/old.ts",
        "export function f() { return 1; }\n",
    );
    write_file(
        t1.path(),
        "alt/lib/old.ts",
        "export function f() { return 2; }\n",
    );
    write_file(
        t1.path(),
        "src/app.ts",
        "import { f } from \"@/lib/old\";\nexport const v = f();\n",
    );

    let mv_ambig = plan_refactor(
        None,
        t1.path(),
        RefactorKind::Move,
        "src/lib/old.ts",
        "src/lib/new.ts",
    )
    .unwrap();
    assert!(
        !mv_ambig.safe,
        "ambiguous multi-target alias move must fail closed"
    );

    let ren_ambig = plan_refactor(
        None,
        t1.path(),
        RefactorKind::Rename,
        "src/lib/old.ts::f",
        "g",
    )
    .unwrap();
    assert!(
        !ren_ambig.safe,
        "ambiguous multi-target alias rename must fail closed"
    );

    // 2. Moving target outside alias prefix (`src/*` -> `outside/new.ts`).
    let t2 = tempfile::tempdir().unwrap();
    write_file(
        t2.path(),
        "tsconfig.json",
        "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@/*\": [\"src/*\"] } } }\n",
    );
    write_file(t2.path(), "src/lib/old.ts", "export const f = 1;\n");
    write_file(
        t2.path(),
        "src/app.ts",
        "import { f } from \"@/lib/old\";\nexport const v = f;\n",
    );
    let mv_out = plan_refactor(
        None,
        t2.path(),
        RefactorKind::Move,
        "src/lib/old.ts",
        "outside/new.ts",
    )
    .unwrap();
    assert!(!mv_out.safe, "moving outside alias prefix must fail closed");

    // 3. Exact non-wildcard alias (`"@old": ["src/lib/old.ts"]`) cannot be rewritten on move.
    let t3 = tempfile::tempdir().unwrap();
    write_file(
        t3.path(),
        "tsconfig.json",
        "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@old\": [\"src/lib/old.ts\"] } } }\n",
    );
    write_file(t3.path(), "src/lib/old.ts", "export const f = 1;\n");
    write_file(
        t3.path(),
        "src/app.ts",
        "import { f } from \"@old\";\nexport const v = f;\n",
    );
    let mv_exact = plan_refactor(
        None,
        t3.path(),
        RefactorKind::Move,
        "src/lib/old.ts",
        "src/lib/new.ts",
    )
    .unwrap();
    assert!(
        !mv_exact.safe,
        "exact non-wildcard alias move must fail closed"
    );

    // 4. Unresolved `extends` in tsconfig with matching alias specifier.
    let t4 = tempfile::tempdir().unwrap();
    write_file(
        t4.path(),
        "tsconfig.json",
        "{ \"extends\": \"./missing-base.json\" }\n",
    );
    write_file(
        t4.path(),
        "src/lib/old.ts",
        "export function f() { return 1; }\n",
    );
    write_file(
        t4.path(),
        "src/app.ts",
        "import { f } from \"@/lib/old\";\nexport const v = f();\n",
    );
    let mv_inc = plan_refactor(
        None,
        t4.path(),
        RefactorKind::Move,
        "src/lib/old.ts",
        "src/lib/new.ts",
    )
    .unwrap();
    assert!(
        !mv_inc.safe,
        "unresolved tsconfig extends must fail closed on move"
    );
    let ren_inc = plan_refactor(
        None,
        t4.path(),
        RefactorKind::Rename,
        "src/lib/old.ts::f",
        "g",
    )
    .unwrap();
    assert!(
        !ren_inc.safe,
        "unresolved tsconfig extends must fail closed on rename"
    );

    // 5. Dynamic import through alias (`import("@/lib/old")`) fails closed.
    let t5 = tempfile::tempdir().unwrap();
    write_file(
        t5.path(),
        "tsconfig.json",
        "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@/*\": [\"src/*\"] } } }\n",
    );
    write_file(t5.path(), "src/lib/old.ts", "export const f = 1;\n");
    write_file(
        t5.path(),
        "src/app.ts",
        "export async function load() { return import(\"@/lib/old\"); }\n",
    );
    let mv_dyn = plan_refactor(
        None,
        t5.path(),
        RefactorKind::Move,
        "src/lib/old.ts",
        "src/lib/new.ts",
    )
    .unwrap();
    assert!(!mv_dyn.safe);
    assert!(
        mv_dyn.conflicts.iter().any(|c| c.kind == "dynamic_import"),
        "{:?}",
        mv_dyn.conflicts
    );
}

#[test]
fn issue_1041_go_and_java_move_and_dissolve_are_blocked() {
    // Go move & dissolve.
    let tgo = tempfile::tempdir().unwrap();
    write_file(
        tgo.path(),
        "pkg/a.go",
        "package pkg\n\nfunc Alpha() int { return 1 }\n",
    );
    write_file(
        tgo.path(),
        "pkg/b.go",
        "package pkg\n\nfunc Beta() int { return 2 }\n",
    );
    let go_mv = plan_refactor(
        None,
        tgo.path(),
        RefactorKind::Move,
        "pkg/a.go",
        "other/a.go",
    )
    .unwrap();
    assert!(!go_mv.safe, "Go move must be blocked");
    assert!(
        go_mv
            .conflicts
            .iter()
            .any(|c| c.kind == "unsupported_language"),
        "expected unsupported_language for Go move: {:?}",
        go_mv.conflicts
    );
    let go_dis = plan_refactor(
        None,
        tgo.path(),
        RefactorKind::Dissolve,
        "pkg/a.go",
        "pkg/b.go",
    )
    .unwrap();
    assert!(!go_dis.safe, "Go dissolve must be blocked");
    assert!(
        go_dis
            .conflicts
            .iter()
            .any(|c| c.kind == "unsupported_language"),
        "expected unsupported_language for Go dissolve: {:?}",
        go_dis.conflicts
    );

    // Java move & dissolve.
    let tjava = tempfile::tempdir().unwrap();
    write_file(
        tjava.path(),
        "src/A.java",
        "package demo;\npublic class A { public static int alpha() { return 1; } }\n",
    );
    write_file(
        tjava.path(),
        "src/B.java",
        "package demo;\npublic class B { public static int beta() { return 2; } }\n",
    );
    let java_mv = plan_refactor(
        None,
        tjava.path(),
        RefactorKind::Move,
        "src/A.java",
        "src/sub/A.java",
    )
    .unwrap();
    assert!(!java_mv.safe, "Java move must be blocked");
    assert!(
        java_mv
            .conflicts
            .iter()
            .any(|c| c.kind == "unsupported_language"),
        "expected unsupported_language for Java move: {:?}",
        java_mv.conflicts
    );
    let java_dis = plan_refactor(
        None,
        tjava.path(),
        RefactorKind::Dissolve,
        "src/A.java",
        "src/B.java",
    )
    .unwrap();
    assert!(!java_dis.safe, "Java dissolve must be blocked");
    assert!(
        java_dis
            .conflicts
            .iter()
            .any(|c| c.kind == "unsupported_language"),
        "expected unsupported_language for Java dissolve: {:?}",
        java_dis.conflicts
    );
}

#[test]
fn issue_1203_js_ts_dissolve_removes_plain_imports_and_reexports_in_to() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/a.ts",
        "export const a = 1;\nexport const a2 = 2;\n",
    );
    write_file(
        t.path(),
        "src/b.ts",
        "import { a } from './a';\nexport { a2 } from './a';\nexport function use() { return a + a2; }\n",
    );

    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Dissolve,
        "src/a.ts",
        "src/b.ts",
    )
    .unwrap();
    assert!(plan.safe, "{:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();

    let b = fs::read_to_string(t.path().join("src/b.ts")).unwrap();
    assert!(
        !b.contains("from './a'"),
        "dangling import of dissolved file kept:\n{b}"
    );
    assert!(b.contains("export const a = 1;"), "{b}");
    assert!(
        b.contains("export function use() { return a + a2; }"),
        "{b}"
    );
}

#[test]
fn issue_1203_js_ts_dissolve_blocks_aliased_namespace_default_and_dynamic_imports() {
    let cases = [
        ("import aAlias from './other';\n", "default import"),
        ("import * as ns from './other';\n", "namespace import"),
        ("import { x as y } from './other';\n", "aliased import"),
        ("export * as ns from './other';\n", "namespace re-export"),
        ("export { x as y } from './other';\n", "aliased re-export"),
        (
            "export const load = () => import('./other');\n",
            "dynamic_import",
        ),
    ];
    for (stmt, label) in cases {
        for from_imports_to in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let a_body = if from_imports_to {
                format!("{}\nexport const a = 1;\n", stmt.replace("./other", "./b"))
            } else {
                "export const a = 1;\nexport const x = 2;\nexport default a;\n".to_string()
            };
            let b_body = if from_imports_to {
                "export const b = 1;\nexport const x = 2;\nexport default b;\n".to_string()
            } else {
                format!("{}\nexport const b = 1;\n", stmt.replace("./other", "./a"))
            };
            write_file(t.path(), "src/a.ts", &a_body);
            write_file(t.path(), "src/b.ts", &b_body);

            let plan = plan_refactor(
                None,
                t.path(),
                RefactorKind::Dissolve,
                "src/a.ts",
                "src/b.ts",
            )
            .unwrap();
            assert!(
                !plan.safe,
                "{label} (from_imports_to={from_imports_to}) must block dissolve"
            );
            assert!(
                !plan.conflicts.is_empty(),
                "{label} (from_imports_to={from_imports_to}) expected conflict"
            );
        }
    }
}

#[test]
fn issue_1203_js_ts_dissolve_blocks_non_literal_dynamic_import_with_orig_line() {
    let t = tempfile::tempdir().unwrap();
    write_file(
        t.path(),
        "src/sub/a.ts",
        "import { b } from '../b';\nexport const a = b;\nexport const load = (p: string) => import(p);\n",
    );
    write_file(t.path(), "src/b.ts", "export const b = 1;\n");

    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Dissolve,
        "src/sub/a.ts",
        "src/b.ts",
    )
    .unwrap();
    assert!(!plan.safe, "non-literal dynamic import must block dissolve");
    let conflict = plan
        .conflicts
        .iter()
        .find(|c| c.kind == "dynamic_import" && c.path.as_deref() == Some("src/sub/a.ts"))
        .unwrap_or_else(|| panic!("expected dynamic_import conflict: {:?}", plan.conflicts));
    assert_eq!(
        conflict.line,
        Some(3),
        "line number must map back to original file line 3: {conflict:?}"
    );
}

#[test]
fn issue_1203_python_dissolve_removes_plain_imports_and_blocks_unsafe_forms() {
    // Plain named import inside `to` is removed cleanly.
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "pkg/__init__.py", "");
    write_file(t.path(), "pkg/a.py", "def helper():\n    return 1\n");
    write_file(
        t.path(),
        "pkg/b.py",
        "from .a import helper\n\ndef main():\n    return helper()\n",
    );
    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Dissolve,
        "pkg/a.py",
        "pkg/b.py",
    )
    .unwrap();
    assert!(plan.safe, "{:?}", plan.conflicts);
    apply_plan(t.path(), None, &plan).unwrap();
    let b = fs::read_to_string(t.path().join("pkg/b.py")).unwrap();
    assert!(
        !b.contains("from .a import helper"),
        "dangling python import kept:\n{b}"
    );
    assert!(b.contains("def helper():"), "{b}");

    // Aliased, `import pkg.from`, and `from pkg import from` block in both directions.
    let unsafe_cases = [
        "from .other import helper as h\n",
        "import pkg.other\n",
        "from pkg import other\n",
        "from . import other\n",
    ];
    for stmt in unsafe_cases {
        for from_imports_to in [false, true] {
            let t = tempfile::tempdir().unwrap();
            write_file(t.path(), "pkg/__init__.py", "");
            let a_body = if from_imports_to {
                format!(
                    "{}\ndef a_fn():\n    return 1\n",
                    stmt.replace("other", "b")
                )
            } else {
                "def helper():\n    return 1\n".to_string()
            };
            let b_body = if from_imports_to {
                "def helper():\n    return 1\n".to_string()
            } else {
                format!(
                    "{}\ndef b_fn():\n    return 1\n",
                    stmt.replace("other", "a")
                )
            };
            write_file(t.path(), "pkg/a.py", &a_body);
            write_file(t.path(), "pkg/b.py", &b_body);

            let plan = plan_refactor(
                None,
                t.path(),
                RefactorKind::Dissolve,
                "pkg/a.py",
                "pkg/b.py",
            )
            .unwrap();
            assert!(
                !plan.safe,
                "{stmt:?} (from_imports_to={from_imports_to}) must block python dissolve"
            );
        }
    }
}

#[test]
fn issue_1203_python_dissolve_reuses_package_check() {
    let t = tempfile::tempdir().unwrap();
    write_file(t.path(), "pkg/__init__.py", "");
    write_file(t.path(), "pkg/helper.py", "def h():\n    return 1\n");
    write_file(
        t.path(),
        "pkg/a.py",
        "from .helper import h\n\ndef a_fn():\n    return h()\n",
    );
    write_file(t.path(), "other.py", "def o():\n    return 2\n");

    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Dissolve,
        "pkg/a.py",
        "other.py",
    )
    .unwrap();
    assert!(
        !plan.safe,
        "dissolving relative import out of package must block"
    );
    assert!(
        plan.conflicts
            .iter()
            .any(|c| c.kind == "unrewritable_import" && c.path.as_deref() == Some("pkg/a.py")),
        "expected unrewritable_import conflict: {:?}",
        plan.conflicts
    );
}

#[test]
fn issue_1203_dissolve_blocks_on_parse_depth_exceeded() {
    let t = tempfile::tempdir().unwrap();
    let nested = format!(
        "export const a = {}1{};\n",
        "(".repeat(200_000),
        ")".repeat(200_000)
    );
    write_file(t.path(), "src/sub/a.ts", &nested);
    write_file(t.path(), "src/b.ts", "export const b = 1;\n");

    let plan = plan_refactor(
        None,
        t.path(),
        RefactorKind::Dissolve,
        "src/sub/a.ts",
        "src/b.ts",
    )
    .unwrap();
    assert!(!plan.safe, "parse depth failure must block dissolve");
    assert!(
        plan.conflicts
            .iter()
            .any(|c| c.kind == "parse_depth_exceeded" && c.path.as_deref() == Some("src/sub/a.ts")),
        "expected parse_depth_exceeded conflict: {:?}",
        plan.conflicts
    );
}

#[test]
fn issue_1203_python_dissolve_blocks_nested_and_compound_line_imports() {
    let cases = [
        (
            "if TYPE_CHECKING:\n    from .other import helper\n",
            "if TYPE_CHECKING",
        ),
        (
            "try:\n    from .other import helper\nexcept ImportError:\n    pass\n",
            "try",
        ),
        (
            "def load():\n    from .other import helper\n    return helper()\n",
            "function",
        ),
        ("from .other import helper; y = 1\n", "semicolon trailing"),
        ("y = 1; from .other import helper\n", "semicolon leading"),
    ];
    for (stmt, label) in cases {
        for from_imports_to in [false, true] {
            let t = tempfile::tempdir().unwrap();
            write_file(t.path(), "pkg/__init__.py", "");
            let a_body = if from_imports_to {
                format!("TYPE_CHECKING = False\n{}", stmt.replace("other", "b"))
            } else {
                "def helper():\n    return 1\n".to_string()
            };
            let b_body = if from_imports_to {
                "def helper():\n    return 1\n".to_string()
            } else {
                format!("TYPE_CHECKING = False\n{}", stmt.replace("other", "a"))
            };
            write_file(t.path(), "pkg/a.py", &a_body);
            write_file(t.path(), "pkg/b.py", &b_body);

            let plan = plan_refactor(
                None,
                t.path(),
                RefactorKind::Dissolve,
                "pkg/a.py",
                "pkg/b.py",
            )
            .unwrap();
            assert!(
                !plan.safe,
                "{label} (from_imports_to={from_imports_to}) must block python dissolve"
            );
            assert!(
                plan.conflicts
                    .iter()
                    .any(|c| c.kind == "unrewritable_import"),
                "{label} (from_imports_to={from_imports_to}) expected unrewritable_import: {:?}",
                plan.conflicts
            );
        }
    }
}

#[test]
fn issue_1203_js_ts_dissolve_blocks_reexported_only_bindings() {
    let cases = [
        ("export { z } from './c';\n", "export specifier from"),
        ("export * from './c';\n", "export star from"),
        (
            "const impl = 1;\nexport { impl as z };\n",
            "aliased local export",
        ),
    ];
    for (target_src, label) in cases {
        for from_imports_to in [false, true] {
            let t = tempfile::tempdir().unwrap();
            write_file(t.path(), "src/c.ts", "export const z = 42;\n");
            let importer = if from_imports_to {
                "import { z } from './b';\nexport function useA() { return z; }\n"
            } else {
                "import { z } from './a';\nexport function useB() { return z; }\n"
            };
            let (a_body, b_body) = if from_imports_to {
                (importer, target_src)
            } else {
                (target_src, importer)
            };
            write_file(t.path(), "src/a.ts", a_body);
            write_file(t.path(), "src/b.ts", b_body);

            let plan = plan_refactor(
                None,
                t.path(),
                RefactorKind::Dissolve,
                "src/a.ts",
                "src/b.ts",
            )
            .unwrap();
            assert!(
                !plan.safe,
                "{label} (from_imports_to={from_imports_to}) must block dissolve"
            );
            assert!(
                plan.conflicts
                    .iter()
                    .any(|c| c.kind == "unrewritable_import"),
                "{label} (from_imports_to={from_imports_to}) expected unrewritable_import: {:?}",
                plan.conflicts
            );
        }
    }
}

#[test]
fn issue_1247_python_dissolve_blocks_eager_top_level_uses() {
    let cases = [
        (
            "class Base:\n    pass\n",
            "from .a import Base\n\nclass Child(Base):\n    pass\n",
            "class base",
        ),
        (
            "def fn():\n    return 1\n",
            "from .a import fn\n\nX = fn()\n",
            "top-level initializer call",
        ),
        (
            "def dec(f):\n    return f\n",
            "from .a import dec\n\n@dec\ndef target():\n    return 1\n",
            "decorator expression",
        ),
        (
            "DEFAULT = 42\n",
            "from .a import DEFAULT\n\ndef f(x=DEFAULT):\n    return x\n",
            "default parameter value",
        ),
        (
            "def helper():\n    return 1\n",
            "from .a import helper\n\nclass C:\n    val = helper()\n",
            "class body initializer",
        ),
        (
            "DEFAULT = 42\n",
            "from .a import DEFAULT\n\nX = f\"{DEFAULT}\"\n",
            "f-string interpolation",
        ),
        (
            "class Base:\n    pass\n",
            "from .a import *\n\nclass Child(Base):\n    pass\n",
            "wildcard import",
        ),
    ];
    for (a_body, b_body, label) in cases {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "pkg/__init__.py", "");
        write_file(t.path(), "pkg/a.py", a_body);
        write_file(t.path(), "pkg/b.py", b_body);

        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Dissolve,
            "pkg/a.py",
            "pkg/b.py",
        )
        .unwrap();
        assert!(
            !plan.safe,
            "{label}: expected eager Python top-level use to block dissolve"
        );
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.kind == "unrewritable_import" && c.path.as_deref() == Some("pkg/b.py")),
            "{label}: expected unrewritable_import conflict in pkg/b.py: {:?}",
            plan.conflicts
        );
    }
}

#[test]
fn issue_1247_python_dissolve_allows_lazy_function_body_use() {
    let cases = [
        (
            "def a():\n    return 1\n",
            "from .a import a\n\ndef f():\n    return a()\n",
            "function body",
        ),
        (
            "def a():\n    return 1\n",
            "from .a import a\n\nclass C:\n    def m(self):\n        return a()\n",
            "method body",
        ),
        (
            "def a():\n    return 1\n",
            "from .a import a\n\nFN = lambda: a()\n",
            "lambda body",
        ),
        (
            "DEFAULT = 42\n",
            "from .a import DEFAULT\n\nX = \"DEFAULT\"\n",
            "plain string literal",
        ),
    ];
    for (a_body, b_body, label) in cases {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "pkg/__init__.py", "");
        write_file(t.path(), "pkg/a.py", a_body);
        write_file(t.path(), "pkg/b.py", b_body);

        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Dissolve,
            "pkg/a.py",
            "pkg/b.py",
        )
        .unwrap();
        assert!(
            plan.safe,
            "{label}: lazy Python use should stay safe, got: {:?}",
            plan.conflicts
        );
    }
}

#[test]
fn issue_1247_js_ts_dissolve_blocks_eager_top_level_uses() {
    let cases = [
        (
            "export const a = 1;\nexport const a2 = 2;\n",
            "import { a, a2 } from './a';\nexport const use = a + a2;\n",
            "export const initializer",
        ),
        (
            "export class Base {}\n",
            "import { Base } from './a';\nexport class C extends Base {}\n",
            "class extends",
        ),
        (
            "export const a = 1;\nexport function init(x: number) { return x; }\n",
            "import { a, init } from './a';\ninit(a);\n",
            "top-level call",
        ),
        (
            "export const k = 'key';\n",
            "import { k } from './a';\nexport const obj = { [k]: 1 };\n",
            "computed object key",
        ),
        (
            "export function dec(_target: unknown) {}\n",
            "import { dec } from './a';\n@dec\nexport class C {}\n",
            "class decorator",
        ),
        (
            "export const a = 1;\n",
            "import { a } from './a';\nexport const s = `v=${a}`;\n",
            "template substitution",
        ),
        (
            "export const TOKEN = Symbol('t');\nexport function Inject(_t: symbol): ParameterDecorator { return () => {}; }\n",
            "import { Inject, TOKEN } from './a';\nexport class C { constructor(@Inject(TOKEN) x: number) { void x; } }\n",
            "parameter decorator",
        ),
        (
            "export const a = 1;\n",
            "import { a } from './a';\nexport const x = (() => a)();\n",
            "immediately invoked arrow function",
        ),
        (
            "export const a = 1;\n",
            "import { a } from './a';\nconst obj: { y?: number } = {};\nexport const { y = a } = obj;\n",
            "object destructuring default",
        ),
        (
            "export const a = 1;\n",
            "import { a } from './a';\nconst arr: number[] = [];\nexport const [y = a] = arr;\n",
            "array destructuring default",
        ),
    ];
    for (a_body, b_body, label) in cases {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "src/a.ts", a_body);
        write_file(t.path(), "src/b.ts", b_body);

        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Dissolve,
            "src/a.ts",
            "src/b.ts",
        )
        .unwrap();
        assert!(
            !plan.safe,
            "{label}: expected eager JS/TS top-level use to block dissolve"
        );
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.kind == "unrewritable_import" && c.path.as_deref() == Some("src/b.ts")),
            "{label}: expected unrewritable_import conflict in src/b.ts: {:?}",
            plan.conflicts
        );
    }
}

#[test]
fn issue_1247_js_ts_dissolve_allows_lazy_and_type_only_uses() {
    let cases = [
        (
            "export const a = 1;\n",
            "import { a } from './a';\nexport function f() { return a; }\n",
            "function body",
        ),
        (
            "export const a = 1;\n",
            "import { a } from './a';\nexport const f = () => a;\n",
            "arrow body",
        ),
        (
            "export const a = 1;\n",
            "import { a } from './a';\nexport class C { m() { return a; } }\n",
            "method body",
        ),
        (
            "export type Foo = { x: number };\n",
            "import { Foo } from './a';\nexport type Bar = Foo;\nexport interface Baz { f: Foo }\nexport const id = (x: Foo): Foo => x;\n",
            "type-only annotations",
        ),
    ];
    for (a_body, b_body, label) in cases {
        let t = tempfile::tempdir().unwrap();
        write_file(t.path(), "src/a.ts", a_body);
        write_file(t.path(), "src/b.ts", b_body);

        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Dissolve,
            "src/a.ts",
            "src/b.ts",
        )
        .unwrap();
        assert!(
            plan.safe,
            "{label}: lazy or type-only JS/TS use should stay safe, got: {:?}",
            plan.conflicts
        );
    }
}

#[test]
fn issue_1247_js_ts_dissolve_blocks_aliased_export_shadow() {
    for from_imports_to in [false, true] {
        let t = tempfile::tempdir().unwrap();
        let target_src = "const z = 1;\nconst impl = 2;\nexport { impl as z };\n";
        let importer = if from_imports_to {
            "import { z } from './b';\nexport function useA() { return z; }\n"
        } else {
            "import { z } from './a';\nexport function useB() { return z; }\n"
        };
        let (a_body, b_body) = if from_imports_to {
            (importer, target_src)
        } else {
            (target_src, importer)
        };
        write_file(t.path(), "src/a.ts", a_body);
        write_file(t.path(), "src/b.ts", b_body);

        let plan = plan_refactor(
            None,
            t.path(),
            RefactorKind::Dissolve,
            "src/a.ts",
            "src/b.ts",
        )
        .unwrap();
        assert!(
            !plan.safe,
            "aliased export shadow (from_imports_to={from_imports_to}) must block dissolve"
        );
        assert!(
            plan.conflicts
                .iter()
                .any(|c| c.kind == "unrewritable_import"),
            "aliased export shadow (from_imports_to={from_imports_to}) expected unrewritable_import: {:?}",
            plan.conflicts
        );
    }
}
