"""The installer prunes old `.replaced-*` copies (#556): `python scripts/test_installer_prune.py`.

Inno Setup code cannot run here, so this pins the order of the calls in `installer/footnote.iss`; the reinstall check in
`installer/smoke-test.ps1` covers the behaviour on a Windows runner.
"""
import re
import unittest
from pathlib import Path

ISS = (Path(__file__).resolve().parent.parent / "installer" / "footnote.iss").read_text(encoding="utf-8")


class PruneReplaced(unittest.TestCase):
    def step(self, name: str) -> str:
        m = re.search(rf"if CurStep = {name} then\s+begin(.*?)\n  end;", ISS, re.S)
        self.assertTrue(m, f"no {name} block")
        return m.group(1)

    def test_all_old_copies_go_before_the_current_files_are_set_aside(self):
        install = self.step("ssInstall")
        self.assertIn("PruneReplaced(False)", install)
        self.assertLess(install.index("PruneReplaced(False)"), install.index("SetAside('footnote.exe')"))

    def test_only_the_rollback_copy_is_kept_after_the_install(self):
        self.assertIn("PruneReplaced(True)", self.step("ssPostInstall"))
        self.assertIn("'footnote.exe.replaced-'", ISS)

    def test_a_copy_still_in_use_does_not_fail_the_install(self):
        body = ISS[ISS.index("procedure PruneReplaced") :]
        body = body[: body.index("\nend;")]
        self.assertRegex(body, r"if not DeleteFile\(")
        self.assertNotRegex(body, r"RaiseException|Abort")


if __name__ == "__main__":
    unittest.main()
