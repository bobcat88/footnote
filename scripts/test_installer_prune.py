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


class RestoreOnFailedUpgrade(unittest.TestCase):
    """#1130: a failed upgrade must put the set-aside files back."""

    def test_every_rename_is_recorded(self):
        body = ISS[ISS.index("function SetAside(") :]
        body = body[: body.index("\nend;")]
        for token in ("SetAsideOrig[SetAsideCount]", "SetAsideBackup[SetAsideCount]", "SetAsideCount := SetAsideCount + 1"):
            self.assertIn(token, body)

    def test_footnote_exe_failure_aborts_after_restoring(self):
        install = re.search(r"if CurStep = ssInstall then\s+begin(.*?)\n  end;", ISS, re.S).group(1)
        self.assertRegex(install, r"if not SetAside\('footnote\.exe'\) then")
        self.assertLess(install.index("RestoreSetAside"), install.index("RaiseException"))

    def test_deinitialize_restores_unless_post_install_was_reached(self):
        self.assertIn("ReachedPostInstall := True", ISS[ISS.index("if CurStep = ssPostInstall") :])
        deinit = ISS[ISS.index("procedure DeinitializeSetup") :]
        deinit = deinit[: deinit.index("\nend;")]
        self.assertIn("if not ReachedPostInstall then RestoreSetAside", deinit)
        restore = ISS[ISS.index("procedure RestoreSetAside") :]
        restore = restore[: restore.index("\nend;")]
        self.assertIn("downto 0", restore)
        self.assertIn("FileExists(SetAsideBackup[I]) and not FileExists(SetAsideOrig[I])", restore)
        self.assertNotRegex(restore, r"RaiseException|Abort")


class StampIsUtc(unittest.TestCase):
    """#1132: `footnote update` stamps UTC, so the installer must too; copies are ordered by name."""

    def test_stamp_uses_utc_not_local_time(self):
        body = ISS[ISS.index("function Stamp") :]
        body = body[: body.index("\nend;")]
        self.assertIn("GetSystemTime(", body)
        self.assertNotIn("GetDateTimeString", body)
        self.assertRegex(ISS, r"external 'GetSystemTime@kernel32\.dll stdcall'")


if __name__ == "__main__":
    unittest.main()
