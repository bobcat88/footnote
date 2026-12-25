//! Parity and cost tests for the #436 text-extraction changes. Expected values in `GOLDEN` were
//! recorded from the code before the change; the `reference_*` helpers are that code.

use super::commands::*;
use super::errors::*;
use super::*;
use crate::test_alloc::count_allocs;
use crate::{MAX_AUTO_ANCHORS, anchor};

fn strip_calls() -> u32 {
    STRIP_URL_CALLS.with(std::cell::Cell::get)
}

fn inputs() -> Vec<String> {
    vec![
        "error[E0425]: cannot find value `x` in this scope\n  --> crates/memory/src/sweep.rs:42:5\nthread 'sweep::tests::it_works' panicked at src/lib.rs:1\n`cargo test` failed with exit code 101 see https://example.com/Foo?Error=1 and #1234".into(),
        "Traceback (most recent call last):\n  File \"app/main.py\", line 3, in run_job\n    import foo\nModuleNotFoundError: No module named 'foo'\nprocess exited with exit code 1: git push origin main".into(),
        "TypeError: x is not a function\n    at doThing (src/app.js:10:5)\n    at node:internal/main:1:1\nFetch failed with SomeException in `load_config` (http://x.test/ErrorPage). Ran PYTHON3.11.EXE script.py; exit code 2 /usr/bin/Cargo.EXE build".into(),
        "Error: Cannot find module 'left-pad'\nnpm run build failed, exit status 1; `yarn test` and C:\\tools\\Dotnet.cmd build error on ValueError for parse_args".into(),
        "no errors here at all, just prose about src/memory.rs and Cargo.toml #86 and `a::b_c` https://a.b/c.rs".into(),
    ]
}

const GOLDEN: [(&[&str], &[&str]); 5] = [
    (
        &[
            "crates/memory/src/sweep.rs",
            "src/lib.rs",
            "#1234",
            "err:code:e0425",
            "err:test:it_works",
            "err:cmd:cargo_test:exit101",
        ],
        &[
            "err:code:e0425",
            "err:test:it_works",
            "err:cmd:cargo_test:exit101",
        ],
    ),
    (
        &[
            "app/main.py",
            "err:exc:modulenotfounderror:foo",
            "err:exc:modulenotfounderror:run_job",
            "err:cmd:git_push:exit1",
            "err:exc:modulenotfounderror",
        ],
        &[
            "err:exc:modulenotfounderror:foo",
            "err:exc:modulenotfounderror:run_job",
            "err:cmd:git_push:exit1",
            "err:exc:modulenotfounderror",
        ],
    ),
    (
        &[
            "src/app.js",
            "script.py",
            "load_config",
            "err:exc:typeerror:dothing",
            "err:exc:someexception:dothing",
            "err:exc:someexception:load_config",
            "err:cmd:python:exit2",
            "err:cmd:cargo_build:exit2",
            "err:exc:typeerror",
            "err:exc:someexception",
        ],
        &[
            "err:exc:typeerror:dothing",
            "err:exc:someexception:dothing",
            "err:exc:someexception:load_config",
            "err:cmd:python:exit2",
            "err:cmd:cargo_build:exit2",
            "err:exc:typeerror",
            "err:exc:someexception",
        ],
    ),
    (
        &[
            "err:code:err_module_not_found",
            "err:exc:module_not_found:left_pad",
            "err:exc:valueerror:parse_args",
            "err:cmd:npm_build:exit1",
            "err:cmd:yarn_test:exit1",
            "err:cmd:dotnet_build:exit1",
            "err:exc:valueerror",
        ],
        &[
            "err:code:err_module_not_found",
            "err:exc:module_not_found:left_pad",
            "err:exc:valueerror:parse_args",
            "err:cmd:npm_build:exit1",
            "err:cmd:yarn_test:exit1",
            "err:cmd:dotnet_build:exit1",
            "err:exc:valueerror",
        ],
    ),
    (&["src/memory.rs", "Cargo.toml", "#86", "a::b_c"], &[]),
];

#[test]
fn anchors_and_signatures_match_the_recorded_output() {
    for (text, (anchors, sigs)) in inputs().iter().zip(GOLDEN) {
        assert_eq!(extract_text_anchors(text), anchors, "anchors of {text:?}");
        assert_eq!(
            extract_error_signatures(text),
            sigs,
            "signatures of {text:?}"
        );
    }
}

// ---- Duplicate strip_urls -----------------------------------------------------------------------

