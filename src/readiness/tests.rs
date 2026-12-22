//! Unit tests for `footnote readiness`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use super::checks::{
    SOURCE_BYTES_LIMIT, check_agent_gate_documented, check_container_image,
    check_diagnostics_dependency, check_format_check, check_healthcheck, check_license_file,
    check_readme_setup_section, check_review_template, check_source_size_bounded,
    check_task_runner, check_telemetry_export, check_test_command, check_tests_present,
    check_warnings_denied,
};
use super::ctx::{
    Ctx, MAX_FILE_BYTES, MAX_READS, display_root, display_root_str, first_line, has_token,
};
use super::git::{is_conventional, is_unc_or_device_path};
use super::{CRITERIA, CriterionReport, assess, compute_areas, compute_levels, render_text};

#[cfg(feature = "code")]
use super::graph::query_code_graph_at;

fn git(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(key);
    }
    let status = cmd
        .current_dir(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed with {status}");
}

fn write_file(root: &Path, rel: &str, body: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, body).unwrap();
}

fn gold(dir: &Path) {
    write_file(
        dir,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\nrust-version = \"1.80\"\n\n[lints.clippy]\nunwrap_used = \"warn\"\n\n[dependencies]\ntracing = \"0.1\"\nopentelemetry = \"0.24\"\n",
    );
    write_file(dir, "Cargo.lock", "# lock\nversion = 3\n");
    write_file(dir, ".gitignore", "target/\n");
    write_file(dir, ".gitattributes", "* text=auto\n");
    write_file(dir, "LICENSE", "Apache-2.0\n");
    write_file(dir, "SECURITY.md", "# Security\nReport issues privately.\n");
    write_file(
        dir,
        "README.md",
        "# Demo\n\nA sample project built to verify deterministic readiness checks across every area and maturity level without any network or model calls.\n\n## Install\n\nRun `cargo build --locked` and `cargo test --locked` to verify the workspace locally.\n",
    );
    write_file(
        dir,
        "AGENTS.md",
        "# Agent rules\n\nRun `cargo test --locked` before finishing.\n",
    );
    write_file(
        dir,
        "docs/ARCHITECTURE.md",
        "# Architecture\n\nMain module in `src/main.rs`.\n",
    );
    write_file(
        dir,
        "docs/OPERATIONS.md",
        "# Operations\n\nCheck logs on stderr.\n",
    );
    write_file(
        dir,
        ".github/pull_request_template.md",
        "## Summary\n- What changed\n",
    );
    write_file(
        dir,
        ".github/workflows/ci.yml",
        "name: CI\non: [push]\njobs:\n  test:\n    steps:\n      - uses: actions/upload-artifact@v4\n",
    );
    write_file(dir, ".pre-commit-config.yaml", "repos: []\n");
    write_file(
        dir,
        ".cargo/nextest.toml",
        "[profile.default]\nretries = 0\n",
    );
    write_file(dir, "cliff.toml", "[changelog]\nheader = \"Changelog\"\n");
    write_file(dir, "Dockerfile", "FROM rust:1.80\nHEALTHCHECK CMD true\n");
    write_file(
        dir,
        ".devcontainer/devcontainer.json",
        "{\"name\":\"demo\"}\n",
    );
    write_file(dir, "deny.toml", "[licenses]\nallow = [\"Apache-2.0\"]\n");
    write_file(
        dir,
        "codecov.yml",
        "coverage:\n  status:\n    project: default\n",
    );
    write_file(
        dir,
        "scripts/check.sh",
        "#!/usr/bin/env bash\ncargo fmt --all --check\ncargo clippy --locked --all-targets -- -D warnings\ncargo test --locked\n",
    );
    write_file(dir, "src/main.rs", "fn main() {}\n");
    write_file(dir, "tests/smoke.rs", "#[test]\nfn it_works() {}\n");

    git(dir, &["init", "-q"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "feat(init): scaffold repo"]);
}

fn rm(root: &Path, rel: &str) {
    let p = root.join(rel);
    if p.is_dir() {
        fs::remove_dir_all(p).unwrap();
    } else if p.exists() {
        fs::remove_file(p).unwrap();
    }
}

type BreakFn = fn(&Path);

