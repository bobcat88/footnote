//! The 40 deterministic criterion checks for `footnote readiness`, grouped by `Area`.

use std::path::Path;

use super::Finding;
use super::ctx::{
    Ctx, HOOKS, MAX_SCRIPTS_SCANNED, cite, first_file_in, first_line, first_non_blank_line,
    has_token, is_comment_line, json_section_key, manifest_dep_line, token_line,
};

pub(super) const SOURCE_BYTES_LIMIT: u64 = 150 * 1024;
const MIN_README_BYTES: u64 = 200;

const SOURCE_EXTS: &[&str] = &[
    "rs", "py", "js", "jsx", "ts", "tsx", "go", "java", "c", "h", "cc", "cpp", "cs", "rb", "kt",
    "swift",
];

const TEST_FILE_EXTS: &[&str] = &[
    "rs", "py", "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "go", "java", "c", "h", "cc",
    "cpp", "cs", "rb", "kt", "swift", "php", "scala", "ex", "exs", "zig", "lua", "dart",
];

const AGENT_FILES: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    "GEMINI.md",
    ".github/copilot-instructions.md",
    ".cursorrules",
];

const READMES: &[&str] = &["README.md", "README.rst", "README.txt", "README"];

// --- 1. Style and validation --------------------------------------------------------------------

pub(super) fn check_format_check(ctx: &Ctx) -> Finding {
    const TOKENS: &[&str] = &[
        "cargo fmt",
        "rustfmt",
        "prettier",
        "biome format",
        "biome check",
        "ruff format",
        "black",
        "gofmt",
        "dprint",
        "clang-format",
    ];
    match token_line(ctx, ctx.automation_files(), TOKENS) {
        Some((rel, line, tok)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("formatter check `{tok}` configured"),
        ),
        None => Finding::fail(
            None,
            "no formatting check found in CI, hooks, tasks, or scripts",
        ),
    }
}

pub(super) fn check_lint_check(ctx: &Ctx) -> Finding {
    const TOKENS: &[&str] = &[
        "cargo clippy",
        "eslint",
        "biome lint",
        "biome check",
        "ruff check",
        "flake8",
        "pylint",
        "golangci-lint",
        "go vet",
    ];
    match token_line(ctx, ctx.automation_files(), TOKENS) {
        Some((rel, line, tok)) => {
            Finding::pass(Some(cite(&rel, line)), format!("linter `{tok}` configured"))
        }
        None => Finding::fail(
            None,
            "no linter invocation found in CI, hooks, tasks, or scripts",
        ),
    }
}

pub(super) fn check_lint_config(ctx: &Ctx) -> Finding {
    if let Some((rel, line)) = first_file_in(ctx, &["clippy.toml", ".clippy.toml"]) {
        return Finding::pass(Some(cite(&rel, line)), format!("lint config in `{rel}`"));
    }
    if let Some(line) = first_line(ctx, "Cargo.toml", |l| {
        let t = l.trim_start();
        t.starts_with("[lints") || t.starts_with("[workspace.lints")
    }) {
        return Finding::pass(
            Some(cite("Cargo.toml", line)),
            "lint config table in `Cargo.toml`",
        );
    }
    if let Some((rel, line)) = first_file_in(
        ctx,
        &[
            "eslint.config.js",
            "eslint.config.mjs",
            "eslint.config.cjs",
            "eslint.config.ts",
            ".eslintrc.json",
            "biome.json",
            "ruff.toml",
        ],
    ) {
        return Finding::pass(Some(cite(&rel, line)), format!("lint config in `{rel}`"));
    }
    if let Some(line) = first_line(ctx, "pyproject.toml", |l| {
        l.trim_start().starts_with("[tool.ruff")
    }) {
        return Finding::pass(
            Some(cite("pyproject.toml", line)),
            "ruff lint config in `pyproject.toml`",
        );
    }
    if let Some((rel, line)) = first_file_in(ctx, &[".golangci.yml"]) {
        return Finding::pass(Some(cite(&rel, line)), format!("lint config in `{rel}`"));
    }
    Finding::fail(None, "no committed linter configuration found")
}