/// A log over the 64 KB scan bound whose head/tail cut lands inside a URL.
fn oversized_log() -> String {
    let mut s = String::new();
    s.push_str("start https://example.com/a?Error=1 TypeError: boom at load_config\n");
    while s.len() < ERROR_SCAN_HEAD_BYTES - 40 {
        s.push_str("compiling crate step ok\n");
    }
    s.push_str("see https://example.com/very/long/path/ValueError/in/the/middle/of/the/cut ok\n");
    while s.len() < MAX_ERROR_SCAN_BYTES + 5_000 {
        s.push_str("Compiling foo v1.0 (/work/foo) https://crates.io/x\n");
    }
    s.push_str("thread 'a::b' panicked at src/x.rs:1\nerror[E0308]: mismatched types\n`cargo build` exit code 101 NameError for `run_it`\n");
    s
}

#[test]
fn anchors_run_strip_urls_once_and_keep_the_old_signatures() {
    for text in inputs().into_iter().chain([oversized_log()]) {
        let before = strip_calls();
        let anchors = extract_text_anchors(&text);
        assert_eq!(
            strip_calls() - before,
            1,
            "one strip pass per anchor extraction"
        );

        // The old anchors path handed the stripped text to the public extractor, which stripped again.
        let cleaned = strip_urls(&text);
        let before = strip_calls();
        let old_sigs = extract_error_signatures(&cleaned);
        assert_eq!(strip_calls() - before, 1);
        let new_sigs = error_signatures_from_stripped(&bounded_error_slice(&cleaned));
        assert_eq!(new_sigs, old_sigs, "signatures of {:.40?}", text);
        for sig in &new_sigs {
            if anchors.len() < MAX_AUTO_ANCHORS {
                assert!(anchors.contains(sig) || anchor(sig).is_none());
            }
        }
    }
    let before = strip_calls();
    let _ = extract_error_signatures(&inputs()[0]);
    assert_eq!(strip_calls() - before, 1);
}

#[test]
fn strip_urls_is_idempotent() {
    for text in inputs().into_iter().chain([oversized_log()]) {
        let once = strip_urls(&text);
        assert_eq!(strip_urls(&once), once);
    }
}

// ---- Exception lines ----------------------------------------------------------------------------

#[test]
fn exception_classes_always_contain_error_or_exception() {
    let parts = [
        "Error",
        "Exception",
        "Type",
        "Value",
        "io",
        "X",
        "Http2",
        "errors",
        "exception",
        "ERROR",
        "_",
        "9",
    ];
    for a in parts {
        for b in parts {
            for c in parts {
                let tok = format!("{a}{b}{c}");
                if is_exception_class(&tok) {
                    assert!(
                        tok.contains("Error") || tok.contains("Exception"),
                        "{tok} passes is_exception_class without Error/Exception"
                    );
                }
            }
        }
    }
}

// ---- Exit-code signatures -----------------------------------------------------------------------

fn reference_normalize_bin_name(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .to_ascii_lowercase();
    let stripped = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".cmd"))
        .or_else(|| base.strip_suffix(".bat"))
        .or_else(|| base.strip_suffix(".ps1"))
        .unwrap_or(&base);
    if stripped == "py" || stripped == "python3" || stripped.starts_with("python3.") {
        "python".to_string()
    } else if stripped == "pip3" {
        "pip".to_string()
    } else if stripped == "nodejs" {
        "node".to_string()
    } else {
        stripped.to_string()
    }
}