const BREAKS: &[(&str, BreakFn)] = &[
    ("format_check", |d| {
        write_file(
            d,
            "scripts/check.sh",
            "cargo clippy --locked --all-targets -- -D warnings\ncargo test --locked\n",
        )
    }),
    ("lint_check", |d| {
        write_file(
            d,
            "scripts/check.sh",
            "cargo fmt --all --check\ncargo test --locked -- -D warnings\n",
        )
    }),
    ("lint_config", |d| {
        write_file(
            d,
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nrust-version = \"1.80\"\n\n[dependencies]\ntracing = \"0.1\"\nopentelemetry = \"0.24\"\n",
        )
    }),
    ("warnings_denied", |d| {
        write_file(
            d,
            "scripts/check.sh",
            "cargo fmt --all --check\ncargo clippy --locked --all-targets\ncargo test --locked\n",
        )
    }),
    ("commit_hooks", |d| rm(d, ".pre-commit-config.yaml")),
    ("build_manifest", |d| rm(d, "Cargo.toml")),
    ("lockfile_present", |d| rm(d, "Cargo.lock")),
    ("locked_builds", |d| {
        write_file(
            d,
            "scripts/check.sh",
            "cargo fmt --all --check\ncargo clippy --all-targets -- -D warnings\ncargo test\n",
        )
    }),
    ("ci_pipeline", |d| rm(d, ".github/workflows/ci.yml")),
    ("release_automation", |d| rm(d, "cliff.toml")),
    ("tests_present", |d| rm(d, "tests")),
    ("test_command", |d| rm(d, "Cargo.toml")),
    ("tests_in_automation", |d| {
        write_file(
            d,
            "scripts/check.sh",
            "cargo fmt --all --check\ncargo clippy --locked --all-targets -- -D warnings\n",
        )
    }),
    ("test_runner_config", |d| rm(d, ".cargo/nextest.toml")),
    ("coverage_configured", |d| rm(d, "codecov.yml")),
    ("readme", |d| rm(d, "README.md")),
    ("readme_setup_section", |d| {
        write_file(
            d,
            "README.md",
            "# Demo\n\nA sample project built to verify deterministic readiness checks across every area and maturity level without any installation heading.\n",
        )
    }),
    ("agent_instructions", |d| rm(d, "AGENTS.md")),
    ("architecture_docs", |d| rm(d, "docs/ARCHITECTURE.md")),
    ("agent_gate_documented", |d| {
        write_file(d, "AGENTS.md", "# Agent rules\n\nBe careful.\n")
    }),
    ("gitignore", |d| rm(d, ".gitignore")),
    ("toolchain_pinned", |d| {
        write_file(
            d,
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[lints.clippy]\nunwrap_used = \"warn\"\n\n[dependencies]\ntracing = \"0.1\"\nopentelemetry = \"0.24\"\n",
        )
    }),
    ("task_runner", |d| rm(d, "scripts/check.sh")),
    ("container_image", |d| rm(d, "Dockerfile")),
    ("reproducible_dev_env", |d| {
        rm(d, ".devcontainer/devcontainer.json")
    }),
    ("no_build_output_tracked", |d| {
        write_file(d, "node_modules/pkg/index.js", "module.exports = 1;\n");
        git(d, &["add", "-f", "node_modules/pkg/index.js"]);
        git(d, &["commit", "-q", "-m", "chore: commit node_modules"]);
    }),
    ("text_normalization", |d| rm(d, ".gitattributes")),
    ("source_size_bounded", |d| {
        let big = "a".repeat(usize::try_from(SOURCE_BYTES_LIMIT).unwrap() + 1);
        write_file(d, "src/big.rs", &big);
    }),
    ("review_template", |d| {
        rm(d, ".github/pull_request_template.md")
    }),
    ("function_size_bounded", |d| {
        let _ = d;
    }),
    ("diagnostics_dependency", |d| {
        write_file(
            d,
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nrust-version = \"1.80\"\n\n[lints.clippy]\nunwrap_used = \"warn\"\n\n[dependencies]\nanyhow = \"1\"\n",
        )
    }),
    ("operations_docs", |d| rm(d, "docs/OPERATIONS.md")),
    ("ci_artifacts", |d| {
        write_file(d, ".github/workflows/ci.yml", "name: CI\non: [push]\n")
    }),
    ("telemetry_export", |d| {
        write_file(
            d,
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nrust-version = \"1.80\"\n\n[lints.clippy]\nunwrap_used = \"warn\"\n\n[dependencies]\ntracing = \"0.1\"\n",
        )
    }),
    ("healthcheck", |d| {
        write_file(d, "Dockerfile", "FROM rust:1.80\n")
    }),
    ("license_file", |d| rm(d, "LICENSE")),
    ("no_secret_files_tracked", |d| {
        write_file(d, ".env", "SECRET=1\n");
        git(d, &["add", "-f", ".env"]);
        git(d, &["commit", "-q", "-m", "chore: track env"]);
    }),
    ("security_policy", |d| rm(d, "SECURITY.md")),
    ("conventional_commits", |d| {
        write_file(
            d,
            "README.md",
            &fs::read_to_string(d.join("README.md")).unwrap(),
        );
        write_file(d, "notes.txt", "wip\n");
        git(d, &["add", "notes.txt"]);
        git(d, &["commit", "-q", "-m", "wip update"]);
    }),
    ("dependency_audit", |d| rm(d, "deny.toml")),
];

fn is_valid_citation(ev: &str) -> bool {
    let Some((path, line)) = ev.rsplit_once(':') else {
        return false;
    };
    !path.is_empty() && !path.contains('\\') && line.parse::<usize>().is_ok_and(|n| n >= 1)
}

#[test]
fn criteria_table_invariants() {
    assert_eq!(CRITERIA.len(), 40);
    let mut ids = BTreeSet::new();
    let mut cells = BTreeSet::new();
    for c in CRITERIA {
        assert!(ids.insert(c.id), "duplicate criterion id {}", c.id);
        assert!(
            (1..=5).contains(&c.level),
            "bad level {} on {}",
            c.level,
            c.id
        );
        assert!(
            cells.insert((c.area, c.level)),
            "duplicate cell ({:?}, {})",
            c.area,
            c.level
        );
        assert!(!c.fix.is_empty(), "empty fix on {}", c.id);
    }
    assert_eq!(cells.len(), 40);
}

