#!/usr/bin/env python3
"""Unit tests for the duplicate-version budget (#967)."""

from __future__ import annotations

import io
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_dep_duplicates as dups


def lock(*packages: tuple[str, str]) -> str:
    return "version = 4\n" + "".join(f'\n[[package]]\nname = "{n}"\nversion = "{v}"\n' for n, v in packages)


def run_main(*args: Path) -> tuple[int, str]:
    out = io.StringIO()
    with redirect_stdout(out):
        code = dups.main(*args)
    return code, out.getvalue()


class TestDuplicates(unittest.TestCase):
    def test_only_crates_with_several_versions_are_listed(self):
        text = lock(("syn", "3.0.0"), ("syn", "2.0.0"), ("serde", "1.0.0"))
        self.assertEqual(dups.versions_by_name(text), {"syn": ["2.0.0", "3.0.0"]})
        self.assertEqual(dups.versions_by_name("version = 4\n"), {})

    def test_within_budget_passes(self):
        self.assertEqual(dups.compare("Cargo.lock", {"syn": ["2", "3"]}, {"syn": 1}), ([], []))

    def test_new_duplicate_and_extra_version_fail(self):
        found = {"itertools": ["0.14.0", "0.16.0"], "syn": ["1", "2", "3"]}
        errors, stale = dups.compare("Cargo.lock", found, {"syn": 1})
        self.assertEqual(len(errors), 2, errors)
        self.assertIn("itertools has 1 extra version(s), budget 0: 0.14.0, 0.16.0", errors[0])
        self.assertIn("syn has 2 extra version(s), budget 1", errors[1])
        self.assertEqual(stale, [])

    def test_budget_above_the_count_must_be_lowered(self):
        errors, stale = dups.compare("Cargo.lock", {"syn": ["2", "3"]}, {"syn": 2, "base64": 1})
        self.assertEqual(errors, [])
        self.assertEqual(len(stale), 2, stale)
        self.assertIn("base64 budget 1, now 0", stale[0])
        self.assertIn("syn budget 2, now 1", stale[1])

    def test_main_exit_code_follows_the_lockfiles(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name, budget in dups.BUDGET.items():
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                rows = [(crate, f"{i}.0.0") for crate, extra in budget.items() for i in range(extra + 1)]
                (root / name).write_text(lock(*rows), encoding="utf-8")
            code, out = run_main(root)
            self.assertEqual(code, 0, out)

            (root / "Cargo.lock").write_text(lock(("itertools", "1.0.0"), ("itertools", "2.0.0")), encoding="utf-8")
            code, out = run_main(root)
            self.assertEqual(code, 1)
            self.assertIn("itertools has 1 extra", out)

    def test_repository_lockfiles_are_within_budget(self):
        code, out = run_main()
        self.assertEqual(code, 0, out)


if __name__ == "__main__":
    unittest.main()
