use super::*;

/// Whether a line is a C/C++ compiler or linker primary error/fatal diagnostic.
fn is_c_primary_error(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.contains(": error:")
        || lower.contains(": fatal error:")
        || lower.starts_with("error:")
        || lower.starts_with("fatal error:")
        || lower.contains("cmake error")
        || lower.contains("undefined reference to")
        || lower.contains("multiple definition of")
        || lower.contains("unresolved external symbol")
        || lower.contains("symbol(s) not found")
        || lower.starts_with("ld: error:")
        || lower.starts_with("collect2: error:")
        || lower.starts_with("failed:")
        || lower.starts_with("ninja: build stopped")
        || lower.starts_with("ninja: fatal:")
        || lower.starts_with("make: ***")
        || (lower.starts_with("make[") && lower.contains("]: ***"))
        || lower.starts_with("gmake: ***")
        || (lower.starts_with("gmake[") && lower.contains("]: ***"))
        || lower.starts_with("mingw32-make: ***")
        || lower.contains("nmake : fatal error u")
        || lower.contains("msbuild : error msb")
        || lower.contains("): error msb")
        || (lower.contains("): error c") || lower.contains("): fatal error"))
        || lower.contains("link : fatal error")
        || lower.contains(": error lnk")
}

/// Whether a line is a C/C++ compiler warning (not a template-instantiation note).
fn is_c_warning(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.contains(": warning:")
        || lower.starts_with("warning:")
        || lower.contains("cmake warning")
        || lower.contains("cmake deprecation warning")
        || lower.contains("): warning c")
}

/// Whether a line starts or continues a verbose C++ template instantiation / overload candidate cascade.
fn is_template_cascade_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("in instantiation of ")
        || lower.contains(": in instantiation of ")
        || lower.contains("required from ")
        || lower.contains("required by substitution of ")
        || lower.starts_with("note: candidate")
        || lower.contains(": note: candidate")
        || lower.starts_with("note:   template argument deduction")
        || lower.starts_with("note: in expansion of macro")
        || lower.contains(": note: in expansion of macro")
        || lower.starts_with("in expansion of macro ")
}

/// Whether a line is a CMake/Ninja/MSBuild progress or informational line that can be folded on success.
fn is_c_progress_line(trimmed: &str) -> bool {
    if trimmed.starts_with('[')
        && let Some(rest) = trimmed.strip_prefix('[')
        && let Some((frac, _)) = rest.split_once(']')
        && let Some((a, b)) = frac.split_once('/')
        && !a.is_empty()
        && !b.is_empty()
        && a.bytes().all(|c| c.is_ascii_digit())
        && b.bytes().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    trimmed.starts_with("-- ")
        || trimmed.starts_with("Building ")
        || trimmed.starts_with("Linking ")
        || trimmed.starts_with("Scanning dependencies ")
        || trimmed.starts_with("Consolidate compiler generated dependencies")
        || trimmed.starts_with("Built target ")
        || trimmed.starts_with("ninja: Entering directory")
        || trimmed.starts_with("ninja: no work to do")
}

/// Whether a line is an indented, caret, or numbered (`10042 | ...`) GCC/Clang diagnostic snippet line.
fn is_c_diag_snippet_line(line: &str, trimmed: &str) -> bool {
    line.starts_with(char::is_whitespace)
        || trimmed.starts_with('|')
        || trimmed.starts_with('^')
        || trimmed.starts_with('~')
        || trimmed.split_once('|').is_some_and(|(num, _)| {
            let n = num.trim();
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
        })
}

/// Whether a line is a CTest passing result line (excluding `***` failure markers and names containing `Passed`).
fn is_ctest_passed_line(trimmed: &str) -> bool {
    let Some((_, rest)) = trimmed.split_once(" Test #") else {
        return false;
    };
    if rest.contains("***") {
        return false;
    }
    let after_colon = rest.split_once(": ").map_or(rest, |(_, tail)| tail);
    let tokens: Vec<&str> = after_colon.split_whitespace().collect();
    match tokens.as_slice() {
        [_, .., "Passed", time, "sec"] => {
            !time.is_empty() && time.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        }
        [_, .., "Passed"] => true,
        _ => false,
    }
}