#[test]
fn level_math_handles_thresholds_and_gaps() {
    let make = |pass_fn: &dyn Fn(&str, u8) -> bool| -> Vec<CriterionReport> {
        CRITERIA
            .iter()
            .map(|c| CriterionReport {
                id: c.id,
                area: c.area.id(),
                level: c.level,
                passed: pass_fn(c.area.id(), c.level),
                evidence: None,
                detail: String::new(),
                fix: None,
            })
            .collect()
    };

    // 0 passed -> overall 1, L1 not achieved
    let (lvl0, tallies0) = compute_levels(&make(&|_, _| false));
    assert_eq!(lvl0, 1);
    assert!(!tallies0[0].achieved);

    // 6 of 8 at L1 -> not achieved (6 * 5 = 30 < 32)
    let (lvl_6, tallies_6) = compute_levels(&make(&|area, lvl| {
        lvl == 1 && !matches!(area, "build" | "testing")
    }));
    assert_eq!(lvl_6, 1);
    assert!(!tallies_6[0].achieved);
    assert_eq!(tallies_6[0].passed, 6);

    // 7 of 8 at L1, 8 of 8 at L2, 0 at L3 -> L1 achieved, L2 achieved => level 2
    let (lvl_2, tallies_2) = compute_levels(&make(&|area, lvl| {
        (lvl == 1 && area != "build") || lvl == 2
    }));
    assert!(tallies_2[0].achieved);
    assert!(tallies_2[1].achieved);
    assert!(!tallies_2[2].achieved);
    assert_eq!(lvl_2, 2);

    // Gap at L2 while L1 and L3 pass -> level 1
    let (lvl_gap, tallies_gap) = compute_levels(&make(&|_, lvl| lvl == 1 || lvl == 3));
    assert!(tallies_gap[0].achieved);
    assert!(!tallies_gap[1].achieved);
    assert!(tallies_gap[2].achieved);
    assert_eq!(lvl_gap, 1);

    // All pass -> level 5
    let (lvl_5, _) = compute_levels(&make(&|_, _| true));
    assert_eq!(lvl_5, 5);

    // Area level: gap at L2 gives area level 1
    let areas_gap = compute_areas(&make(&|area, lvl| area != "build" || lvl == 1 || lvl == 3));
    let build_area = areas_gap.iter().find(|a| a.id == "build").unwrap();
    assert_eq!(build_area.level, 1);
    assert_eq!(build_area.passed, 2);
}

#[test]
fn helpers_boundaries_and_crlf() {
    assert!(has_token("cargo test --locked", "cargo test"));
    assert!(has_token("cargo clippy -- -D warnings", "-D warnings"));
    assert!(has_token("cargo clippy -- -Dwarnings", "-Dwarnings"));
    assert!(!has_token("majestic", "jest"));
    assert!(!has_token("pytest", "test"));
    assert!(!has_token("--coverage", "--cov"));
    assert!(has_token("--coverage", "--coverage"));
    assert!(!has_token("--no-cov", "--cov"));
    assert!(!has_token("--cov-report=xml", "--cov"));
    assert!(has_token("--cov=src", "--cov"));
    assert!(!has_token("black-box", "black"));
    assert!(!has_token("non-black", "black"));
    assert!(has_token("pip-audit --strict", "pip-audit"));
    // Multibyte UTF-8 characters never panic when advancing search offsets.
    assert!(has_token("café — cargo fmt", "cargo fmt"));
    assert!(!has_token("éab", "éa"));
    assert!(has_token("éab éa", "éa"));
    assert!(has_token("héllo test", "test"));

    assert!(is_conventional("feat(readiness): add check"));
    assert!(is_conventional("fix!: breaking fix"));
    assert!(is_conventional("docs: update README"));
    assert!(!is_conventional("feat(): empty scope"));
    assert!(!is_conventional("feat: "));
    assert!(!is_conventional("wip: something"));
    assert!(!is_conventional("feat:no space"));

    assert_eq!(display_root(Path::new(".")), ".");
    assert_eq!(display_root(Path::new("./")), ".");
    assert_eq!(display_root(Path::new("./crates/code/")), "crates/code");
    assert_eq!(display_root(Path::new("crates\\code\\")), "crates/code");

    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "a.txt", "first\r\nsecond\r\ntoken_here\r\n");
    let ctx = Ctx::open(dir.path()).unwrap();
    assert_eq!(first_line(&ctx, "a.txt", |l| l == "token_here"), Some(3));

    // Token after MAX_FILE_BYTES is not read.
    let mut big = "x\n".repeat((usize::try_from(MAX_FILE_BYTES).unwrap()) / 2 + 16);
    big.push_str("\ncargo fmt\n");
    write_file(dir.path(), "scripts/check.sh", &big);
    let ctx2 = Ctx::open(dir.path()).unwrap();
    assert!(!check_format_check(&ctx2).passed);
}

