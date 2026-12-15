#!/usr/bin/env python3
"""Unit tests for scripts/release_local.py and the hosted CI backup."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_local  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


class TestReleaseLocal(unittest.TestCase):
    def test_normalize_version(self) -> None:
        self.assertEqual(release_local.normalize_version("0.18.0"), "0.18.0")
        self.assertEqual(release_local.normalize_version("v0.18.0"), "0.18.0")
        self.assertEqual(release_local.normalize_version("  v1.2.3  "), "1.2.3")
        for bad in ("", "0.18", "0.18.0-rc.1", "v0.18.0+build", "abc"):
            with self.assertRaises(release_local.ReleaseError):
                release_local.normalize_version(bad)

    def test_extract_changelog_notes(self) -> None:
        sample = (
            "# Changelog\n\n"
            "## [Unreleased]\n\n"
            "## 0.18.0 - 2026-12-14\n\n"
            "### New\n\n"
            "- Added local release script.\n\n"
            "## 0.17.0 - 2026-12-08\n\n"
            "- Older entry.\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            changelog = Path(tmp) / "CHANGELOG.md"
            changelog.write_text(sample, encoding="utf-8")
            notes = release_local.extract_changelog_notes(changelog, "v0.18.0")
            self.assertIn("### New", notes)
            self.assertIn("- Added local release script.", notes)
            self.assertNotIn("0.17.0", notes)
            with self.assertRaises(release_local.ReleaseError):
                release_local.extract_changelog_notes(changelog, "0.99.0")

    def test_missing_key_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "does-not-exist.hex"
            fake_ok = subprocess.CompletedProcess(args=["ok"], returncode=0, stdout="", stderr="")
            with mock.patch.object(release_local, "validate_preconditions") as mocked_val:
                mocked_val.side_effect = release_local.ReleaseError(f"signing key file not found: {missing}")
                rc = release_local.main(["--dry-run", "--key-file", str(missing)])
                self.assertEqual(rc, 1)

            with self.assertRaises(release_local.ReleaseError):
                release_local.validate_preconditions(
                    ROOT,
                    missing,
                    dry_run=True,
                    runner=lambda *a, **kw: fake_ok,
                )

    def test_dry_run_succeeds_with_mocked_checks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            key_file = Path(tmp) / "release-signing-key.hex"
            key_file.write_text("placeholder", encoding="ascii")
            fake_ok = subprocess.CompletedProcess(args=["ok"], returncode=0, stdout="", stderr="")
            with mock.patch.object(release_local.subprocess, "run", return_value=fake_ok):
                rc = release_local.main(["--dry-run", "--key-file", str(key_file), "--out-dir", tmp])
            self.assertEqual(rc, 0)

    def test_gitlab_ci_backup_parity_and_guard(self) -> None:
        ci_path = ROOT / ".gitlab-ci.yml"
        backup_path = ROOT / "docs" / "gitlab-ci.hosted-backup.yml"
        self.assertTrue(backup_path.is_file(), "docs/gitlab-ci.hosted-backup.yml must exist")

        ci_text = ci_path.read_text(encoding="utf-8")
        backup_text = backup_path.read_text(encoding="utf-8")

        expected_guarded = (
            '- if: $CI_COMMIT_TAG =~ /^v[0-9]+\\.[0-9]+\\.[0-9]+$/ '
            '&& $CI_COMMIT_REF_PROTECTED == "true" && $RUN_GITLAB_RELEASE == "1"'
        )
        expected_unguarded = (
            '- if: $CI_COMMIT_TAG =~ /^v[0-9]+\\.[0-9]+\\.[0-9]+$/ '
            '&& $CI_COMMIT_REF_PROTECTED == "true"'
        )
        self.assertIn(expected_guarded, ci_text)
        self.assertNotIn(expected_guarded, backup_text)
        self.assertEqual(ci_text.replace(' && $RUN_GITLAB_RELEASE == "1"', "", 1), backup_text)

    def test_find_inno_setup_detects_per_user_localappdata(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            iscc = Path(tmp) / "Programs" / "Inno Setup 6" / "ISCC.exe"
            iscc.parent.mkdir(parents=True)
            iscc.write_bytes(b"stub")
            with mock.patch.dict("os.environ", {"LOCALAPPDATA": tmp}, clear=False):
                with mock.patch.object(
                    Path,
                    "is_file",
                    autospec=True,
                    side_effect=lambda self_p: self_p == iscc,
                ):
                    found = release_local.find_inno_setup(which_fn=lambda _: None)
            self.assertEqual(found, iscc)

    def test_publish_release_uses_posix_wiki_script_path(self) -> None:
        recorded: list[list[str]] = []

        def fake_runner(cmd, **kwargs):
            recorded.append(list(cmd))
            return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            asset = Path(tmp) / "footnote.zip"
            asset.write_bytes(b"zip")
            release_local.publish_release(
                ROOT,
                "0.18.0",
                [asset],
                "### New\n- Release\n",
                dry_run=False,
                runner=fake_runner,
            )
        self.assertGreaterEqual(len(recorded), 1)
        self.assertTrue(recorded[0][0].endswith(("bash", "bash.exe")))
        self.assertEqual(recorded[0][1:3], ["scripts/publish_wiki.sh", "v0.18.0"])
        self.assertNotIn("\\", recorded[0][1])

    def test_find_launcher_exe_honors_cargo_target_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            target_dir = Path(tmp) / "custom-target"
            launcher = target_dir / "release" / "footnote-launcher.exe"
            launcher.parent.mkdir(parents=True)
            launcher.write_bytes(b"exe")
            self.assertEqual(release_local.find_launcher_exe(root, target_dir), launcher)

    def test_collect_vcrt_dlls_falls_back_to_second_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            sys32 = Path(tmp) / "sys32"
            fallback = Path(tmp) / "installed"
            dst = Path(tmp) / "out"
            sys32.mkdir()
            fallback.mkdir()
            dst.mkdir()
            (sys32 / "vcruntime140.dll").write_bytes(b"sys")
            (fallback / "vcruntime140_1.dll").write_bytes(b"fb")
            copied = release_local.collect_vcrt_dlls(dst, search_dirs=[sys32, fallback])
            names = sorted(p.name for p in copied)
            self.assertEqual(names, ["vcruntime140.dll", "vcruntime140_1.dll"])


if __name__ == "__main__":
    unittest.main()