pub(super) fn check_warnings_denied(ctx: &Ctx) -> Finding {
    const TOKENS: &[&str] = &[
        "-D warnings",
        "-Dwarnings",
        "--deny warnings",
        "--max-warnings 0",
        "--max-warnings=0",
        "--error-on-warnings",
        "-Werror",
    ];
    match token_line(ctx, ctx.automation_files(), TOKENS) {
        Some((rel, line, tok)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("warnings treated as errors via `{tok}`"),
        ),
        None => Finding::fail(None, "no warning-denial flag found in automation"),
    }
}

pub(super) fn check_commit_hooks(ctx: &Ctx) -> Finding {
    match first_file_in(ctx, HOOKS) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("commit hook `{rel}` present"),
        ),
        None => Finding::fail(None, "no repository git hooks configuration found"),
    }
}

// --- 2. Build -----------------------------------------------------------------------------------

pub(super) fn check_build_manifest(ctx: &Ctx) -> Finding {
    const MANIFEST_FILES: &[&str] = &[
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "setup.py",
        "go.mod",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "CMakeLists.txt",
        "Makefile",
    ];
    match first_file_in(ctx, MANIFEST_FILES) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("build manifest `{rel}` present"),
        ),
        None => Finding::fail(None, "no build manifest found at repository root"),
    }
}

pub(super) fn check_lockfile_present(ctx: &Ctx) -> Finding {
    const LOCKFILES: &[&str] = &[
        "Cargo.lock",
        "package-lock.json",
        "pnpm-lock.yaml",
        "yarn.lock",
        "bun.lock",
        "uv.lock",
        "poetry.lock",
        "Pipfile.lock",
        "go.sum",
    ];
    match first_file_in(ctx, LOCKFILES) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("lockfile `{rel}` committed"),
        ),
        None => Finding::fail(None, "no dependency lockfile found at repository root"),
    }
}

pub(super) fn check_locked_builds(ctx: &Ctx) -> Finding {
    const TOKENS: &[&str] = &[
        "--locked",
        "--frozen",
        "npm ci",
        "--frozen-lockfile",
        "--immutable",
        "--require-hashes",
        "-mod=readonly",
    ];
    match token_line(ctx, ctx.automation_files(), TOKENS) {
        Some((rel, line, tok)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("locked build enforced via `{tok}`"),
        ),
        None => Finding::fail(
            None,
            "no locked/frozen install or build flag found in automation",
        ),
    }
}

pub(super) fn check_ci_pipeline(ctx: &Ctx) -> Finding {
    match first_file_in(ctx, ctx.ci_files()) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("CI pipeline `{rel}` present"),
        ),
        None => Finding::fail(None, "no CI pipeline definition found"),
    }
}

pub(super) fn check_release_automation(ctx: &Ctx) -> Finding {
    const RELEASE_FILES: &[&str] = &[
        "dist-workspace.toml",
        "cliff.toml",
        ".goreleaser.yaml",
        ".goreleaser.yml",
        "release-please-config.json",
        ".releaserc",
        ".releaserc.json",
        ".changeset/config.json",
    ];
    match first_file_in(ctx, RELEASE_FILES) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("release configuration `{rel}` present"),
        ),
        None => Finding::fail(None, "no release automation configuration found"),
    }
}

// --- 3. Testing ---------------------------------------------------------------------------------

#[must_use]
fn has_test_ext(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            let lower = ext.to_ascii_lowercase();
            TEST_FILE_EXTS.contains(&lower.as_str())
        })
}

#[must_use]
pub(super) fn is_test_path(rel: &str) -> bool {
    let Some(name) = rel.rsplit('/').next() else {
        return false;
    };
    if !has_test_ext(name) {
        return false;
    }
    let mut parts = rel.split('/').peekable();
    while let Some(seg) = parts.next() {
        if parts.peek().is_some() && matches!(seg, "tests" | "test" | "__tests__") {
            return true;
        }
    }
    if (name.starts_with("test_") && name.ends_with(".py"))
        || name.ends_with("_test.py")
        || name.ends_with("_test.go")
        || name.ends_with("_test.rs")
        || name.ends_with("_tests.rs")
        || name == "tests.rs"
    {
        return true;
    }
    const TEST_SUFFIXES: &[&str] = &[
        ".test.js",
        ".test.jsx",
        ".test.ts",
        ".test.tsx",
        ".test.mjs",
        ".test.cjs",
        ".spec.js",
        ".spec.jsx",
        ".spec.ts",
        ".spec.tsx",
        ".spec.mjs",
        ".spec.cjs",
    ];
    TEST_SUFFIXES.iter().any(|suf| name.ends_with(suf))
}