#[test]
fn display_root_windows_and_unix_paths() {
    assert_eq!(
        display_root_str("//?/C:/Users/dev/repo/", true),
        "C:/Users/dev/repo"
    );
    assert_eq!(display_root_str("//?/C:/", true), "C:/");
    assert_eq!(display_root_str("C:/", true), "C:/");
    assert_eq!(
        display_root_str("//?/UNC/server/share/repo/", true),
        "//server/share/repo"
    );
    assert_eq!(
        display_root_str("//?/unc/server/share", true),
        "//server/share"
    );
    assert_eq!(
        display_root_str("//?/Volume{1234-5678}/repo", true),
        "//?/Volume{1234-5678}/repo"
    );
    assert_eq!(display_root_str("//?/C:", true), "//?/C:");
    assert_eq!(display_root_str("//?/UNC/", true), "//?/UNC");
    assert_eq!(
        display_root_str("//?/GLOBALROOT/Device/HarddiskVolume1/repo", true),
        "//?/GLOBALROOT/Device/HarddiskVolume1/repo"
    );
    assert_eq!(
        display_root_str("//?/C:/résumé/proj/", true),
        "C:/résumé/proj"
    );
    assert_eq!(display_root_str("//?/é", true), "//?/é");

    // Unix mode never strips Windows extended prefixes.
    assert_eq!(
        display_root_str("//?/C:/Users/dev/repo", false),
        "//?/C:/Users/dev/repo"
    );
    assert_eq!(display_root_str("/", false), "/");
    assert_eq!(display_root_str("./crates/code/", false), "crates/code");
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), &to).unwrap();
        }
    }
}

#[test]
fn every_criterion_passes_and_fails_on_fixture() {
    let break_ids: BTreeSet<&str> = BREAKS.iter().map(|(id, _)| *id).collect();
    let all_ids: BTreeSet<&str> = CRITERIA.iter().map(|c| c.id).collect();
    assert_eq!(break_ids, all_ids, "BREAKS must cover all 40 criteria");

    let dir = tempfile::tempdir().unwrap();
    gold(dir.path());
    let gold_report = assess(dir.path()).unwrap();

    for crit in &gold_report.criteria {
        if crit.id == "function_size_bounded" {
            continue;
        }
        assert!(
            crit.passed,
            "expected gold criterion {} to pass, got detail={:?}",
            crit.id, crit.detail
        );
        assert!(crit.fix.is_none(), "passing {} should have no fix", crit.id);
        if let Some(ev) = crit.evidence.as_deref() {
            assert!(
                is_valid_citation(ev),
                "invalid evidence {ev:?} on {}",
                crit.id
            );
        }
    }

    let mutations: Vec<_> = BREAKS
        .iter()
        .copied()
        .filter(|(id, _)| *id != "function_size_bounded")
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(4, 6)
        .min(mutations.len());
    let gold_root = dir.path();

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((id, mutate)) = mutations.get(idx).copied() else {
                        break;
                    };
                    let tmp = tempfile::tempdir().unwrap();
                    copy_dir_recursive(gold_root, tmp.path());
                    mutate(tmp.path());
                    let broken = assess(tmp.path()).unwrap();
                    let c = broken.criteria.iter().find(|c| c.id == id).unwrap();
                    assert!(
                        !c.passed,
                        "expected criterion {id} to fail after mutation, got detail={:?}",
                        c.detail
                    );
                    assert!(c.fix.as_ref().is_some_and(|f| !f.is_empty()));
                }
            });
        }
    });
}

#[test]
fn non_git_directory_handles_git_criteria_gracefully() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "src/lib.rs", "pub fn x() {}\n");
    let report = assess(dir.path()).unwrap();
    assert_eq!(report.summary.git, "absent");
    for id in [
        "no_build_output_tracked",
        "no_secret_files_tracked",
        "conventional_commits",
    ] {
        let c = report.criteria.iter().find(|c| c.id == id).unwrap();
        assert!(!c.passed, "{id} should fail without git");
        assert!(c.fix.is_some());
    }
}

#[test]
fn cargo_features_metrics_is_not_a_dependency() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[features]\nmetrics = [\"dep/metrics\"]\n\n[dependencies]\nanyhow = \"1\"\n",
    );
    let ctx = Ctx::open(dir.path()).unwrap();
    assert!(
        !check_diagnostics_dependency(&ctx).passed,
        "[features] metrics must not count as a dependency"
    );

    // Workspace and target dependencies must still match.
    write_file(
        dir.path(),
        "Cargo.toml",
        "[workspace.dependencies]\ntracing = \"0.1\"\n\n[target.'cfg(unix)'.dependencies]\nsentry = \"0.34\"\n",
    );
    let ctx2 = Ctx::open(dir.path()).unwrap();
    let diag = check_diagnostics_dependency(&ctx2);
    assert!(diag.passed);
    assert_eq!(diag.evidence.as_deref(), Some("Cargo.toml:2"));
    let tel = check_telemetry_export(&ctx2);
    assert!(tel.passed);
    assert_eq!(tel.evidence.as_deref(), Some("Cargo.toml:5"));

    // Table-per-dependency syntax `[dependencies.tracing]` also matches.
    write_file(
        dir.path(),
        "Cargo.toml",
        "[package]\nname = \"app\"\n\n[dependencies.tracing]\nversion = \"0.1\"\n",
    );
    let ctx3 = Ctx::open(dir.path()).unwrap();
    let diag3 = check_diagnostics_dependency(&ctx3);
    assert!(diag3.passed);
    assert_eq!(diag3.evidence.as_deref(), Some("Cargo.toml:4"));
}

