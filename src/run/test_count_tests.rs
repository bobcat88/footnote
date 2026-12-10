use super::*;

fn numbers(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// The tail of `python -m unittest ... 2>&1 | tail -2`, exactly as the issue reports it.
#[test]
fn bare_ok_marker_gets_no_invented_count() {
    let raw = "\nOK\n";
    assert_eq!(filter_test_runner(raw), raw);
    assert_eq!(filter_test_runner("\nOK"), "\nOK");
    let out = filter_output(CommandFamily::TestRunner, Some("unittest"), "\nOK");
    assert_eq!(out, "\nOK");
}

#[test]
fn small_output_passes_through_byte_identical() {
    for raw in [
        "",
        "OK",
        "\nOK\n",
        "ok  \texample.com/a\t0.012s\n",
        "..........\n",
        "5 passed in 0.10s\n",
        "PASS src/a.test.js\r\n",
    ] {
        assert!(raw.len() <= TEST_RUNNER_PASSTHROUGH_BYTES);
        assert_eq!(filter_test_runner(raw), raw, "{raw:?}");
    }
}

const UNITTEST_OK: &str = "........................\n----------------------------------------------------------------------\nRan 24 tests in 0.512s\n\nOK\n";
const PYTEST_Q: &str = "....................................................................... [ 45%]\n....................................................................... [ 91%]\n..........                                                               [100%]\n120 passed in 3.41s\n";
const GO_TEST: &str = "ok  \texample.com/a\t0.012s\nok  \texample.com/b\t0.340s\nok  \texample.com/c\t(cached)\nok  \texample.com/d\t0.002s\n";
const GO_V: &str = "=== RUN   TestOne\n--- PASS: TestOne (0.00s)\n=== RUN   TestTwo\n--- PASS: TestTwo (0.00s)\n=== RUN   TestThree\n--- PASS: TestThree (0.00s)\nPASS\nok  \texample.com/a\t0.012s\n";
const NODE_TEST: &str = "✔ groups by language (4.8ms)\n✔ sorts rows (1.2ms)\n✔ filters rows (0.9ms)\nℹ tests 3\nℹ suites 0\nℹ pass 3\nℹ fail 0\nℹ cancelled 0\nℹ skipped 0\nℹ todo 0\nℹ duration_ms 112.4\n";
const PYTEST_V: &str = "============================= test session starts =============================\nplatform linux -- Python 3.12.1, pytest-8.0.0\ncollected 3 items\n\ntests/test_a.py::test_one PASSED [ 33%]\ntests/test_a.py::test_two PASSED [ 66%]\ntests/test_a.py::test_three PASSED [100%]\n\n============================== 3 passed in 0.02s ===============================\n";
const UNITTEST_FAIL: &str = "..F.\n======================================================================\nFAIL: test_two (tests.test_a.A)\nTraceback (most recent call last):\n  File \"tests/test_a.py\", line 9, in test_two\nAssertionError: 1 != 2\n\n----------------------------------------------------------------------\nRan 4 tests in 0.003s\n\nFAILED (failures=1)\n";
const DOTS_ONLY: &str = "..................................................................................................................................................................................................................\n";
const GO_V_NO_COUNT: &str = "=== RUN   TestOne
--- PASS: TestOne (0.00s)
=== RUN   TestTwo
--- PASS: TestTwo (0.00s)
=== RUN   TestThree
--- PASS: TestThree (0.00s)
=== RUN   TestFour
--- PASS: TestFour (0.00s)
=== RUN   TestFive
--- PASS: TestFive (0.00s)
PASS
";

fn fixtures() -> Vec<&'static str> {
    vec![
        UNITTEST_OK,
        PYTEST_Q,
        GO_TEST,
        GO_V,
        NODE_TEST,
        PYTEST_V,
        UNITTEST_FAIL,
        DOTS_ONLY,
        GO_V_NO_COUNT,
    ]
}

/// Property: every number in the summary appears in the raw output.
#[test]
fn every_number_in_a_summary_appears_in_the_input() {
    for raw in fixtures() {
        let out = filter_test_runner(raw);
        let seen = numbers(raw);
        for n in numbers(&out) {
            assert!(
                seen.contains(&n),
                "{n} invented\n--- input\n{raw}\n--- output\n{out}"
            );
        }
    }
}