pub(super) fn check_tests_present(ctx: &Ctx) -> Finding {
    if let Some((rel, _)) = ctx
        .files()
        .iter()
        .find(|(rel, size)| *size > 0 && is_test_path(rel))
    {
        return Finding::pass(Some(cite(rel, 1)), format!("test file `{rel}` present"));
    }
    if ctx.truncated()
        && let Some(rel) = ctx.probe_root_test_file(is_test_path)
    {
        return Finding::pass(Some(cite(&rel, 1)), format!("test file `{rel}` present"));
    }
    Finding::fail(None, "no test directory or test file detected")
}

pub(super) fn check_test_command(ctx: &Ctx) -> Finding {
    if let Some((rel, line)) = first_file_in(ctx, &["Cargo.toml"]) {
        return Finding::pass(
            Some(cite(&rel, line)),
            "`cargo test` implied by `Cargo.toml`",
        );
    }
    if let Some(text) = ctx.read_text("package.json")
        && let Some((line, ())) =
            json_section_key(&text, &["scripts"], |key| (key == "test").then_some(()))
    {
        return Finding::pass(
            Some(cite("package.json", line)),
            "`test` script declared in `package.json`",
        );
    }
    if let Some((rel, line)) = first_file_in(ctx, &["go.mod", "pytest.ini", "tox.ini"]) {
        return Finding::pass(Some(cite(&rel, line)), format!("test command via `{rel}`"));
    }
    if let Some(line) = first_line(ctx, "pyproject.toml", |l| {
        !is_comment_line(l) && l.contains("pytest")
    }) {
        return Finding::pass(
            Some(cite("pyproject.toml", line)),
            "`pytest` configured in `pyproject.toml`",
        );
    }
    if let Some(line) = first_line(ctx, "Makefile", |l| l.starts_with("test:")) {
        return Finding::pass(
            Some(cite("Makefile", line)),
            "`test:` target declared in `Makefile`",
        );
    }
    Finding::fail(None, "no standard project test command detected")
}

pub(super) fn check_tests_in_automation(ctx: &Ctx) -> Finding {
    const TOKENS: &[&str] = &[
        "cargo test",
        "cargo nextest",
        "npm test",
        "npm run test",
        "pnpm test",
        "yarn test",
        "vitest",
        "jest",
        "pytest",
        "go test",
    ];
    match token_line(ctx, ctx.automation_files(), TOKENS) {
        Some((rel, line, tok)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("automated test run `{tok}` found"),
        ),
        None => Finding::fail(
            None,
            "no automated test command found in CI, hooks, tasks, or scripts",
        ),
    }
}

pub(super) fn check_test_runner_config(ctx: &Ctx) -> Finding {
    if let Some((rel, line)) = first_file_in(
        ctx,
        &[
            ".cargo/nextest.toml",
            ".config/nextest.toml",
            "jest.config.js",
            "jest.config.ts",
            "jest.config.mjs",
            "jest.config.cjs",
            "vitest.config.js",
            "vitest.config.ts",
            "vitest.config.mjs",
            "pytest.ini",
            "conftest.py",
        ],
    ) {
        return Finding::pass(
            Some(cite(&rel, line)),
            format!("test runner config `{rel}` present"),
        );
    }
    if let Some(line) = first_line(ctx, "pyproject.toml", |l| {
        l.trim_start().starts_with("[tool.pytest")
    }) {
        return Finding::pass(
            Some(cite("pyproject.toml", line)),
            "pytest config in `pyproject.toml`",
        );
    }
    if let Some((rel, line)) = first_file_in(ctx, &["playwright.config.ts"]) {
        return Finding::pass(
            Some(cite(&rel, line)),
            format!("test runner config `{rel}` present"),
        );
    }
    Finding::fail(None, "no test runner configuration file found")
}