/// Compact `cmake`, `ninja`, `gcc`/`g++`, `clang`/`clang++`, `cl`, and `msbuild` build output.
///
/// Folds progress lines and verbose C++ template instantiation / overload candidate cascades while
/// preserving every primary `error:` / `fatal error:` + `file:line:col` and linker error.
#[must_use]
pub(super) fn filter_c_build(raw: &str, exit_code: Option<i32>) -> String {
    let clean = strip_ansi(raw);
    let mut kept: Vec<String> = Vec::new();
    let mut progress_count = 0usize;
    let mut in_cascade = false;
    let mut cascade_folded = 0usize;
    let mut in_primary_diag = false;
    let mut in_traceback = false;
    let mut saw_error = false;

    let flush_cascade = |kept: &mut Vec<String>, folded: &mut usize| {
        if *folded >= 2 {
            kept.push(format!("[... {} template/candidate lines folded]", *folded));
        }
        *folded = 0;
    };

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if in_cascade {
                flush_cascade(&mut kept, &mut cascade_folded);
                in_cascade = false;
            }
            in_primary_diag = false;
            in_traceback = false;
            continue;
        }

        if trimmed.starts_with("Traceback (most recent call last):") {
            if in_cascade {
                flush_cascade(&mut kept, &mut cascade_folded);
                in_cascade = false;
            }
            in_primary_diag = false;
            in_traceback = true;
            saw_error = true;
            kept.push(line.to_string());
            continue;
        }

        if in_traceback {
            kept.push(line.to_string());
            if !line.starts_with(char::is_whitespace) {
                in_traceback = false;
            }
            continue;
        }

        if is_template_cascade_line(trimmed) {
            in_primary_diag = false;
            in_cascade = true;
            cascade_folded = cascade_folded.saturating_add(1);
            continue;
        }

        if is_c_primary_error(trimmed) {
            if in_cascade {
                flush_cascade(&mut kept, &mut cascade_folded);
                in_cascade = false;
            }
            in_primary_diag = true;
            saw_error = true;
            kept.push(line.to_string());
            continue;
        }

        if is_c_warning(trimmed) {
            if in_cascade {
                flush_cascade(&mut kept, &mut cascade_folded);
                in_cascade = false;
            }
            in_primary_diag = true;
            kept.push(line.to_string());
            continue;
        }

        if is_c_progress_line(trimmed) {
            if in_cascade {
                flush_cascade(&mut kept, &mut cascade_folded);
                in_cascade = false;
            }
            in_primary_diag = false;
            progress_count = progress_count.saturating_add(1);
            continue;
        }

        if in_cascade {
            // Indented source/caret lines under a folded template/candidate note are folded with it.
            if is_c_diag_snippet_line(line, trimmed) {
                cascade_folded = cascade_folded.saturating_add(1);
                continue;
            }
            flush_cascade(&mut kept, &mut cascade_folded);
            in_cascade = false;
        }

        if in_primary_diag {
            // Preserve immediate source/caret lines for the primary error.
            if is_c_diag_snippet_line(line, trimmed) {
                kept.push(line.to_string());
                continue;
            }
            in_primary_diag = false;
        }

        let is_err = trimmed.contains("error generated.")
            || trimmed.contains("errors generated.")
            || trimmed.contains("Build FAILED.");
        if is_err || trimmed.contains("Build succeeded.") {
            if is_err {
                saw_error = true;
            }
            kept.push(line.to_string());
        }
    }

    if in_cascade {
        flush_cascade(&mut kept, &mut cascade_folded);
    }

    let failed = exit_code.is_some_and(|code| code != 0);
    if kept.is_empty() {
        if failed {
            return cap_failed_tail(raw);
        }
        if progress_count > 0 {
            return format!("c-build: ok ({progress_count} steps)");
        }
        return raw.to_string();
    }
    if failed && !saw_error {
        kept.push(cap_failed_tail(raw));
    }
    kept.join("\n")
}