/// The old function: collects every normalized word of the log into a `Vec<String>` first.
fn reference_exit_signatures(text: &str, out: &mut Vec<String>) {
    let Some(code) = extract_exit_code_from_text(text) else {
        return;
    };
    let words: Vec<String> = text
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '`' | '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';' | ':'
                )
        })
        .filter(|w| !w.is_empty())
        .map(reference_normalize_bin_name)
        .collect();
    let mut i = 0;
    while i < words.len() {
        let w = words[i].as_str();
        let next = words.get(i + 1).map(String::as_str);
        let next2 = words.get(i + 2).map(String::as_str);
        let matched = match w {
            "cargo" => match next {
                Some(sub) if CARGO_SUBCMDS.contains(&sub) => Some(format!("cargo_{sub}")),
                _ => Some("cargo".to_string()),
            },
            "git" => match next {
                Some(sub) if GIT_SUBCMDS.contains(&sub) => {
                    Some(format!("git_{}", sub.replace('-', "_")))
                }
                _ => Some("git".to_string()),
            },
            "npm" | "pnpm" | "yarn" | "bun" => {
                if next == Some("run")
                    && let Some(script) = next2
                    && let Some(s) = sanitize_sig_part(script)
                {
                    Some(format!("{w}_{s}"))
                } else if let Some(sub) = next
                    && PM_SUBCMDS.contains(&sub)
                {
                    Some(format!("{w}_{sub}"))
                } else {
                    Some(w.to_string())
                }
            }
            "go" => match next {
                Some(sub) if GO_SUBCMDS.contains(&sub) => Some(format!("go_{sub}")),
                _ => None,
            },
            "docker" => match next {
                Some(sub) if DOCKER_SUBCMDS.contains(&sub) => Some(format!("docker_{sub}")),
                _ => Some("docker".to_string()),
            },
            "gh" => match next {
                Some(sub) if GH_SUBCMDS.contains(&sub) => Some(format!("gh_{sub}")),
                _ => None,
            },
            "uv" => match next {
                Some(sub) if UV_SUBCMDS.contains(&sub) => Some(format!("uv_{sub}")),
                _ => None,
            },
            "dotnet" => match next {
                Some(sub) if DOTNET_SUBCMDS.contains(&sub) => Some(format!("dotnet_{sub}")),
                _ => Some("dotnet".to_string()),
            },
            "pytest" | "jest" | "vitest" | "tsc" | "rustc" | "eslint" | "ruff" | "mypy"
            | "cmake" | "msbuild" | "ninja" | "wrangler" | "webpack" | "gradle" | "mvn"
            | "kubectl" | "terraform" | "python" => Some(w.to_string()),
            _ => None,
        };
        if let Some(tool) = matched {
            out.push(format!("err:cmd:{tool}:exit{code}"));
        }
        i += 1;
    }
}

#[test]
fn bin_name_normalization_matches_the_old_one() {
    for raw in [
        "cargo",
        "Cargo.EXE",
        "C:\\tools\\Dotnet.cmd",
        "/usr/bin/python3.12",
        "PY",
        "python3",
        "Pip3.BAT",
        "NodeJS.ps1",
        "node",
        "x.exe.exe",
        ".exe",
        "",
        "/",
        "ünï/Çargo.EXE",
        "a.CMD",
        "git",
        "python3x",
    ] {
        assert_eq!(
            normalize_bin_name(raw),
            reference_normalize_bin_name(raw),
            "{raw:?}"
        );
        let mut reused = String::from("stale buffer content");
        normalize_bin_name_into(raw, &mut reused);
        assert_eq!(reused, reference_normalize_bin_name(raw), "{raw:?}");
    }
}

#[test]
fn exit_signatures_match_the_old_word_vector() {
    let extra = [
        "ran cargo",
        "ran git",
        "go build ./... then go",
        "CARGO.EXE Test then Yarn Run Build and NPM install",
        "docker compose up; gh pr view; uv run x; dotnet; pytest -x",
        "python3.12.exe -m pytest\nC:\\x\\NODEJS.CMD x",
        "unicode ünï cargo ñ git push",
        "pnpm run",
        "bun",
    ];
    let mut tools = 0u32;
    for text in inputs().iter().map(String::as_str).chain(extra) {
        let text = format!("{text}\nexit code 3\n");
        let (mut want, mut got) = (Vec::new(), Vec::new());
        reference_exit_signatures(&text, &mut want);
        extract_text_command_exit_signatures(&text, &mut got);
        assert_eq!(got, want, "{text:?}");
        tools += want.len() as u32;
    }
    assert!(tools > 15, "fixture should produce signatures, got {tools}");
}

// ---- Cost (run with `--nocapture` for the numbers) ----------------------------------------------

/// About 64 KB of cargo-style output: mostly plain lines, a few errors, URLs, a final exit code.
fn build_log() -> String {
    let mut s = String::new();
    let mut i = 0;
    while s.len() < 60_000 {
        s.push_str(&format!(
            "   Compiling crate-{i} v0.{i}.1 (/work/crates/crate-{i}) from https://crates.io/crates/crate-{i}\n"
        ));
        if i % 97 == 0 {
            s.push_str("warning: unused variable `x` in src/lib.rs:12\n");
        }
        i += 1;
    }
    s.push_str("error[E0308]: mismatched types\nthread 'a::b' panicked at src/x.rs:1\nValueError: bad value in `load_config`\n`cargo build` failed: exit code 101\n");
    s
}