pub(super) fn check_coverage_configured(ctx: &Ctx) -> Finding {
    const COV_FILES: &[&str] = &[
        "codecov.yml",
        ".codecov.yml",
        ".coveragerc",
        "tarpaulin.toml",
        ".nycrc",
        ".nycrc.json",
    ];
    if let Some((rel, line)) = first_file_in(ctx, COV_FILES) {
        return Finding::pass(
            Some(cite(&rel, line)),
            format!("coverage config `{rel}` present"),
        );
    }
    const TOKENS: &[&str] = &[
        "cargo llvm-cov",
        "cargo tarpaulin",
        "--coverage",
        "--cov",
        "-coverprofile",
        "nyc",
        "c8",
    ];
    match token_line(ctx, ctx.automation_files(), TOKENS) {
        Some((rel, line, tok)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("coverage tool `{tok}` configured"),
        ),
        None => Finding::fail(None, "no test coverage config or tool found"),
    }
}

// --- 4. Documentation ---------------------------------------------------------------------------

pub(super) fn check_readme(ctx: &Ctx) -> Finding {
    for &rel in READMES {
        let Some(size) = ctx.regular_size(rel) else {
            continue;
        };
        if size < MIN_README_BYTES {
            continue;
        }
        let Some(text) = ctx.read_text(rel) else {
            continue;
        };
        let line = text
            .split('\n')
            .enumerate()
            .find(|(_, raw)| raw.trim_end_matches('\r').trim_start().starts_with('#'))
            .map(|(i, _)| i + 1)
            .or_else(|| first_non_blank_line(&text));
        if let Some(line) = line {
            return Finding::pass(
                Some(cite(rel, line)),
                format!("`{rel}` present ({size} bytes)"),
            );
        }
    }
    Finding::fail(
        None,
        format!("no non-empty README of at least {MIN_README_BYTES} bytes found"),
    )
}

pub(super) fn check_readme_setup_section(ctx: &Ctx) -> Finding {
    const TERMS: &[&str] = &[
        "install",
        "build",
        "usage",
        "quick start",
        "quickstart",
        "getting started",
        "setup",
    ];
    for &rel in READMES {
        let Some(text) = ctx.read_text(rel) else {
            continue;
        };
        let mut fence: Option<(u8, usize)> = None;
        for (i, raw) in text.split('\n').enumerate() {
            let t = raw.trim_end_matches('\r').trim_start();
            if let Some((fch, flen)) = fence {
                let run = t.bytes().take_while(|&b| b == fch).count();
                if run >= flen && t[run..].trim().is_empty() {
                    fence = None;
                }
                continue;
            }
            if let Some(first) = t.as_bytes().first().copied()
                && matches!(first, b'`' | b'~')
            {
                let run = t.bytes().take_while(|&b| b == first).count();
                if run >= 3 {
                    fence = Some((first, run));
                    continue;
                }
            }
            if !t.starts_with('#') {
                continue;
            }
            let lower = t.to_ascii_lowercase();
            if TERMS.iter().any(|term| lower.contains(term)) {
                return Finding::pass(
                    Some(cite(rel, i + 1)),
                    format!("setup/usage heading in `{rel}`"),
                );
            }
        }
    }
    Finding::fail(
        None,
        "no install, build, usage, or setup heading found in README",
    )
}

pub(super) fn check_agent_instructions(ctx: &Ctx) -> Finding {
    match first_file_in(ctx, AGENT_FILES) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("agent instructions `{rel}` present"),
        ),
        None => Finding::fail(None, "no agent instructions file (e.g. AGENTS.md) found"),
    }
}

pub(super) fn check_architecture_docs(ctx: &Ctx) -> Finding {
    const DOC_EXTS: &[&str] = &["md", "txt", "rst", "adoc"];
    let mut candidates: Vec<String> = vec![
        "ARCHITECTURE.md".to_string(),
        "docs/ARCHITECTURE.md".to_string(),
        "docs/architecture.md".to_string(),
    ];
    candidates.extend(ctx.dir_files("docs/adr", DOC_EXTS, MAX_SCRIPTS_SCANNED));
    candidates.extend(ctx.dir_files("docs/design", DOC_EXTS, MAX_SCRIPTS_SCANNED));
    match first_file_in(ctx, &candidates) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("architecture docs in `{rel}`"),
        ),
        None => Finding::fail(None, "no architecture or ADR documentation found"),
    }
}