/// Real counts survive: unittest `Ran N tests`, pytest `N passed`, node `ℹ pass N`.
#[test]
fn counts_the_runner_printed_are_kept() {
    assert!(filter_test_runner(UNITTEST_OK).contains("Ran 24 tests"));
    assert!(filter_test_runner(PYTEST_Q).contains("120 passed"));
    assert!(filter_test_runner(NODE_TEST).contains("ℹ pass 3"));
    assert!(filter_test_runner(PYTEST_V).contains("3 passed"));
    assert!(filter_test_runner(UNITTEST_FAIL).contains("FAILED (failures=1)"));
}

/// With passes and no printed count, the summary says `ok` and gives no number.
#[test]
fn passes_without_a_printed_count_omit_the_count() {
    assert_eq!(filter_test_runner(DOTS_ONLY), "tests: ok");
    assert_eq!(filter_test_runner(GO_V_NO_COUNT), "tests: ok");
}

#[test]
fn important_line_catches_npm_k8s_http_and_bounded_fail() {
    for pos in [
        "npm ERR! code ERESOLVE",
        "api-pod-88 0/1 CrashLoopBackOff 14 2m",
        "pod/worker OOMKilled exit 137",
        "2026-12-02T21:00:00Z WARN upstream status=502 req_id=err_1",
        "| 112 | idx-112 | FAIL | 4200 |",
        "EACCES: permission denied, open '/etc/secret'",
        "connect ECONNREFUSED 127.0.0.1:5432",
    ] {
        assert!(is_important_line(pos), "expected important: {pos}");
    }
    for neg in [
        "2026-12-02T21:00:00Z INFO failover cluster healthy",
        "all unfailing health checks status=200 ok",
        "added 42 packages in 1.2s",
    ] {
        assert!(!is_important_line(neg), "unexpected false hit: {neg}");
    }
    assert!(has_unnegated_token("CrashLoopBackOff", TokenScope::Level));
    assert!(has_unnegated_token(
        "CreateContainerConfigError",
        TokenScope::Level
    ));
}