#[test]
fn text_extraction_allocation_report() {
    let log = build_log();
    // Warm one-time process-wide OnceLock<AhoCorasick> automata so cold nextest
    // processes measure steady-state per-call allocations consistently with cargo test.
    let _ = extract_error_signatures("test_warmup fail exit code 1");
    let (sigs, sig_allocs) = count_allocs(|| extract_error_signatures(&log));
    let (anchors, anchor_allocs) = count_allocs(|| extract_text_anchors(&log));
    let cleaned = strip_urls(&log);
    let mut out = Vec::new();
    let (_, exit_allocs) =
        count_allocs(|| extract_text_command_exit_signatures(&cleaned, &mut out));
    let lines = log.lines().count();
    let words = log.split_whitespace().count();
    eprintln!(
        "#436 text_extract on a {} byte log ({lines} lines, {words} words): allocations\n  \
         extract_error_signatures: {sig_allocs}\n  \
         extract_text_anchors:     {anchor_allocs}\n  \
         exit-code signatures:     {exit_allocs}  (the old code made one String per word, ~{words})",
        log.len()
    );
    assert!(sigs.iter().any(|s| s == "err:code:e0308"));
    assert!(sigs.iter().any(|s| s == "err:cmd:cargo_build:exit101"));
    assert!(anchors.iter().any(|a| a == "src/lib.rs"));
    // Far below one allocation per word or per line: the word loop no longer allocates.
    assert!(exit_allocs < 50, "{exit_allocs}");
    // Calibrated on 043edd09: sig_allocs=59, anchor_allocs=3264.
    assert!(
        sig_allocs <= 80,
        "sig_allocs={sig_allocs} exceeded ceiling 80"
    );
    assert!(
        anchor_allocs <= 3_600,
        "anchor_allocs={anchor_allocs} exceeded ceiling 3600"
    );
}

// ---- Shell and text surfaces share one table ---------------------------------------------------

fn text_sigs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    extract_text_command_exit_signatures(text, &mut out);
    out
}

#[test]
fn shell_and_text_surfaces_differ_only_where_the_table_says() {
    // Same table, same spelling for a listed subcommand.
    assert_eq!(
        normalize_command_tool("cargo test -p x").as_deref(),
        Some("cargo_test")
    );
    assert_eq!(
        text_sigs("cargo test failed, exit code 101"),
        ["err:cmd:cargo_test:exit101"]
    );
    assert_eq!(
        normalize_command_tool("git cherry-pick abc").as_deref(),
        Some("git_cherry_pick")
    );
    assert_eq!(
        text_sigs("git cherry-pick failed, exit code 1"),
        ["err:cmd:git_cherry_pick:exit1"]
    );

    // Shell skips leading flags; text reads only the next word.
    assert_eq!(
        normalize_command_tool("cargo +nightly fmt").as_deref(),
        Some("cargo_fmt")
    );
    assert_eq!(
        text_sigs("cargo +nightly fmt failed, exit code 1"),
        ["err:cmd:cargo:exit1"]
    );

    // `go`, `gh` and `uv` need a subcommand in prose, not on a command line.
    for tool in ["go", "gh", "uv"] {
        assert_eq!(normalize_command_tool(tool).as_deref(), Some(tool));
        assert!(
            text_sigs(&format!("{tool} is great, exit code 2")).is_empty(),
            "{tool}"
        );
    }

    // Tool sets: `webpack` is text-only, `make` and `curl` are shell-only. `python -m pytest` is one
    // `pytest` command on the shell surface; the text surface sees two words, `python` and `pytest`.
    assert_eq!(normalize_command_tool("webpack --mode production"), None);
    assert_eq!(
        text_sigs("webpack failed, exit code 1"),
        ["err:cmd:webpack:exit1"]
    );
    assert_eq!(normalize_command_tool("make all").as_deref(), Some("make"));
    assert!(text_sigs("make all failed, exit code 2").is_empty());
    assert_eq!(
        normalize_command_tool("python -m pytest").as_deref(),
        Some("pytest")
    );
    assert_eq!(
        normalize_command_tool("g++ -O2 a.cpp").as_deref(),
        Some("gpppp")
    );
    assert_eq!(
        text_sigs("python -m pytest failed, exit code 1"),
        ["err:cmd:python:exit1", "err:cmd:pytest:exit1"]
    );

    // `run <script>` reports the script on both surfaces.
    assert_eq!(
        normalize_command_tool("npm run build-prod").as_deref(),
        Some("npm_build_prod")
    );
    assert_eq!(
        text_sigs("npm run lint failed, exit code 1"),
        ["err:cmd:npm_lint:exit1"]
    );
}
