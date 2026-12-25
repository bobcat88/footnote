"""Unit tests for scripts/_common.py: the two error-detail behaviours `flow.py` and `release_local.py` rely on."""

from __future__ import annotations

import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402


class RunCmdTests(unittest.TestCase):
    def _fail(self, **kwargs) -> str:
        def runner(cmd, **_):
            return subprocess.CompletedProcess(cmd, 2, stdout="from stdout\n", stderr="")

        with self.assertRaises(RuntimeError) as caught:
            _common.run_cmd(["tool", "x"], error_cls=RuntimeError, capture=True, runner=runner, **kwargs)
        return str(caught.exception)

    def test_stdout_is_reported_only_when_asked(self) -> None:
        self.assertEqual(self._fail(), "command failed (2): tool x")
        self.assertEqual(self._fail(include_stdout_on_error=True), "command failed (2): tool x: from stdout")


if __name__ == "__main__":
    unittest.main()