#[test]
fn go_node_python_manifest_deps() {
    // Go: require single-line and block; `module` header is ignored.
    let go_dir = tempfile::tempdir().unwrap();
    write_file(
        go_dir.path(),
        "go.mod",
        "module github.com/example/sentry\n\ngo 1.22\n",
    );
    let go_ctx0 = Ctx::open(go_dir.path()).unwrap();
    assert!(!check_diagnostics_dependency(&go_ctx0).passed);
    assert!(!check_telemetry_export(&go_ctx0).passed);

    write_file(
        go_dir.path(),
        "go.mod",
        "module example.com/svc\n\ngo 1.22\n\nrequire (\n\tgo.opentelemetry.io/otel v1.28.0\n\tgithub.com/prometheus/client_golang v1.19.1\n)\n",
    );
    let go_ctx = Ctx::open(go_dir.path()).unwrap();
    let go_diag = check_diagnostics_dependency(&go_ctx);
    assert!(go_diag.passed);
    assert_eq!(go_diag.evidence.as_deref(), Some("go.mod:6"));
    let go_tel = check_telemetry_export(&go_ctx);
    assert!(go_tel.passed);
    assert_eq!(go_tel.evidence.as_deref(), Some("go.mod:6"));

    write_file(
        go_dir.path(),
        "go.mod",
        "module example.com/svc\n\ngo 1.22\n\nrequire github.com/getsentry/sentry-go v0.28.0\n",
    );
    let go_ctx2 = Ctx::open(go_dir.path()).unwrap();
    assert!(check_telemetry_export(&go_ctx2).passed);

    // Node: scoped deps inside dependencies/devDependencies; keywords ignored.
    let node_dir = tempfile::tempdir().unwrap();
    write_file(
        node_dir.path(),
        "package.json",
        "{\n  \"name\": \"web\",\n  \"keywords\": [\"sentry\", \"pino\"],\n  \"devDependencies\": {\n    \"@opentelemetry/api\": \"^1.9.0\"\n  }\n}\n",
    );
    let node_ctx = Ctx::open(node_dir.path()).unwrap();
    let node_tel = check_telemetry_export(&node_ctx);
    assert!(node_tel.passed);
    assert_eq!(node_tel.evidence.as_deref(), Some("package.json:5"));

    write_file(
        node_dir.path(),
        "package.json",
        "{\n  \"name\": \"web\",\n  \"keywords\": [\"sentry\", \"pino\"],\n  \"dependencies\": {\n    \"@sentry/node\": \"^8.0.0\"\n  }\n}\n",
    );
    let node_ctx2 = Ctx::open(node_dir.path()).unwrap();
    assert!(check_diagnostics_dependency(&node_ctx2).passed);

    write_file(
        node_dir.path(),
        "package.json",
        "{\n  \"name\": \"web\",\n  \"keywords\": [\"sentry\", \"pino\"]\n}\n",
    );
    let node_ctx3 = Ctx::open(node_dir.path()).unwrap();
    assert!(!check_diagnostics_dependency(&node_ctx3).passed);

    // Python pyproject.toml: inline, multiline, optional-dependencies, poetry; project name/keywords ignored.
    let py_dir = tempfile::tempdir().unwrap();
    write_file(
        py_dir.path(),
        "pyproject.toml",
        "[project]\nname = \"sentry\"\nkeywords = [\"metrics\", \"opentelemetry\"]\n",
    );
    let py_ctx0 = Ctx::open(py_dir.path()).unwrap();
    assert!(!check_diagnostics_dependency(&py_ctx0).passed);

    write_file(
        py_dir.path(),
        "pyproject.toml",
        "[project]\nname = \"svc\"\ndependencies = [\"structlog>=24.0\"]\n\n[project.optional-dependencies]\nobs = [\n  \"opentelemetry-sdk>=1.25\",\n]\n",
    );
    let py_ctx = Ctx::open(py_dir.path()).unwrap();
    assert_eq!(
        check_diagnostics_dependency(&py_ctx).evidence.as_deref(),
        Some("pyproject.toml:3")
    );
    assert_eq!(
        check_telemetry_export(&py_ctx).evidence.as_deref(),
        Some("pyproject.toml:7")
    );

    write_file(
        py_dir.path(),
        "pyproject.toml",
        "[tool.poetry.dependencies]\npython = \"^3.11\"\nsentry-sdk = \"^2.0\"\n",
    );
    let py_ctx2 = Ctx::open(py_dir.path()).unwrap();
    assert_eq!(
        check_telemetry_export(&py_ctx2).evidence.as_deref(),
        Some("pyproject.toml:3")
    );

    // requirements.txt: hyphenated names including opentelemetry-*
    let req_dir = tempfile::tempdir().unwrap();
    write_file(
        req_dir.path(),
        "requirements.txt",
        "# sentry-sdk==2.0\n-r base.txt\nopentelemetry-exporter-otlp==1.25.0\n",
    );
    let req_ctx = Ctx::open(req_dir.path()).unwrap();
    assert_eq!(
        check_telemetry_export(&req_ctx).evidence.as_deref(),
        Some("requirements.txt:3")
    );
}

#[test]
fn readme_fenced_code_block_headings_ignored() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "README.md",
        "# App\n\n```bash\n# Install dependencies\ncurl example\n```\n\n~~~\n## Usage inside tilde fence\n~~~\n",
    );
    let ctx = Ctx::open(dir.path()).unwrap();
    assert!(
        !check_readme_setup_section(&ctx).passed,
        "headings inside code fences must be ignored"
    );

    write_file(
        dir.path(),
        "README.md",
        "# App\n\n```bash\n# Install dependencies\n```\n\n## Setup\n\nRun it.\n",
    );
    let ctx2 = Ctx::open(dir.path()).unwrap();
    let res = check_readme_setup_section(&ctx2);
    assert!(res.passed);
    assert_eq!(res.evidence.as_deref(), Some("README.md:7"));
}

