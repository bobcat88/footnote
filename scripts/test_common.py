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


class GateMetadataTests(unittest.TestCase):
    def test_docs_stamp_does_not_satisfy_python_only(self) -> None:
        self.assertNotIn("docs", _common.STAMP_SATISFIES["python-only"])
        self.assertIn("python-only", _common.STAMP_SATISFIES["python-only"])

    def test_rust_input_package_specific_rules(self) -> None:
        self.assertEqual(_common.rust_input_package("docs/benchmarks/memory-scale-baseline.json"), "footnote-memory")
        self.assertEqual(_common.rust_input_package("docs/benchmarks/search-745-lang-verification.json"), "footnote-search")
        self.assertEqual(_common.rust_input_package("scripts/testdata/golden.sig"), "footnote")


if __name__ == "__main__":
    unittest.main()
