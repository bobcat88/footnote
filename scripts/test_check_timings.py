"""Unit tests for the step timings of scripts/check.sh."""

from __future__ import annotations

import re
import subprocess
import unittest
from pathlib import Path

SCRIPT = (Path(__file__).parent / "check.sh").read_text(encoding="utf-8")
# The helpers, the cleanup functions and the EXIT trap.
PRELUDE = SCRIPT[SCRIPT.index("# >>> step timings"):SCRIPT.index("trap on_exit EXIT\n") + len("trap on_exit EXIT\n")]


def run(body: str) -> tuple[int, dict[str, int], str]:
    """Run `body` under the check.sh prelude; return the exit status, the summary rows and the header."""
    shell = "set -euo pipefail\n" + PRELUDE + body
    result = subprocess.run(["bash", "-s"], input=shell.encode(), capture_output=True, check=False, timeout=60)
    out = result.stdout.decode().replace("\r", "")
    header = next((line for line in out.splitlines() if line.startswith("check.sh: step timings")), "")
    rows = {m[1]: int(m[2]) for m in re.finditer(r"^  (\S.*?) +(\d+)$", out, flags=re.M)}
    return result.returncode, rows, header


class StepTimings(unittest.TestCase):
    def test_summary_lists_each_phase_once_and_adds_repeats(self) -> None:
        code, rows, header = run(
            "step fmt\nSECONDS=$((SECONDS + 3))\n"
            "step clippy\nSECONDS=$((SECONDS + 40))\n"
            "step fmt\nSECONDS=$((SECONDS + 2))\n"
        )
        self.assertEqual(code, 0)
        self.assertEqual(list(rows), ["fmt", "clippy"])
        self.assertGreaterEqual(rows["fmt"], 5)
        self.assertGreaterEqual(rows["clippy"], 40)
        self.assertIn("(exit 0, total ", header)

    def test_failure_keeps_the_status_and_marks_the_phase(self) -> None:
        code, rows, header = run("step lints\nstep tests\n(exit 7)\nstep never\n")
        self.assertEqual(code, 7)
        self.assertEqual(list(rows), ["lints", "tests (failed)"])
        self.assertIn("(exit 7, ", header)

    def test_parallel_job_reports_its_own_time(self) -> None:
        code, rows, _ = run(
            'rel_log="$(mktemp)"; rel_start=$SECONDS\n'
            '( time_job "$rel_log"; SECONDS=$((SECONDS + 25)); exit 3 ) & rel_pid=$!\n'
            'status=0; wait "$rel_pid" || status=$?; rel_pid=""\n'
            'add_job release-check "$rel_log" "$rel_start"\n'
            '[[ $status -eq 3 && ! -f "$rel_log.secs" ]]\n'
        )
        self.assertEqual(code, 0)
        self.assertGreaterEqual(rows["release-check (parallel)"], 25)

    def test_job_stopped_by_a_failure_is_still_listed(self) -> None:
        code, rows, _ = run(
            'aux_log="$(mktemp)"; aux_start=$SECONDS\n'
            '( sleep 30 ) >/dev/null 2>&1 & aux_pid=$!\n'
            "step tests\nfalse\n"
        )
        self.assertEqual(code, 1)
        self.assertEqual(list(rows), ["launcher stopped (parallel)", "tests (failed)"])

    def test_every_required_phase_is_instrumented(self) -> None:
        for name in ("lints", "fmt", "clippy", "tests", "encryption-tests", "launcher", "python", "commits"):
            self.assertRegex(SCRIPT, rf"(?m)^\s*step {name}$")
        for name in ("launcher", "release-check"):
            self.assertRegex(SCRIPT, rf'(?m)^\s*add_job {name} "')


if __name__ == "__main__":
    unittest.main()