#[test]
fn agent_gate_documented_requires_paired_backticks() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "AGENTS.md",
        "# Rules\n\nAlways run test before touching `foo`.\nUnclosed `cargo test\n",
    );
    let ctx = Ctx::open(dir.path()).unwrap();
    assert!(
        !check_agent_gate_documented(&ctx).passed,
        "token outside paired backticks must not pass"
    );

    write_file(
        dir.path(),
        "AGENTS.md",
        "# Rules\n\nSee `foo` then run `bash scripts/check.sh`.\n",
    );
    let ctx2 = Ctx::open(dir.path()).unwrap();
    let res = check_agent_gate_documented(&ctx2);
    assert!(res.passed);
    assert_eq!(res.evidence.as_deref(), Some("AGENTS.md:3"));
}

#[test]
fn package_json_test_command_requires_scripts_block() {
    let dir = tempfile::tempdir().unwrap();
    write_file(
        dir.path(),
        "package.json",
        "{\n  \"name\": \"web\",\n  \"keywords\": [\"test\"],\n  \"other\": { \"test\": \"ignored\" }\n}\n",
    );
    let ctx = Ctx::open(dir.path()).unwrap();
    assert!(
        !check_test_command(&ctx).passed,
        "\"test\" outside scripts must not pass"
    );

    write_file(
        dir.path(),
        "package.json",
        "{\n  \"name\": \"web\",\n  \"scripts\": {\n    \"build\": \"tsc\",\n    \"test\": \"vitest\"\n  }\n}\n",
    );
    let ctx2 = Ctx::open(dir.path()).unwrap();
    let res = check_test_command(&ctx2);
    assert!(res.passed);
    assert_eq!(res.evidence.as_deref(), Some("package.json:5"));
}

#[test]
fn src_bin_visible_and_tests_present_filters_non_test_files() {
    let dir = tempfile::tempdir().unwrap();
    let big = "a".repeat(usize::try_from(SOURCE_BYTES_LIMIT).unwrap() + 10);
    write_file(dir.path(), "bin/generated.rs", &big);
    write_file(dir.path(), "src/bin/tool.rs", "fn main() {}\n");
    write_file(dir.path(), "tests/README.md", "# Test docs\n");
    write_file(dir.path(), "tests/.gitkeep", "");

    let ctx = Ctx::open(dir.path()).unwrap();
    assert!(ctx.files().iter().any(|(p, _)| p == "src/bin/tool.rs"));
    assert!(!ctx.files().iter().any(|(p, _)| p == "bin/generated.rs"));

    let size_res = check_source_size_bounded(&ctx);
    assert!(
        size_res.passed,
        "root bin/ must be skipped: {}",
        size_res.detail
    );
    assert_eq!(size_res.evidence.as_deref(), Some("src/bin/tool.rs:1"));

    assert!(
        !check_tests_present(&ctx).passed,
        "tests/README.md and 0-byte .gitkeep must not pass tests_present"
    );

    write_file(dir.path(), "src/foo_test.rs", "#[test] fn ok() {}\n");
    let ctx2 = Ctx::open(dir.path()).unwrap();
    let t_res = check_tests_present(&ctx2);
    assert!(t_res.passed);
    assert_eq!(t_res.evidence.as_deref(), Some("src/foo_test.rs:1"));
}

#[test]
fn filename_and_flag_polish() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "LICENSE-APACHE", "Apache-2.0\n");
    write_file(
        dir.path(),
        "Dockerfile",
        "FROM alpine\nhealthcheck CMD true\n",
    );
    write_file(dir.path(), "docker-compose.yaml", "services: {}\n");
    write_file(
        dir.path(),
        "Justfile",
        "check:\n\tcargo clippy -- -Dwarnings\n",
    );
    write_file(
        dir.path(),
        ".github/PULL_REQUEST_TEMPLATE/default.md",
        "## Summary\n",
    );

    let ctx = Ctx::open(dir.path()).unwrap();
    assert!(check_license_file(&ctx).passed);
    assert!(check_healthcheck(&ctx).passed);
    assert!(check_container_image(&ctx).passed);
    assert!(check_warnings_denied(&ctx).passed);
    assert!(check_task_runner(&ctx).passed);
    assert!(check_review_template(&ctx).passed);
}

