use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommandFamily {
    CargoTest,
    CargoBuild,
    CBuild,
    CTest,
    TestRunner,
    Git,
    Search,
    Linter,
    JsonArray,
    Listing,
    Generic,
}

impl CommandFamily {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CargoTest => "cargo-test",
            Self::CargoBuild => "cargo-build",
            Self::CBuild => "c-build",
            Self::CTest => "c-test",
            Self::TestRunner => "tests",
            Self::Git => "git",
            Self::Search => "search",
            Self::Linter => "linter",
            Self::JsonArray => "json-array",
            Self::Listing => "listing",
            Self::Generic => "generic",
        }
    }

    #[must_use]
    pub fn parse_override(name: &str) -> Option<Self> {
        match name {
            "cargo-test" => Some(Self::CargoTest),
            "cargo-build" => Some(Self::CargoBuild),
            "c-build" => Some(Self::CBuild),
            "c-test" => Some(Self::CTest),
            "tests" => Some(Self::TestRunner),
            "git" => Some(Self::Git),
            "search" => Some(Self::Search),
            "linter" => Some(Self::Linter),
            "json-array" => Some(Self::JsonArray),
            "listing" => Some(Self::Listing),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }
}

/// Classify a command invocation (`argv`) into its preservation-first filter family.
#[must_use]
pub fn classify_command(cmd: &[String]) -> CommandFamily {
    let Some(first) = cmd.first() else {
        return CommandFamily::Generic;
    };
    let bin = Path::new(first)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(first.as_str())
        .to_ascii_lowercase();
    let sub = subcommand_of(cmd).map(str::to_ascii_lowercase);

    match bin.as_str() {
        "cargo" => match sub.as_deref() {
            Some("test" | "nextest" | "bench") => CommandFamily::CargoTest,
            Some("build" | "check" | "clippy" | "doc" | "b" | "c") => CommandFamily::CargoBuild,
            _ => CommandFamily::Generic,
        },
        "cmake" | "ninja" | "gcc" | "g++" | "clang" | "clang++" | "cl" | "msbuild" => {
            CommandFamily::CBuild
        }
        "ctest" => CommandFamily::CTest,
        "git" => match sub.as_deref() {
            Some("grep") => CommandFamily::Search,
            Some(
                "status" | "diff" | "log" | "branch" | "show" | "fetch" | "pull" | "push"
                | "checkout" | "switch" | "merge" | "rebase" | "add" | "commit" | "worktree"
                | "stash" | "ls-files" | "ls-tree" | "ls-remote" | "blame" | "shortlog" | "reflog"
                | "tag" | "remote" | "clone" | "cherry-pick" | "restore" | "reset" | "rm" | "mv"
                | "clean" | "rev-list" | "submodule",
            ) => CommandFamily::Git,
            _ => CommandFamily::Generic,
        },
        "rg" | "grep" | "egrep" | "fgrep" | "findstr" | "ag" => CommandFamily::Search,
        "ls" => CommandFamily::Listing,
        "pytest" | "jest" | "vitest" | "mocha" => CommandFamily::TestRunner,
        "go" if sub.as_deref() == Some("test") => CommandFamily::TestRunner,
        "node" if cmd.iter().any(|a| a == "--test") => CommandFamily::TestRunner,
        "npm" | "pnpm" | "yarn" | "bun" if matches!(sub.as_deref(), Some("test" | "t")) => {
            CommandFamily::TestRunner
        }
        "python" | "python3" | "py" => classify_python_args(&cmd[1..]),
        "uv" => classify_uv_invocation(&cmd[1..]),
        "ruff" | "eslint" | "tsc" | "mypy" | "flake8" | "biome" | "pylint" => CommandFamily::Linter,
        "gh" if matches!(
            sub.as_deref(),
            Some("issue" | "pr" | "run" | "release" | "repo")
        ) && cmd.iter().any(|a| a == "--json") =>
        {
            CommandFamily::JsonArray
        }
        "glab"
            if matches!(
                sub.as_deref(),
                Some("issue" | "mr" | "ci" | "release" | "repo")
            ) && !cmd.iter().any(|a| {
                matches!(a.as_str(), "auth" | "config" | "-q" | "--jq" | "--template")
            }) =>
        {
            CommandFamily::JsonArray
        }
        "npx" | "pnpx" | "bunx" => match sub.as_deref() {
            Some("jest" | "vitest" | "mocha" | "playwright") => CommandFamily::TestRunner,
            Some("eslint" | "tsc" | "biome") => CommandFamily::Linter,
            _ => CommandFamily::Generic,
        },
        _ => CommandFamily::Generic,
    }
}

