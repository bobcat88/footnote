"""The installer prunes old `.replaced-*` copies (#556): `python scripts/test_installer_prune.py`.

Inno Setup code cannot run here, so this pins the order of the calls in `installer/footnote.iss`; the reinstall check in
`installer/smoke-test.ps1` covers the behaviour on a Windows runner.
"""
import re
import shutil
import subprocess
import unittest
from pathlib import Path

ISS = (Path(__file__).resolve().parent.parent / "installer" / "footnote.iss").read_text(encoding="utf-8")


class PruneReplaced(unittest.TestCase):
    def step(self, name: str) -> str:
        m = re.search(rf"if CurStep = {name} then\s+begin(.*?)\n  end;", ISS, re.S)
        self.assertTrue(m, f"no {name} block")
        return m.group(1)

    def test_prune_runs_only_in_post_install_not_before_set_aside(self):
        install = self.step("ssInstall")
        self.assertNotIn("PruneReplaced", install)
        self.assertIn("PruneReplaced(True)", self.step("ssPostInstall"))

    def test_only_the_rollback_copy_is_kept_after_the_install(self):
        self.assertIn("PruneReplaced(True)", self.step("ssPostInstall"))
        self.assertIn("'footnote.exe.replaced-'", ISS)

    def test_successful_upgrade_keeps_exact_set_aside_copy(self):
        body = ISS[ISS.index("procedure PruneReplaced") :]
        body = body[: body.index("\nend;")]
        self.assertIn("CompareText(SetAsideOrig[I], EnginePath) = 0", body)
        self.assertIn("KeepEngineName := ExtractFileName(SetAsideBackup[I]);", body)
        keep_branch = body[body.index("if KeepEngineName <> '' then") :]
        keep_branch = keep_branch[: keep_branch.index("else if not HasNewest then")]
        self.assertIn("CompareText(FindRec.Name, KeepEngineName) <> 0", keep_branch)
        self.assertNotIn("CompareFileTime", keep_branch)

    def test_fallback_keeps_newest_when_nothing_set_aside(self):
        body = ISS[ISS.index("procedure PruneReplaced") :]
        body = body[: body.index("\nend;")]
        fallback = body[body.index("else if not HasNewest then") :]
        self.assertIn("CompareFileTime(FindRec.LastWriteTime, NewestTime)", fallback)
        self.assertIn("CompareText(FindRec.Name, NewestName) > 0", fallback)
        self.assertIn("Names[Count] := NewestName;", fallback)
        self.assertRegex(ISS, r"external 'CompareFileTime@kernel32\.dll stdcall'")

    def test_prune_clears_rolled_back_leftovers(self):
        body = ISS[ISS.index("procedure PruneReplaced") :]
        body = body[: body.index("\nend;")]
        self.assertIn("*.rolled-back-*", body)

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

    def test_set_aside_retries_rename_briefly(self):
        body = ISS[ISS.index("function SetAside(") :]
        body = body[: body.index("\nend;")]
        self.assertRegex(body, r"for Attempt := 1 to \d+ do")
        self.assertIn("RenameFile(Path, Dest)", body)
        self.assertIn("Sleep(", body)

    def test_footnote_exe_failure_aborts_after_restoring(self):
        install = re.search(r"if CurStep = ssInstall then\s+begin(.*?)\n  end;", ISS, re.S).group(1)
        self.assertRegex(install, r"if not SetAside\('footnote\.exe'\) then")
        self.assertLess(install.index("RestoreSetAside"), install.index("RaiseException"))

    def test_launcher_failure_aborts_after_restoring(self):
        install = re.search(r"if CurStep = ssInstall then\s+begin(.*?)\n  end;", ISS, re.S).group(1)
        self.assertRegex(install, r"if not SetAside\('footnote-launcher\.exe'\) then")
        launcher_block = install[install.index("SetAside('footnote-launcher.exe')") :]
        self.assertLess(launcher_block.index("RestoreSetAside"), launcher_block.index("RaiseException"))

    def test_failed_upgrade_preserves_previous_rollback_copy(self):
        install = re.search(r"if CurStep = ssInstall then\s+begin(.*?)\n  end;", ISS, re.S).group(1)
        self.assertNotIn("PruneReplaced", install)
        post = re.search(r"if CurStep = ssPostInstall then\s+begin(.*?)\n  end;", ISS, re.S).group(1)
        self.assertIn("PruneReplaced(True)", post)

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


