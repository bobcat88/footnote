#!/usr/bin/env python3
"""Unit tests for scripts/check_repo_hygiene.py."""

from __future__ import annotations

import io
import json
import sys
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
    ".github/workflows/ci.yml",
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

    def test_cli_exit_codes_report_vs_strict_and_json(self) -> None:
        dirty = CLEAN_SAMPLE + ["docs/roadmap/BACKLOG.md"]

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


if __name__ == "__main__":
    unittest.main()
