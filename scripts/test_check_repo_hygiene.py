#!/usr/bin/env python3
"""Unit tests for scripts/check_repo_hygiene.py."""

from __future__ import annotations

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_repo_hygiene as hygiene


CLEAN_SAMPLE = [
    "BENCHMARKS.md",
    "Cargo.toml",
    "README.md",
    ".cargo/config.toml",
    ".githooks/pre-push",
    ".gitlab/issue_templates/Bug.md",
    "apps/launcher/package.json",
    "bench/README.md",
    "bench/run.py",
    "crates/core/src/lib.rs",
    "docs/ARCHITECTURE.md",
    "docs/security/AUDIT-2026-11-18.md",
    "installer/README.md",
    "rules/lean/LEAN-B.md",
    "scripts/check_repo_hygiene.py",
    "site/build.mjs",
    "skills/footnote/SKILL.md",
    "src/main.rs",
    "tests/cli.rs",
    "tests/fixtures/sample.jsonl",
    "tools/extract.py",
]


class TestCheckRepoHygiene(unittest.TestCase):
    def test_clean_repo_passes_strict(self) -> None:
        report = hygiene.analyze_files(CLEAN_SAMPLE, bench_budget=15)
        self.assertFalse(report.has_violations)
        self.assertEqual(report.target_cleanup_delta, 0)
        self.assertEqual(report.bench_count, 2)
        self.assertEqual(report.bench_over_budget, 0)
        self.assertEqual(report.dir_counts["<root>"], 3)

    def test_disallowed_top_level_directory_flagged(self) -> None:
        files = CLEAN_SAMPLE + ["scratch/notes.txt", "artifacts/out.bin"]
        report = hygiene.analyze_files(files, bench_budget=15)
        self.assertTrue(report.has_violations)
        self.assertEqual(
            report.disallowed_top_level,
            ["artifacts/out.bin", "scratch/notes.txt"],
        )
        self.assertEqual(report.target_cleanup_delta, 2)

    def test_bench_budget_enforced_and_configurable(self) -> None:
        bench_files = [f"bench/file_{i:02d}.py" for i in range(16)]
        report_default = hygiene.analyze_files(CLEAN_SAMPLE[:3] + bench_files, bench_budget=15)
        self.assertTrue(report_default.has_violations)
        self.assertEqual(report_default.bench_count, 16)
        self.assertEqual(report_default.bench_over_budget, 1)
        self.assertEqual(report_default.target_cleanup_delta, 1)

        report_relaxed = hygiene.analyze_files(CLEAN_SAMPLE[:3] + bench_files, bench_budget=20)
        self.assertFalse(report_relaxed.has_violations)
        self.assertEqual(report_relaxed.bench_over_budget, 0)

    def test_raw_data_dated_logs_one_off_scripts_and_internal_docs_flagged(self) -> None:
        files = CLEAN_SAMPLE + [
            "bench/sweeps/run.jsonl",
            "bench/receipts/lme.rankings.json.gz",
            "bench/experiments/SIMD-DOT-I8-2026-11-25.md",
            "bench/CONCISE-MEMORY-2026-11-23.md",
            "bench/allocator_trial.py",
            "bench/claude_context_replay.py",
            "docs/research/CODE-GRAPH-STUDY.md",
            "docs/roadmap/PRIORITY-QUEUE.md",
            "docs/NOTES-2026-11-20.md",
        ]
        report = hygiene.analyze_files(files, bench_budget=15)
        self.assertTrue(report.has_violations)
        self.assertEqual(
            report.raw_data_files,
            ["bench/receipts/lme.rankings.json.gz", "bench/sweeps/run.jsonl"],
        )
        self.assertEqual(
            report.dated_experiment_logs,
            [
                "bench/CONCISE-MEMORY-2026-11-23.md",
                "bench/experiments/SIMD-DOT-I8-2026-11-25.md",
                "docs/NOTES-2026-11-20.md",
            ],
        )
        self.assertEqual(
            report.one_off_scripts,
            ["bench/allocator_trial.py", "bench/claude_context_replay.py"],
        )
        self.assertEqual(
            report.internal_docs_files,
            ["docs/research/CODE-GRAPH-STUDY.md", "docs/roadmap/PRIORITY-QUEUE.md"],
        )
        # docs/security/AUDIT-2026-11-18.md and tests/fixtures/sample.jsonl stay allowed
        self.assertNotIn("docs/security/AUDIT-2026-11-18.md", report.dated_experiment_logs)
        self.assertNotIn("tests/fixtures/sample.jsonl", report.raw_data_files)
        # 6 violating bench files + 3 violating docs files = 9
        self.assertEqual(report.target_cleanup_delta, 9)

    def test_tests_in_their_folders_pass(self) -> None:
        files = CLEAN_SAMPLE + [
            "scripts/test_check_repo_hygiene.py",
            "scripts/lint_launcher.test.mjs",
            "apps/launcher/src/format.test.js",
            "apps/launcher/src/Plugins.test.jsx",
            "crates/core/tests/audit.rs",
            "skills/foo/scripts/test_bar.py",
            "skills/foo/scripts/tests/bar.test.mjs",
            "tests/fixtures/lean-search/pytest-traceback.txt",
        ]
        self.assertEqual(hygiene.find_misplaced_tests(files), [])
        self.assertFalse(hygiene.analyze_files(files).has_violations)

    def test_misplaced_tests_are_flagged_with_the_convention(self) -> None:
        files = CLEAN_SAMPLE + [
            "scripts/sub/test_nested.py",
            "scripts/foo_test.py",
            "scripts/other.test.mjs",
            "tools/embed_test.py",
            "site/build.test.mjs",
            "apps/launcher/src/foo.spec.js",
            "apps/launcher/src/foo.test.ts",
            "apps/launcher/src-tauri/ui.test.js",
            "tests/notes.txt",
            "crates/core/tests/data.json",
        ]
        found = hygiene.find_misplaced_tests(files)
        self.assertEqual(
            [f.split(":", 1)[0] for f in found],
            [
                "apps/launcher/src-tauri/ui.test.js",
                "apps/launcher/src/foo.spec.js",
                "apps/launcher/src/foo.test.ts",
                "crates/core/tests/data.json",
                "scripts/foo_test.py",
                "scripts/other.test.mjs",
                "scripts/sub/test_nested.py",
                "site/build.test.mjs",
                "tests/notes.txt",
                "tools/embed_test.py",
            ],
        )
        self.assertIn("directly in scripts/", found[4])
        self.assertIn("scripts/lint_launcher.test.mjs", found[5])
        self.assertIn("tests/fixtures/", found[3])
        report = hygiene.analyze_files(files)
        self.assertTrue(report.has_violations)
        self.assertEqual(len(report.misplaced_tests), 10)

    def test_rust_tests_outside_src_and_tests_are_flagged_by_content(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            (tmp / "bench").mkdir()
            (tmp / "crates" / "core" / "src").mkdir(parents=True)
            (tmp / "bench" / "probe.rs").write_text("fn a() {}\n\n#[test]\nfn t() {}\n", encoding="utf-8")
            (tmp / "bench" / "plain.rs").write_text("fn a() {}\n", encoding="utf-8")
            (tmp / "crates" / "core" / "src" / "lib.rs").write_text("#[cfg(test)]\nmod t {}\n", encoding="utf-8")
            files = ["bench/probe.rs", "bench/plain.rs", "crates/core/src/lib.rs"]
            found = hygiene.find_misplaced_tests(files, root=tmp)
            self.assertEqual(len(found), 1)
            self.assertTrue(found[0].startswith("bench/probe.rs:3: Rust tests live in tests/"))
            self.assertEqual(hygiene.find_misplaced_tests(files), [])  # no root: paths only

    def test_cli_exit_codes_report_vs_strict_and_json(self) -> None:
        dirty = CLEAN_SAMPLE + ["docs/roadmap/BACKLOG.md"]

        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            (tmp / "BENCHMARKS.md").write_text("# Benchmarks\n", encoding="utf-8")
            (tmp / "docs" / "security").mkdir(parents=True)
            (tmp / "docs" / "ARCHITECTURE.md").write_text(
                "# Arch\n\nSee [Benchmarks](../BENCHMARKS.md).\n",
                encoding="utf-8",
            )
            (tmp / "docs" / "security" / "AUDIT-2026-11-18.md").write_text(
                "# Audit\n", encoding="utf-8"
            )

            with mock.patch.object(hygiene, "ROOT", tmp):
                with mock.patch.object(hygiene, "git_ls_files", return_value=dirty):
                    buf = io.StringIO()
                    with redirect_stdout(buf):
                        rc_report = hygiene.main(["--report"])
                    self.assertEqual(rc_report, 0)
                    self.assertIn("Target cleanup delta", buf.getvalue())

                    buf_strict = io.StringIO()
                    with redirect_stdout(buf_strict):
                        rc_strict = hygiene.main(["--strict"])
                    self.assertEqual(rc_strict, 1)

                    buf_json = io.StringIO()
                    with redirect_stdout(buf_json):
                        rc_json = hygiene.main(["--report", "--json"])
                    self.assertEqual(rc_json, 0)
                    payload = json.loads(buf_json.getvalue())
                    self.assertTrue(payload["has_violations"])
                    self.assertEqual(payload["violation_counts"]["internal_docs_files"], 1)

                with mock.patch.object(hygiene, "git_ls_files", return_value=CLEAN_SAMPLE):
                    buf_clean = io.StringIO()
                    with redirect_stdout(buf_clean):
                        rc_clean = hygiene.main(["--strict"])
                    self.assertEqual(rc_clean, 0)
                    self.assertIn("Status: CLEAN", buf_clean.getvalue())

    def test_valid_doc_links_and_ignored_constructs_pass(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            (tmp / "BENCHMARKS.md").write_text("# Benchmarks\n", encoding="utf-8")
            (tmp / "PRODUCT.md").write_text("# Product\n", encoding="utf-8")
            (tmp / "docs" / "adr").mkdir(parents=True)
            (tmp / "docs" / "adr" / "0001.md").write_text("# ADR 0001\n", encoding="utf-8")
            (tmp / "skills" / "demo").mkdir(parents=True)
            (tmp / "skills" / "demo" / "SKILL.md").write_text("# Demo\n", encoding="utf-8")
            (tmp / "docs" / "GUIDE.md").write_text(
                "\n".join(
                    [
                        "# Guide",
                        "",
                        "See [Benchmarks](../BENCHMARKS.md) and [Product](../PRODUCT.md#1-product-family).",
                        "Query: [Benchmarks](../BENCHMARKS.md?raw=1) and [`ADR 0001`](adr/0001.md).",
                        "Multi-code label: [`fn()` (`x`)](adr/0001.md#L1-L5).",
                        "Directories: [ADRs](adr/) and [Skills](../skills/).",
                        "External: [HTTPS](https://example.com), [HTTP](http://example.com), [Mail](mailto:test@example.com), [Anchor](#local-section).",
                        "Inline code skipped: `[fake](missing.md)` and `` `[also-fake](nope.md)` ``.",
                        "",
                        "```markdown",
                        "[fenced-backtick](does-not-exist.md)",
                        "```",
                        "",
                        "~~~markdown",
                        "[fenced-tilde](still-does-not-exist.md)",
                        "~~~",
                        "",
                    ]
                ),
                encoding="utf-8",
            )
            files = [
                "BENCHMARKS.md",
                "PRODUCT.md",
                "docs/GUIDE.md",
                "docs/adr/0001.md",
                "skills/demo/SKILL.md",
            ]

            report = hygiene.analyze_files(files, bench_budget=15, root=tmp)
            self.assertEqual(report.broken_doc_links, [])
            self.assertFalse(report.has_violations)

            with (
                mock.patch.object(hygiene, "ROOT", tmp),
                mock.patch.object(hygiene, "git_ls_files", return_value=files),
            ):
                buf = io.StringIO()
                with redirect_stdout(buf):
                    rc = hygiene.main(["--strict"])
                self.assertEqual(rc, 0)
                self.assertIn("Status: CLEAN", buf.getvalue())

    def test_broken_doc_links_in_top_level_markdown_are_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            (tmp / "README.md").write_text("See [missing](docs/NOPE.md).\n", encoding="utf-8")
            (tmp / "CHANGELOG.md").write_text("See [self](README.md).\n", encoding="utf-8")
            broken = hygiene.find_broken_doc_links(["README.md", "CHANGELOG.md"], root=tmp)
            self.assertEqual(len(broken), 1)
            self.assertTrue(broken[0].startswith("README.md:1 -> docs/NOPE.md"))

    def test_broken_doc_links_fail_strict_and_report_json(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = Path(tmpdir)
            (tmp / "BENCHMARKS.md").write_text("# Benchmarks\n", encoding="utf-8")
            (tmp / "docs").mkdir(parents=True)
            (tmp / "docs" / "UNTRACKED.md").write_text("# Untracked\n", encoding="utf-8")
            (tmp / "docs" / "GUIDE.md").write_text(
                "\n".join(
                    [
                        "# Guide",
                        "",
                        "1. [hybrid](HYBRID.md)",
                        "2. [study](research/CODE-GRAPH-STUDY.md)",
                        "3. [escape](../../outside.md)",
                        "4. [notdir](../BENCHMARKS.md/)",
                        "5. [untracked](UNTRACKED.md)",
                        "6. [ref][missing-ref]",
                        "",
                        "[missing-ref]: missing/ref.md",
                    ]
                ),
                encoding="utf-8",
            )
            files = ["BENCHMARKS.md", "docs/GUIDE.md"]

            report = hygiene.analyze_files(files, bench_budget=15, root=tmp)
            self.assertEqual(len(report.broken_doc_links), 6)
            self.assertTrue(report.has_violations)
            self.assertEqual(report.target_cleanup_delta, 0)

            with (
                mock.patch.object(hygiene, "ROOT", tmp),
                mock.patch.object(hygiene, "git_ls_files", return_value=files),
            ):
                buf_strict = io.StringIO()
                with redirect_stdout(buf_strict):
                    rc_strict = hygiene.main(["--strict"])
                self.assertEqual(rc_strict, 1)

                buf_report = io.StringIO()
                with redirect_stdout(buf_report):
                    rc_report = hygiene.main(["--report"])
                self.assertEqual(rc_report, 0)
                self.assertIn("Broken doc links to repair", buf_report.getvalue())

                buf_json = io.StringIO()
                with redirect_stdout(buf_json):
                    rc_json = hygiene.main(["--report", "--json"])
                self.assertEqual(rc_json, 0)
                payload = json.loads(buf_json.getvalue())
                self.assertTrue(payload["has_violations"])
                self.assertEqual(payload["violation_counts"]["broken_doc_links"], 6)
                self.assertEqual(len(payload["violations"]["broken_doc_links"]), 6)


if __name__ == "__main__":
    unittest.main()