#[must_use]
fn has_token_in_backticks(line: &str, tokens: &[&str]) -> bool {
    let mut parts = line.split('`');
    let _ = parts.next();
    while let Some(span) = parts.next() {
        if parts.next().is_none() {
            break;
        }
        if tokens.iter().any(|tok| has_token(span, tok)) {
            return true;
        }
    }
    false
}

pub(super) fn check_agent_gate_documented(ctx: &Ctx) -> Finding {
    const TOKENS: &[&str] = &["test", "check", "lint", "gate"];
    for &rel in AGENT_FILES {
        if let Some(line) = first_line(ctx, rel, |l| has_token_in_backticks(l, TOKENS)) {
            return Finding::pass(
                Some(cite(rel, line)),
                format!("verification command documented in `{rel}`"),
            );
        }
    }
    Finding::fail(
        None,
        "no backticked test/check/lint/gate command found in agent instructions",
    )
}

// --- 5. Dev environment -------------------------------------------------------------------------

pub(super) fn check_gitignore(ctx: &Ctx) -> Finding {
    match first_file_in(ctx, &[".gitignore"]) {
        Some((rel, line)) => Finding::pass(Some(cite(&rel, line)), "`.gitignore` present"),
        None => Finding::fail(None, "no non-empty `.gitignore` at repository root"),
    }
}

pub(super) fn check_toolchain_pinned(ctx: &Ctx) -> Finding {
    if let Some((rel, line)) = first_file_in(ctx, &["rust-toolchain.toml", "rust-toolchain"]) {
        return Finding::pass(
            Some(cite(&rel, line)),
            format!("toolchain pinned in `{rel}`"),
        );
    }
    if let Some(line) = first_line(ctx, "Cargo.toml", |l| {
        l.trim_start().starts_with("rust-version")
    }) {
        return Finding::pass(
            Some(cite("Cargo.toml", line)),
            "`rust-version` pinned in `Cargo.toml`",
        );
    }
    if let Some((rel, line)) = first_file_in(ctx, &[".nvmrc", ".node-version"]) {
        return Finding::pass(
            Some(cite(&rel, line)),
            format!("Node version pinned in `{rel}`"),
        );
    }
    if let Some(line) = first_line(ctx, "package.json", |l| {
        !is_comment_line(l) && l.contains("\"engines\"")
    }) {
        return Finding::pass(
            Some(cite("package.json", line)),
            "`engines` pinned in `package.json`",
        );
    }
    if let Some((rel, line)) = first_file_in(ctx, &[".python-version"]) {
        return Finding::pass(
            Some(cite(&rel, line)),
            format!("Python version pinned in `{rel}`"),
        );
    }
    if let Some(line) = first_line(ctx, "pyproject.toml", |l| {
        l.trim_start().starts_with("requires-python")
    }) {
        return Finding::pass(
            Some(cite("pyproject.toml", line)),
            "`requires-python` pinned in `pyproject.toml`",
        );
    }
    if let Some(line) = first_line(ctx, "go.mod", |l| l.trim_start().starts_with("go ")) {
        return Finding::pass(Some(cite("go.mod", line)), "Go version pinned in `go.mod`");
    }
    if let Some((rel, line)) = first_file_in(ctx, &[".tool-versions", "mise.toml"]) {
        return Finding::pass(
            Some(cite(&rel, line)),
            format!("toolchain pinned in `{rel}`"),
        );
    }
    Finding::fail(None, "no pinned toolchain version found")
}