/// The subcommand of `cmd`: its first argument that is not an option, skipping the values of the global options that
/// take one, so `git -C <dir> status` is `status` and `cargo +nightly test` is `test`.
#[must_use]
pub fn subcommand_of(cmd: &[String]) -> Option<&str> {
    let bin = Path::new(cmd.first()?)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let takes_value: &[&str] = match bin.as_str() {
        "git" => &[
            "-C",
            "-c",
            "--git-dir",
            "--work-tree",
            "--namespace",
            "--config-env",
        ],
        "cargo" => &["-C", "--config", "-Z"],
        _ => &[],
    };
    let mut args = cmd.iter().skip(1);
    while let Some(a) = args.next() {
        if takes_value.contains(&a.as_str()) {
            args.next();
            continue;
        }
        if a.starts_with('-') || (bin == "cargo" && a.starts_with('+')) {
            continue;
        }
        return Some(a);
    }
    None
}

pub(super) fn is_python_runner_stem(token: &str) -> bool {
    let stem = Path::new(token)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(token)
        .to_ascii_lowercase();
    stem.split(['_', '-', '.']).any(|part| {
        matches!(
            part,
            "test"
                | "tests"
                | "pytest"
                | "unittest"
                | "check"
                | "checks"
                | "lint"
                | "verify"
                | "bench"
                | "benchmark"
        )
    })
}

pub(super) fn classify_python_module(module: &str) -> CommandFamily {
    let top = module
        .split('.')
        .next()
        .unwrap_or(module)
        .to_ascii_lowercase();
    match top.as_str() {
        "pytest" | "unittest" => CommandFamily::TestRunner,
        "ruff" | "mypy" | "flake8" | "pylint" => CommandFamily::Linter,
        _ => CommandFamily::Generic,
    }
}

pub(super) fn classify_python_args(args: &[String]) -> CommandFamily {
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "-m" {
            return args
                .get(i + 1)
                .map_or(CommandFamily::Generic, |m| classify_python_module(m));
        }
        if let Some(module) = arg.strip_prefix("-m")
            && !module.is_empty()
        {
            return classify_python_module(module);
        }
        if arg == "-c" || arg.starts_with("-c") || arg == "-" {
            return CommandFamily::Generic;
        }
        if matches!(arg, "-W" | "-X" | "--check-hash-based-pycs") {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return if is_python_runner_stem(arg) {
            CommandFamily::TestRunner
        } else {
            CommandFamily::Generic
        };
    }
    CommandFamily::Generic
}

pub(super) fn classify_uv_invocation(args: &[String]) -> CommandFamily {
    let Some(sub_idx) = args.iter().position(|a| !a.starts_with('-')) else {
        return CommandFamily::Generic;
    };
    if !args[sub_idx].eq_ignore_ascii_case("run") {
        return CommandFamily::Generic;
    }
    let mut i = sub_idx + 1;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(
            arg,
            "-p" | "--python"
                | "--with"
                | "--with-editable"
                | "--with-requirements"
                | "--directory"
                | "--project"
                | "-C"
                | "--extra"
                | "--group"
                | "--env-file"
                | "--index"
                | "--from"
                | "--index-url"
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        let tool = Path::new(arg)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(arg)
            .to_ascii_lowercase();
        return match tool.as_str() {
            "pytest" => CommandFamily::TestRunner,
            "ruff" | "mypy" | "flake8" | "pylint" => CommandFamily::Linter,
            "python" | "python3" | "py" => classify_python_args(&args[i + 1..]),
            _ if arg.ends_with(".py") || arg.ends_with(".pyw") => {
                if is_python_runner_stem(arg) {
                    CommandFamily::TestRunner
                } else {
                    CommandFamily::Generic
                }
            }
            _ => CommandFamily::Generic,
        };
    }
    CommandFamily::Generic
}