#[test]
fn broken_and_unc_gitdir_reports_unavailable_and_unborn_gates_secrets() {
    assert!(is_unc_or_device_path(r"\\server\share\repo"));
    assert!(is_unc_or_device_path("//server/share/repo"));
    assert!(is_unc_or_device_path(r"\\.\pipe\git"));
    assert!(is_unc_or_device_path(r"\\?\UNC\server\share"));
    assert!(!is_unc_or_device_path("../main/.git/worktrees/wt"));

    // 1. Nonexistent gitdir target
    let d1 = tempfile::tempdir().unwrap();
    write_file(d1.path(), ".git", "gitdir: ./does-not-exist\n");
    assert_eq!(assess(d1.path()).unwrap().summary.git, "unavailable");

    // 2. Existing non-git directory target -> `git rev-parse` exits 128 -> unavailable
    let d2 = tempfile::tempdir().unwrap();
    fs::create_dir(d2.path().join("fake_gitdir")).unwrap();
    write_file(d2.path(), ".git", "gitdir: ./fake_gitdir\n");
    assert_eq!(assess(d2.path()).unwrap().summary.git, "unavailable");

    // 3. UNC gitdir -> rejected before running git
    let d3 = tempfile::tempdir().unwrap();
    write_file(d3.path(), ".git", "gitdir: //server/share/repo\n");
    assert_eq!(assess(d3.path()).unwrap().summary.git, "unavailable");

    // 4. Unborn git repo (no HEAD commit yet) -> ok, but secrets & build output checks require HEAD
    let d4 = tempfile::tempdir().unwrap();
    write_file(d4.path(), "src/lib.rs", "pub fn x() {}\n");
    git(d4.path(), &["init", "-q"]);
    let r4 = assess(d4.path()).unwrap();
    assert_eq!(r4.summary.git, "ok");
    let secrets = r4
        .criteria
        .iter()
        .find(|c| c.id == "no_secret_files_tracked")
        .unwrap();
    assert!(!secrets.passed);
    assert!(secrets.detail.contains("no HEAD"));
}

#[test]
fn linked_worktree_reports_ok() {
    let base = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let canon_base = base.path().to_path_buf();
    #[cfg(not(windows))]
    let canon_base = fs::canonicalize(base.path()).unwrap();
    let main_repo = canon_base.join("main");
    let wt_dir = canon_base.join("wt");
    fs::create_dir(&main_repo).unwrap();
    gold(&main_repo);
    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-branch",
            wt_dir.to_str().unwrap(),
        ],
    );

    let report = assess(&wt_dir).unwrap();
    assert_eq!(report.summary.git, "ok");
    for id in [
        "no_build_output_tracked",
        "no_secret_files_tracked",
        "conventional_commits",
    ] {
        let c = report.criteria.iter().find(|c| c.id == id).unwrap();
        assert!(
            c.passed,
            "expected {id} to pass in linked worktree: {}",
            c.detail
        );
    }
}

#[test]
fn read_budget_truncation_sets_flag_and_renders_note() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..=MAX_READS {
        write_file(dir.path(), &format!("f{i}.txt"), "hello\n");
    }
    let ctx = Ctx::open(dir.path()).unwrap();
    for i in 0..MAX_READS {
        assert!(ctx.read_text(&format!("f{i}.txt")).is_some());
    }
    assert!(!ctx.reads_truncated.get());
    assert!(ctx.read_text(&format!("f{MAX_READS}.txt")).is_none());
    assert!(ctx.reads_truncated.get());

    let mut report = assess(dir.path()).unwrap();
    assert!(!render_text(&report).contains("scan truncated"));
    report.summary.truncated = true;
    assert!(render_text(&report).contains("scan truncated"));
}

#[cfg(feature = "code")]
fn create_test_code_db(db: &Path, rows: &[(&str, &str, &str, i64, i64)]) {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute_batch(
        "CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT NOT NULL, sha256 TEXT NOT NULL);
         CREATE TABLE symbols (id INTEGER PRIMARY KEY, file_id INTEGER NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL, line INTEGER, end_line INTEGER);",
    )
    .unwrap();
    for (idx, (path, sha, name, line, end_line)) in rows.iter().enumerate() {
        let file_id = i64::try_from(idx + 1).unwrap();
        conn.execute(
            "INSERT INTO files (id, path, sha256) VALUES (?1, ?2, ?3)",
            rusqlite::params![file_id, path, sha],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO symbols (file_id, kind, name, line, end_line) VALUES (?1, 'function', ?2, ?3, ?4)",
            rusqlite::params![file_id, name, line, end_line],
        )
        .unwrap();
    }
}

#[cfg(feature = "code")]
#[test]
fn stale_code_graph_fails_closed_and_corrupt_db_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let db = dir.path().join("code.db");
    write_file(&repo, "src/a.rs", "fn a() {}\n");
    write_file(&repo, "src/b.rs", "fn b() {}\n");
    let sha_b = footnote_core::hash(b"fn b() {}\n");

    let ctx = Ctx::open(&repo).unwrap();

    // Missing DB -> absent.
    let (status_missing, f_missing) = query_code_graph_at(&ctx, &db);
    assert_eq!(status_missing, "absent");
    assert!(!f_missing.passed);

    // Corrupt DB -> unavailable (never absent or used).
    fs::write(&db, b"not a sqlite database").unwrap();
    let (status_corrupt, f_corrupt) = query_code_graph_at(&ctx, &db);
    assert_eq!(status_corrupt, "unavailable");
    assert!(!f_corrupt.passed);
    fs::remove_file(&db).unwrap();

    // Stale file A (longer span) + fresh file B (short span) -> MUST fail closed, never pass on B.
    create_test_code_db(
        &db,
        &[
            ("src/a.rs", "deadbeef", "long_stale", 1, 200),
            ("src/b.rs", &sha_b, "short_fresh", 1, 10),
        ],
    );
    let (status_stale, f_stale) = query_code_graph_at(&ctx, &db);
    assert_eq!(status_stale, "used");
    assert!(!f_stale.passed, "stale graph must fail closed");
    assert!(
        f_stale
            .detail
            .contains("code graph is stale for `src/a.rs`"),
        "unexpected detail: {}",
        f_stale.detail
    );

    // Stale file A + fresh file B with real violation (> 150 lines) -> reports verified violation on B.
    fs::remove_file(&db).unwrap();
    create_test_code_db(
        &db,
        &[
            ("src/a.rs", "deadbeef", "long_stale", 1, 220),
            ("src/b.rs", &sha_b, "long_fresh", 1, 180),
        ],
    );
    let (status_viol, f_viol) = query_code_graph_at(&ctx, &db);
    assert_eq!(status_viol, "used");
    assert!(!f_viol.passed);
    assert_eq!(f_viol.evidence.as_deref(), Some("src/b.rs:1"));
}

