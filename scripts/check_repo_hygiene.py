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
import posixpath
import re
import sys
import tomllib
import urllib.parse
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _common import git_ls_files  # noqa: E402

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
        ".gitlab",
        ".cargo",
        ".githooks",
    }
)

DEFAULT_BENCH_BUDGET = 15

RAW_DATA_RE = re.compile(r"\.(?:jsonl|gz)$", re.IGNORECASE)
DATED_EXPERIMENT_LOG_RE = re.compile(r".+-202[0-9]-\d{2}-\d{2}(?:-[A-Za-z0-9]+)?(?:_\(\d+\))?\.md$")
ONE_OFF_SCRIPT_RE = re.compile(r".+_(?:trial|replay)\.py$")
FENCE_RE = re.compile(r"^[ \t]*(`{3,}|~{3,})")
INLINE_LINK_RE = re.compile(r"!?\[[^\[\]]*\]\(([^)\r\n]+)\)")
REF_DEF_RE = re.compile(r"^[ \t]{0,3}\[[^\]]+\]:[ \t]*(.+)$")
URL_SCHEME_RE = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")

# Where tests live (#327, CONTRIBUTING.md "Where tests live"). skills/ ships its own packages and keeps its own layout.
PY_TEST_RE = re.compile(r"(?:^|/)(?:test_[^/]+|[^/]+_test)\.py$")
JS_TEST_RE = re.compile(r"\.(?:test|spec)\.(?:m?js|cjs|jsx|tsx?)$")
RUST_TEST_RE = re.compile(r"#\[\s*(?:tokio::)?test\b|#\[cfg\(test\)\]")
TEST_DIRS = frozenset({"src", "tests", "benches", "examples"})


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
    broken_doc_links: list[str] = field(default_factory=list)
    misplaced_tests: list[str] = field(default_factory=list)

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
            or self.broken_doc_links
            or self.misplaced_tests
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
                "broken_doc_links": self.broken_doc_links,
                "misplaced_tests": self.misplaced_tests,
            },
            "violation_counts": {
                "disallowed_top_level": len(self.disallowed_top_level),
                "bench_over_budget": self.bench_over_budget,
                "raw_data_files": len(self.raw_data_files),
                "dated_experiment_logs": len(self.dated_experiment_logs),
                "one_off_scripts": len(self.one_off_scripts),
                "internal_docs_files": len(self.internal_docs_files),
                "broken_doc_links": len(self.broken_doc_links),
                "misplaced_tests": len(self.misplaced_tests),
            },
            "target_cleanup_delta": self.target_cleanup_delta,
            "has_violations": self.has_violations,
        }


def _strip_inline_code(line: str) -> str:
    """Remove CommonMark inline code spans while keeping unmatched backticks."""
    out: list[str] = []
    i = 0
    n = len(line)
    while i < n:
        if line[i] != "`":
            out.append(line[i])
            i += 1
            continue
        tick_len = 0
        while i + tick_len < n and line[i + tick_len] == "`":
            tick_len += 1
        j = i + tick_len
        matched_end = -1
        while j < n:
            if line[j] != "`":
                j += 1
                continue
            close_len = 0
            while j + close_len < n and line[j + close_len] == "`":
                close_len += 1
            if close_len == tick_len:
                matched_end = j + close_len
                break
            j += close_len
        if matched_end != -1:
            i = matched_end
        else:
            out.append(line[i : i + tick_len])
            i += tick_len
    return "".join(out)


def _parse_link_destination(raw: str) -> str:
    """Extract the link destination from an inline target or reference definition."""
    s = raw.strip()
    if not s:
        return ""
    if s.startswith("<"):
        end = s.find(">")
        if end != -1:
            return s[1:end].strip()
    return s.split(None, 1)[0]


