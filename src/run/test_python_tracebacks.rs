use super::*;

/// `python -m unittest discover -s tests -v` with 3 failures, shaped like the LEAN-38 H2 run (#610).
fn unittest_three_failures() -> String {
    let mut raw = String::from(
        "Discovering tests under tests/ with python -m unittest discover 
",
    );
    for i in 0..21 {
        raw.push_str(&format!(
            "test_case_{i} (tests.test_limit_guard.TestLimitGuard.test_case_{i}) ... ok\n"
        ));
    }
    raw.push_str(
            "test_cross_file_limit (tests.test_limit_guard.TestLimitGuard.test_cross_file_limit) ... FAIL\n\
             test_missing_key (tests.test_limit_guard.TestLimitGuard.test_missing_key) ... ERROR\n\
             test_prose_fix (tests.test_prose.TestProse.test_prose_fix) ... FAIL\n\
             \n\
             ======================================================================\n\
             ERROR: test_missing_key (tests.test_limit_guard.TestLimitGuard.test_missing_key)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
             \x20\x20File \"C:\\work\\proj\\tests\\test_limit_guard.py\", line 58, in test_missing_key\n\
             \x20\x20\x20\x20result = guard.check_all(self.payload, limits=self.limits)\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n\
             \x20\x20File \"C:\\work\\proj\\app\\guard.py\", line 112, in check_all\n\
             \x20\x20\x20\x20return [self._check_one(item, limits) for item in payload[\"items\"]]\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20~~~~~~~^^^^^^^^^\n\
             \x20\x20File \"C:\\work\\proj\\app\\guard.py\", line 112, in <listcomp>\n\
             \x20\x20\x20\x20return [self._check_one(item, limits) for item in payload[\"items\"]]\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\n\
             \x20\x20File \"C:\\work\\proj\\app\\guard.py\", line 87, in _check_one\n\
             \x20\x20\x20\x20limit = limits[item.kind][item.scope]\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20~~~~~~~~~~~~~~~~^^^^^^^^^^^^^\n\
             KeyError: 'workspace'\n\
             \n\
             ======================================================================\n\
             FAIL: test_cross_file_limit (tests.test_limit_guard.TestLimitGuard.test_cross_file_limit)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
             \x20\x20File \"C:\\work\\proj\\tests\\test_limit_guard.py\", line 41, in test_cross_file_limit\n\
             \x20\x20\x20\x20self.assertEqual(guard.remaining(\"a.py\", \"b.py\"), 3)\n\
             AssertionError: 5 != 3\n\
             \n\
             ======================================================================\n\
             FAIL: test_prose_fix (tests.test_prose.TestProse.test_prose_fix)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
             \x20\x20File \"C:\\work\\proj\\tests\\test_prose.py\", line 23, in test_prose_fix\n\
             \x20\x20\x20\x20self.assertIn(\"durable\", render_summary(self.notes))\n\
             AssertionError: 'durable' not found in 'Notes: 4 items kept, 0 pinned'\n\
             \n\
             ----------------------------------------------------------------------\n\
             Ran 24 tests in 0.031s\n\
             \n\
             FAILED (failures=2, errors=1)\n",
        );
    raw
}

#[test]
fn unittest_three_failures_shrink_by_70_percent_and_keep_every_name_and_message() {
    let raw = unittest_three_failures();
    assert_eq!(raw.len(), 3855, "fixture must match the LEAN-38 size");
    let out = filter_output_for_exit(CommandFamily::TestRunner, None, &raw, 1);
    assert!(
        out.len() * 100 <= raw.len() * 30,
        "expected >=70% reduction, got {} -> {}B:\n{out}",
        raw.len(),
        out.len()
    );
    for must in [
        "ERROR: test_missing_key (tests.test_limit_guard.TestLimitGuard.test_missing_key)",
        "FAIL: test_cross_file_limit (tests.test_limit_guard.TestLimitGuard.test_cross_file_limit)",
        "FAIL: test_prose_fix (tests.test_prose.TestProse.test_prose_fix)",
        "KeyError: 'workspace'",
        "AssertionError: 5 != 3",
        "AssertionError: 'durable' not found in 'Notes: 4 items kept, 0 pinned'",
        "guard.py:87 in _check_one",
        "test_limit_guard.py:41",
        "test_prose.py:23",
        "Ran 24 tests in 0.031s",
        "FAILED (failures=2, errors=1)",
    ] {
        assert!(out.contains(must), "missing {must:?}:\n{out}");
    }
    for gone in [
        "=====",
        "-----",
        "Traceback (most recent call last)",
        "^^^^",
    ] {
        assert!(!out.contains(gone), "kept {gone:?}:\n{out}");
    }
}

#[test]
fn unittest_keeps_project_frame_and_library_frame_but_not_the_rest() {
    let raw = "======================================================================\n\
             ERROR: test_a (tests.test_a.A.test_a)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n\
             \x20\x20File \"/srv/app/tests/test_a.py\", line 9, in test_a\n\
             \x20\x20\x20\x20run()\n\
             \x20\x20File \"/srv/app/app/core.py\", line 4, in run\n\
             \x20\x20\x20\x20fetch()\n\
             \x20\x20File \"/usr/lib/python3.12/site-packages/requests/api.py\", line 59, in get\n\
             \x20\x20\x20\x20raise Boom\n\
             ValueError: bad url\n\
             \n\
             ----------------------------------------------------------------------\n\
             Ran 1 test in 0.001s\n";
    let out = compact_python_failures(raw);
    assert_eq!(
        out,
        "ERROR: test_a (tests.test_a.A.test_a)\n  /srv/app/app/core.py:4 in run\n  \
             /usr/lib/python3.12/site-packages/requests/api.py:59 in get\nValueError: bad url\n\
             Ran 1 test in 0.001s"
    );
}