pub(super) fn check_task_runner(ctx: &Ctx) -> Finding {
    if let Some((rel, line)) = first_file_in(
        ctx,
        &[
            "Makefile",
            "justfile",
            "Justfile",
            "Taskfile.yml",
            "Taskfile.yaml",
        ],
    ) {
        return Finding::pass(
            Some(cite(&rel, line)),
            format!("task runner `{rel}` present"),
        );
    }
    if let Some(line) = first_line(ctx, "package.json", |l| {
        !is_comment_line(l) && l.contains("\"scripts\"")
    }) {
        return Finding::pass(
            Some(cite("package.json", line)),
            "`scripts` declared in `package.json`",
        );
    }
    let scripts = ctx.dir_files("scripts", &["sh", "ps1"], MAX_SCRIPTS_SCANNED);
    if let Some((rel, line)) = first_file_in(ctx, &scripts) {
        return Finding::pass(
            Some(cite(&rel, line)),
            format!("task script `{rel}` present"),
        );
    }
    Finding::fail(
        None,
        "no task runner or `scripts/*.{sh,ps1}` entry point found",
    )
}

pub(super) fn check_container_image(ctx: &Ctx) -> Finding {
    const FILES: &[&str] = &[
        "Dockerfile",
        "Containerfile",
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yaml",
        "compose.yml",
    ];
    match first_file_in(ctx, FILES) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("container definition `{rel}` present"),
        ),
        None => Finding::fail(
            None,
            "no Dockerfile, Containerfile, or compose definition found",
        ),
    }
}

pub(super) fn check_reproducible_dev_env(ctx: &Ctx) -> Finding {
    const FILES: &[&str] = &[
        ".devcontainer/devcontainer.json",
        ".devcontainer.json",
        "flake.nix",
        "shell.nix",
        "devbox.json",
        "mise.toml",
        ".tool-versions",
    ];
    match first_file_in(ctx, FILES) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("reproducible dev environment `{rel}` present"),
        ),
        None => Finding::fail(
            None,
            "no devcontainer, Nix, devbox, or mise environment file found",
        ),
    }
}

// --- 6. Code quality ----------------------------------------------------------------------------

pub(super) fn check_no_build_output_tracked(ctx: &Ctx) -> Finding {
    let git = ctx.git();
    if git.status != "ok" {
        return Finding::fail(None, format!("git repository is {}", git.status));
    }
    if !git.has_head {
        return Finding::fail(None, "git repository has no HEAD commit yet");
    }
    let Some(dirs) = git.tracked_build_dirs.as_ref() else {
        return Finding::fail(None, "could not list tracked directories in git");
    };
    if let Some(first) = dirs.first() {
        return Finding::fail(
            None,
            format!(
                "tracked build/cache directory `{first}` ({} total)",
                dirs.len()
            ),
        );
    }
    Finding::pass(None, "no tracked build or dependency cache directories")
}

pub(super) fn check_text_normalization(ctx: &Ctx) -> Finding {
    match first_file_in(ctx, &[".gitattributes", ".editorconfig"]) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("line/text normalization in `{rel}`"),
        ),
        None => Finding::fail(None, "no `.gitattributes` or `.editorconfig` found"),
    }
}

pub(super) fn check_source_size_bounded(ctx: &Ctx) -> Finding {
    let mut source_count = 0usize;
    let mut over_count = 0usize;
    let mut largest: Option<(&str, u64)> = None;

    for (rel, size) in ctx.files() {
        let Some(ext) = Path::new(rel).extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let lower = ext.to_ascii_lowercase();
        if !SOURCE_EXTS.contains(&lower.as_str()) {
            continue;
        }
        source_count += 1;
        if *size > SOURCE_BYTES_LIMIT {
            over_count += 1;
        }
        if largest.is_none_or(|(best_rel, best_size)| {
            *size > best_size || (*size == best_size && rel.as_str() < best_rel)
        }) {
            largest = Some((rel.as_str(), *size));
        }
    }

    let Some((best_rel, best_size)) = largest else {
        return Finding::fail(None, "no source files found");
    };
    let suffix = if ctx.truncated() {
        " (inventory truncated)"
    } else {
        ""
    };
    if over_count > 0 {
        return Finding::fail(
            Some(cite(best_rel, 1)),
            format!("{over_count} source files over {SOURCE_BYTES_LIMIT} bytes{suffix}"),
        );
    }
    Finding::pass(
        Some(cite(best_rel, 1)),
        format!(
            "{source_count} source files, largest is {best_size} bytes (limit {SOURCE_BYTES_LIMIT}){suffix}"
        ),
    )
}

