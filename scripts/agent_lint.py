#!/usr/bin/env python3
"""Shared pieces of the agent-directing lint rules (#327): findings, the ratchet and the report.

Every rule script (check_network_boundary.py, check_crate_layering.py, lint_rust_rules.py,
lint_python_rules.py) prints one line when it passes and `path:line: rule: message` lines, then one
instruction line ("Write X instead. See docs/RUST-RULES.md#...") when it fails.

Ratchet: a rule rolled out to code that already breaks it records today's count per file in
scripts/lint-baseline.json. A file may never exceed its recorded count (new file: zero), and a file
under its count fails too until the baseline is lowered with `--update-baseline`, so the number can
only go down. A rule with no entry (or `{}`) is an error at the first finding.
"""

from __future__ import annotations

import json
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BASELINE_PATH = ROOT / "scripts" / "lint-baseline.json"


@dataclass(frozen=True)
class Finding:
    rule: str
    path: str
    line: int
    message: str

    def render(self) -> str:
        return f"{self.path}:{self.line}: {self.rule}: {self.message}"


def git_ls_files(root: Path = ROOT) -> list[str]:
    proc = subprocess.run(
        ["git", "ls-files", "-z"], cwd=root, capture_output=True, check=True, timeout=30
    )
    return [p.decode("utf-8").replace("\\", "/") for p in proc.stdout.split(b"\0") if p]


def load_baseline(path: Path = BASELINE_PATH) -> dict[str, dict[str, int]]:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {}
    return {rule: dict(files) for rule, files in raw.items() if not rule.startswith("_")}


def save_baseline(data: dict[str, dict[str, int]], path: Path = BASELINE_PATH) -> None:
    out: dict[str, object] = {
        "_doc": "Ratchet baselines for the agent lint rules (#327). Counts only go down; see docs/RUST-RULES.md#lint-ratchet."
    }
    for rule in sorted(data):
        out[rule] = dict(sorted(data[rule].items()))
    path.write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8", newline="\n")


def count_by_file(findings: list[Finding], rule: str) -> dict[str, int]:
    counts: dict[str, int] = {}
    for f in findings:
        if f.rule == rule:
            counts[f.path] = counts.get(f.path, 0) + 1
    return counts


def ratchet(
    rule: str, findings: list[Finding], baseline: dict[str, dict[str, int]]
) -> tuple[list[str], list[str]]:
    """Return (errors, stale) for one rule: errors are regressions, stale are files that improved."""
    allowed = baseline.get(rule, {})
    current = count_by_file(findings, rule)
    errors: list[str] = []
    stale: list[str] = []
    for path, count in sorted(current.items()):
        base = allowed.get(path, 0)
        if count > base:
            sites = [f for f in findings if f.rule == rule and f.path == path]
            note = f" (baseline {base}, now {count})" if base else ""
            errors.extend(f.render() + note for f in sites)
    for path, base in sorted(allowed.items()):
        count = current.get(path, 0)
        if count < base:
            stale.append(
                f"{path}: {rule}: baseline {base}, now {count}; lower it with --update-baseline"
            )
    return errors, stale


def apply_update(
    rules: list[str], findings: list[Finding], baseline: dict[str, dict[str, int]]
) -> dict[str, dict[str, int]]:
    """Return the baseline with every listed rule set to today's counts (never raises a count)."""
    new = {rule: dict(files) for rule, files in baseline.items()}
    for rule in rules:
        current = count_by_file(findings, rule)
        old = new.get(rule)
        if old is None:
            new[rule] = current
            continue
        new[rule] = {p: min(c, old.get(p, c)) for p, c in current.items()}
    return new


def finish(
    name: str,
    ok_line: str,
    errors: list[str],
    instruction: str,
    stale: list[str] | None = None,
) -> int:
    """Print the one-line pass or the failure list plus the instruction; return the exit code."""
    stale = stale or []
    if not errors and not stale:
        print(f"{name}: {ok_line}")
        return 0
    for line in errors + stale:
        print(line)
    if errors:
        print(f"{name}: {instruction}")
    return 1


def run_ratchet_rules(
    name: str,
    rules: list[str],
    findings: list[Finding],
    instructions: dict[str, str],
    ok_line: str,
    update: bool,
    baseline_path: Path = BASELINE_PATH,
) -> int:
    """Shared tail of a ratchet-based script: compare, optionally rewrite, report."""
    baseline = load_baseline(baseline_path)
    if update:
        save_baseline(apply_update(rules, findings, baseline), baseline_path)
        baseline = load_baseline(baseline_path)
    errors: list[str] = []
    stale: list[str] = []
    hints: list[str] = []
    for rule in rules:
        e, s = ratchet(rule, findings, baseline)
        errors += e
        stale += s
        if e:
            hints.append(f"[{rule}] {instructions[rule]}")
    total = {r: sum(count_by_file(findings, r).values()) for r in rules}
    summary = ", ".join(f"{r} {total[r]}/{sum(baseline.get(r, {}).values())}" for r in rules)
    return finish(name, f"{ok_line} (ratchet now/baseline: {summary})", errors, " ".join(hints), stale)


def ratchet_args(argv: list[str] | None, description: str):
    import argparse

    parser = argparse.ArgumentParser(description=description)
    parser.add_argument(
        "--update-baseline",
        action="store_true",
        help="Lower the recorded counts to today's (never raises one).",
    )
    return parser.parse_args(argv)


def cargo_metadata(root: Path = ROOT) -> dict:
    proc = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--offline"],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=60,
    )
    if proc.returncode != 0:
        print(f"cargo metadata failed:\n{proc.stderr.strip()}", file=sys.stderr)
        raise SystemExit(2)
    return json.loads(proc.stdout)