/// Compact `ctest` output: drop passing test lines while preserving failing test names, failure output, and summaries.
#[must_use]
pub(super) fn filter_c_test(raw: &str, exit_code: Option<i32>) -> String {
    let clean = strip_ansi(raw);
    let mut kept: Vec<String> = Vec::new();
    let mut passed_count = 0usize;
    let mut in_failed_list = false;
    let mut saw_error = false;

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_failed_list = false;
            continue;
        }

        if trimmed.starts_with("Start ") {
            continue;
        }

        if is_ctest_passed_line(trimmed) {
            passed_count = passed_count.saturating_add(1);
            continue;
        }

        if trimmed == "The following tests FAILED:" {
            in_failed_list = true;
            saw_error = true;
            kept.push(line.to_string());
            continue;
        }

        if in_failed_list {
            kept.push(line.to_string());
            continue;
        }

        let is_err = trimmed.contains("***Failed")
            || trimmed.contains("***Timeout")
            || trimmed.contains("***Exception")
            || trimmed.contains("***Not Run")
            || trimmed.starts_with("Errors while running CTest")
            || trimmed.starts_with("No tests were found")
            || trimmed.contains("FAILED")
            || trimmed.contains("Assertion")
            || trimmed.contains("error:");
        if is_err || trimmed.contains("tests passed,") || trimmed.starts_with("Total Test time") {
            if is_err {
                saw_error = true;
            }
            kept.push(line.to_string());
        }
    }

    let failed = exit_code.is_some_and(|code| code != 0);
    if kept.is_empty() {
        if failed {
            return cap_failed_tail(raw);
        }
        if passed_count > 0 {
            return format!("ctest: ok ({passed_count} passed)");
        }
        return raw.to_string();
    }
    if failed && !saw_error {
        kept.push(cap_failed_tail(raw));
    }
    kept.join("\n")
}

#[cfg(test)]
mod cbuild_tests {
    use super::*;

    #[test]
    fn ninja_clean_build_compacts_to_summary() {
        let raw = "\
[1/4] Building CXX object src/a.cpp.o
[2/4] Building CXX object src/b.cpp.o
[3/4] Building CXX object src/c.cpp.o
[4/4] Linking CXX executable app
";
        let out = filter_c_build(raw, Some(0));
        assert_eq!(out, "c-build: ok (4 steps)");
    }

    #[test]
    fn cpp_template_cascade_folded_while_primary_error_and_linker_kept() {
        let raw = "\
[1/3] Building CXX object src/main.cpp.o
FAILED: src/main.cpp.o
src/main.cpp:42:13: error: no matching function for call to 'foo'
  42 |     foo(bar);
     |     ^~~
In file included from src/main.cpp:1:
src/vec.hpp:10:6: note: candidate: 'template<class T> void foo(T&)'
   10 | void foo(T& x) {}
      |      ^~~
note:   template argument deduction/substitution failed:
src/main.cpp:42:13: note:   cannot convert 'bar' (type 'int') to type 'double&'
src/vec.hpp:18:6: note: candidate: 'void foo(const char*)'
   18 | void foo(const char*) {}
      |      ^~~
ld: error: undefined symbol: missing_fn()
ninja: build stopped: subcommand failed.
";
        let out = filter_c_build(raw, Some(1));
        assert!(
            out.contains("src/main.cpp:42:13: error: no matching function"),
            "{out}"
        );
        assert!(
            out.contains("ld: error: undefined symbol: missing_fn()"),
            "{out}"
        );
        assert!(out.contains("ninja: build stopped"), "{out}");
        assert!(out.contains("template/candidate lines folded"), "{out}");
        assert!(
            !out.contains("note: candidate: 'void foo(const char*)'"),
            "{out}"
        );
    }

    #[test]
    fn ctest_compacts_passing_lines_and_keeps_failures() {
        let raw = "\
Test project /tmp/build
    Start 1: alpha
1/3 Test #1: alpha ............................   Passed    0.01 sec
    Start 2: beta
2/3 Test #2: beta .............................***Failed    0.05 sec
    Start 3: gamma
3/3 Test #3: gamma ............................   Passed    0.02 sec

67% tests passed, 1 tests failed out of 3
Total Test time (real) =   0.08 sec
The following tests FAILED:
\t  2 - beta (Failed)
Errors while running CTest
";
        let out = filter_c_test(raw, Some(8));
        assert!(!out.contains("alpha"), "{out}");
        assert!(!out.contains("gamma"), "{out}");
        assert!(out.contains("2/3 Test #2: beta"), "{out}");
        assert!(out.contains("The following tests FAILED:"), "{out}");
        assert!(out.contains("2 - beta (Failed)"), "{out}");
        assert!(out.contains("67% tests passed"), "{out}");
    }

