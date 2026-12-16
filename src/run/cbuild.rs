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

/// Compact `cmake`, `ninja`, `gcc`/`g++`, `clang`/`clang++`, `cl`, and `msbuild` build output.
///
/// Folds progress lines and verbose C++ template instantiation / overload candidate cascades while
/// preserving every primary `error:` / `fatal error:` + `file:line:col` and linker error.
#[must_use]
pub(super) fn filter_c_build(raw: &str) -> String {
    let clean = strip_ansi(raw);
    let mut kept: Vec<String> = Vec::new();
    let mut progress_count = 0usize;
    let mut in_cascade = false;
    let mut cascade_folded = 0usize;
    let mut in_primary_diag = false;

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
            let is_snippet = line.starts_with(char::is_whitespace)
                || trimmed.starts_with('|')
                || trimmed.starts_with('^')
                || trimmed.starts_with('~')
                || trimmed
                    .split_once('|')
                    .is_some_and(|(num, _)| num.trim().bytes().all(|b| b.is_ascii_digit()));
            if is_snippet {
                cascade_folded = cascade_folded.saturating_add(1);
                continue;
            }
            flush_cascade(&mut kept, &mut cascade_folded);
            in_cascade = false;
        }

        if in_primary_diag {
            // Preserve immediate source/caret lines for the primary error.
            let is_snippet = line.starts_with(char::is_whitespace)
                || trimmed.starts_with('|')
                || trimmed.starts_with('^')
                || trimmed.starts_with('~');
            if is_snippet {
                kept.push(line.to_string());
                continue;
            }
            in_primary_diag = false;
        }

        if trimmed.contains("error generated.")
            || trimmed.contains("errors generated.")
            || trimmed.contains("Build FAILED.")
            || trimmed.contains("Build succeeded.")
        {
            kept.push(line.to_string());
        }
    }

    if in_cascade {
        flush_cascade(&mut kept, &mut cascade_folded);
    }

    if kept.is_empty() && progress_count > 0 {
        return format!("c-build: ok ({progress_count} steps)");
    }
    if kept.is_empty() {
        return raw.to_string();
    }
    kept.join("\n")
}

/// Compact `ctest` output: drop passing test lines while preserving failing test names, failure output, and summaries.
#[must_use]
pub(super) fn filter_c_test(raw: &str) -> String {
    let clean = strip_ansi(raw);
    let mut kept: Vec<String> = Vec::new();
    let mut passed_count = 0usize;
    let mut in_failed_list = false;

    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_failed_list = false;
            continue;
        }

        if trimmed.starts_with("Start ") {
            continue;
        }

        if trimmed.contains(" Test #") && trimmed.contains("Passed") {
            passed_count = passed_count.saturating_add(1);
            continue;
        }

        if trimmed == "The following tests FAILED:" {
            in_failed_list = true;
            kept.push(line.to_string());
            continue;
        }

        if in_failed_list {
            kept.push(line.to_string());
            continue;
        }

        if trimmed.contains("***Failed")
            || trimmed.contains("***Timeout")
            || trimmed.contains("***Exception")
            || trimmed.contains("***Not Run")
            || trimmed.contains("tests passed,")
            || trimmed.starts_with("Total Test time")
            || trimmed.starts_with("Errors while running CTest")
            || trimmed.starts_with("No tests were found")
            || trimmed.contains("FAILED")
            || trimmed.contains("Assertion")
            || trimmed.contains("error:")
        {
            kept.push(line.to_string());
        }
    }

    if kept.is_empty() && passed_count > 0 {
        return format!("ctest: ok ({passed_count} passed)");
    }
    if kept.is_empty() {
        return raw.to_string();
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
        let out = filter_c_build(raw);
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
        let out = filter_c_build(raw);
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
        let out = filter_c_test(raw);
        assert!(!out.contains("alpha"), "{out}");
        assert!(!out.contains("gamma"), "{out}");
        assert!(out.contains("2/3 Test #2: beta"), "{out}");
        assert!(out.contains("The following tests FAILED:"), "{out}");
        assert!(out.contains("2 - beta (Failed)"), "{out}");
        assert!(out.contains("67% tests passed"), "{out}");
    }
}