#[test]
fn tabular_and_structured_config_preserve_anomalies_and_exclude_code_diffs() {
    let rs_code = (0..60)
        .map(|i| format!("pub fn fn_{i}(x: i64) -> i64 {{\n    x + {i}\n}}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(filter_tabular(&rs_code).is_none());
    assert!(filter_structured_config(&rs_code).is_none());

    let git_diff = "diff --git a/src/lib.rs b/src/lib.rs\n@@ -1,5 +1,5 @@\n".to_string()
        + &(0..80)
            .map(|i| format!("+    step_{i}();"))
            .collect::<Vec<_>>()
            .join("\n");
    assert!(filter_tabular(&git_diff).is_none());
    assert!(filter_structured_config(&git_diff).is_none());
    // TOML starting cleanly at line 1 with `[workspace]` must pass (not be confused with JSON array).
    let toml_manifest = "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.dependencies]\n"
            .to_string()
            + &(0..40)
                .map(|i| {
                    format!(
                        "# Detailed dependency audit note #{i} explaining licensing, platform build flags, and verification details.\ncrate_{i} = \"1.0.{i}\""
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
    let toml_out = filter_structured_config(&toml_manifest).expect("toml should compact");
    assert!(toml_out.contains("[workspace]"));
    assert!(toml_out.contains("crate_39 = \"1.0.39\""));
    assert!(
        filter_structured_config(
            &("[{\"id\": 1},\n".to_string() + &"{\"id\": 2},\n".repeat(120) + "]")
        )
        .is_none()
    );

    // YAML keeps 5-line lists/scripts intact while folding longer >5-line scripts (keeping head 2 + tail 1 + error lines).
    let yaml_cfg = "workflow:\n  name: ci\nstages:\n  - plan\n  - build\n  - test\n  - package\n  - publish\nmr:\n  stage: plan\n  script:\n    - line_a\n    - line_b\n    - line_c\n    - line_d\n    - check-commits\nlong_job:\n  stage: build\n  script:\n"
            .to_string()
            + &(0..12)
                .map(|i| {
                    if i == 7 {
                        "    - fatal_step_marker".to_string()
                    } else {
                        format!(
                            "    - echo \"step number {i} running lengthy command line padding text for yaml compaction\""
                        )
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
            + "\ntail_key: ok\nother_key: ok\n";
    assert!(yaml_cfg.len() < 6 * 1024);
    let padded_yaml = yaml_cfg
        + &(0..120)
            .map(|i| format!("# filler comment line {i} padding beyond 6 KiB\n"))
            .collect::<String>();
    let yaml_out = filter_structured_config(&padded_yaml).expect("large yaml should compact");
    for keep in [
        "publish",
        "check-commits",
        "step number 0",
        "step number 1",
        "fatal_step_marker",
        "step number 11",
    ] {
        assert!(yaml_out.contains(keep), "missing {keep} in yaml_out");
    }
    assert!(yaml_out.contains("script/body lines omitted"));
}

#[test]
fn json_anomaly_fast_paths_match_reference_semantics() {
    // has_unnegated_token: case-insensitivity, punctuation splits, negations, and long tokens.
    for (raw, scope, want) in [
        ("ERROR", TokenScope::Level, true),
        ("Critical Timeout", TokenScope::Message, true),
        ("ERR-500", TokenScope::Level, true),
        ("0 errors", TokenScope::Message, false),
        ("failed=0", TokenScope::Level, false),
        ("no failure recorded", TokenScope::Message, false),
        ("error: false", TokenScope::Message, false),
        ("supercalifragilisticerror", TokenScope::Level, false),
        ("healthy", TokenScope::Level, false),
    ] {
        assert_eq!(has_unnegated_token(raw, scope), want, "{raw:?}");
    }

    // value_is_active_error
    for (val, want) in [
        (json!(null), false),
        (json!(false), false),
        (json!(true), true),
        (json!(0), false),
        (json!(1), true),
        (json!(""), false),
        (json!("  None "), false),
        (json!("N/A"), false),
        (json!("FALSE"), false),
        (json!("ERR-1000"), true),
    ] {
        assert_eq!(value_is_active_error(&val), want, "{val:?}");
    }

    // compact_json_val_with_cap equivalence against reference whitespace collapse + char cut.
    for (raw, cap) in [
        ("  hello   world  ", 11usize),
        ("  hello   world  ", 10usize),
        ("café   crème   brûlée", 12usize),
        ("   \n\t  ", 8usize),
        ("abcdef", 2usize),
    ] {
        let expected = {
            let one: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            if one.chars().count() > cap {
                let cut: String = one.chars().take(cap.saturating_sub(3)).collect();
                format!("\"{cut}...\"")
            } else {
                format!("\"{one}\"")
            }
        };
        assert_eq!(
            compact_json_val_with_cap(&json!(raw), cap),
            expected,
            "{raw:?} cap={cap}"
        );
    }

    // BoundedCountWriter accepts small siblings and aborts early beyond 512 bytes.
    let small = json!({"env": "prod", "page": 1});
    let mut w_ok = BoundedCountWriter::new(JSON_ENVELOPE_MAX_SIBLING_BYTES, 160);
    serde_json::to_writer(&mut w_ok, &small).unwrap();
    let ok_str = serde_json::to_string(&small).unwrap();
    assert_eq!(w_ok.count(), ok_str.len());
    assert_eq!(String::from_utf8(w_ok.into_preview()).unwrap(), ok_str);

    let large = json!({"blob": "x".repeat(600)});
    let mut w_fail = BoundedCountWriter::new(JSON_ENVELOPE_MAX_SIBLING_BYTES, 160);
    assert!(serde_json::to_writer(&mut w_fail, &large).is_err());
}

/// Release in-process microbenchmark harness for LEAN-21 (driven dynamically by `FOOTNOTE_INPROC_BENCH_MANIFEST`).
#[test]
#[ignore = "opt-in in-process microbenchmark driven by FOOTNOTE_INPROC_BENCH_MANIFEST"]
fn bench_filter_inproc_lean21() {
    let Some(manifest_path) = std::env::var_os("FOOTNOTE_INPROC_BENCH_MANIFEST") else {
        return;
    };
    let manifest_raw =
        std::fs::read_to_string(&manifest_path).expect("FOOTNOTE_INPROC_BENCH_MANIFEST unreadable");
    let entries: Vec<Value> =
        serde_json::from_str(&manifest_raw).expect("valid JSON manifest array");
    let warmup: usize = std::env::var("FOOTNOTE_INPROC_WARMUP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let iters: usize = std::env::var("FOOTNOTE_INPROC_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);

    for entry in entries {
        let name = entry["name"].as_str().expect("entry name");
        let family_str = entry["family"].as_str().unwrap_or("generic");
        let subcmd = entry["subcommand"].as_str();
        let payload_path = entry["path"].as_str().expect("entry path");
        let raw = std::fs::read_to_string(payload_path).expect("payload file");
        let family = CommandFamily::parse_override(family_str).unwrap_or(CommandFamily::Generic);

        for _ in 0..warmup {
            std::hint::black_box(filter_output(family, subcmd, &raw));
        }
        let mut times_ms = Vec::with_capacity(iters);
        let mut out_len = 0usize;
        for _ in 0..iters {
            let t0 = std::time::Instant::now();
            let out = filter_output(family, subcmd, &raw);
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            out_len = out.len();
            std::hint::black_box(out);
            times_ms.push(dt);
        }
        times_ms.sort_by(f64::total_cmp);
        let median_ms = times_ms[iters / 2];
        let p95_idx = ((iters as f64) * 0.95).ceil() as usize;
        let p95_ms = times_ms[p95_idx.saturating_sub(1).min(iters - 1)];
        let min_ms = times_ms[0];
        let max_ms = times_ms[iters - 1];
        let row = serde_json::json!({
            "name": name,
            "family": family_str,
            "warmup": warmup,
            "iters": iters,
            "raw_bytes": raw.len(),
            "out_bytes": out_len,
            "median_ms": median_ms,
            "p95_ms": p95_ms,
            "min_ms": min_ms,
            "max_ms": max_ms,
        });
        println!("LEAN21_INPROC:{row}");
    }
}

#[test]
fn filter_git_diff_preserves_stat_lines_and_trims_patch_context() {
    let stat_raw = " src/run.rs  | 12 +++++++-----\n src/mcp.rs  |  4 ++--\n 2 files changed, 9 insertions(+), 7 deletions(-)";
    let stat_out = filter_git_diff(stat_raw);
    assert!(
        stat_out.contains("src/run.rs  | 12 +++++++-----"),
        "{stat_out}"
    );
    assert!(stat_out.contains("src/mcp.rs  |  4 ++--"), "{stat_out}");
    assert!(stat_out.contains("2 files changed"), "{stat_out}");

    let patch_raw = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,6 +1,6 @@\n ctx1\n ctx2\n ctx3\n-old\n+new\n ctx4\n ctx5";
    let patch_out = filter_git_diff(patch_raw);
    assert!(!patch_out.contains(" ctx1"), "{patch_out}");
    assert!(patch_out.contains(" ctx3"), "{patch_out}");
    assert!(patch_out.contains("-old"), "{patch_out}");
    assert!(patch_out.contains("+new"), "{patch_out}");
    assert!(patch_out.contains(" ctx4"), "{patch_out}");
    assert!(!patch_out.contains(" ctx5"), "{patch_out}");
}

#[test]
fn classify_glab_and_python_script_compaction() {
    let glab_cmd: Vec<String> = ["glab", "mr", "list"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(classify_command(&glab_cmd), CommandFamily::JsonArray);

    let py_cmd: Vec<String> = ["python", "tools/run_noisy_tests.py"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(classify_command(&py_cmd), CommandFamily::TestRunner);

    let mut raw = String::new();
    for i in 0..250 {
        if i == 137 {
            raw.push_str("ASSERTION FAILED: expected 42, got 0\n");
        } else if i % 2 == 0 {
            raw.push_str(&format!(
                "[OK] check_{i} passed in 1ms with verbose details\n"
            ));
        } else {
            raw.push_str(&format!(
                "[WARN] check_{i} minor note with verbose details\n"
            ));
        }
    }
    let filtered = filter_output(CommandFamily::TestRunner, None, &raw);
    assert!(
        filtered.contains("ASSERTION FAILED: expected 42, got 0"),
        "{filtered}"
    );
    assert!(
        filtered.len() * 100 < raw.len() * 40,
        "expected >60% savings: {} -> {}",
        raw.len(),
        filtered.len()
    );
}

#[cfg(feature = "code")]
#[test]
fn outline_instead_filters_unnamed_and_other_rows() {
    let symbols = vec![
        serde_json::json!({"lines": [10, 10], "kind": "other", "name": ""}),
        serde_json::json!({"lines": [12, 12], "kind": "other", "name": "param_x"}),
        serde_json::json!({"lines": [15, 15], "kind": "function", "name": "   "}),
        serde_json::json!({"lines": [20, 45], "kind": "function", "name": "encode_batch"}),
        serde_json::json!({"lines": [50, 80], "kind": "class", "name": "Codec"}),
    ];
    let out = format_outline_symbols(&symbols).expect("should keep real symbols");
    assert!(!out.contains(" other "), "unexpected other row: {out}");
    assert!(!out.contains("param_x"), "unexpected param row: {out}");
    assert!(out.contains("20-45 function encode_batch"), "{out}");
    assert!(out.contains("50-80 class Codec"), "{out}");

    let only_junk = vec![
        serde_json::json!({"lines": [1, 1], "kind": "other", "name": ""}),
        serde_json::json!({"lines": [2, 2], "kind": "function", "name": ""}),
    ];
    assert!(format_outline_symbols(&only_junk).is_none());
}

#[cfg(feature = "code")]
#[test]
fn format_outline_symbols_enforces_byte_cap_on_oversized_first_entry_and_footer() {
    let single_huge = vec![serde_json::json!({
        "lines": [1, 500],
        "kind": "function",
        "name": "very_long_symbol_".to_string() + &"x".repeat(2_500),
    })];
    let out_single = format_outline_symbols(&single_huge).expect("oversized single symbol");
    assert!(
        out_single.len() <= 1_400,
        "single oversized symbol len={}",
        out_single.len()
    );
    assert!(out_single.ends_with("..."), "{out_single}");

    let utf8_huge_with_more = vec![
        serde_json::json!({
            "lines": [1, 500],
            "kind": "function",
            "name": "sym_".to_string() + &"é🚀".repeat(500),
        }),
        serde_json::json!({"lines": [501, 510], "kind": "function", "name": "two"}),
        serde_json::json!({"lines": [511, 520], "kind": "function", "name": "three"}),
        serde_json::json!({"lines": [521, 530], "kind": "function", "name": "four"}),
        serde_json::json!({"lines": [531, 540], "kind": "function", "name": "five"}),
    ];
    let out_utf8 = format_outline_symbols(&utf8_huge_with_more).expect("utf8 oversized symbol");
    assert!(
        out_utf8.len() <= 1_400,
        "utf8 oversized first entry + footer len={}",
        out_utf8.len()
    );
    assert!(out_utf8.contains("... 4 more symbols"), "{out_utf8}");

    let many: Vec<serde_json::Value> = (0..80)
        .map(|i| {
            serde_json::json!({
                "lines": [i * 10 + 1, i * 10 + 9],
                "kind": "function",
                "name": format!("symbol_{i:02}_{}", "z".repeat(40)),
            })
        })
        .collect();
    let out_many = format_outline_symbols(&many).expect("many symbols");
    assert!(
        out_many.len() <= 1_400,
        "many symbols with footer len={}",
        out_many.len()
    );
    assert!(out_many.contains("more symbols"), "{out_many}");
}

#[test]
fn filter_test_runner_compacts_unittest_json_info_and_spinners() {
    let mut raw = String::new();
    raw.push_str("loading\r\x1b[2Kready\n");
    for i in 0..80 {
        raw.push_str(&format!(
            "{{\"level\":30,\"msg\":\"tick {i}\",\"statusCode\":200}}\n"
        ));
    }
    raw.push_str("test_alpha (suite.TestCore) ... ok\n");
    raw.push_str("FAIL: test_beta (suite.TestCore)\n");
    raw.push_str("Traceback (most recent call last):\n");
    raw.push_str("  File \"test_core.py\", line 42, in test_beta\n");
    raw.push_str("AssertionError: expected 1 got 2\n");
    raw.push_str("Ran 2 tests in 0.012s\n");
    raw.push_str("FAILED (failures=1)\n");

    let out = filter_test_runner(&raw);
    assert!(out.contains("FAIL: test_beta"));
    assert!(out.contains("AssertionError: expected 1 got 2"));
    assert!(out.contains("FAILED (failures=1)"));
    assert!(!out.contains("tick 10"));
    assert!(!out.contains("test_alpha (suite.TestCore) ... ok"));
}

#[test]
fn filter_generic_strips_json_info_and_spinner_frames() {
    let mut raw = String::new();
    raw.push_str("step 1\rstep 2\r\x1b[2Kstep 3\n");
    for i in 0..300 {
        raw.push_str(&format!(
            "{{\"level\":\"info\",\"msg\":\"ok {i} padding_for_generic_threshold_bytes\"}}\n"
        ));
    }
    raw.push_str("ERROR: HTTP 500 from upstream\n");
    let out = filter_generic(&raw);
    assert!(out.contains("ERROR: HTTP 500 from upstream"));
    assert!(out.contains("300 info log lines omitted"));
    assert!(!out.contains("ok 12"));
    assert!(!out.contains("step 1"));
}

#[test]
fn filter_generic_strips_json_info_under_threshold() {
    let mut raw = String::new();
    raw.push_str("loading 10%\r\x1b[2Kloading 20%\r\x1b[2Kdone\n");
    for i in 0..80 {
        raw.push_str(&format!("{{\"level\": \"info\", \"seq\": {i}}}\n"));
    }
    raw.push_str("ERROR: HTTP 500 upstream timeout\n");
    assert!(raw.len() <= GENERIC_THRESHOLD_BYTES);
    let out = filter_generic(&raw);
    assert!(out.contains("ERROR: HTTP 500 upstream timeout"));
    assert!(out.contains("80 info log lines omitted"));
    assert!(!out.contains("\"level\": \"info\""));
}

#[test]
fn filter_test_runner_unittest_failed_summary_drops_trailing_json_info_and_keeps_both_tracebacks() {
    let mut raw = String::new();
    raw.push_str(
            "======================================================================\n\
             FAIL: test_drift_bps_exact (tests.test_reconciler.TestReconciler.test_drift_bps_exact)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
               File \"tests/test_reconciler.py\", line 21, in test_drift_bps_exact\n\
                 self.assertEqual(compute_drift_bps(10000, 10010), 10)\n\
             AssertionError: 20010 != 10\n\
             \n\
             ======================================================================\n\
             FAIL: test_within_tolerance (tests.test_reconciler.TestReconciler.test_within_tolerance)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
               File \"tests/test_reconciler.py\", line 24, in test_within_tolerance\n\
                 self.assertTrue(is_within_tolerance(10000, 10010, max_bps=15))\n\
             AssertionError: False is not true\n\
             \n\
             ----------------------------------------------------------------------\n\
             Ran 2 tests in 0.001s\n\
             \n\
             FAILED (failures=2)\n",
        );
    for i in 0..80 {
        raw.push_str(&format!(
            "{{\"level\": \"info\", \"seq\": {i}, \"msg\": \"reconciler heartbeat ok\"}}\n"
        ));
    }
    raw.push_str("Summary: 0 errors, 0 warnings\n");

    let out = filter_test_runner(&raw);
    assert!(out.contains("FAIL: test_drift_bps_exact"), "{out}");
    assert!(out.contains("FAIL: test_within_tolerance"), "{out}");
    assert!(out.contains("AssertionError: False is not true"), "{out}");
    assert!(out.contains("FAILED (failures=2)"), "{out}");
    assert!(!out.contains("reconciler heartbeat ok"), "{out}");
    assert!(!out.contains("Summary: 0 errors"), "{out}");
    assert!(
        out.len() < 1_200,
        "expected compact output <1200 B, got {}",
        out.len()
    );
}

#[test]
fn filter_test_runner_compacts_passing_json_info_check_scripts() {
    let mut types_raw = String::new();
    for step in 0..130 {
        types_raw.push_str(&format!(
            "{{\"level\": \"info\", \"check\": \"tools/check_types.py\", \"step\": {step}}}\n"
        ));
    }
    types_raw.push_str("PASS: tools/check_types.py\n");
    assert_eq!(filter_test_runner(&types_raw), "PASS: tools/check_types.py");

    let mut ops_raw = String::new();
    for step in 0..130 {
        ops_raw.push_str(&format!(
            "{{\"level\": \"info\", \"check\": \"tools/check_ops.py\", \"step\": {step}}}\n"
        ));
    }
    ops_raw.push_str("CHECK_OPS_OK\n");
    assert_eq!(filter_test_runner(&ops_raw), "CHECK_OPS_OK");
}

#[test]
fn is_important_line_ignores_benign_zero_counts() {
    assert!(!is_important_line("Build succeeded: 0 errors, 0 warnings."));
    assert!(is_important_line("Found 10 errors in build output."));
    assert!(is_important_line("worker #0 error: connection refused"));
}

#[test]
fn classify_python_test_runner_uses_basename_not_substrings() {
    let v = |args: &[&str]| args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    for generic in [
        &["python", "checkout_helper.py"][..],
        &["python3", "workbench.py"][..],
        &["python", "tests/helper.py"][..],
        &["python", "src/test_utils/build_data.py"][..],
        &["python", "scripts/migrate.py", "--env", "test"][..],
        &["python", "-c", "print('test check')"][..],
        &["uv", "sync"][..],
    ] {
        assert_eq!(
            classify_command(&v(generic)),
            CommandFamily::Generic,
            "expected Generic for {generic:?}"
        );
    }

    for runner in [
        &["python", "-m", "pytest", "-q"][..],
        &["python3", "-m", "unittest", "discover"][..],
        &["python", "tests/test_reconciler.py"][..],
        &["python", "foo_test.py"][..],
        &["python", "tools/check_types.py"][..],
        &["python", "tools/run_noisy_tests.py"][..],
        &["python", "scripts/verify_release.py"][..],
        &["uv", "run", "pytest", "-q"][..],
        &["py", "-3.12", "tools/check_ops.py"][..],
    ] {
        assert_eq!(
            classify_command(&v(runner)),
            CommandFamily::TestRunner,
            "expected TestRunner for {runner:?}"
        );
    }

    for linter in [
        &["python", "-m", "ruff", "check", "."][..],
        &["uv", "run", "mypy", "src"][..],
    ] {
        assert_eq!(
            classify_command(&v(linter)),
            CommandFamily::Linter,
            "expected Linter for {linter:?}"
        );
    }
}

#[test]
fn filter_test_runner_preserves_failure_diagnostics_on_nonzero_exit() {
    let mut raw_custom = String::new();
    for i in 0..80 {
        raw_custom.push_str(&format!("{{\"level\":\"info\",\"step\":{i}}}\n"));
    }
    for step in 1..=12 {
        raw_custom.push_str(&format!(
            "mismatch at step {step} expected alpha got beta\n"
        ));
    }
    let out_custom = filter_output_for_exit(CommandFamily::TestRunner, None, &raw_custom, 1);
    assert_ne!(out_custom, "tests: ok");
    assert!(
        out_custom.contains("mismatch at step 1"),
        "lost first diagnostic on exit 1: {out_custom}"
    );
    assert!(
        out_custom.contains("mismatch at step 12"),
        "lost tail diagnostic on exit 1: {out_custom}"
    );

    let mut raw_only_json = String::new();
    for i in 0..80 {
        raw_only_json.push_str(&format!("{{\"level\":\"info\",\"step\":{i}}}\n"));
    }
    let out_json = filter_output_for_exit(CommandFamily::TestRunner, None, &raw_only_json, 1);
    assert_ne!(out_json, "tests: ok");
    assert!(out_json.contains("\"step\":"), "{out_json}");

    let raw_passing_crash = "test_alpha (suite.TestCore) ... ok\n".repeat(20);
    assert!(raw_passing_crash.len() > TEST_RUNNER_PASSTHROUGH_BYTES);
    let out_pass_crash =
        filter_output_for_exit(CommandFamily::TestRunner, None, &raw_passing_crash, 1);
    assert_ne!(out_pass_crash, "tests: ok");
    assert!(out_pass_crash.contains("test_alpha"), "{out_pass_crash}");

    let mut raw_ok_check = String::new();
    for step in 0..130 {
        raw_ok_check.push_str(&format!(
            "{{\"level\": \"info\", \"check\": \"tools/check_ops.py\", \"step\": {step}}}\n"
        ));
    }
    raw_ok_check.push_str("CHECK_OPS_OK\n");
    assert_eq!(
        filter_output_for_exit(CommandFamily::TestRunner, None, &raw_ok_check, 0),
        "CHECK_OPS_OK"
    );
}

#[test]
fn filter_test_runner_reports_grouped_passing_suites_even_when_tracebacks_exceed_cap() {
    let mut raw = String::new();
    for i in 0..4 {
        raw.push_str(&format!(
            "test_codec_{i} (test_codec.TestCodec.test_codec_{i}) ... ok\n"
        ));
    }
    for i in 0..4 {
        raw.push_str(&format!(
            "test_exp_{i} (test_exporter.TestExporter.test_exp_{i}) ... ok\n"
        ));
    }
    for i in 0..2 {
        raw.push_str(&format!(
            "test_norm_{i} (test_normalizer.TestNormalizer.test_norm_{i}) ... ok\n"
        ));
    }
    for f in 0..20 {
        raw.push_str(&format!(
            "ERROR: test_preexisting_{f} (test_normalizer.TestNormalizer.test_preexisting_{f})\n\
                 ----------------------------------------------------------------------\n\
                 Traceback (most recent call last):\n"
        ));
        for stack in 0..8 {
            raw.push_str(&format!(
                "  File \"tests/test_normalizer.py\", line {}, in frame_{stack}\n    {}\n",
                10 + stack,
                "x".repeat(90)
            ));
        }
        raw.push_str("AssertionError: pre-existing failure\n\n");
    }
    raw.push_str("Ran 13 tests in 0.002s\nFAILED (failures=3)\n");

    let out = filter_output_for_exit(CommandFamily::TestRunner, None, &raw, 1);
    assert!(
        out.contains("[... middle truncated ...]"),
        "expected truncation above 2400B: {out}"
    );
    assert!(
        out.contains("passed (10): test_codec (4), test_exporter (4), test_normalizer (2)"),
        "missing grouped passing summary in tail: {out}"
    );

    assert_eq!(
        extract_passing_suite("tests/test_exporter.py::TestCls::test_ok PASSED [ 25%]"),
        Some("tests/test_exporter.py".into())
    );
    assert_eq!(
        extract_passing_suite("PASS src/foo.test.ts (1.2 s)"),
        Some("src/foo.test.ts".into())
    );
    assert_eq!(
        extract_passing_suite("test mod::sub::case ... ok"),
        Some("mod::sub".into())
    );
    assert_eq!(extract_passing_suite("ok  \tpkg/foo\t0.01s"), None);

    // Ensure `filter_test_runner_with_exit` recognizes `test mod::sub::case ... ok` end-to-end.
    let wrapper_raw = format!(
        "test alpha::one ... ok\n\
             test alpha::two ... ok\n\
             ERROR: broken_step\n\
             {}\n\
             AssertionError: failed\n",
        "x".repeat(200)
    );
    let wrapper_out = filter_output_for_exit(CommandFamily::TestRunner, None, &wrapper_raw, 1);
    assert!(
        wrapper_out.contains("passed (2): alpha (2)"),
        "missing `test mod::...` summary in TestRunner output: {wrapper_out}"
    );
}

#[test]
fn python_src_import_hint_validates_modules_paths_and_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/ledgerflow")).unwrap();
    std::fs::write(root.join("src/ledgerflow/__init__.py"), "").unwrap();
    std::fs::write(root.join("src/solo_mod.py"), "VALUE = 1\n").unwrap();

    let err = "Traceback:\nModuleNotFoundError: No module named 'ledgerflow.core'\n";
    let hint = python_src_import_hint_with(root, 1, err, None).unwrap();
    assert_eq!(
        hint,
        "footnote hint: 'ledgerflow' lives under src/ — rerun with PYTHONPATH=src"
    );
    assert_eq!(
        format_output_with_hint(err, Some(&hint)),
        format!("{}\n{hint}\n", err.trim_end_matches('\n'))
    );

    let single_err = "ModuleNotFoundError: No module named 'solo_mod'\n";
    assert!(python_src_import_hint_with(root, 1, single_err, None).is_some());

    // Zero exit, already-set PYTHONPATH, missing file, or traversal/unclean module names stay quiet.
    assert_eq!(python_src_import_hint_with(root, 0, err, None), None);
    assert_eq!(
        python_src_import_hint_with(root, 1, err, Some(std::ffi::OsStr::new("src"))),
        None
    );
    assert_eq!(
        python_src_import_hint_with(
            root,
            1,
            "ModuleNotFoundError: No module named '../evil'",
            None
        ),
        None
    );
    assert_eq!(
        python_src_import_hint_with(
            root,
            1,
            "ModuleNotFoundError: No module named 'missing_pkg'",
            None
        ),
        None
    );

    // Symlink/junction under src/ is refused by no_links.
    let link_root = root.join("linked");
    let target = root.join("outside");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("sneaky.py"), "").unwrap();
    std::fs::create_dir_all(&link_root).unwrap();
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(&target, link_root.join("src")).is_ok();
    #[cfg(windows)]
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link_root.join("src"))
        .arg(&target)
        .status()
        .is_ok_and(|s| s.success());
    if made {
        assert_eq!(
            python_src_import_hint_with(
                &link_root,
                1,
                "ModuleNotFoundError: No module named 'sneaky'",
                None
            ),
            None
        );
    }
}
