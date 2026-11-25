#!/usr/bin/env python3
"""Check repository hygiene and enforce the no-bloat policy (Issue #756).

Modes:
  --report (default)  Print tracked file counts per directory, violations, and
                      target cleanup delta; exit 0.
  --strict            Enforce all hygiene rules and exit 1 on any violation.
  --json              Emit machine-readable JSON summary (still honors --strict).
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

ALLOWED_TOP_LEVEL_DIRS: frozenset[str] = frozenset(
    {
        "crates",
        "src",
        "tests",
        "apps",
        "docs",
        "bench",
        "scripts",
        "installer",
        "site",
        "skills",
        "rules",
        "tools",
        ".github",
        ".cargo",
        ".githooks",
    }
)

DEFAULT_BENCH_BUDGET = 15

RAW_DATA_RE = re.compile(r"\.(?:jsonl|gz)$", re.IGNORECASE)
DATED_EXPERIMENT_LOG_RE = re.compile(r".+-202[0-9]-\d{2}-\d{2}(?:-[A-Za-z0-9]+)?\.md$")
ONE_OFF_SCRIPT_RE = re.compile(r".+_(?:trial|replay)\.py$")


@dataclass
class HygieneReport:
    total_files: int
    bench_budget: int
    dir_counts: dict[str, int]
    disallowed_top_level: list[str] = field(default_factory=list)
    bench_count: int = 0
    bench_over_budget: int = 0
    raw_data_files: list[str] = field(default_factory=list)
    dated_experiment_logs: list[str] = field(default_factory=list)
    one_off_scripts: list[str] = field(default_factory=list)
    internal_docs_files: list[str] = field(default_factory=list)

    @property
    def violation_files(self) -> set[str]:
        files: set[str] = set()
        files.update(self.disallowed_top_level)
        files.update(self.raw_data_files)
        files.update(self.dated_experiment_logs)
        files.update(self.one_off_scripts)
        files.update(self.internal_docs_files)
        return files

    @property
    def has_violations(self) -> bool:
        return bool(
            self.disallowed_top_level
            or self.bench_over_budget > 0
            or self.raw_data_files
            or self.dated_experiment_logs
            or self.one_off_scripts
            or self.internal_docs_files
        )

    @property
    def target_cleanup_delta(self) -> int:
        """Minimum number of tracked files to remove/migrate to pass --strict."""
        non_bench_violations = {
            f for f in self.violation_files if not f.startswith("bench/")
        }
        bench_violations = {
            f for f in self.violation_files if f.startswith("bench/")
        }
        bench_delta = max(self.bench_over_budget, len(bench_violations))
        return len(non_bench_violations) + bench_delta

    def to_dict(self) -> dict:
        return {
            "total_files": self.total_files,
            "bench_budget": self.bench_budget,
            "bench_count": self.bench_count,
            "bench_over_budget": self.bench_over_budget,
            "dir_counts": self.dir_counts,
            "violations": {
                "disallowed_top_level": self.disallowed_top_level,
                "raw_data_files": self.raw_data_files,
                "dated_experiment_logs": self.dated_experiment_logs,
                "one_off_scripts": self.one_off_scripts,
                "internal_docs_files": self.internal_docs_files,
            },
            "violation_counts": {
                "disallowed_top_level": len(self.disallowed_top_level),
                "bench_over_budget": self.bench_over_budget,
                "raw_data_files": len(self.raw_data_files),
                "dated_experiment_logs": len(self.dated_experiment_logs),
                "one_off_scripts": len(self.one_off_scripts),
                "internal_docs_files": len(self.internal_docs_files),
            },
            "target_cleanup_delta": self.target_cleanup_delta,
            "has_violations": self.has_violations,
        }


def git_ls_files(root: Path = ROOT) -> list[str]:
    proc = subprocess.run(
        ["git", "ls-files"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    )
    return [line.strip().replace("\\", "/") for line in proc.stdout.splitlines() if line.strip()]


def analyze_files(
    files: list[str],
    bench_budget: int = DEFAULT_BENCH_BUDGET,
    allowed_top_level: frozenset[str] = ALLOWED_TOP_LEVEL_DIRS,
) -> HygieneReport:
    counts: Counter[str] = Counter()
    disallowed_top_level: list[str] = []
    raw_data_files: list[str] = []
    dated_experiment_logs: list[str] = []
    one_off_scripts: list[str] = []
    internal_docs_files: list[str] = []

    for raw in sorted(files):
        path = raw.replace("\\", "/")
        if "/" not in path:
            counts["<root>"] += 1
            continue

        top = path.split("/", 1)[0]
        counts[top] += 1

        if top not in allowed_top_level:
            disallowed_top_level.append(path)

        in_bench_or_docs = top in ("bench", "docs")
        if in_bench_or_docs:
            name = path.rsplit("/", 1)[-1]
            if RAW_DATA_RE.search(name):
                raw_data_files.append(path)
            if DATED_EXPERIMENT_LOG_RE.match(name) and not path.startswith("docs/security/"):
                dated_experiment_logs.append(path)
            if ONE_OFF_SCRIPT_RE.match(name):
                one_off_scripts.append(path)

        if path.startswith("docs/research/") or path.startswith("docs/roadmap/"):
            internal_docs_files.append(path)

    bench_count = counts.get("bench", 0)
    bench_over_budget = max(0, bench_count - bench_budget)

    ordered_counts = dict(sorted(counts.items(), key=lambda kv: (-kv[1], kv[0])))

    return HygieneReport(
        total_files=len(files),
        bench_budget=bench_budget,
        dir_counts=ordered_counts,
        disallowed_top_level=disallowed_top_level,
        bench_count=bench_count,
        bench_over_budget=bench_over_budget,
        raw_data_files=raw_data_files,
        dated_experiment_logs=dated_experiment_logs,
        one_off_scripts=one_off_scripts,
        internal_docs_files=internal_docs_files,
    )


def format_report(report: HygieneReport, max_samples: int = 10) -> str:
    lines: list[str] = []
    lines.append(f"Repository Hygiene Report ({report.total_files} tracked files)")
    lines.append("=" * 56)
    lines.append("Tracked files by top-level directory:")
    for name, count in report.dir_counts.items():
        marker = ""
        if name != "<root>" and name not in ALLOWED_TOP_LEVEL_DIRS:
            marker = "  [DISALLOWED]"
        elif name == "bench" and report.bench_over_budget > 0:
            marker = f"  [OVER BUDGET: {count} > {report.bench_budget}]"
        lines.append(f"  {name:<16} {count:>5}{marker}")

    lines.append("")
    lines.append("Strict-mode policy checks:")
    lines.append(
        f"  - Disallowed top-level entries : {len(report.disallowed_top_level)}"
    )
    lines.append(
        f"  - bench/ budget (<= {report.bench_budget:>2})        : "
        f"{report.bench_count} (over by {report.bench_over_budget})"
    )
    lines.append(
        f"  - Raw .jsonl/.gz data files    : {len(report.raw_data_files)}"
    )
    lines.append(
        f"  - Dated experiment logs (*.md) : {len(report.dated_experiment_logs)}"
    )
    lines.append(
        f"  - One-off *_trial/_replay.py   : {len(report.one_off_scripts)}"
    )
    lines.append(
        f"  - Internal docs/research|roadmap: {len(report.internal_docs_files)}"
    )

    def _emit_section(title: str, items: list[str]) -> None:
        if not items:
            return
        lines.append("")
        lines.append(f"{title} ({len(items)}):")
        for item in items[:max_samples]:
            lines.append(f"  - {item}")
        if len(items) > max_samples:
            lines.append(f"  ... and {len(items) - max_samples} more")

    _emit_section("Disallowed top-level files", report.disallowed_top_level)
    _emit_section("Raw data files (.jsonl/.gz in bench/ or docs/)", report.raw_data_files)
    _emit_section("Dated experiment logs (*-202x-*.md in bench/ or docs/)", report.dated_experiment_logs)
    _emit_section("One-off scripts (*_trial.py / *_replay.py in bench/ or docs/)", report.one_off_scripts)
    _emit_section("Internal docs (docs/research/ and docs/roadmap/)", report.internal_docs_files)

    lines.append("")
    if report.has_violations:
        lines.append(
            f"Target cleanup delta to pass --strict: {report.target_cleanup_delta} files "
            f"(projected tracked total: {report.total_files - report.target_cleanup_delta})"
        )
    else:
        lines.append("Status: CLEAN (0 violations; passes --strict).")

    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Check Footnote repository hygiene and no-bloat rules."
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--report",
        action="store_true",
        help="Print counts, violations, and cleanup delta, and exit 0 (default).",
    )
    mode.add_argument(
        "--strict",
        action="store_true",
        help="Fail with exit code 1 if any hygiene rule is violated.",
    )
    parser.add_argument(
        "--bench-budget",
        type=int,
        default=DEFAULT_BENCH_BUDGET,
        help=f"Maximum allowed tracked files under bench/ in --strict mode (default: {DEFAULT_BENCH_BUDGET}).",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="as_json",
        help="Output machine-readable JSON.",
    )
    parser.add_argument(
        "--max-samples",
        type=int,
        default=10,
        help="Maximum sample paths per violation category in text report (default: 10).",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.bench_budget < 0:
        parser.error("--bench-budget must be >= 0")

    files = git_ls_files(ROOT)
    report = analyze_files(files, bench_budget=args.bench_budget)

    if args.as_json:
        print(json.dumps(report.to_dict(), indent=2))
    else:
        print(format_report(report, max_samples=args.max_samples))

    if args.strict and report.has_violations:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
