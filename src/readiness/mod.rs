//! `footnote readiness` (#334): deterministic, local agent-readiness report across eight areas and five maturity levels.
//! Reads repository files, local git metadata, and (when built with `code` and already indexed) the read-only code graph;
//! makes zero model or network calls, cites `rel/path:line` evidence, and names a concrete fix for every failed criterion.

mod checks;
mod ctx;
mod git;
mod graph;
mod render;
#[cfg(test)]
mod tests;

use anyhow::Result;
use serde::Serialize;
use std::path::Path;

use self::ctx::{Ctx, display_root};
pub(crate) use self::git::is_unc_or_device_path;
use self::render::render_text;

const SCHEMA_VERSION: u32 = 1;

const LEVEL_NAMES: [&str; 5] = [
    "basic",
    "repeatable",
    "standardized",
    "enforced",
    "autonomous",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Area {
    StyleAndValidation,
    Build,
    Testing,
    Documentation,
    DevEnvironment,
    CodeQuality,
    Observability,
    SecurityAndGovernance,
}

impl Area {
    const ALL: [Self; 8] = [
        Self::StyleAndValidation,
        Self::Build,
        Self::Testing,
        Self::Documentation,
        Self::DevEnvironment,
        Self::CodeQuality,
        Self::Observability,
        Self::SecurityAndGovernance,
    ];

    #[must_use]
    const fn id(self) -> &'static str {
        match self {
            Self::StyleAndValidation => "style_and_validation",
            Self::Build => "build",
            Self::Testing => "testing",
            Self::Documentation => "documentation",
            Self::DevEnvironment => "dev_environment",
            Self::CodeQuality => "code_quality",
            Self::Observability => "observability",
            Self::SecurityAndGovernance => "security_and_governance",
        }
    }

    #[must_use]
    const fn name(self) -> &'static str {
        match self {
            Self::StyleAndValidation => "Style and validation",
            Self::Build => "Build",
            Self::Testing => "Testing",
            Self::Documentation => "Documentation",
            Self::DevEnvironment => "Dev environment",
            Self::CodeQuality => "Code quality",
            Self::Observability => "Observability",
            Self::SecurityAndGovernance => "Security and governance",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct Report {
    version: u32,
    root: String,
    level: u8,
    levels: Vec<LevelTally>,
    areas: Vec<AreaReport>,
    criteria: Vec<CriterionReport>,
    summary: Summary,
}

#[derive(Debug, Clone, Serialize)]
struct LevelTally {
    level: u8,
    name: &'static str,
    passed: u32,
    total: u32,
    achieved: bool,
}

#[derive(Debug, Clone, Serialize)]
struct AreaReport {
    id: &'static str,
    name: &'static str,
    level: u8,
    passed: u32,
    total: u32,
}

#[derive(Debug, Clone, Serialize)]
struct CriterionReport {
    id: &'static str,
    area: &'static str,
    level: u8,
    passed: bool,
    evidence: Option<String>,
    detail: String,
    fix: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct Summary {
    passed: u32,
    failed: u32,
    total: u32,
    files_scanned: u32,
    truncated: bool,
    git: &'static str,
    code_graph: &'static str,
    next: Option<&'static str>,
}

struct Criterion {
    id: &'static str,
    area: Area,
    level: u8,
    check: fn(&Ctx) -> Finding,
    fix: &'static str,
}

#[derive(Clone)]
struct Finding {
    passed: bool,
    evidence: Option<String>,
    detail: String,
}

impl Finding {
    #[must_use]
    fn pass(evidence: Option<String>, detail: impl Into<String>) -> Self {
        Self {
            passed: true,
            evidence,
            detail: detail.into(),
        }
    }

    #[must_use]
    fn fail(evidence: Option<String>, detail: impl Into<String>) -> Self {
        Self {
            passed: false,
            evidence,
            detail: detail.into(),
        }
    }
}

const CRITERIA: &[Criterion] = &[
    // 1. Style and validation
    Criterion {
        id: "format_check",
        area: Area::StyleAndValidation,
        level: 1,
        check: checks::check_format_check,
        fix: "add a format check to your gate script or CI, e.g. `cargo fmt --all --check`",
    },
    Criterion {
        id: "lint_check",
        area: Area::StyleAndValidation,
        level: 2,
        check: checks::check_lint_check,
        fix: "add a linter run to the gate, e.g. `cargo clippy --all-targets`",
    },
    Criterion {
        id: "lint_config",
        area: Area::StyleAndValidation,
        level: 3,
        check: checks::check_lint_config,
        fix: "commit a lint configuration, e.g. a `[lints]` table in `Cargo.toml`",
    },
    Criterion {
        id: "warnings_denied",
        area: Area::StyleAndValidation,
        level: 4,
        check: checks::check_warnings_denied,
        fix: "make lint warnings fail the gate, e.g. `cargo clippy -- -D warnings`",
    },
    Criterion {
        id: "commit_hooks",
        area: Area::StyleAndValidation,
        level: 5,
        check: checks::check_commit_hooks,
        fix: "add a pre-push or pre-commit hook that runs the gate",
    },
    // 2. Build
    Criterion {
        id: "build_manifest",
        area: Area::Build,
        level: 1,
        check: checks::check_build_manifest,
        fix: "add the build manifest of your toolchain at the project root",
    },
    Criterion {
        id: "lockfile_present",
        area: Area::Build,
        level: 2,
        check: checks::check_lockfile_present,
        fix: "generate and commit the lockfile, e.g. `cargo generate-lockfile`",
    },
    Criterion {
        id: "locked_builds",
        area: Area::Build,
        level: 3,
        check: checks::check_locked_builds,
        fix: "build from the lockfile in the gate, e.g. `cargo build --locked` or `npm ci`",
    },
    Criterion {
        id: "ci_pipeline",
        area: Area::Build,
        level: 4,
        check: checks::check_ci_pipeline,
        fix: "add a CI pipeline file, e.g. `.gitlab-ci.yml`",
    },
    Criterion {
        id: "release_automation",
        area: Area::Build,
        level: 5,
        check: checks::check_release_automation,
        fix: "add a release configuration such as `cliff.toml` or `.goreleaser.yaml`",
    },
    // 3. Testing
    Criterion {
        id: "tests_present",
        area: Area::Testing,
        level: 1,
        check: checks::check_tests_present,
        fix: "add a first test under `tests/`",
    },
    Criterion {
        id: "test_command",
        area: Area::Testing,
        level: 2,
        check: checks::check_test_command,
        fix: "declare a test command, e.g. a `\"test\"` script in `package.json`",
    },
    Criterion {
        id: "tests_in_automation",
        area: Area::Testing,
        level: 3,
        check: checks::check_tests_in_automation,
        fix: "run the tests from the gate script or CI",
    },
    Criterion {
        id: "test_runner_config",
        area: Area::Testing,
        level: 4,
        check: checks::check_test_runner_config,
        fix: "commit the test runner's configuration (timeouts, retries, selection)",
    },
    Criterion {
        id: "coverage_configured",
        area: Area::Testing,
        level: 5,
        check: checks::check_coverage_configured,
        fix: "measure coverage in the gate, e.g. `cargo llvm-cov` or `pytest --cov`",
    },
    // 4. Documentation
    Criterion {
        id: "readme",
        area: Area::Documentation,
        level: 1,
        check: checks::check_readme,
        fix: "write a `README.md` with the goal, how to install and how to run it",
    },
    Criterion {
        id: "readme_setup_section",
        area: Area::Documentation,
        level: 2,
        check: checks::check_readme_setup_section,
        fix: "add an `## Install` or `## Usage` section to the README",
    },
    Criterion {
        id: "agent_instructions",
        area: Area::Documentation,
        level: 3,
        check: checks::check_agent_instructions,
        fix: "add an `AGENTS.md` with the project's rules for agents",
    },
    Criterion {
        id: "architecture_docs",
        area: Area::Documentation,
        level: 4,
        check: checks::check_architecture_docs,
        fix: "add `docs/ARCHITECTURE.md` naming the main modules and data flow",
    },
    Criterion {
        id: "agent_gate_documented",
        area: Area::Documentation,
        level: 5,
        check: checks::check_agent_gate_documented,
        fix: "state the exact verification command in `AGENTS.md`, in backticks",
    },
    // 5. Dev environment
    Criterion {
        id: "gitignore",
        area: Area::DevEnvironment,
        level: 1,
        check: checks::check_gitignore,
        fix: "add a `.gitignore` covering build output and local state",
    },
    Criterion {
        id: "toolchain_pinned",
        area: Area::DevEnvironment,
        level: 2,
        check: checks::check_toolchain_pinned,
        fix: "pin the toolchain version, e.g. `rust-version` in `Cargo.toml` or `.nvmrc`",
    },
    Criterion {
        id: "task_runner",
        area: Area::DevEnvironment,
        level: 3,
        check: checks::check_task_runner,
        fix: "add one entry point for the checks, e.g. `scripts/check.sh`",
    },
    Criterion {
        id: "container_image",
        area: Area::DevEnvironment,
        level: 4,
        check: checks::check_container_image,
        fix: "add a `Dockerfile` that builds and runs the project",
    },
    Criterion {
        id: "reproducible_dev_env",
        area: Area::DevEnvironment,
        level: 5,
        check: checks::check_reproducible_dev_env,
        fix: "add `.devcontainer/devcontainer.json` or `flake.nix`",
    },
    // 6. Code quality
    Criterion {
        id: "no_build_output_tracked",
        area: Area::CodeQuality,
        level: 1,
        check: checks::check_no_build_output_tracked,
        fix: "commit the project to git, then `git rm -r --cached <dir>` and list it in `.gitignore`",
    },
    Criterion {
        id: "text_normalization",
        area: Area::CodeQuality,
        level: 2,
        check: checks::check_text_normalization,
        fix: "add a `.gitattributes` with `* text=auto`",
    },
    Criterion {
        id: "source_size_bounded",
        area: Area::CodeQuality,
        level: 3,
        check: checks::check_source_size_bounded,
        fix: "split the largest source file into modules",
    },
    Criterion {
        id: "review_template",
        area: Area::CodeQuality,
        level: 4,
        check: checks::check_review_template,
        fix: "add a merge request template stating what changed and how it was checked",
    },
    Criterion {
        id: "function_size_bounded",
        area: Area::CodeQuality,
        level: 5,
        check: checks::check_function_size_bounded,
        fix: "run `footnote code-index <path>` (needs Footnote Code), then split any function over 150 lines",
    },
    // 7. Observability
    Criterion {
        id: "diagnostics_dependency",
        area: Area::Observability,
        level: 1,
        check: checks::check_diagnostics_dependency,
        fix: "declare a logging or metrics facility, e.g. `tracing` or `pino`",
    },
    Criterion {
        id: "operations_docs",
        area: Area::Observability,
        level: 2,
        check: checks::check_operations_docs,
        fix: "add `docs/OPERATIONS.md`: how to run it, read its logs and recover",
    },
    Criterion {
        id: "ci_artifacts",
        area: Area::Observability,
        level: 3,
        check: checks::check_ci_artifacts,
        fix: "keep build or test output as CI artifacts",
    },
    Criterion {
        id: "telemetry_export",
        area: Area::Observability,
        level: 4,
        check: checks::check_telemetry_export,
        fix: "add an error or metrics exporter, e.g. `opentelemetry`",
    },
    Criterion {
        id: "healthcheck",
        area: Area::Observability,
        level: 5,
        check: checks::check_healthcheck,
        fix: "add a `HEALTHCHECK` to the `Dockerfile`",
    },
    // 8. Security and governance
    Criterion {
        id: "license_file",
        area: Area::SecurityAndGovernance,
        level: 1,
        check: checks::check_license_file,
        fix: "add a `LICENSE` file",
    },
    Criterion {
        id: "no_secret_files_tracked",
        area: Area::SecurityAndGovernance,
        level: 2,
        check: checks::check_no_secret_files_tracked,
        fix: "commit the project to git; `git rm --cached <file>`, rotate the secret, add the pattern to `.gitignore`",
    },
    Criterion {
        id: "security_policy",
        area: Area::SecurityAndGovernance,
        level: 3,
        check: checks::check_security_policy,
        fix: "add a `SECURITY.md` saying how to report a vulnerability",
    },
    Criterion {
        id: "conventional_commits",
        area: Area::SecurityAndGovernance,
        level: 4,
        check: checks::check_conventional_commits,
        fix: "write subjects as `type(scope): summary` and check them in a hook or CI",
    },
    Criterion {
        id: "dependency_audit",
        area: Area::SecurityAndGovernance,
        level: 5,
        check: checks::check_dependency_audit,
        fix: "add a dependency audit to CI, e.g. `cargo deny check` or `osv-scanner`",
    },
];

#[must_use]
fn compute_levels(criteria: &[CriterionReport]) -> (u8, Vec<LevelTally>) {
    let mut levels = Vec::with_capacity(5);
    for (idx, name) in LEVEL_NAMES.iter().enumerate() {
        let level_num = u8::try_from(idx + 1).unwrap_or(5);
        let matching = criteria.iter().filter(|c| c.level == level_num);
        let total = u32::try_from(matching.clone().count()).unwrap_or(u32::MAX);
        let passed = u32::try_from(matching.filter(|c| c.passed).count()).unwrap_or(u32::MAX);
        let achieved = total > 0 && passed * 5 >= total * 4;
        levels.push(LevelTally {
            level: level_num,
            name,
            passed,
            total,
            achieved,
        });
    }
    let consecutive = levels.iter().take_while(|l| l.achieved).count();
    let overall = u8::try_from(consecutive.max(1)).unwrap_or(1);
    (overall, levels)
}

#[must_use]
fn compute_areas(criteria: &[CriterionReport]) -> Vec<AreaReport> {
    Area::ALL
        .iter()
        .map(|area| {
            let area_id = area.id();
            let matching: Vec<&CriterionReport> =
                criteria.iter().filter(|c| c.area == area_id).collect();
            let total = u32::try_from(matching.len()).unwrap_or(u32::MAX);
            let passed =
                u32::try_from(matching.iter().filter(|c| c.passed).count()).unwrap_or(u32::MAX);
            let consecutive = (1u8..=5)
                .take_while(|lvl| matching.iter().any(|c| c.level == *lvl && c.passed))
                .count();
            let level = u8::try_from(consecutive.max(1)).unwrap_or(1);
            AreaReport {
                id: area_id,
                name: area.name(),
                level,
                passed,
                total,
            }
        })
        .collect()
}

#[must_use]
fn area_rank(area_id: &str) -> usize {
    Area::ALL
        .iter()
        .position(|a| a.id() == area_id)
        .unwrap_or(usize::MAX)
}

fn assess(path: &Path) -> Result<Report> {
    let ctx = Ctx::open(path)?;
    ctx.prefetch();
    let criteria: Vec<CriterionReport> = CRITERIA
        .iter()
        .map(|spec| {
            let finding = (spec.check)(&ctx);
            CriterionReport {
                id: spec.id,
                area: spec.area.id(),
                level: spec.level,
                passed: finding.passed,
                evidence: finding.evidence,
                detail: finding.detail,
                fix: (!finding.passed).then(|| spec.fix.to_string()),
            }
        })
        .collect();

    let (level, levels) = compute_levels(&criteria);
    let areas = compute_areas(&criteria);

    let total = u32::try_from(criteria.len()).unwrap_or(u32::MAX);
    let passed = u32::try_from(criteria.iter().filter(|c| c.passed).count()).unwrap_or(u32::MAX);
    let failed = total.saturating_sub(passed);
    let files_scanned = u32::try_from(ctx.files().len()).unwrap_or(u32::MAX);

    let next = criteria
        .iter()
        .filter(|c| !c.passed)
        .min_by_key(|c| (c.level, area_rank(c.area)))
        .map(|c| c.id);

    let git = ctx.git().status;
    let code_graph = ctx.graph_check().0;

    Ok(Report {
        version: SCHEMA_VERSION,
        root: display_root(&ctx.target),
        level,
        levels,
        areas,
        criteria,
        summary: Summary {
            passed,
            failed,
            total,
            files_scanned,
            truncated: ctx.truncated() || ctx.reads_truncated.get(),
            git,
            code_graph,
            next,
        },
    })
}

pub(crate) fn run(path: &Path, json: bool) -> Result<serde_json::Value> {
    let report = assess(path)?;
    if json {
        return Ok(serde_json::to_value(&report)?);
    }
    print!("{}", render_text(&report));
    Ok(serde_json::Value::Null)
}