def _iter_markdown_links(text: str) -> list[tuple[int, str]]:
    """Return (line_number, destination) for non-code Markdown links."""
    links: list[tuple[int, str]] = []
    in_fence = False
    fence_char = ""
    fence_len = 0

    for lineno, line in enumerate(text.splitlines(), 1):
        if in_fence:
            if re.match(rf"^[ \t]*{re.escape(fence_char)}{{{fence_len},}}[ \t]*$", line):
                in_fence = False
            continue

        fm = FENCE_RE.match(line)
        if fm:
            fence = fm.group(1)
            if fence[0] == "~" or "`" not in line[fm.end() :]:
                in_fence = True
                fence_char = fence[0]
                fence_len = len(fence)
                continue

        cleaned = _strip_inline_code(line)
        for m in INLINE_LINK_RE.finditer(cleaned):
            dest = _parse_link_destination(m.group(1))
            if dest:
                links.append((lineno, dest))
        rm = REF_DEF_RE.match(cleaned)
        if rm:
            dest = _parse_link_destination(rm.group(1))
            if dest:
                links.append((lineno, dest))

    return links


def find_broken_doc_links(files: list[str], root: Path = ROOT) -> list[str]:
    """Validate that relative Markdown links in tracked docs/**/*.md and top-level *.md resolve to tracked paths."""
    tracked_files = {f.replace("\\", "/") for f in files}
    tracked_dirs: set[str] = set()
    if tracked_files:
        tracked_dirs.add(".")
    for path in tracked_files:
        parts = path.split("/")
        for idx in range(1, len(parts)):
            tracked_dirs.add("/".join(parts[:idx]))

    broken: list[str] = []
    doc_files = sorted(
        f for f in tracked_files if (f.startswith("docs/") or "/" not in f) and f.endswith(".md")
    )
    for doc_path in doc_files:
        full_path = root / doc_path
        if not full_path.is_file():
            continue
        text = full_path.read_text(encoding="utf-8")
        doc_dir = posixpath.dirname(doc_path)
        for lineno, raw_target in _iter_markdown_links(text):
            if (
                not raw_target
                or raw_target.startswith("#")
                or raw_target.startswith("//")
                or URL_SCHEME_RE.match(raw_target)
            ):
                continue
            target_no_frag = raw_target.split("#", 1)[0].split("?", 1)[0]
            target_path = urllib.parse.unquote(target_no_frag)
            if not target_path:
                continue
            is_dir_link = target_path.endswith("/")
            if target_path.startswith("/"):
                resolved = posixpath.normpath(target_path.lstrip("/"))
            else:
                resolved = posixpath.normpath(posixpath.join(doc_dir, target_path))
            if resolved == ".." or resolved.startswith("../"):
                broken.append(f"{doc_path}:{lineno} -> {raw_target} (resolved: {resolved})")
                continue
            if is_dir_link:
                valid = resolved in tracked_dirs
            else:
                valid = resolved in tracked_files or resolved in tracked_dirs
            if not valid:
                broken.append(f"{doc_path}:{lineno} -> {raw_target} (resolved: {resolved})")
    return broken


def _rust_has_tests(text: str) -> int:
    """Line number of the first test attribute in Rust source, or 0."""
    m = RUST_TEST_RE.search(text)
    return text.count("\n", 0, m.start()) + 1 if m else 0


def find_misplaced_tests(files: list[str], root: Path | None = None) -> list[str]:
    """Tests outside the places scripts/check.sh runs them from (see CONTRIBUTING.md "Where tests live")."""
    out: list[str] = []
    for raw in sorted(files):
        path = raw.replace("\\", "/")
        if path.startswith("skills/"):
            continue
        parts = path.split("/")
        if PY_TEST_RE.search(path) and not (
            len(parts) == 2 and parts[0] == "scripts" and parts[1].startswith("test_")
        ):
            out.append(
                f"{path}:1: Python tests live directly in scripts/ as test_*.py; "
                "unittest discover in scripts/check.sh does not enter subfolders"
            )
        elif JS_TEST_RE.search(path) and not (
            (path.startswith("apps/launcher/src/") and re.search(r"\.test\.jsx?$", path))
            or path == "scripts/lint_launcher.test.mjs"
        ):
            out.append(
                f"{path}:1: JS tests live next to their module in apps/launcher/src/ as *.test.{{js,jsx}} "
                "(or scripts/lint_launcher.test.mjs); scripts/check.sh runs no others"
            )
        elif "tests" in parts[:-1] and not path.endswith(".rs") and "fixtures" not in parts[:-1]:
            out.append(f"{path}:1: data under tests/ lives in tests/fixtures/")
        elif path.endswith(".rs") and root is not None and not TEST_DIRS.intersection(parts[:-1]):
            try:
                line = _rust_has_tests((root / path).read_text(encoding="utf-8", errors="replace"))
            except OSError:
                line = 0
            if line:
                out.append(
                    f"{path}:{line}: Rust tests live in tests/, crates/<name>/tests/ or a #[cfg(test)] module under src/"
                )
    return out


