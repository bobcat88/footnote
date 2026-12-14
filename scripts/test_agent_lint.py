#!/usr/bin/env python3
"""Unit tests for the agent-directing lint rules (#327): passing and failing fixtures for each rule."""

from __future__ import annotations

import io
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import agent_lint
import check_crate_layering as layering
import check_network_boundary as network
import lint_python_rules as pyrules
import lint_rust_rules as rustrules
from agent_lint import Finding

SCRIPTS = Path(__file__).resolve().parent


def rules_of(findings: list[Finding]) -> list[tuple[str, int]]:
    return [(f.rule, f.line) for f in findings]


def package(name: str, deps: list[tuple[str, str | None]] | None = None, manifest: str | None = None) -> dict:
    root = str(agent_lint.ROOT).replace("\\", "/")
    return {
        "name": name,
        "manifest_path": manifest or f"{root}/crates/{name}/Cargo.toml",
        "dependencies": [{"name": d, "kind": kind} for d, kind in (deps or [])],
    }


class TestRatchet(unittest.TestCase):
    def finding(self, path: str, line: int) -> Finding:
        return Finding("demo", path, line, "demo finding")

    def test_new_file_and_growth_fail_and_list_every_site(self) -> None:
        findings = [self.finding("a.rs", 1), self.finding("a.rs", 9), self.finding("b.rs", 3)]
        errors, stale = agent_lint.ratchet("demo", findings, {"demo": {"a.rs": 1}})
        self.assertEqual(stale, [])
        self.assertEqual(
            errors,
            [
                "a.rs:1: demo: demo finding (baseline 1, now 2)",
                "a.rs:9: demo: demo finding (baseline 1, now 2)",
                "b.rs:3: demo: demo finding",
            ],
        )

    def test_equal_count_passes_and_lower_count_is_stale(self) -> None:
        findings = [self.finding("a.rs", 1)]
        self.assertEqual(agent_lint.ratchet("demo", findings, {"demo": {"a.rs": 1}}), ([], []))
        errors, stale = agent_lint.ratchet("demo", findings, {"demo": {"a.rs": 3, "gone.rs": 1}})
        self.assertEqual(errors, [])
        self.assertEqual(len(stale), 2)
        self.assertIn("lower it with --update-baseline", stale[0])

    def test_rule_without_baseline_is_an_error_at_the_first_finding(self) -> None:
        errors, _ = agent_lint.ratchet("demo", [self.finding("a.rs", 1)], {})
        self.assertEqual(len(errors), 1)

    def test_update_lowers_but_never_raises(self) -> None:
        findings = [self.finding("a.rs", 1), self.finding("a.rs", 2), self.finding("c.rs", 1)]
        updated = agent_lint.apply_update(["demo"], findings, {"demo": {"a.rs": 5, "b.rs": 2}})
        self.assertEqual(updated["demo"], {"a.rs": 2, "c.rs": 1})
        raised = agent_lint.apply_update(["demo"], findings, {"demo": {"a.rs": 1}})
        self.assertEqual(raised["demo"]["a.rs"], 1)

    def test_baseline_round_trip_is_sorted_and_documented(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "baseline.json"
            agent_lint.save_baseline({"z": {"b": 1, "a": 2}, "a": {}}, path)
            raw = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(list(raw), ["_doc", "a", "z"])
            self.assertEqual(agent_lint.load_baseline(path), {"a": {}, "z": {"a": 2, "b": 1}})
            self.assertEqual(agent_lint.load_baseline(Path(tmp) / "missing.json"), {})

    def test_finish_prints_one_line_on_pass_and_instruction_on_failure(self) -> None:
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(agent_lint.finish("demo", "ok (3 files)", [], "do X"), 0)
        self.assertEqual(out.getvalue(), "demo: ok (3 files)\n")
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(agent_lint.finish("demo", "ok", ["a.rs:4: demo: bad"], "do X"), 1)
        self.assertEqual(out.getvalue().splitlines(), ["a.rs:4: demo: bad", "demo: do X"])


class TestRustRules(unittest.TestCase):
    def scan(self, source: str, path: str = "src/demo.rs") -> list[tuple[str, int]]:
        return rules_of(rustrules.scan_source(path, source))

    def test_let_underscore_on_a_write_fails(self) -> None:
        src = "fn f(mut out: File) {\n    let _ = out.write_all(b\"x\");\n    let _ = std::fs::write(p, b);\n    let _ = writeln!(out, \"x\");\n}\n"
        self.assertEqual(
            self.scan(src),
            [("let-underscore-write", 2), ("let-underscore-write", 3), ("let-underscore-write", 4)],
        )

    def test_let_underscore_that_is_not_a_write_or_is_handled_passes(self) -> None:
        src = (
            "fn f() -> Result<()> {\n"
            "    let _ = tx.send(1);\n"
            "    let _guard = out.write_all(b\"x\");\n"
            "    out.write_all(b\"x\")?;\n"
            "    // let _ = out.write_all(b\"in a comment\");\n"
            "    let s = \"let _ = out.write_all(b)\";\n"
            "    Ok(())\n}\n"
        )
        self.assertEqual(self.scan(src), [])

    def test_let_underscore_in_tests_or_suppressed_passes(self) -> None:
        in_mod = "#[cfg(test)]\nmod tests {\n    fn t() { let _ = f.flush(); }\n}\n"
        self.assertEqual(self.scan(in_mod), [])
        self.assertEqual(self.scan("fn t() { let _ = f.flush(); }\n", "tests/cli.rs"), [])
        self.assertEqual(self.scan("fn t() { let _ = f.flush(); }\n", "src/hook/tests.rs"), [])
        ok = "// lint-ignore: let-underscore-write - stderr may be closed\nlet _ = writeln!(err, \"x\");\n"
        self.assertEqual(self.scan(ok), [])

    def test_unsafe_without_safety_comment_fails(self) -> None:
        src = "fn f() {\n    let x = unsafe { read(p) };\n    unsafe {\n        write(p);\n    }\n}\nunsafe impl Send for T {}\n"
        self.assertEqual(
            self.scan(src), [("undocumented-unsafe", 2), ("undocumented-unsafe", 3), ("undocumented-unsafe", 7)]
        )

    def test_unsafe_with_safety_comment_passes(self) -> None:
        src = (
            "fn f() {\n"
            "    // SAFETY: p is valid for reads, checked above.\n"
            "    let x = unsafe { read(p) };\n"
            "    let y = unsafe { read(p) }; // SAFETY: same pointer\n"
            "    // SAFETY: handle owned by us\n"
            "    let z =\n"
            "        unsafe { read(p) };\n"
            "    unsafe {\n        // SAFETY: bounds checked\n        write(p);\n    }\n"
            "}\n"
            "// SAFETY: T has no interior pointers.\n"
            "unsafe impl Send for T {}\n"
            "/// An `unsafe { }` in a doc comment is not code.\n"
            "fn g() { let s = \"unsafe { x }\"; }\n"
        )
        self.assertEqual(self.scan(src), [])

    def test_unsafe_is_checked_even_in_test_files(self) -> None:
        self.assertEqual(self.scan("fn t() { unsafe { x() } }\n", "crates/memory/src/test_alloc.rs"), [("undocumented-unsafe", 1)])

    def test_parser_indexing_and_arithmetic_fail_in_a_parser_module(self) -> None:
        src = "fn parse(buf: &[u8]) -> usize {\n    let a = buf[0];\n    let b = &buf[1..4];\n    let n = len + 4;\n    n * 2\n}\n"
        found = rules_of(rustrules.scan_source("crates/library/src/pdf.rs", src))
        self.assertEqual(
            found,
            [("parser-indexing", 2), ("parser-indexing", 3), ("parser-arithmetic", 4), ("parser-arithmetic", 5)],
        )

    def test_parser_checked_code_passes(self) -> None:
        src = (
            "fn parse(buf: &[u8]) -> Option<usize> {\n"
            "    let a = *buf.first()?;\n"
            "    let b = buf.get(1..4)?;\n"
            "    let n = len.checked_add(4)?;\n"
            "    let v: Vec<[u8; 4]> = vec![[0; 4]];\n"
            "    let half = n / 2;\n"
            "    let neg = -1;\n"
            "    let r = &*ptr;\n"
            "    let t: Box<dyn Fn() + Send + 'static> = f;\n"
            "    let c = 3 * 4;\n"
            "    s += \"text\";\n"
            "    n.checked_mul(a as usize)\n"
            "}\n"
            "#[cfg(test)]\nmod tests {\n    fn t() { let a = b[0] + 1; }\n}\n"
        )
        self.assertEqual(rules_of(rustrules.scan_source("crates/library/src/office.rs", src)), [])

    def test_parser_rules_do_not_apply_to_other_modules(self) -> None:
        self.assertEqual(self.scan("fn f(b: &[u8]) -> u8 { b[0] + 1 }\n", "src/other.rs"), [])

    def test_parser_suppression_comment(self) -> None:
        src = "fn f(b: &[u8]) -> u8 {\n    // lint-ignore: parser-indexing - length checked on the line above\n    b[0]\n}\n"
        self.assertEqual(rules_of(rustrules.scan_source("crates/code/src/scip.rs", src)), [])

    def test_mask_keeps_offsets_and_blanks_strings_and_comments(self) -> None:
        src = 'let a = "x // y"; // c\nlet b = r#"q"#; /* m\nn */ let c = \'x\';\n'
        masked = rustrules.mask(src)
        self.assertEqual(len(masked), len(src))
        self.assertEqual(masked.count("\n"), src.count("\n"))
        self.assertNotIn("//", masked)
        self.assertNotIn("m\nn", masked)

    def test_every_rule_has_an_instruction_naming_the_doc(self) -> None:
        for rule in rustrules.RULES:
            self.assertIn("docs/RUST-RULES.md#", rustrules.INSTRUCTIONS[rule])


class TestPythonRules(unittest.TestCase):
    def scan(self, source: str) -> list[tuple[str, int]]:
        return rules_of(pyrules.scan_source("scripts/x.py", source))

    def test_blind_except_fails(self) -> None:
        src = "try:\n    f()\nexcept:\n    pass\ntry:\n    f()\nexcept Exception:\n    pass\ntry:\n    f()\nexcept (OSError, BaseException):\n    log()\n"
        self.assertEqual(
            self.scan(src), [("py-blind-except", 3), ("py-blind-except", 7), ("py-blind-except", 11)]
        )

    def test_specific_or_reraising_except_passes(self) -> None:
        src = (
            "try:\n    f()\nexcept (OSError, ValueError) as err:\n    log(err)\n"
            "try:\n    f()\nexcept Exception:\n    cleanup()\n    raise\n"
            "try:\n    f()\nexcept Exception as err:  # lint-ignore: py-blind-except - top-level report\n    print(err)\n"
        )
        self.assertEqual(self.scan(src), [])

    def test_shell_true_and_os_system_fail(self) -> None:
        src = "import os, subprocess\nsubprocess.run('ls', shell=True)\nos.system('ls')\nos.popen('ls')\nsubprocess.run(['ls'], shell=False)\n"
        self.assertEqual(self.scan(src), [("py-shell-true", 2), ("py-shell-true", 3), ("py-shell-true", 4)])

    def test_argument_lists_pass(self) -> None:
        self.assertEqual(self.scan("import subprocess\nsubprocess.run(['ls'], check=True, timeout=5)\n"), [])

    def test_network_call_without_timeout_fails(self) -> None:
        src = (
            "import urllib.request, http.client, requests\n"
            "urllib.request.urlopen(url)\n"
            "urllib.request.urlretrieve(url, p)\n"
            "http.client.HTTPSConnection(host)\n"
            "requests.get(url)\n"
        )
        self.assertEqual(
            self.scan(src),
            [("py-network-timeout", 2), ("py-network-timeout", 3), ("py-network-timeout", 4), ("py-network-timeout", 5)],
        )

    def test_network_call_with_timeout_passes(self) -> None:
        src = (
            "import urllib.request, http.client, requests\n"
            "urllib.request.urlopen(url, timeout=10)\n"
            "urllib.request.urlopen(url, None, 10)\n"
            "http.client.HTTPSConnection(host, timeout=10)\n"
            "requests.get(url, timeout=10)\n"
            "urllib.request.urlopen(url, **opts)\n"
        )
        self.assertEqual(self.scan(src), [])

    def test_syntax_error_is_left_to_the_ast_check(self) -> None:
        self.assertEqual(self.scan("def (:\n"), [])

    def test_every_rule_has_an_instruction_naming_the_doc(self) -> None:
        for rule in pyrules.RULES:
            self.assertIn("docs/RUST-RULES.md#", pyrules.INSTRUCTIONS[rule])


class TestNetworkBoundary(unittest.TestCase):
    def test_allowlisted_crates_may_use_the_network(self) -> None:
        meta = {"packages": [package("footnote-library", [("ureq", None)]), package("footnote", [("ureq", None)])]}
        self.assertEqual(network.find_violations(meta), [])

    def test_other_crates_with_a_network_crate_fail_in_any_dependency_kind(self) -> None:
        meta = {
            "packages": [
                package("footnote-memory", [("reqwest", None), ("serde", None)]),
                package("footnote-search", [("hyper", "dev")]),
                package("footnote-core", [("serde", None)]),
            ]
        }
        found = network.find_violations(meta)
        self.assertEqual(len(found), 2)
        self.assertIn("crates/footnote-memory/Cargo.toml:1: network-boundary: footnote-memory depends on reqwest (normal)", found[0])
        self.assertIn("footnote-search depends on hyper (dev)", found[1])

    def test_instruction_names_the_boundary_and_the_docs(self) -> None:
        self.assertIn("local-first", network.INSTRUCTION)
        self.assertIn("docs/RUST-RULES.md#network-boundary", network.INSTRUCTION)

    def test_the_real_workspace_passes(self) -> None:
        if shutil.which("cargo") is None:
            self.skipTest("cargo not on PATH")
        proc = subprocess.run(
            [sys.executable, str(SCRIPTS / "check_network_boundary.py")], capture_output=True, text=True, timeout=60
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(len(proc.stdout.strip().splitlines()), 1)


class TestCrateLayering(unittest.TestCase):
    LAYERS = {"core": 1, "search": 2, "library": 3, "memory": 3, "footnote": 4}

    def meta(self, *packages: dict) -> dict:
        return {"packages": list(packages)}

    def test_downward_dependencies_pass(self) -> None:
        meta = self.meta(
            package("core"),
            package("search", [("core", None)]),
            package("library", [("core", None), ("search", None)]),
            package("footnote", [("library", None), ("memory", None), ("serde", None)]),
            package("memory", [("search", None)]),
        )
        self.assertEqual(layering.find_violations(meta, self.LAYERS), [])

    def test_upward_sideways_and_unknown_crates_fail(self) -> None:
        meta = self.meta(
            package("core", [("search", None)]),
            package("library", [("memory", None)]),
            package("memory", [("footnote", "dev")]),
            package("search", [("core", None)]),
            package("footnote"),
            package("mystery"),
        )
        found = layering.find_violations(meta, self.LAYERS)
        self.assertEqual(len(found), 4)
        self.assertTrue(any("core (layer 1) depends on search (layer 2" in f for f in found))
        self.assertTrue(any("library (layer 3) depends on memory (layer 3" in f for f in found))
        self.assertTrue(any("memory (layer 3) depends on footnote (layer 4, dev)" in f for f in found))
        self.assertTrue(any("mystery has no layer" in f for f in found))

    def test_the_documented_layers_cover_the_architecture_table(self) -> None:
        docs = (agent_lint.ROOT / "docs" / "ARCHITECTURE.md").read_text(encoding="utf-8")
        for crate in ("footnote-core", "footnote-search", "footnote-library", "footnote-memory"):
            self.assertIn(crate, docs)
            self.assertIn(crate, layering.LAYERS)
        self.assertLess(layering.LAYERS["footnote-core"], layering.LAYERS["footnote-search"])
        self.assertLess(layering.LAYERS["footnote-search"], layering.LAYERS["footnote-library"])
        self.assertEqual(layering.LAYERS["footnote-library"], layering.LAYERS["footnote-memory"])

    def test_the_real_workspace_passes(self) -> None:
        if shutil.which("cargo") is None:
            self.skipTest("cargo not on PATH")
        proc = subprocess.run(
            [sys.executable, str(SCRIPTS / "check_crate_layering.py")], capture_output=True, text=True, timeout=60
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertEqual(len(proc.stdout.strip().splitlines()), 1)


class TestRepoBaselines(unittest.TestCase):
    """The checked-in baseline matches the tree: a stale or exceeded count fails here and in check.sh."""

    def test_rust_rules_pass_against_the_baseline(self) -> None:
        findings, _ = rustrules.scan_repo()
        baseline = agent_lint.load_baseline()
        for rule in rustrules.RULES:
            errors, stale = agent_lint.ratchet(rule, findings, baseline)
            self.assertEqual((errors, stale), ([], []), rule)

    def test_python_rules_pass_against_the_baseline(self) -> None:
        findings, _ = pyrules.scan_repo()
        baseline = agent_lint.load_baseline()
        for rule in pyrules.RULES:
            errors, stale = agent_lint.ratchet(rule, findings, baseline)
            self.assertEqual((errors, stale), ([], []), rule)


if __name__ == "__main__":
    unittest.main()