#[test]
fn unittest_chained_or_traceback_less_blocks_stay_verbatim() {
    let chained = "ERROR: test_a (t.A.test_a)\n\
             ----------------------------------------------------------------------\n\
             Traceback (most recent call last):\n  File \"a.py\", line 1, in f\n    x\nKeyError: 'k'\n\n\
             During handling of the above exception, another exception occurred:\n\n\
             Traceback (most recent call last):\n  File \"a.py\", line 3, in f\n    y\nValueError: v\n\n\
             ----------------------------------------------------------------------\nRan 1 test in 0.1s\n";
    assert_eq!(compact_python_failures(chained), chained);
    let bare = "FAIL: test_b (t.A.test_b)\n\
             ----------------------------------------------------------------------\n\
             AssertionError: odd shape\n\n\
             ----------------------------------------------------------------------\nRan 1 test in 0.1s\n";
    assert_eq!(compact_python_failures(bare), bare);
}

#[test]
fn pytest_tracebacks_shrink_to_id_location_and_e_lines() {
    let mut raw = String::from(
        "============================= test session starts =============================\n\
             platform linux -- Python 3.12.1, pytest-8.0.0\ncollected 3 items\n\n\
             tests/test_a.py .F.                                                      [100%]\n\n\
             =================================== FAILURES ===================================\n\
             ______________________________ test_total_mismatch _____________________________\n\n\
             \x20\x20\x20\x20def test_total_mismatch():\n\
             \x20\x20\x20\x20\x20\x20\x20\x20order = make_order(items=3)\n\
             >       assert order.total() == 30\n\
             E       assert 25 == 30\n\
             E        +  where 25 = <bound method Order.total of <Order 3>>()\n\
             E        +    where <bound method Order.total of <Order 3>> = <Order 3>.total\n\n\
             tests/test_a.py:14: AssertionError\n\
             ----------------------------- Captured stdout call -----------------------------\n",
    );
    for i in 0..12 {
        raw.push_str(&format!("debug line {i} with some captured output text\n"));
    }
    raw.push_str(
        "_______________________________ test_lookup_error ______________________________\n\n\
             >       return cache[key]\n\
             E       KeyError: 'missing'\n\n\
             src/cache.py:31: KeyError\n\
             =========================== short test summary info ============================\n\
             FAILED tests/test_a.py::test_total_mismatch - assert 25 == 30\n\
             FAILED tests/test_a.py::test_lookup_error - KeyError: 'missing'\n\
             ========================= 2 failed, 1 passed in 0.12s ==========================\n",
    );
    let out = filter_output_for_exit(CommandFamily::TestRunner, None, &raw, 1);
    for must in [
        "test_total_mismatch",
        "tests/test_a.py:14: AssertionError",
        "E       assert 25 == 30",
        "test_lookup_error",
        "src/cache.py:31: KeyError",
        "E       KeyError: 'missing'",
        "FAILED tests/test_a.py::test_lookup_error - KeyError: 'missing'",
        "2 failed, 1 passed in 0.12s",
    ] {
        assert!(out.contains(must), "missing {must:?}:\n{out}");
    }
    for gone in ["debug line 3", "make_order", "Captured stdout"] {
        assert!(!out.contains(gone), "kept {gone:?}:\n{out}");
    }
    assert!(
        out.len() * 100 <= raw.len() * 50,
        "{} -> {}",
        raw.len(),
        out.len()
    );
}

/// Other runners reach the filter untouched by the Python pass: it must not change their text at all.
#[test]
fn non_python_runners_are_not_compacted() {
    let cargo = "running 2 tests\ntest a ... ok\ntest b ... FAILED\n\nfailures:\n\n---- b stdout ----\n\
             thread 'b' panicked at src/lib.rs:9:5:\nassertion `left == right` failed\n  left: 1\n right: 2\n\n\
             failures:\n    b\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored;\n";
    let jest = "FAIL src/grid.test.js\n  ● groups by language\n\n    expect(received).toBe(expected)\n\n\
             Expected: 2\nReceived: 1\n\n      at Object.<anonymous> (src/grid.test.js:12:20)\n\n\
             Tests:       1 failed, 1 passed, 2 total\n";
    let node = "✖ src\\grid.test.js (41.6ms)\n✔ groups by language (4.8ms)\nℹ tests 2\nℹ pass 1\nℹ fail 1\n";
    for raw in [cargo, jest, node] {
        assert!(
            matches!(compact_python_failures(raw), Cow::Borrowed(_)),
            "{raw}"
        );
    }
    let out = filter_test_runner(jest);
    assert!(
        out.contains("FAIL src/grid.test.js") && out.contains("Tests:       1 failed"),
        "{out}"
    );
}

#[test]
fn small_python_failure_output_passes_through_unchanged() {
    let raw = "FAIL: test_a (t.A.test_a)\nTraceback (most recent call last):\n  File \"a.py\", line 1, in f\nAssertionError\n";
    assert!(raw.len() <= TEST_RUNNER_PASSTHROUGH_BYTES);
    assert_eq!(filter_test_runner(raw), raw);
}