def find_undeclared_tests(files: list[str], root: Path) -> list[str]:
    """Test files that no target builds, in packages that set `autotests = false` (#938)."""
    tracked = {f.replace("\\", "/") for f in files}
    out: list[str] = []
    for manifest in sorted(f for f in tracked if posixpath.basename(f) == "Cargo.toml"):
        if not (root / manifest).is_file():
            continue
        data = tomllib.loads((root / manifest).read_text(encoding="utf-8"))
        if data.get("package", {}).get("autotests", True):
            continue
        base = posixpath.dirname(manifest)
        tests = posixpath.join(base, "tests")
        built = {posixpath.join(base, t["path"]) for t in data.get("test", []) if "path" in t}
        for main in sorted(built):
            if (root / main).is_file():
                text = (root / main).read_text(encoding="utf-8")
                for included in re.findall(r'^#\[path = "([^"]+)"\]', text, re.M):
                    built.add(posixpath.normpath(posixpath.join(posixpath.dirname(main), included)))
        for path in sorted(tracked):
            parent = posixpath.dirname(path)
            is_target = (parent == tests and path.endswith(".rs")) or (
                posixpath.dirname(parent) == tests and posixpath.basename(path) == "main.rs"
            )
            if is_target and path not in built:
                out.append(f"{path}:1: {manifest} sets autotests = false and no [[test]] or suite module builds this file")
    return out


def analyze_files(
    files: list[str],
    bench_budget: int = DEFAULT_BENCH_BUDGET,
    allowed_top_level: frozenset[str] = ALLOWED_TOP_LEVEL_DIRS,
    root: Path | None = None,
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
    broken_doc_links = find_broken_doc_links(files, root=root) if root is not None else []
    misplaced_tests = find_misplaced_tests(files, root=root)
    if root is not None:
        misplaced_tests += find_undeclared_tests(files, root)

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
        broken_doc_links=broken_doc_links,
        misplaced_tests=misplaced_tests,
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
    lines.append(
        f"  - Broken relative docs links   : {len(report.broken_doc_links)}"
    )
    lines.append(
        f"  - Tests outside their folders  : {len(report.misplaced_tests)}"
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
    _emit_section("Broken relative links in docs/**/*.md", report.broken_doc_links)
    _emit_section("Tests outside the folders check.sh runs (CONTRIBUTING.md, Where tests live)", report.misplaced_tests)

    lines.append("")
    if report.has_violations:
        if report.target_cleanup_delta > 0:
            lines.append(
                f"Target cleanup delta to pass --strict: {report.target_cleanup_delta} files "
                f"(projected tracked total: {report.total_files - report.target_cleanup_delta})"
            )
        if report.broken_doc_links:
            lines.append(
                f"Broken doc links to repair to pass --strict: {len(report.broken_doc_links)}"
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

    files = git_ls_files(ROOT, timeout=None)
    report = analyze_files(files, bench_budget=args.bench_budget, root=ROOT)

    if args.as_json:
        print(json.dumps(report.to_dict(), indent=2))
    else:
        print(format_report(report, max_samples=args.max_samples))

    if args.strict and report.has_violations:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
