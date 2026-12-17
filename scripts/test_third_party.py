#!/usr/bin/env python3
"""Unit tests for scripts/third_party.py SPDX expression parser."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import third_party  # noqa: E402


class ThirdPartySpdxTests(unittest.TestCase):
    def test_valid_expressions(self) -> None:
        self.assertTrue(third_party.allowed("MIT"))
        self.assertTrue(third_party.allowed("MIT OR Apache-2.0"))
        self.assertTrue(third_party.allowed("(MIT OR Apache-2.0) AND Unicode-3.0"))
        self.assertTrue(third_party.allowed("MIT OR GPL-3.0-only"))
        self.assertTrue(third_party.allowed("MIT / Apache-2.0"))
        self.assertTrue(third_party.allowed("Apache-2.0 WITH LLVM-exception"))
        self.assertFalse(third_party.allowed("GPL-3.0-only"))
        self.assertFalse(third_party.allowed("GPL-3.0-only AND MIT"))
        self.assertFalse(third_party.allowed("MIT AND (GPL-3.0-only OR AGPL-3.0)"))

    def test_malformed_and_unknown_expressions_fail_closed(self) -> None:
        for expr in (
            "",
            None,
            "()",
            "MIT AND",
            "OR MIT",
            "(MIT",
            "MIT)",
            "MIT Apache-2.0",
            "MIT WITH",
            "MIT WITH unknown-exception",
            "MIT; __import__('os').system('echo pwned')",
        ):
            self.assertFalse(third_party.allowed(expr), f"expected False for {expr!r}")

    def test_lang_cpp_is_included_in_third_party_and_check_sh(self) -> None:
        root = Path(__file__).resolve().parent.parent
        tp_text = (root / "scripts" / "third_party.py").read_text(encoding="utf-8")
        check_text = (root / "scripts" / "check.sh").read_text(encoding="utf-8")
        self.assertIn("crates/lang-cpp/Cargo.toml", tp_text)
        self.assertIn("cargo fmt --manifest-path crates/lang-cpp/Cargo.toml --check", check_text)


if __name__ == "__main__":
    unittest.main()