    #[test]
    fn cmake_generator_error_keeps_traceback_and_make_error() {
        let raw = "\
-- Configuring done
-- Generating done
[ 10%] Generating foo.c
Traceback (most recent call last):
  File \"gen.py\", line 10, in <module>
    raise RuntimeError(\"boom\")
RuntimeError: boom
make[2]: *** [gen] Error 1
make: *** [all] Error 2
";
        let out = filter_c_build(raw, Some(2));
        assert!(out.contains("Traceback (most recent call last):"), "{out}");
        assert!(out.contains("RuntimeError: boom"), "{out}");
        assert!(out.contains("make[2]: *** [gen] Error 1"), "{out}");
        assert!(out.contains("make: *** [all] Error 2"), "{out}");
        assert!(!out.contains(": ok ("), "{out}");
    }

    #[test]
    fn c_primary_error_matches_make_ninja_and_msbuild() {
        assert!(is_c_primary_error("make: *** [Makefile:12: all] Error 2"));
        assert!(is_c_primary_error("make[2]: *** [gen] Error 1"));
        assert!(is_c_primary_error("gmake: *** [all] Error 127"));
        assert!(is_c_primary_error("gmake[2]: *** [gen] Error 1"));
        assert!(is_c_primary_error("mingw32-make: *** [all] Error 2"));
        assert!(is_c_primary_error(
            "NMAKE : fatal error U1077: 'cl.exe' : return code '0x2'"
        ));
        assert!(is_c_primary_error(
            "ninja: fatal: chdir to 'build' - No such file or directory"
        ));
        assert!(is_c_primary_error(
            "MSBUILD : error MSB1009: Project file does not exist."
        ));
        assert!(is_c_primary_error(
            "src\\app.vcxproj(12,5): error MSB4019: The imported project was not found."
        ));
    }

    #[test]
    fn c_build_warning_plus_unrecognized_failure_appends_tail() {
        let raw = "\
foo.c:3:1: warning: unused variable 'x'
/bin/sh: gen: not found
";
        let out = filter_c_build(raw, Some(127));
        assert!(out.contains("warning: unused variable 'x'"), "{out}");
        assert!(out.contains("/bin/sh: gen: not found"), "{out}");
    }

    #[test]
    fn ctest_nonzero_exit_with_passing_summary_appends_tail() {
        let raw = "\
Test project /tmp/build
1/1 Test #1: alpha ...   Passed    0.01 sec
100% tests passed, 0 tests failed out of 1
segfault in teardown hook
";
        let out = filter_c_test(raw, Some(139));
        assert!(out.contains("100% tests passed, 0 tests failed"), "{out}");
        assert!(out.contains("segfault in teardown hook"), "{out}");
    }

    #[test]
    fn nonzero_exit_never_emits_ok_summary() {
        let cbuild_progress = "\
[1/2] Building CXX object src/a.cpp.o
[2/2] Linking CXX executable app
";
        let cbuild_out = filter_c_build(cbuild_progress, Some(2));
        assert!(!cbuild_out.contains(": ok"), "{cbuild_out}");
        assert!(
            cbuild_out.contains("Linking CXX executable app"),
            "{cbuild_out}"
        );

        let ctest_progress = "\
Test project /tmp/build
1/1 Test #1: alpha ...   Passed    0.01 sec
";
        let ctest_out = filter_c_test(ctest_progress, Some(1));
        assert!(!ctest_out.contains(": ok"), "{ctest_out}");
        assert!(ctest_out.contains("alpha"), "{ctest_out}");

        let cargo_progress = "   Compiling demo v0.1.0\n    Checking demo v0.1.0\n";
        let cargo_out = filter_cargo_build(cargo_progress, Some(101));
        assert!(!cargo_out.contains(": ok"), "{cargo_out}");
        assert!(cargo_out.contains("Checking demo"), "{cargo_out}");
    }

    #[test]
    fn ctest_failing_test_named_passed_is_not_dropped() {
        let raw = "\
Test project /tmp/build
1/2 Test #1: AuthPassedToken ...............***Failed    0.05 sec
2/2 Test #2: FailedCheck ...................   Passed    0.01 sec

50% tests passed, 1 tests failed out of 2
The following tests FAILED:
\t  1 - AuthPassedToken (Failed)
";
        let out = filter_c_test(raw, Some(8));
        assert!(
            out.contains("1/2 Test #1: AuthPassedToken ...............***Failed"),
            "{out}"
        );
        assert!(!out.contains("FailedCheck"), "{out}");
    }

    #[test]
    fn c_build_keeps_primary_diag_source_line_at_10000_plus() {
        let raw = "\
src/big.cpp:10042:9: error: use of undeclared identifier 'nope'
10042 |     nope();
      |     ^~~~
";
        let out = filter_c_build(raw, Some(1));
        assert!(out.contains("10042 |     nope();"), "{out}");
        assert!(out.contains("|     ^~~~"), "{out}");
    }
}