def uninstall_section(name: str) -> str:
    m = re.search(rf"^\[{name}\]\r?\n(.*?)(?=^\[|\Z)", ISS, re.S | re.M)
    assert m, f"no [{name}] section"
    return m.group(1)


class UninstallCleanup(unittest.TestCase):
    """#1133: uninstall must not leave the logon task or the rolled-back / staged copies behind."""

    def test_uninstall_delete_covers_every_set_aside_copy(self):
        section = uninstall_section("UninstallDelete")
        for pattern in ("*.replaced-*", "*.rolled-back-*", "*.staged-*"):
            self.assertRegex(section, rf'(?m)^Type: files; Name: "\{{app\}}\\{re.escape(pattern)}"')

    def logon_task_command(self) -> str:
        line = next(
            (l for l in uninstall_section("UninstallRun").splitlines() if 'RunOnceId: "RemoveLogonTasks"' in l), None
        )
        self.assertIsNotNone(line, "no RemoveLogonTasks entry in [UninstallRun]")
        params = re.search(r'Parameters: "(.*?)"; Flags', line).group(1)
        command = params.split("-Command ", 1)[1].strip('"')
        return command.replace('""', '"').replace("{{", "{")

    def test_logon_task_removal_is_scoped_to_footnote_tasks_in_app(self):
        command = self.logon_task_command()
        self.assertIn("FOOTNOTE_UNINSTALL_DIR", command)
        self.assertIn("'footnote-*'", command)
        self.assertIn("StartsWith($d", command)
        self.assertIn("Unregister-ScheduledTask", command)

    @unittest.skipUnless(shutil.which("powershell") or shutil.which("pwsh"), "needs PowerShell")
    def test_logon_task_filter_matches_only_footnote_tasks_in_app(self):
        app = "C:\\Users\\me\\AppData\\Local\\Programs\\Footnote One"
        tasks = [
            ("footnote-a1", app + "\\footnote.exe"),  # ours
            ("footnote-b2", app.lower() + "\\footnote.exe"),  # ours, other case
            ("footnote-e5", '"' + app.replace("\\", "/") + '/footnote.exe"'),  # ours, quoted forward slashes
            ("footnote-c3", app + "-2\\footnote.exe"),  # sibling folder with the same prefix
            ("footnote-f6", '"' + app.replace("\\", "/") + '-2/footnote.exe"'),  # sibling folder, quoted forward slashes
            ("footnote-d4", "D:\\other\\footnote.exe"),  # other install
            ("Backup-nightly", app + "\\footnote.exe"),  # unrelated name
        ]
        fakes = "; ".join(f"[pscustomobject]@{{TaskName='{n}'; Actions=@([pscustomobject]@{{Execute='{e}'}})}}" for n, e in tasks)
        script = (
            f"function Get-ScheduledTask {{ param($ErrorAction) @({fakes}) }}\n"
            "function Unregister-ScheduledTask { param($Confirm, $ErrorAction) process { Write-Output $_.TaskName } }\n"
            f"$env:FOOTNOTE_UNINSTALL_DIR = '{app}'\n" + self.logon_task_command()
        )
        exe = shutil.which("powershell") or shutil.which("pwsh")
        out = subprocess.run([exe, "-NoProfile", "-Command", script], capture_output=True, text=True, timeout=60)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(sorted(out.stdout.split()), ["footnote-a1", "footnote-b2", "footnote-e5"])

if __name__ == "__main__":
    unittest.main()