pub(super) fn check_review_template(ctx: &Ctx) -> Finding {
    let mut candidates = vec![
        ".github/pull_request_template.md".to_string(),
        ".github/PULL_REQUEST_TEMPLATE.md".to_string(),
    ];
    candidates.extend(ctx.dir_files(
        ".github/PULL_REQUEST_TEMPLATE",
        &["md"],
        MAX_SCRIPTS_SCANNED,
    ));
    candidates.extend(ctx.dir_files(
        ".gitlab/merge_request_templates",
        &["md"],
        MAX_SCRIPTS_SCANNED,
    ));
    candidates.push("docs/pull_request_template.md".to_string());
    match first_file_in(ctx, &candidates) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("review template `{rel}` present"),
        ),
        None => Finding::fail(None, "no PR or merge request template found"),
    }
}

pub(super) fn check_function_size_bounded(ctx: &Ctx) -> Finding {
    ctx.graph_check().1.clone()
}

// --- 7. Observability ---------------------------------------------------------------------------

pub(super) fn check_diagnostics_dependency(ctx: &Ctx) -> Finding {
    const DEPS: &[&str] = &[
        "tracing",
        "log",
        "slog",
        "env_logger",
        "metrics",
        "opentelemetry-api",
        "opentelemetry-sdk",
        "opentelemetry",
        "@opentelemetry/",
        "go.opentelemetry.io/otel",
        "sentry-sdk",
        "sentry",
        "@sentry/",
        "github.com/getsentry/sentry-go",
        "github.com/prometheus/client_golang",
        "pino",
        "winston",
        "structlog",
        "loguru",
        "go.uber.org/zap",
        "github.com/rs/zerolog",
    ];
    match manifest_dep_line(ctx, DEPS) {
        Some((rel, line, dep)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("diagnostics dependency `{dep}` declared in `{rel}`"),
        ),
        None => Finding::fail(
            None,
            "no logging or metrics dependency declared in manifests",
        ),
    }
}

pub(super) fn check_operations_docs(ctx: &Ctx) -> Finding {
    const DOCS: &[&str] = &[
        "docs/OPERATIONS.md",
        "docs/operations.md",
        "RUNBOOK.md",
        "docs/RUNBOOK.md",
        "docs/runbook.md",
        "TROUBLESHOOTING.md",
        "docs/TROUBLESHOOTING.md",
        "docs/troubleshooting.md",
    ];
    match first_file_in(ctx, DOCS) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("operations guide `{rel}` present"),
        ),
        None => Finding::fail(
            None,
            "no operations, runbook, or troubleshooting documentation found",
        ),
    }
}

pub(super) fn check_ci_artifacts(ctx: &Ctx) -> Finding {
    const TOKENS: &[&str] = &[
        "artifacts:",
        "upload-artifact",
        "store_artifacts",
        "store_test_results",
        "junit",
    ];
    match token_line(ctx, ctx.ci_files(), TOKENS) {
        Some((rel, line, tok)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("CI artifacts configured via `{tok}`"),
        ),
        None => Finding::fail(None, "no CI artifact or test-report retention found"),
    }
}

pub(super) fn check_telemetry_export(ctx: &Ctx) -> Finding {
    const DEPS: &[&str] = &[
        "opentelemetry-api",
        "opentelemetry-sdk",
        "opentelemetry",
        "@opentelemetry/",
        "go.opentelemetry.io/otel",
        "sentry-sdk",
        "sentry",
        "@sentry/",
        "github.com/getsentry/sentry-go",
        "prometheus",
        "github.com/prometheus/client_golang",
        "datadog",
        "dd-trace",
        "statsd",
        "bugsnag",
        "rollbar",
        "honeycomb",
    ];
    match manifest_dep_line(ctx, DEPS) {
        Some((rel, line, dep)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("telemetry exporter `{dep}` declared in `{rel}`"),
        ),
        None => Finding::fail(
            None,
            "no telemetry or error-reporting exporter declared in manifests",
        ),
    }
}