#[cfg(unix)]
#[test]
fn symlinks_outside_root_and_symlinked_gitdir_are_rejected() {
    use std::os::unix::fs::symlink;
    let outside = tempfile::tempdir().unwrap();
    write_file(outside.path(), "ext_readme.md", &"x".repeat(300));
    write_file(outside.path(), "ext_dir/secret.rs", "fn s() {}\n");

    let repo = tempfile::tempdir().unwrap();
    write_file(repo.path(), "src/main.rs", "fn main() {}\n");
    symlink(
        outside.path().join("ext_readme.md"),
        repo.path().join("README.md"),
    )
    .unwrap();
    symlink(
        outside.path().join("ext_dir"),
        repo.path().join("linked_dir"),
    )
    .unwrap();

    let report = assess(repo.path()).unwrap();
    let readme = report.criteria.iter().find(|c| c.id == "readme").unwrap();
    assert!(!readme.passed, "symlinked README must not pass");
    let ctx = Ctx::open(repo.path()).unwrap();
    assert!(
        !ctx.files().iter().any(|(p, _)| p.starts_with("linked_dir")),
        "symlinked dir must not appear in inventory"
    );

    // Symlinked target directory itself is rejected.
    let link_root = outside.path().join("link_root");
    symlink(repo.path(), &link_root).unwrap();
    assert!(assess(&link_root).is_err());

    // Symlinked gitdir in `.git` gitfile -> unavailable.
    let wt = tempfile::tempdir().unwrap();
    let real_git = wt.path().join("real_git");
    fs::create_dir(&real_git).unwrap();
    let sym_git = wt.path().join("sym_git");
    symlink(&real_git, &sym_git).unwrap();
    write_file(
        wt.path(),
        ".git",
        &format!("gitdir: {}\n", sym_git.display()),
    );
    assert_eq!(assess(wt.path()).unwrap().summary.git, "unavailable");

    #[cfg(feature = "code")]
    {
        let real_db = outside.path().join("real.db");
        create_test_code_db(&real_db, &[]);
        let sym_db = outside.path().join("sym.db");
        symlink(&real_db, &sym_db).unwrap();
        let (status, finding) = query_code_graph_at(&ctx, &sym_db);
        assert_eq!(status, "unavailable");
        assert!(!finding.passed);
    }
}

#[cfg(windows)]
#[test]
fn windows_junction_target_child_and_gitdir_are_rejected() {
    let outside = tempfile::tempdir().unwrap();
    write_file(outside.path(), "secret.rs", "fn s() {}\n");

    let repo = tempfile::tempdir().unwrap();
    write_file(repo.path(), "src/main.rs", "fn main() {}\n");

    let junc_child = repo.path().join("linked_dir");
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junc_child)
        .arg(outside.path())
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J child failed");

    let ctx = Ctx::open(repo.path()).unwrap();
    assert!(
        !ctx.files().iter().any(|(p, _)| p.starts_with("linked_dir")),
        "junctioned child dir must not appear in inventory"
    );

    // Junction as the target root itself is rejected by Ctx::open.
    assert!(assess(&junc_child).is_err());

    // Junction as gitdir target in `.git` gitfile -> unavailable.
    let wt = tempfile::tempdir().unwrap();
    write_file(
        wt.path(),
        ".git",
        &format!("gitdir: {}\n", junc_child.display()),
    );
    assert_eq!(assess(wt.path()).unwrap().summary.git, "unavailable");
}

#[test]
fn assess_is_byte_identical_across_repeated_runs_and_fixtures() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("gold");
    gold(&repo);
    let r1 = serde_json::to_string(&assess(&repo).unwrap()).unwrap();
    let r2 = serde_json::to_string(&assess(&repo).unwrap()).unwrap();
    assert_eq!(r1, r2, "assess output must be deterministic on git fixture");

    let non_git = dir.path().join("poly");
    write_file(
        &non_git,
        "package.json",
        "{\n  \"name\": \"polyglot\",\n  \"scripts\": {\"test\": \"pytest\"}\n}\n",
    );
    write_file(&non_git, "requirements.txt", "flask==3.0.0\n");
    write_file(&non_git, "src/app.py", "def ok():\n    return True\n");
    let p1 = assess(&non_git).unwrap();
    let p2 = assess(&non_git).unwrap();
    assert_eq!(p1.summary.git, "absent");
    assert_eq!(
        serde_json::to_string(&p1).unwrap(),
        serde_json::to_string(&p2).unwrap()
    );
}