pub(super) fn check_healthcheck(ctx: &Ctx) -> Finding {
    for rel in ["Dockerfile", "Containerfile"] {
        if let Some(line) = first_line(ctx, rel, |l| {
            let t = l.trim_start();
            t.as_bytes()
                .get(..11)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"HEALTHCHECK"))
                && t.as_bytes().get(11).is_none_or(u8::is_ascii_whitespace)
        }) {
            return Finding::pass(Some(cite(rel, line)), format!("`HEALTHCHECK` in `{rel}`"));
        }
    }
    for rel in [
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yaml",
        "compose.yml",
    ] {
        if let Some(line) = first_line(ctx, rel, |l| {
            !is_comment_line(l) && l.contains("healthcheck:")
        }) {
            return Finding::pass(Some(cite(rel, line)), format!("`healthcheck:` in `{rel}`"));
        }
    }
    Finding::fail(
        None,
        "no container `HEALTHCHECK` or compose `healthcheck:` found",
    )
}

// --- 8. Security and governance -----------------------------------------------------------------

pub(super) fn check_license_file(ctx: &Ctx) -> Finding {
    const FILES: &[&str] = &[
        "LICENSE",
        "LICENSE.md",
        "LICENSE.txt",
        "LICENSE-APACHE",
        "LICENSE-MIT",
        "LICENCE",
        "COPYING",
    ];
    match first_file_in(ctx, FILES) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("license file `{rel}` present"),
        ),
        None => Finding::fail(None, "no non-empty LICENSE file found at repository root"),
    }
}

pub(super) fn check_no_secret_files_tracked(ctx: &Ctx) -> Finding {
    let git = ctx.git();
    if git.status != "ok" {
        return Finding::fail(None, format!("git repository is {}", git.status));
    }
    if !git.has_head {
        return Finding::fail(None, "git repository has no HEAD commit yet");
    }
    let Some(secrets) = git.tracked_secrets.as_ref() else {
        return Finding::fail(None, "could not inspect tracked secret paths in git");
    };
    if let Some(first) = secrets.first() {
        return Finding::fail(
            Some(cite(first, 1)),
            format!(
                "tracked secret-like file `{first}` ({} total)",
                secrets.len()
            ),
        );
    }
    Finding::pass(None, "no tracked `.env`, key, or certificate files")
}

pub(super) fn check_security_policy(ctx: &Ctx) -> Finding {
    const FILES: &[&str] = &["SECURITY.md", ".github/SECURITY.md", "docs/SECURITY.md"];
    match first_file_in(ctx, FILES) {
        Some((rel, line)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("security policy `{rel}` present"),
        ),
        None => Finding::fail(None, "no `SECURITY.md` disclosure policy found"),
    }
}

pub(super) fn check_conventional_commits(ctx: &Ctx) -> Finding {
    let git = ctx.git();
    if git.status != "ok" {
        return Finding::fail(None, format!("git repository is {}", git.status));
    }
    let Some((valid, total)) = git.commits else {
        return Finding::fail(None, "could not read git commit log");
    };
    let detail = format!("{valid}/{total} recent commits follow conventional format");
    if total > 0 && valid * 5 >= total * 4 {
        Finding::pass(None, detail)
    } else {
        Finding::fail(None, detail)
    }
}

pub(super) fn check_dependency_audit(ctx: &Ctx) -> Finding {
    const AUDIT_FILES: &[&str] = &[
        "deny.toml",
        ".github/dependabot.yml",
        "renovate.json",
        ".renovaterc.json",
        "osv-scanner.toml",
    ];
    if let Some((rel, line)) = first_file_in(ctx, AUDIT_FILES) {
        return Finding::pass(
            Some(cite(&rel, line)),
            format!("dependency audit config `{rel}` present"),
        );
    }
    const TOKENS: &[&str] = &[
        "cargo audit",
        "cargo deny",
        "npm audit",
        "pip-audit",
        "osv-scanner",
        "govulncheck",
        "trivy",
        "snyk",
    ];
    match token_line(ctx, ctx.automation_files(), TOKENS) {
        Some((rel, line, tok)) => Finding::pass(
            Some(cite(&rel, line)),
            format!("dependency audit `{tok}` configured"),
        ),
        None => Finding::fail(None, "no dependency audit configuration or step found"),
    }
}
