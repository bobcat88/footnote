#!/usr/bin/env python3
"""Unit tests for scripts/release_local.py and the hosted CI backup."""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import flow  # noqa: E402
import github_bridge_release as bridge  # noqa: E402
import release_local  # noqa: E402
import test_github_release_job as ghjob  # noqa: E402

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
        github_attached: list[str] = []
        tag = "v0.18.0"
        gitlab = FakeGitLab(tag)

        def fake_runner(cmd, **kwargs):
            recorded.append(list(cmd))
            if cmd[0] == "glab":
                return gitlab(cmd)
            if cmd[:3] == ["gh", "release", "view"]:
                if not github_attached:
                    return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="release not found")
                return subprocess.CompletedProcess(
                    args=cmd,
                    returncode=0,
                    stdout=json.dumps({
                        "assets": [
                            {"name": name, "digest": "sha256:" + release_local.file_sha256(asset)}
                            for name in github_attached
                        ]
                    }),
                    stderr="",
                )
            if cmd[:3] == ["gh", "release", "upload"]:
                github_attached.extend(Path(p).name for p in cmd[cmd.index("--clobber") + 1 :])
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
                sleep_fn=lambda _: None,
            )
        wiki = next(c for c in recorded if "scripts/publish_wiki.sh" in c)
        # shutil.which keeps the PATHEXT case on Windows (bash.EXE) when Git is not under Program Files.
        self.assertTrue(wiki[0].lower().endswith(("bash", "bash.exe")))
        self.assertEqual(wiki[1:3], ["scripts/publish_wiki.sh", "v0.18.0"])
        self.assertNotIn("\\", wiki[1])
        # The tag is claimed before anything is published.
        self.assertLess(
            next(i for i, c in enumerate(recorded) if "PUT" in c), recorded.index(wiki)
        )
        create_cmds = [
            c
            for c in recorded
            if c[:2] == ["glab", "api"]
            and "POST" in c
            and any(a.endswith("/releases") for a in c)
        ]
        self.assertEqual(len(create_cmds), 1)
        self.assertEqual(len(gitlab.created_payloads), 1)
        self.assertEqual(gitlab.created_payloads[0]["tag_name"], tag)
        self.assertEqual(gitlab.created_payloads[0]["name"], tag)
        self.assertEqual(
            [link["name"] for link in gitlab.created_payloads[0]["assets"]["links"]],
            ["footnote.zip"],
        )
        self.assertEqual(gitlab.uploads, ["publisher.txt", "footnote.zip"])
        self.assertEqual(list(gitlab.links), ["footnote.zip"])

    def test_find_launcher_exe_honors_cargo_target_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            target_dir = Path(tmp) / "custom-target"
            launcher = target_dir / "release" / "footnote-launcher.exe"
            launcher.parent.mkdir(parents=True)
            launcher.write_bytes(b"exe")
            self.assertEqual(release_local.find_launcher_exe(root, target_dir), launcher)

    def test_find_git_bash_prefers_git_install_and_localappdata_over_wsl(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            wsl_bash = r"C:\Windows\System32\bash.exe"

            # 1. <root>/cmd/git.exe -> <root>/bin/bash.exe over WSL bash.
            git_root = base / "portable-git"
            cmd_git = git_root / "cmd" / "git.exe"
            bin_bash = git_root / "bin" / "bash.exe"
            usr_bash = git_root / "usr" / "bin" / "bash.exe"
            for p in (cmd_git, bin_bash, usr_bash):
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"")
            which = lambda name: str(cmd_git) if name == "git" else wsl_bash  # noqa: E731
            self.assertEqual(
                release_local.find_git_bash(which_fn=which, platform_name="nt", env={}),
                str(bin_bash),
            )

            # 2. Falls back to <root>/usr/bin/bash.exe when bin/bash.exe is absent.
            bin_bash.unlink()
            self.assertEqual(
                release_local.find_git_bash(which_fn=which, platform_name="nt", env={}),
                str(usr_bash),
            )

            # 3. <root>/mingw64/bin/git.exe -> <root>/bin/bash.exe.
            mingw_root = base / "mingw-git"
            mingw_git = mingw_root / "mingw64" / "bin" / "git.exe"
            mingw_bash = mingw_root / "bin" / "bash.exe"
            for p in (mingw_git, mingw_bash):
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"")
            which_mingw = lambda name: str(mingw_git) if name == "git" else wsl_bash  # noqa: E731
            self.assertEqual(
                release_local.find_git_bash(which_fn=which_mingw, platform_name="nt", env={}),
                str(mingw_bash),
            )

            # 4. %LOCALAPPDATA%/Programs/Git/bin/bash.exe when git is not on PATH.
            local_app_data = base / "localappdata"
            user_bash = local_app_data / "Programs" / "Git" / "bin" / "bash.exe"
            user_bash.parent.mkdir(parents=True, exist_ok=True)
            user_bash.write_bytes(b"")
            self.assertEqual(
                release_local.find_git_bash(
                    which_fn=lambda name: None if name == "git" else wsl_bash,
                    platform_name="nt",
                    env={"LOCALAPPDATA": str(local_app_data)},
                ),
                str(user_bash),
            )

            # 5. Unrecognized git shim dir does not probe unrelated ancestor bin\bash.exe
            #    and never falls back to WSL System32\bash.exe.
            shim_root = base / "tools"
            shim_git = shim_root / "shims" / "git.exe"
            bogus_bash = shim_root / "bin" / "bash.exe"
            for p in (shim_git, bogus_bash):
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(b"")
            orig_is_file = Path.is_file

            def fake_is_file(self: Path) -> bool:
                if str(self).startswith(r"C:\Program Files\Git"):
                    return False
                return orig_is_file(self)

            with mock.patch.object(Path, "is_file", fake_is_file):
                with self.assertRaises(release_local.ReleaseError):
                    release_local.find_git_bash(
                        which_fn=lambda name: str(shim_git) if name == "git" else wsl_bash,
                        platform_name="nt",
                        env={},
                    )
                # If a real per-user Git Bash exists, shim dir still loses to it.
                self.assertEqual(
                    release_local.find_git_bash(
                        which_fn=lambda name: str(shim_git) if name == "git" else wsl_bash,
                        platform_name="nt",
                        env={"LOCALAPPDATA": str(local_app_data)},
                    ),
                    str(user_bash),
                )

            # 6. POSIX ignores Windows candidates and falls back to which("bash") or "bash".
            self.assertEqual(
                release_local.find_git_bash(
                    which_fn=lambda name: "/usr/bin/bash" if name == "bash" else str(cmd_git),
                    platform_name="posix",
                    env={"LOCALAPPDATA": str(local_app_data)},
                ),
                "/usr/bin/bash",
            )
            self.assertEqual(
                release_local.find_git_bash(which_fn=lambda _name: None, platform_name="posix", env={}),
                "bash",
            )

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

    def test_clean_stale_artifacts_removes_old_release_files_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            out_dir.mkdir()
            stale = [
                "Footnote-Setup-0.21.0-x64.exe",
                "Footnote-Setup-0.21.0-x64.exe.sha256",
                "Footnote-Setup-0.21.0-x64.exe.sig",
                "footnote-x86_64-pc-windows-msvc-0.21.0.zip",
                "footnote-x86_64-pc-windows-msvc-0.21.0.zip.sha256",
                "ggml-vulkan.dll",
                "ggml-vulkan.dll.sig",
                "footnote-lang-cpp-x86_64-pc-windows-msvc.dll",
                "footnote-lang-cpp-x86_64-pc-windows-msvc.dll.sha256",
                "footnote-lang-cpp-x86_64-pc-windows-msvc.dll.sig",
                "sha256.sum",
            ]
            for name in stale:
                (out_dir / name).write_bytes(b"old")
            keep = out_dir / "notes.txt"
            keep.write_text("keep", encoding="utf-8")

            removed = release_local.clean_stale_artifacts(out_dir)
            self.assertEqual(sorted(p.name for p in removed), sorted(stale))
            self.assertTrue(keep.is_file())
            for name in stale:
                self.assertFalse((out_dir / name).exists())

    def test_collect_local_plugin_dlls_copies_and_skips_dry_run(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            lad = Path(tmp) / "localappdata"
            target_dir = Path(tmp) / "target"
            out_dir = Path(tmp) / "out"

            (lad / "footnote" / "gpu").mkdir(parents=True)
            (lad / "footnote" / "gpu" / "ggml-vulkan.dll").write_bytes(b"vk")
            (lad / "footnote" / "plugins" / "pdfium").mkdir(parents=True)
            (lad / "footnote" / "plugins" / "pdfium" / "pdfium.dll").write_bytes(b"pdf")
            (target_dir / "release").mkdir(parents=True)
            (target_dir / "release" / "footnote_gguf_runtime.dll").write_bytes(b"gguf")

            dry = release_local.collect_local_plugin_dlls(
                out_dir, local_app_data=lad, target_dir=target_dir, dry_run=True
            )
            self.assertEqual(dry, [])
            self.assertFalse(out_dir.exists())

            with mock.patch.dict(release_local.PREBUILT_PLUGIN_PINS, {"pdfium.dll": hashlib.sha256(b"pdf").hexdigest()}):
                copied = release_local.collect_local_plugin_dlls(
                    out_dir, local_app_data=lad, target_dir=target_dir, dry_run=False
                )
            self.assertEqual(
                sorted(p.name for p in copied),
                [
                    "footnote-gguf-runtime-x86_64-pc-windows-msvc.dll",
                    "ggml-vulkan.dll",
                    "pdfium.dll",
                ],
            )
            self.assertFalse((out_dir / "onnxruntime.dll").exists())

    def test_collect_local_plugin_dlls_finds_footnote_gguf_dll(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            lad = Path(tmp) / "localappdata"
            target_dir = Path(tmp) / "target"
            out_dir = Path(tmp) / "out"

            (lad / "footnote" / "plugins" / "gguf-runtime").mkdir(parents=True)
            (lad / "footnote" / "plugins" / "gguf-runtime" / "footnote_gguf.dll").write_bytes(b"gguf2")
            (target_dir / "release").mkdir(parents=True)

            copied = release_local.collect_local_plugin_dlls(
                out_dir, local_app_data=lad, target_dir=target_dir, dry_run=False
            )
            names = [p.name for p in copied]
            self.assertIn("footnote-gguf-runtime-x86_64-pc-windows-msvc.dll", names)
            self.assertTrue((out_dir / "footnote-gguf-runtime-x86_64-pc-windows-msvc.dll").is_file())

    def test_collect_local_plugin_dlls_finds_lang_cpp_from_release_dir_and_plugins(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            lad = Path(tmp) / "localappdata"
            target_dir = Path(tmp) / "target"
            out_dir = Path(tmp) / "out"

            (target_dir / "release").mkdir(parents=True)
            (target_dir / "release" / "footnote_lang_cpp.dll").write_bytes(b"cpp-release")

            copied = release_local.collect_local_plugin_dlls(
                out_dir, local_app_data=lad, target_dir=target_dir, dry_run=False
            )
            names = [p.name for p in copied]
            self.assertIn("footnote-lang-cpp-x86_64-pc-windows-msvc.dll", names)
            self.assertEqual(
                (out_dir / "footnote-lang-cpp-x86_64-pc-windows-msvc.dll").read_bytes(),
                b"cpp-release",
            )

        with tempfile.TemporaryDirectory() as tmp:
            lad = Path(tmp) / "localappdata"
            target_dir = Path(tmp) / "target"
            out_dir = Path(tmp) / "out"

            (target_dir / "release").mkdir(parents=True)
            plugin_dir = lad / "footnote" / "plugins" / "lang-cpp"
            plugin_dir.mkdir(parents=True)
            (plugin_dir / "footnote-lang-cpp-x86_64-pc-windows-msvc.dll").write_bytes(b"cpp-installed")

            copied = release_local.collect_local_plugin_dlls(
                out_dir, local_app_data=lad, target_dir=target_dir, dry_run=False
            )
            names = [p.name for p in copied]
            self.assertIn("footnote-lang-cpp-x86_64-pc-windows-msvc.dll", names)
            self.assertEqual(
                (out_dir / "footnote-lang-cpp-x86_64-pc-windows-msvc.dll").read_bytes(),
                b"cpp-installed",
            )

    def test_package_and_sign_includes_plugin_dlls(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            out_dir.mkdir()
            key_file = Path(tmp) / "key.hex"
            key_file.write_text("00" * 32, encoding="ascii")
            (out_dir / "footnote-x86_64-pc-windows-msvc-0.22.0.zip").write_bytes(b"zip")
            (out_dir / "pdfium.dll").write_bytes(b"pdf")

            def fake_runner(cmd, **kwargs):
                if len(cmd) > 1 and "plugins_manifest.py" in str(cmd[1]):
                    out_idx = cmd.index("--out") + 1
                    Path(cmd[out_idx]).write_text('{"format":1,"version":"0.22.0","plugins":[]}\n', encoding="utf-8")
                elif "--verify" not in cmd:
                    for idx, arg in enumerate(cmd):
                        if arg == "--file" and idx + 1 < len(cmd):
                            p = Path(cmd[idx + 1])
                            p.with_name(p.name + ".sig").write_text("sig", encoding="ascii")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            assets = release_local.package_and_sign(
                ROOT, "0.22.0", out_dir, key_file, dry_run=False, runner=fake_runner
            )
            names = {p.name for p in assets}
            self.assertIn("pdfium.dll", names)
            self.assertIn("pdfium.dll.sha256", names)
            self.assertIn("pdfium.dll.sig", names)
            self.assertIn("plugins-manifest.json", names)
            self.assertIn("plugins-manifest.json.sig", names)
            self.assertIn("sha256.sum", names)

    def test_package_and_sign_generates_plugins_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            out_dir.mkdir()
            key_file = Path(tmp) / "key.hex"
            key_file.write_text("00" * 32, encoding="ascii")
            for name in (
                "ggml-vulkan.dll",
                "pdfium.dll",
                "onnxruntime.dll",
                "footnote-lang-cpp-x86_64-pc-windows-msvc.dll",
                "footnote_gguf.dll",
                "llama.dll",
                "ggml.dll",
                "ggml-base.dll",
                "ggml-cpu-x64.dll",
            ):
                (out_dir / name).write_bytes(name.encode("ascii"))

            seen_cmds: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                seen_cmds.append(list(cmd))
                if len(cmd) >= 2 and cmd[1] == "-c":
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="0.22.0\n", stderr="")
                if len(cmd) > 1 and "plugins_manifest.py" in str(cmd[1]):
                    out_idx = cmd.index("--out") + 1
                    Path(cmd[out_idx]).write_text('{"format":1,"version":"0.22.0","plugins":[]}\n', encoding="utf-8")
                elif "--verify" not in cmd:
                    for idx, arg in enumerate(cmd):
                        if arg == "--file" and idx + 1 < len(cmd):
                            p = Path(cmd[idx + 1])
                            p.with_name(p.name + ".sig").write_text("sig", encoding="ascii")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            assets = release_local.package_and_sign(
                ROOT, "0.22.0", out_dir, key_file, dry_run=False, runner=fake_runner
            )
            names = {p.name for p in assets}
            self.assertIn("plugins-manifest.json", names)
            self.assertIn("plugins-manifest.json.sig", names)
            probe_cmds = [c for c in seen_cmds if len(c) >= 4 and c[1] == "-c"]
            self.assertTrue(
                any(Path(c[3]).name == "footnote_gguf.dll" for c in probe_cmds),
                f"expected footnote_gguf.dll probe in {probe_cmds}",
            )
            manifest_cmds = [c for c in seen_cmds if len(c) > 1 and "plugins_manifest.py" in str(c[1])]
            self.assertEqual(len(manifest_cmds), 1)
            plugin_args = [manifest_cmds[0][i + 1] for i, a in enumerate(manifest_cmds[0]) if a == "--plugin"]
            for prefix in (
                "gpu-vulkan:windows-x64:",
                "pdfium:windows-x64:",
                "onnxruntime:windows-x64:",
                "lang-cpp:windows-x64:",
                "gguf-runtime:windows-x64:",
            ):
                self.assertTrue(any(p.startswith(prefix) for p in plugin_args), f"missing {prefix} in {plugin_args}")

    def test_gguf_target_dir_uses_short_windows_path_and_respects_override(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            long_root = Path(tmp) / "deep" / "workspace" / "footnote"
            with mock.patch.object(release_local, "_is_windows", return_value=True):
                self.assertEqual(
                    release_local._gguf_target_dir(long_root, env={}),
                    Path(long_root.anchor) / ".fn-gguf",
                )
                self.assertEqual(
                    release_local._gguf_target_dir(long_root, env={"CARGO_TARGET_DIR": ""}),
                    Path(long_root.anchor) / ".fn-gguf",
                )
                custom = str(Path(tmp) / "custom-gguf")
                self.assertEqual(
                    release_local._gguf_target_dir(long_root, env={"CARGO_TARGET_DIR": custom}),
                    Path(custom),
                )
            with mock.patch.object(release_local, "_is_windows", return_value=False):
                self.assertEqual(
                    release_local._gguf_target_dir(long_root, env={}),
                    long_root / "crates" / "gguf-runtime" / "target",
                )

    def test_build_artifacts_passes_short_gguf_target_dir_and_discovers_vulkan_dll(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            out_dir = Path(tmp) / "out"
            short_target = Path(tmp) / "fn-gguf"
            (root / "crates" / "gguf-runtime").mkdir(parents=True)
            (root / "crates" / "gguf-runtime" / "Cargo.toml").write_text("[package]\nname='gguf-runtime'\n", encoding="utf-8")

            recorded: list[tuple[list[str], dict[str, str] | None]] = []

            def fake_runner(cmd, **kwargs):
                recorded.append((list(cmd), kwargs.get("env")))
                if "crates" in " ".join(cmd) and "gguf-runtime" in " ".join(cmd):
                    (short_target / "release").mkdir(parents=True, exist_ok=True)
                    (short_target / "release" / "footnote_gguf.dll").write_bytes(b"gguf-vk")
                    vk_dir = short_target / "release" / "build" / "llama-cpp-sys-2" / "out" / "bin"
                    vk_dir.mkdir(parents=True, exist_ok=True)
                    (vk_dir / "ggml-vulkan.dll").write_bytes(b"vulkan-dll")
                elif cmd[:3] == ["cargo", "build", "--locked"]:
                    exe = root / "target" / "release" / "footnote.exe"
                    exe.parent.mkdir(parents=True, exist_ok=True)
                    exe.write_bytes(b"exe")
                elif len(cmd) >= 3 and cmd[1:3] == ["plugins", "install"]:
                    return subprocess.CompletedProcess(
                        args=cmd, returncode=0, stdout="SHA-256 pinned in this engine", stderr=""
                    )
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            with mock.patch.dict("os.environ", {"VULKAN_SDK": "C:\\VulkanSDK\\1.3", "CARGO_TARGET_DIR": ""}, clear=False):
                with mock.patch.object(release_local, "_is_windows", return_value=True):
                    with mock.patch.object(release_local, "_gguf_target_dir", return_value=short_target):
                        with mock.patch.dict("os.environ", {"CARGO_TARGET_DIR": ""}, clear=False), \
                 mock.patch.object(release_local, "find_inno_setup", return_value=None):
                            built = release_local.build_artifacts(
                                root,
                                "0.28.7",
                                out_dir,
                                dry_run=False, allow_no_installer=True,
                                runner=fake_runner,
                                which_fn=lambda n: "llvm-objdump" if n == "llvm-objdump" else None,
                            )

            gguf_calls = [c for c in recorded if "gguf-runtime" in " ".join(c[0])]
            self.assertEqual(len(gguf_calls), 1)
            gguf_cmd, gguf_env = gguf_calls[0]
            self.assertIn("--features", gguf_cmd)
            self.assertIn("vulkan", gguf_cmd)
            self.assertIn("-j", gguf_cmd)
            self.assertEqual(gguf_cmd[gguf_cmd.index("-j") + 1], "1")
            self.assertIsNotNone(gguf_env)
            self.assertEqual(gguf_env["CARGO_TARGET_DIR"], str(short_target))
            self.assertEqual(gguf_env["CMAKE_BUILD_PARALLEL_LEVEL"], "1")

            built_names = {p.name for p in built}
            self.assertIn("ggml-vulkan.dll", built_names)
            self.assertIn("footnote_gguf.dll", built_names)
            self.assertIn("footnote-gguf-runtime-x86_64-pc-windows-msvc.dll", built_names)

            engine_calls = [c for c in recorded if c[0][:3] == ["cargo", "build", "--locked"]]
            self.assertEqual(len(engine_calls), 1)
            self.assertIn("--features", engine_calls[0][0])
            self.assertIn("gpu-module", engine_calls[0][0])

    def test_collect_local_plugin_dlls_prefers_gguf_target_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            lad = Path(tmp) / "localappdata"
            out_dir = Path(tmp) / "out"
            short_target = Path(tmp) / "fn-gguf"

            (short_target / "release").mkdir(parents=True)
            (short_target / "release" / "footnote_gguf.dll").write_bytes(b"short-gguf")
            default_gguf = root / "crates" / "gguf-runtime" / "target" / "release" / "footnote_gguf.dll"
            default_gguf.parent.mkdir(parents=True)
            default_gguf.write_bytes(b"default-gguf")

            with mock.patch.object(release_local, "ROOT", root):
                with mock.patch.object(release_local, "_gguf_target_dir", return_value=short_target):
                    copied = release_local.collect_local_plugin_dlls(
                        out_dir, local_app_data=lad, dry_run=False
                    )

            names = [p.name for p in copied]
            self.assertIn("footnote-gguf-runtime-x86_64-pc-windows-msvc.dll", names)
            self.assertEqual(
                (out_dir / "footnote-gguf-runtime-x86_64-pc-windows-msvc.dll").read_bytes(),
                b"short-gguf",
            )

    def test_publish_gitlab_retries_transient_error_and_resumes_idempotently(self) -> None:
        tag = "v0.30.0"
        sleeps: list[float] = []
        gitlab = FakeGitLab(tag)
        gitlab.exists = True
        gitlab.fail_once = {"b.sig"}

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            notes = root / "notes.md"
            notes.write_text("notes\n", encoding="utf-8")
            a = root / "a.zip"
            b = root / "b.sig"
            a.write_bytes(b"a")
            b.write_bytes(b"b")
            release_local._publish_gitlab_release(root, tag, [a], notes, runner=gitlab, sleep_fn=sleeps.append)
            release_local._publish_gitlab_release(
                root, tag, [a, b], notes, runner=gitlab, sleep_fn=sleeps.append
            )

        self.assertEqual(gitlab.uploads, ["a.zip", "b.sig"], "the attached a.zip is not uploaded again")
        self.assertEqual(sleeps, [2])

    def test_publish_gitlab_confirms_already_attached_after_upload_error(self) -> None:
        tag = "v0.30.0"
        sleeps: list[float] = []
        gitlab = FakeGitLab(tag)

        def fake_runner(cmd, **kwargs):
            res = gitlab(cmd)
            if "PUT" in cmd:  # the file arrived, the answer did not
                return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="connection reset")
            return res

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            notes = root / "notes.md"
            notes.write_text("notes\n", encoding="utf-8")
            a = root / "a.zip"
            a.write_bytes(b"a")
            release_local._publish_gitlab_release(
                root, tag, [a], notes, runner=fake_runner, sleep_fn=sleeps.append
            )

        self.assertEqual(gitlab.uploads, ["a.zip"])
        self.assertEqual(sleeps, [])

    def test_publish_gitlab_rejects_bad_direct_asset_url(self) -> None:
        tag = "v0.30.0"
        gitlab = FakeGitLab(tag)
        gitlab.exists = True
        gitlab.links["a.zip"] = {
            "name": "a.zip",
            "url": f"{release_local.GENERIC_PACKAGE_URL}/0.30.0/a.zip",
            "direct_asset_url": "https://gitlab.com/wrong/url/a.zip",
        }

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            notes = root / "notes.md"
            notes.write_text("notes\n", encoding="utf-8")
            a = root / "a.zip"
            a.write_bytes(b"a")
            with self.assertRaises(release_local.ReleaseError) as ctx:
                release_local._publish_gitlab_release(root, tag, [a], notes, runner=gitlab, sleep_fn=lambda _: None)
            self.assertIn("direct_asset_url mismatch", str(ctx.exception))

    def test_publish_github_batches_uploads_and_retries(self) -> None:
        tag = "v0.30.0"
        attached: set[str] = set()
        batch_sizes: list[int] = []
        sleeps: list[float] = []
        failed_once = False
        is_draft = False
        events: list[str] = []

        def fake_runner(cmd, **kwargs):
            nonlocal failed_once, is_draft
            if cmd[:3] == ["gh", "release", "view"]:
                if not events:
                    return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="release not found")
                return subprocess.CompletedProcess(
                    args=cmd,
                    returncode=0,
                    stdout=json.dumps({
                        "assets": [{"name": n, "digest": asset_digests[n]} for n in sorted(attached)],
                        "isDraft": is_draft,
                    }),
                    stderr="",
                )
            if cmd[:3] == ["gh", "release", "create"]:
                self.assertIn("--draft", cmd)
                is_draft = True
                events.append("create-draft")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")
            if cmd[:3] == ["gh", "release", "upload"]:
                files = [Path(p).name for p in cmd[cmd.index("--clobber") + 1 :]]
                batch_sizes.append(len(files))
                if not failed_once and len(attached) == 4:
                    failed_once = True
                    return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="502")
                attached.update(files)
                events.append(f"upload:{len(files)}")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")
            if cmd[:3] == ["gh", "release", "edit"]:
                self.assertIn("--draft=false", cmd)
                self.assertIn("--latest", cmd)
                is_draft = False
                events.append("publish")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")
            raise AssertionError(f"unexpected cmd: {cmd}")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            notes = root / "gh-notes.md"
            notes.write_text("notes\n", encoding="utf-8")
            assets = []
            for i in range(10):
                p = root / f"asset-{i:02d}.bin"
                p.write_bytes(b"x")
                assets.append(p)
            asset_digests = {a.name: "sha256:" + release_local.file_sha256(a) for a in assets}
            release_local._publish_github_release(
                root, tag, assets, notes, runner=fake_runner, sleep_fn=sleeps.append, batch_size=4
            )

        self.assertEqual(batch_sizes, [4, 4, 4, 2])
        self.assertEqual(sleeps, [2])
        self.assertEqual(len(attached), 10)
        self.assertEqual(events[0], "create-draft")
        self.assertEqual(events[-1], "publish")
        self.assertFalse(is_draft)

    def test_publish_github_repairs_incomplete_draft_assets(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            assets = [root / name for name in ("short", "pending", "digest", "matching", "missing")]
            for asset in assets:
                asset.write_bytes(b"content")
            good_digest = "sha256:" + release_local.file_sha256(assets[0])
            existing = [
                {"name": "short", "state": "uploaded", "size": 1, "digest": good_digest},
                {"name": "pending", "state": "starter", "size": 7, "digest": good_digest},
                {"name": "digest", "state": "uploaded", "size": 7, "digest": "sha256:wrong"},
                {"name": "matching", "state": "uploaded", "size": 7, "digest": good_digest},
            ]
            events = []

            def fake_runner(cmd, **kwargs):
                if cmd[:3] == ["gh", "release", "view"]:
                    payload = existing if "assets,isDraft" in cmd else [{"name": a.name, "digest": good_digest} for a in assets]
                    return subprocess.CompletedProcess(cmd, 0, json.dumps({"assets": payload, "isDraft": True}), "")
                if cmd[:3] == ["gh", "release", "upload"]:
                    self.assertIn("--clobber", cmd)
                    events.append([Path(p).name for p in cmd[cmd.index("--clobber") + 1:]])
                elif cmd[:3] == ["gh", "release", "edit"]:
                    events.append("publish")
                else:
                    raise AssertionError(f"unexpected cmd: {cmd}")
                return subprocess.CompletedProcess(cmd, 0, "", "")

            release_local._publish_github_release(root, "v1", assets, root / "notes", runner=fake_runner)
            self.assertEqual(events, [["short", "pending", "digest", "missing"], "publish"])

    def test_build_artifacts_uses_ninja_and_retries_on_windows_vulkan(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            out_dir = Path(tmp) / "out"
            short_target = Path(tmp) / "fn-gguf"
            (root / "crates" / "gguf-runtime").mkdir(parents=True)
            (root / "crates" / "gguf-runtime" / "Cargo.toml").write_text("[package]\nname='gguf-runtime'\n", encoding="utf-8")

            gguf_attempts = 0
            recorded: list[tuple[list[str], dict[str, str] | None]] = []

            def fake_runner(cmd, **kwargs):
                nonlocal gguf_attempts
                recorded.append((list(cmd), kwargs.get("env")))
                if "gguf-runtime" in " ".join(cmd):
                    gguf_attempts += 1
                    if gguf_attempts == 1:
                        return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="transient")
                    (short_target / "release").mkdir(parents=True, exist_ok=True)
                    (short_target / "release" / "footnote_gguf.dll").write_bytes(b"gguf-vk")
                    vk_dir = short_target / "release" / "build" / "llama-cpp-sys-2" / "out" / "bin"
                    vk_dir.mkdir(parents=True, exist_ok=True)
                    (vk_dir / "ggml-vulkan.dll").write_bytes(b"vk")
                elif cmd[:3] == ["cargo", "build", "--locked"]:
                    exe = root / "target" / "release" / "footnote.exe"
                    exe.parent.mkdir(parents=True, exist_ok=True)
                    exe.write_bytes(b"exe")
                elif len(cmd) >= 3 and cmd[1:3] == ["plugins", "install"]:
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="SHA-256 pinned in this engine", stderr="")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            with mock.patch.dict("os.environ", {"VULKAN_SDK": r"C:\VulkanSDK\1.4", "CARGO_TARGET_DIR": ""}, clear=False), \
                 mock.patch.object(release_local, "_is_windows", return_value=True), \
                 mock.patch.object(release_local, "_gguf_target_dir", return_value=short_target), \
                 mock.patch.object(release_local, "find_inno_setup", return_value=None):
                release_local.build_artifacts(
                    root,
                    "0.32.0",
                    out_dir,
                    dry_run=False, allow_no_installer=True,
                    runner=fake_runner,
                    which_fn=lambda name: (
                        r"C:\bin\ninja.exe" if name in ("ninja", "ninja.exe")
                        else ("llvm-objdump" if name == "llvm-objdump" else None)
                    ),
                )

            gguf_calls = [c for c in recorded if "gguf-runtime" in " ".join(c[0])]
            self.assertEqual(len(gguf_calls), 2)
            for cmd, env in gguf_calls:
                self.assertNotIn("-j", cmd)
                self.assertEqual(env["CMAKE_GENERATOR"], "Ninja")
                self.assertNotIn("CMAKE_BUILD_PARALLEL_LEVEL", env)

    def test_build_artifacts_fails_closed_without_allow_missing_plugins(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            out_dir = Path(tmp) / "out"
            (root / "crates" / "lang-cpp").mkdir(parents=True)
            (root / "crates" / "lang-cpp" / "Cargo.toml").write_text("[package]\nname='lang-cpp'\n", encoding="utf-8")

            def fake_runner(cmd, **kwargs):
                if "lang-cpp" in " ".join(cmd):
                    return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="boom")
                exe = root / "target" / "release" / "footnote.exe"
                exe.parent.mkdir(parents=True, exist_ok=True)
                exe.write_bytes(b"exe")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            with mock.patch.dict("os.environ", {"CARGO_TARGET_DIR": ""}, clear=False), \
                 mock.patch.object(release_local, "find_inno_setup", return_value=None):
                with self.assertRaises(release_local.ReleaseError):
                    release_local.build_artifacts(
                        root, "0.32.0", out_dir, dry_run=False, allow_no_installer=True, allow_missing_plugins=False, runner=fake_runner, which_fn=lambda _: None
                    )
                recorded_cmds: list[list[str]] = []

                def recording_runner(cmd, **kwargs):
                    recorded_cmds.append(list(cmd))
                    return fake_runner(cmd, **kwargs)

                built = release_local.build_artifacts(
                    root,
                    "0.32.0",
                    out_dir,
                    dry_run=False,
                    allow_no_installer=True,
                    allow_missing_plugins=True,
                    runner=recording_runner,
                    which_fn=lambda n: "llvm-objdump" if n == "llvm-objdump" else None,
                )
            self.assertTrue(any(p.name.endswith(".zip") for p in built))
            engine_calls = [c for c in recorded_cmds if c[:3] == ["cargo", "build", "--locked"]]
            self.assertEqual(len(engine_calls), 1)
            self.assertIn("--features", engine_calls[0])
            self.assertIn("llama", engine_calls[0])

    def test_launcher_needs_npm_ci(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            launcher = Path(tmp)
            self.assertTrue(release_local._launcher_needs_npm_ci(launcher))
            bin_path = launcher / "node_modules" / ".bin" / "tauri.cmd"
            bin_path.parent.mkdir(parents=True)
            bin_path.write_text("stub", encoding="ascii")
            lock = launcher / "package-lock.json"
            inst = launcher / "node_modules" / ".package-lock.json"
            lock.write_text("{}", encoding="ascii")
            inst.write_text("{}", encoding="ascii")
            import os
            os.utime(lock, (1000, 1000))
            os.utime(inst, (2000, 2000))
            self.assertFalse(release_local._launcher_needs_npm_ci(launcher))
            os.utime(lock, (3000, 3000))
            self.assertTrue(release_local._launcher_needs_npm_ci(launcher))

    def test_verify_built_engine_objdump_and_gpu_pin(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "footnote.exe"
            exe.write_bytes(b"mz")

            def bad_objdump(cmd, **kwargs):
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="    DLL Name: ggml-base.dll\n", stderr="")

            with self.assertRaises(release_local.ReleaseError):
                release_local.verify_built_engine(
                    exe, vulkan_enabled=False, which_fn=lambda n: "llvm-objdump" if n == "llvm-objdump" else None, runner=bad_objdump
                )

            def good_objdump_bad_pin(cmd, **kwargs):
                if cmd[0] == "llvm-objdump":
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="    DLL Name: KERNEL32.dll\n", stderr="")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="no pin here\n", stderr="")

            with self.assertRaises(release_local.ReleaseError):
                release_local.verify_built_engine(
                    exe, vulkan_enabled=True, which_fn=lambda n: "llvm-objdump" if n == "llvm-objdump" else None, runner=good_objdump_bad_pin
                )

            def good_all(cmd, **kwargs):
                if cmd[0] == "llvm-objdump":
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="    DLL Name: KERNEL32.dll\n", stderr="")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="SHA-256 pinned in this engine\n", stderr="")

            release_local.verify_built_engine(
                exe, vulkan_enabled=True, which_fn=lambda n: "llvm-objdump" if n == "llvm-objdump" else None, runner=good_all
            )

            with mock.patch.object(release_local, "_find_llvm_objdump", return_value=None):
                with self.assertRaisesRegex(release_local.ReleaseError, "llvm-objdump"):
                    release_local.verify_built_engine(exe, vulkan_enabled=False, runner=good_all)

    def test_publish_gitlab_parallel_uploads_and_retries(self) -> None:
        tag = "v0.32.0"
        gitlab = FakeGitLab(tag)
        gitlab.exists = True
        gitlab.fail_once = {"a2.bin"}

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            notes = root / "notes.md"
            notes.write_text("notes\n", encoding="utf-8")
            assets = []
            for i in range(6):
                p = root / f"a{i}.bin"
                p.write_bytes(b"x")
                assets.append(p)
            release_local._publish_gitlab_release(
                root, tag, assets, notes, runner=gitlab, sleep_fn=lambda _: None, max_workers=4
            )
        self.assertEqual(len(gitlab.links), 6)
        self.assertEqual(gitlab.fail_once, set())

    def test_install_built_locally_reuses_install_local(self) -> None:
        import install_local

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            engine = root / "footnote.exe"
            launcher = root / "footnote-launcher.exe"
            dest = root / "installed"
            engine.write_bytes(b"e")
            launcher.write_bytes(b"l")
            with mock.patch.object(install_local, "verify_installed") as m_verify:
                installed = release_local.install_built_locally(
                    ROOT, engine, launcher, expect_gpu_module=True, install_dir=dest
                )
            self.assertEqual([p.name for p in installed], ["footnote.exe", "footnote-launcher.exe"])
            m_verify.assert_called_once_with(dest / "footnote.exe", expect_gpu_module=True)

    def test_verify_gguf_runtime_versions_accepts_matching_dlls(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            out_dir.mkdir()
            direct = out_dir / "footnote_gguf.dll"
            named = out_dir / "footnote-gguf-runtime-x86_64-pc-windows-msvc.dll"
            direct.write_bytes(b"direct")
            named.write_bytes(b"named")
            probed: list[str] = []

            def fake_runner(cmd, **kwargs):
                probed.append(Path(cmd[3]).name)
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="0.31.1\n", stderr="")

            result = release_local.verify_gguf_runtime_versions(out_dir, "0.31.1", runner=fake_runner)

        self.assertEqual(probed, [direct.name, named.name])
        self.assertEqual([(p.name, v) for p, v in result], [(direct.name, "0.31.1"), (named.name, "0.31.1")])

    def test_verify_gguf_runtime_versions_rejects_zero_version(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            out_dir.mkdir()
            (out_dir / "footnote_gguf.dll").write_bytes(b"stale")

            def fake_runner(cmd, **kwargs):
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="0.0.0\n", stderr="")

            with self.assertRaises(release_local.ReleaseError) as ctx:
                release_local.verify_gguf_runtime_versions(out_dir, "0.31.1", runner=fake_runner)
            self.assertIn("0.0.0", str(ctx.exception))

    def test_verify_gguf_runtime_versions_rejects_mismatched_version(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            out_dir.mkdir()
            (out_dir / "footnote_gguf.dll").write_bytes(b"old")

            def fake_runner(cmd, **kwargs):
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="0.31.0\n", stderr="")

            with self.assertRaises(release_local.ReleaseError) as ctx:
                release_local.verify_gguf_runtime_versions(out_dir, "0.31.1", runner=fake_runner)
            self.assertIn("mismatch", str(ctx.exception))

    def test_verify_gguf_runtime_versions_propagates_probe_failure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            out_dir.mkdir()
            (out_dir / "footnote_gguf.dll").write_bytes(b"broken")

            def fake_runner(cmd, **kwargs):
                return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="DLL load failed")

            with self.assertRaises(release_local.ReleaseError) as ctx:
                release_local.verify_gguf_runtime_versions(out_dir, "0.31.1", runner=fake_runner)
            self.assertIn("DLL load failed", str(ctx.exception))

    def test_package_and_sign_aborts_before_signing_on_stale_gguf_version(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            out_dir.mkdir()
            key_file = Path(tmp) / "key.hex"
            key_file.write_text("00" * 32, encoding="ascii")
            (out_dir / "footnote_gguf.dll").write_bytes(b"stale")
            seen_cmds: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                seen_cmds.append(list(cmd))
                if len(cmd) >= 2 and cmd[1] == "-c":
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="0.0.0\n", stderr="")
                raise AssertionError(f"should not run after stale GGUF check: {cmd}")

            with self.assertRaises(release_local.ReleaseError) as ctx:
                release_local.package_and_sign(
                    ROOT, "0.31.1", out_dir, key_file, dry_run=False, runner=fake_runner
                )
            self.assertIn("0.0.0", str(ctx.exception))
            self.assertEqual(len(seen_cmds), 1)
            created = sorted(p.name for p in out_dir.iterdir())
            self.assertEqual(created, ["footnote_gguf.dll"])

    def test_refresh_local_installed_plugins_uses_signed_artifacts_offline(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            engine = root / "footnote.exe"
            engine.write_bytes(b"e")
            out_dir = root / "out"
            out_dir.mkdir()
            for name in ("footnote_gguf.dll", "ggml-base.dll", "pdfium.dll"):
                (out_dir / name).write_bytes(b"bin")
                (out_dir / f"{name}.sig").write_text("sig", encoding="ascii")
            listing = {
                "plugins": [
                    {
                        "id": "gguf-runtime",
                        "installed": True,
                        "needs_upgrade": True,
                        "policy": {"action": "allow"},
                        "files": ["footnote_gguf.dll", "ggml-base.dll"],
                    },
                    {
                        "id": "pdfium",
                        "installed": True,
                        "needs_upgrade": False,
                        "policy": {"action": "allow"},
                        "files": ["pdfium.dll"],
                    },
                    {
                        "id": "pdfium-new",
                        "installed": False,
                        "needs_upgrade": False,
                        "policy": {"action": "allow"},
                        "files": ["pdfium.dll"],
                    },
                    {
                        "id": "lang-cpp",
                        "installed": True,
                        "needs_upgrade": True,
                        "policy": {"action": "forbid"},
                        "files": ["lang-cpp.dll"],
                    },
                    {
                        "id": "onnxruntime",
                        "installed": True,
                        "needs_upgrade": True,
                        "policy": {"error": "bad policy"},
                        "files": ["onnxruntime.dll"],
                    },
                    {
                        "id": "gpu-vulkan",
                        "installed": True,
                        "enabled": False,
                        "needs_upgrade": True,
                        "policy": {"action": "allow"},
                        "files": ["ggml-vulkan.dll"],
                    },
                ]
            }
            calls: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                calls.append(list(cmd))
                if cmd[1:] == ["plugins", "list"]:
                    return subprocess.CompletedProcess(cmd, 0, json.dumps(listing), "")
                return subprocess.CompletedProcess(cmd, 0, "{}", "")

            refreshed = release_local.refresh_local_installed_plugins(
                engine, out_dir, runner=fake_runner
            )
            self.assertEqual(refreshed, ["gguf-runtime"])
            self.assertEqual(calls[0], [str(engine), "plugins", "list"])
            self.assertEqual(calls[1], [str(engine), "gpu", "restart"])
            self.assertEqual(
                calls[2],
                [
                    str(engine),
                    "plugins",
                    "install",
                    "gguf-runtime",
                    "--yes",
                    "--from",
                    str(out_dir / "footnote_gguf.dll"),
                    "--sig",
                    str(out_dir / "footnote_gguf.dll.sig"),
                ],
            )
            self.assertEqual(len(calls), 3)

    def test_refresh_local_installed_plugins_skips_missing_signed_assets(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            engine = root / "footnote.exe"
            engine.write_bytes(b"e")
            out_dir = root / "out"
            out_dir.mkdir()
            (out_dir / "pdfium.dll").write_bytes(b"bin")
            # Missing pdfium.dll.sig
            listing = {
                "plugins": [
                    {
                        "id": "pdfium",
                        "installed": True,
                        "needs_upgrade": True,
                        "policy": {"action": "allow"},
                        "files": ["pdfium.dll"],
                    }
                ]
            }
            calls: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                calls.append(list(cmd))
                return subprocess.CompletedProcess(cmd, 0, json.dumps(listing), "")

            refreshed = release_local.refresh_local_installed_plugins(
                engine, out_dir, runner=fake_runner
            )
            self.assertEqual(refreshed, [])
            self.assertEqual(len(calls), 1)

    def test_build_artifacts_cpu_only_gguf_passes_llama_feature(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            out_dir = Path(tmp) / "out"
            short_target = Path(tmp) / "fn-gguf"
            (root / "crates" / "gguf-runtime").mkdir(parents=True)
            (root / "crates" / "gguf-runtime" / "Cargo.toml").write_text(
                "[package]\nname='gguf-runtime'\n", encoding="utf-8"
            )

            recorded: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                recorded.append(list(cmd))
                if "gguf-runtime" in " ".join(cmd):
                    (short_target / "release").mkdir(parents=True, exist_ok=True)
                    (short_target / "release" / "footnote_gguf.dll").write_bytes(b"gguf-cpu")
                    out_base = short_target / "release" / "build" / "llama-cpp-sys-2-cpu" / "out"
                    (out_base / "bin").mkdir(parents=True, exist_ok=True)
                    (out_base / "backends").mkdir(parents=True, exist_ok=True)
                    for name in ("llama.dll", "ggml.dll", "ggml-base.dll"):
                        (out_base / "bin" / name).write_bytes(name.encode("ascii"))
                    (out_base / "backends" / "ggml-cpu-x64.dll").write_bytes(b"cpu")
                elif cmd[:3] == ["cargo", "build", "--locked"]:
                    exe = root / "target" / "release" / "footnote.exe"
                    exe.parent.mkdir(parents=True, exist_ok=True)
                    exe.write_bytes(b"exe")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            with mock.patch.dict("os.environ", {"VULKAN_SDK": "", "CARGO_TARGET_DIR": ""}, clear=False), \
                 mock.patch.object(release_local, "_gguf_target_dir", return_value=short_target), \
                 mock.patch.object(release_local, "find_inno_setup", return_value=None):
                built = release_local.build_artifacts(
                    root,
                    "0.35.0",
                    out_dir,
                    dry_run=False, allow_no_installer=True,
                    runner=fake_runner,
                    which_fn=lambda n: "llvm-objdump" if n == "llvm-objdump" else None,
                )

            built_names = {p.name for p in built}
            self.assertIn("footnote_gguf.dll", built_names)
            self.assertIn("llama.dll", built_names)
            self.assertIn("ggml.dll", built_names)
            self.assertIn("ggml-base.dll", built_names)
            self.assertIn("ggml-cpu-x64.dll", built_names)
            self.assertNotIn("ggml-vulkan.dll", built_names)

            engine_calls = [c for c in recorded if c[:3] == ["cargo", "build", "--locked"]]
            self.assertEqual(len(engine_calls), 1)
            self.assertIn("--features", engine_calls[0])
            self.assertIn("llama", engine_calls[0])
            self.assertNotIn("gpu-module", engine_calls[0])

    def test_build_artifacts_cpu_fallback_uses_llama_and_skips_stale_vulkan(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            out_dir = Path(tmp) / "out"
            short_target = Path(tmp) / "fn-gguf"
            (root / "crates" / "gguf-runtime").mkdir(parents=True)
            (root / "crates" / "gguf-runtime" / "Cargo.toml").write_text(
                "[package]\nname='gguf-runtime'\n", encoding="utf-8"
            )

            recorded: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                recorded.append(list(cmd))
                if "gguf-runtime" in " ".join(cmd):
                    if "--features" in cmd and "vulkan" in cmd:
                        stale_vk = short_target / "release" / "build" / "llama-cpp-sys-2-vk" / "out" / "bin"
                        stale_vk.mkdir(parents=True, exist_ok=True)
                        (stale_vk / "ggml-vulkan.dll").write_bytes(b"stale-vk")
                        return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="vk failed")
                    (short_target / "release").mkdir(parents=True, exist_ok=True)
                    (short_target / "release" / "footnote_gguf.dll").write_bytes(b"gguf-cpu")
                    out_base = short_target / "release" / "build" / "llama-cpp-sys-2-cpu" / "out"
                    (out_base / "bin").mkdir(parents=True, exist_ok=True)
                    (out_base / "backends").mkdir(parents=True, exist_ok=True)
                    (out_base / "backends" / "ggml-cpu-x64.dll").write_bytes(b"cpu")
                elif cmd[:3] == ["cargo", "build", "--locked"]:
                    exe = root / "target" / "release" / "footnote.exe"
                    exe.parent.mkdir(parents=True, exist_ok=True)
                    exe.write_bytes(b"exe")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            with mock.patch.dict("os.environ", {"VULKAN_SDK": r"C:\VulkanSDK\1.4", "CARGO_TARGET_DIR": ""}, clear=False), \
                 mock.patch.object(release_local, "_gguf_target_dir", return_value=short_target), \
                 mock.patch.object(release_local, "find_inno_setup", return_value=None):
                built = release_local.build_artifacts(
                    root,
                    "0.35.0",
                    out_dir,
                    dry_run=False, allow_no_installer=True,
                    allow_missing_plugins=True,
                    runner=fake_runner,
                    which_fn=lambda n: "llvm-objdump" if n == "llvm-objdump" else None,
                )

            self.assertNotIn("ggml-vulkan.dll", {p.name for p in built})
            engine_calls = [c for c in recorded if c[:3] == ["cargo", "build", "--locked"]]
            self.assertEqual(len(engine_calls), 1)
            self.assertIn("--features", engine_calls[0])
            self.assertIn("llama", engine_calls[0])
            self.assertNotIn("gpu-module", engine_calls[0])

    def test_build_artifacts_prefers_active_gguf_target_and_newest_out_backends(self) -> None:
        import os

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            out_dir = Path(tmp) / "out"
            short_target = Path(tmp) / "fn-gguf"
            (root / "crates" / "gguf-runtime").mkdir(parents=True)
            (root / "crates" / "gguf-runtime" / "Cargo.toml").write_text(
                "[package]\nname='gguf-runtime'\n", encoding="utf-8"
            )

            # Older hash under the active gguf_target (even includes a stale ggml-vulkan.dll).
            old_out = short_target / "release" / "build" / "llama-cpp-sys-2-aaa-old" / "out"
            (old_out / "bin").mkdir(parents=True)
            (old_out / "backends").mkdir(parents=True)
            (old_out / "bin" / "llama.dll").write_bytes(b"llama-old")
            (old_out / "bin" / "ggml-vulkan.dll").write_bytes(b"vk-old")
            (old_out / "backends" / "ggml-cpu-old.dll").write_bytes(b"cpu-old")
            os.utime(old_out / "backends", (1000, 1000))

            # Newer hash under the active gguf_target (CPU-only).
            new_out = short_target / "release" / "build" / "llama-cpp-sys-2-zzz-new" / "out"
            (new_out / "bin").mkdir(parents=True)
            (new_out / "backends").mkdir(parents=True)
            (new_out / "bin" / "llama.dll").write_bytes(b"llama-new")
            (new_out / "bin" / "ggml.dll").write_bytes(b"ggml-new")
            (new_out / "bin" / "ggml-base.dll").write_bytes(b"base-new")
            (new_out / "backends" / "ggml-cpu-new.dll").write_bytes(b"cpu-new")
            os.utime(new_out / "backends", (2000, 2000))

            # Even newer hash under the fallback root — must NOT be chosen over active gguf_target.
            fallback_out = (
                root / "crates" / "gguf-runtime" / "target" / "release" / "build" / "llama-cpp-sys-2-fallback" / "out"
            )
            (fallback_out / "bin").mkdir(parents=True)
            (fallback_out / "backends").mkdir(parents=True)
            (fallback_out / "bin" / "llama.dll").write_bytes(b"llama-fallback")
            (fallback_out / "backends" / "ggml-cpu-fallback.dll").write_bytes(b"cpu-fallback")
            os.utime(fallback_out / "backends", (9000, 9000))

            recorded: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                recorded.append(list(cmd))
                if "gguf-runtime" in " ".join(cmd):
                    (short_target / "release").mkdir(parents=True, exist_ok=True)
                    (short_target / "release" / "footnote_gguf.dll").write_bytes(b"gguf-new")
                elif cmd[:3] == ["cargo", "build", "--locked"]:
                    exe = root / "target" / "release" / "footnote.exe"
                    exe.parent.mkdir(parents=True, exist_ok=True)
                    exe.write_bytes(b"exe")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            with mock.patch.dict("os.environ", {"VULKAN_SDK": "", "CARGO_TARGET_DIR": ""}, clear=False), \
                 mock.patch.object(release_local, "_gguf_target_dir", return_value=short_target), \
                 mock.patch.object(release_local, "find_inno_setup", return_value=None):
                built = release_local.build_artifacts(
                    root,
                    "0.35.0",
                    out_dir,
                    dry_run=False, allow_no_installer=True,
                    runner=fake_runner,
                    which_fn=lambda n: "llvm-objdump" if n == "llvm-objdump" else None,
                )

            built_names = {p.name for p in built}
            self.assertIn("ggml-cpu-new.dll", built_names)
            self.assertNotIn("ggml-cpu-old.dll", built_names)
            self.assertNotIn("ggml-cpu-fallback.dll", built_names)
            self.assertNotIn("ggml-vulkan.dll", built_names)
            self.assertEqual((out_dir / "llama.dll").read_bytes(), b"llama-new")

            engine_calls = [c for c in recorded if c[:3] == ["cargo", "build", "--locked"]]
            self.assertEqual(len(engine_calls), 1)
            self.assertIn("--features", engine_calls[0])
            self.assertIn("llama", engine_calls[0])
            self.assertNotIn("gpu-module", engine_calls[0])

    def test_main_collects_local_plugin_dlls_only_on_skip_build(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            key_file = Path(tmp) / "key.hex"
            key_file.write_text("00" * 32, encoding="ascii")
            out_dir = Path(tmp) / "out"
            lad = Path(tmp) / "localappdata"
            (lad / "footnote" / "gpu").mkdir(parents=True)
            (lad / "footnote" / "gpu" / "ggml-vulkan.dll").write_bytes(b"stale-vk")
            (lad / "footnote" / "plugins" / "gguf-runtime").mkdir(parents=True)
            (lad / "footnote" / "plugins" / "gguf-runtime" / "ggml-cpu-stale.dll").write_bytes(b"stale-cpu")

            base_args = [
                "--version", "0.35.0",
                "--key-file", str(key_file),
                "--out-dir", str(out_dir),
                "--skip-publish",
            ]

            with mock.patch.dict("os.environ", {"LOCALAPPDATA": str(lad)}, clear=False), \
                 mock.patch.object(release_local, "workspace_version", return_value="0.35.0"), \
                 mock.patch.object(release_local, "check_release_tools"), \
                 mock.patch.object(release_local, "validate_preconditions"), \
                 mock.patch.object(release_local, "extract_changelog_notes", return_value="notes\n"), \
                 mock.patch.object(release_local, "build_artifacts", return_value=[]) as m_build, \
                 mock.patch.object(release_local, "require_prebuilt_plugins"), \
                 mock.patch.object(release_local, "package_and_sign", return_value=[]):
                rc_fresh = release_local.main(base_args)
                self.assertEqual(rc_fresh, 0)
                m_build.assert_called_once()
                self.assertFalse((out_dir / "ggml-vulkan.dll").exists())
                self.assertFalse((out_dir / "ggml-cpu-stale.dll").exists())

                rc_skip = release_local.main([*base_args, "--skip-build"])
                self.assertEqual(rc_skip, 1, "the empty build recorded nothing to reuse")
                m_build.assert_called_once()
                self.assertFalse((out_dir / "ggml-vulkan.dll").exists())
                self.assertFalse((out_dir / "ggml-cpu-stale.dll").exists())

            out_dir_no_plugins = Path(tmp) / "out-no-plugins"
            with mock.patch.dict("os.environ", {"LOCALAPPDATA": str(lad)}, clear=False), \
                 mock.patch.object(release_local, "workspace_version", return_value="0.35.0"), \
                 mock.patch.object(release_local, "check_release_tools"), \
                 mock.patch.object(release_local, "validate_preconditions"), \
                 mock.patch.object(release_local, "extract_changelog_notes", return_value="notes\n"), \
                 mock.patch.object(release_local, "build_artifacts", return_value=[]) as m_build2, \
                 mock.patch.object(release_local, "package_and_sign", return_value=[]):
                rc_no_plugins = release_local.main([
                    "--version", "0.35.0",
                    "--key-file", str(key_file),
                    "--out-dir", str(out_dir_no_plugins),
                    "--skip-publish",
                    "--skip-build",
                    "--no-plugins",
                ])
                self.assertEqual(rc_no_plugins, 1)
                m_build2.assert_not_called()
                self.assertFalse((out_dir_no_plugins / "ggml-vulkan.dll").exists())

    def test_main_without_skip_build_collects_prebuilt_plugins_after_build_before_package(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            key_file = Path(tmp) / "key.hex"
            key_file.write_text("00" * 32, encoding="ascii")
            out_dir = Path(tmp) / "out"
            lad = Path(tmp) / "localappdata"
            (lad / "footnote" / "plugins" / "pdfium").mkdir(parents=True)
            (lad / "footnote" / "plugins" / "pdfium" / "pdfium.dll").write_bytes(b"pdf-prebuilt")
            (lad / "footnote" / "plugins" / "onnxruntime").mkdir(parents=True)
            (lad / "footnote" / "plugins" / "onnxruntime" / "onnxruntime.dll").write_bytes(b"ort-prebuilt")
            (lad / "footnote" / "gpu").mkdir(parents=True)
            (lad / "footnote" / "gpu" / "ggml-vulkan.dll").write_bytes(b"stale-vk")
            (lad / "footnote" / "plugins" / "gguf-runtime").mkdir(parents=True)
            (lad / "footnote" / "plugins" / "gguf-runtime" / "footnote_gguf.dll").write_bytes(b"stale-gguf")
            (lad / "footnote" / "plugins" / "lang-cpp").mkdir(parents=True)
            (lad / "footnote" / "plugins" / "lang-cpp" / "footnote-lang-cpp-x86_64-pc-windows-msvc.dll").write_bytes(
                b"stale-cpp"
            )

            call_order: list[str] = []
            real_collect = release_local.collect_local_plugin_dlls

            def fake_build(root, version, out_path, **kwargs):
                call_order.append("build_artifacts")
                out_path.mkdir(parents=True, exist_ok=True)
                (out_path / "footnote-gguf-runtime-x86_64-pc-windows-msvc.dll").write_bytes(b"fresh-gguf")
                (out_path / "footnote-lang-cpp-x86_64-pc-windows-msvc.dll").write_bytes(b"fresh-cpp")
                return []

            def spy_collect(out_path, **kwargs):
                call_order.append("collect_local_plugin_dlls")
                self.assertTrue(kwargs.get("prebuilt_only"))
                return real_collect(out_path, **kwargs)

            def fake_package(root, version, out_path, kf, **kwargs):
                call_order.append("package_and_sign")
                self.assertTrue((out_path / "pdfium.dll").is_file())
                self.assertTrue((out_path / "onnxruntime.dll").is_file())
                self.assertEqual((out_path / "pdfium.dll").read_bytes(), b"pdf-prebuilt")
                self.assertEqual((out_path / "onnxruntime.dll").read_bytes(), b"ort-prebuilt")
                self.assertEqual(
                    (out_path / "footnote-gguf-runtime-x86_64-pc-windows-msvc.dll").read_bytes(),
                    b"fresh-gguf",
                )
                self.assertEqual(
                    (out_path / "footnote-lang-cpp-x86_64-pc-windows-msvc.dll").read_bytes(),
                    b"fresh-cpp",
                )
                self.assertFalse((out_path / "ggml-vulkan.dll").exists())
                self.assertFalse((out_path / "footnote_gguf.dll").exists())
                return []

            base_args = [
                "--version", "0.35.0",
                "--key-file", str(key_file),
                "--out-dir", str(out_dir),
                "--skip-publish",
            ]
            pins = {
                "pdfium.dll": hashlib.sha256(b"pdf-prebuilt").hexdigest(),
                "onnxruntime.dll": hashlib.sha256(b"ort-prebuilt").hexdigest(),
            }
            with mock.patch.dict("os.environ", {"LOCALAPPDATA": str(lad)}, clear=False), \
                 mock.patch.dict(release_local.PREBUILT_PLUGIN_PINS, pins), \
                 mock.patch.object(release_local, "workspace_version", return_value="0.35.0"), \
                 mock.patch.object(release_local, "check_release_tools"), \
                 mock.patch.object(release_local, "validate_preconditions"), \
                 mock.patch.object(release_local, "extract_changelog_notes", return_value="notes\n"), \
                 mock.patch.object(release_local, "build_artifacts", side_effect=fake_build), \
                 mock.patch.object(release_local, "require_prebuilt_plugins"), \
                 mock.patch.object(release_local, "collect_local_plugin_dlls", side_effect=spy_collect), \
                 mock.patch.object(release_local, "package_and_sign", side_effect=fake_package):
                rc = release_local.main(base_args)
                self.assertEqual(rc, 0)
            self.assertEqual(call_order, ["build_artifacts", "collect_local_plugin_dlls", "package_and_sign"])

            out_no_plugins = Path(tmp) / "out-no-plugins"
            with mock.patch.dict("os.environ", {"LOCALAPPDATA": str(lad)}, clear=False), \
                 mock.patch.object(release_local, "workspace_version", return_value="0.35.0"), \
                 mock.patch.object(release_local, "check_release_tools"), \
                 mock.patch.object(release_local, "validate_preconditions"), \
                 mock.patch.object(release_local, "extract_changelog_notes", return_value="notes\n"), \
                 mock.patch.object(release_local, "build_artifacts", return_value=[]), \
                 mock.patch.object(release_local, "collect_local_plugin_dlls") as m_collect, \
                 mock.patch.object(release_local, "require_prebuilt_plugins"), \
                 mock.patch.object(release_local, "package_and_sign", return_value=[]):
                rc_no = release_local.main([
                    "--version", "0.35.0",
                    "--key-file", str(key_file),
                    "--out-dir", str(out_no_plugins),
                    "--skip-publish",
                    "--no-plugins",
                ])
                self.assertEqual(rc_no, 0)
                m_collect.assert_not_called()

    def test_clean_stale_artifacts_removes_so_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            for name in ("libfootnote_gguf.so", "libfootnote_gguf.so.sig", "keep.txt"):
                (out / name).write_bytes(b"x")
            removed = release_local.clean_stale_artifacts(out)
            self.assertEqual([p.name for p in removed], ["libfootnote_gguf.so", "libfootnote_gguf.so.sig"])
            self.assertTrue((out / "keep.txt").is_file())

    def test_plugin_manifest_specs_include_linux_plugins(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            for name in (
                "footnote-lang-cpp-x86_64-unknown-linux-gnu.so",
                "libfootnote_gguf.so",
                "libllama.so",
                "libggml.so",
                "libggml-base.so",
                "libggml-cpu-haswell.so",
            ):
                (out / name).write_bytes(b"so")
            specs = release_local._plugin_manifest_specs(out)
            self.assertIn(f"lang-cpp:linux-x64:{out / 'footnote-lang-cpp-x86_64-unknown-linux-gnu.so'}", specs)
            self.assertIn(f"gguf-runtime:linux-x64:{out / 'libfootnote_gguf.so'}", specs)
            self.assertIn(f"gguf-runtime:linux-x64:{out / 'libllama.so'}", specs)
            self.assertIn(f"gguf-runtime:linux-x64:{out / 'libggml-cpu-haswell.so'}", specs)

    def test_win_to_wsl_path_and_build_linux_plugins(self) -> None:
        self.assertEqual(
            release_local._win_to_wsl_path(Path(r"D:\Projets\Footnote")),
            "/mnt/d/Projets/Footnote",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "repo"
            out = Path(tmp) / "out"
            root.mkdir()
            calls: list[list[str]] = []

            def fake_runner(cmd, **kwargs):
                calls.append(list(cmd))
                out.mkdir(parents=True, exist_ok=True)
                (out / "libfootnote_gguf.so").write_bytes(b"elf")
                (out / "libggml-cpu-x64.so").write_bytes(b"elf")
                (out / "footnote-lang-cpp-x86_64-unknown-linux-gnu.so").write_bytes(b"elf")
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")

            with mock.patch.dict("os.environ", {"FOOTNOTE_WSL_DISTRO": ""}, clear=False):
                produced = release_local.build_linux_plugins(
                    root,
                    out,
                    which_fn=lambda name: r"C:\Windows\System32\wsl.exe" if name in ("wsl", "wsl.exe") else None,
                    runner=fake_runner,
                )
            self.assertEqual(len(calls), 1)
            self.assertEqual(calls[0][:4], ["wsl", "-e", "bash", "-lc"])
            self.assertIn("libllama-common", calls[0][4])
            self.assertIn("-print -quit", calls[0][4])
            self.assertIn('dyn="$(readelf -d "$out_dir/libfootnote_gguf.so")"', calls[0][4])
            self.assertEqual(
                sorted(p.name for p in produced),
                [
                    "footnote-lang-cpp-x86_64-unknown-linux-gnu.so",
                    "libfootnote_gguf.so",
                    "libggml-cpu-x64.so",
                ],
            )

            with mock.patch.dict("os.environ", {"FOOTNOTE_WSL_DISTRO": "Ubuntu-24.04"}, clear=False):
                release_local.build_linux_plugins(
                    root,
                    out,
                    which_fn=lambda name: r"C:\Windows\System32\wsl.exe" if name in ("wsl", "wsl.exe") else None,
                    runner=fake_runner,
                )
            self.assertEqual(len(calls), 2)
            self.assertEqual(calls[1][:6], ["wsl", "-d", "Ubuntu-24.04", "-e", "bash", "-lc"])
            self.assertIn("libllama-common", calls[1][6])

            with self.assertRaises(release_local.ReleaseError):
                release_local.build_linux_plugins(root, out, which_fn=lambda _: None, runner=fake_runner)


def _ok(cmd, stdout="", code=0, stderr=""):
    return subprocess.CompletedProcess(cmd, code, stdout, stderr)


class FakeGitLab:
    """A stateful stand-in for `glab`: release, links, generic package files, pipelines."""

    def __init__(self, tag: str) -> None:
        self.tag = tag
        self.files: dict[str, bytes] = {}
        self.links: dict[str, dict] = {}
        self.pipelines: list[dict] = []
        self.uploads: list[str] = []
        self.created_payloads: list[dict] = []
        self.fail_once: set[str] = set()
        self.exists = False
        self.lock = threading.Lock()

    def __call__(self, cmd, **kwargs):
        with self.lock:
            return self._call(list(cmd))

    def _call(self, cmd):
        if cmd[:3] == ["glab", "release", "view"]:
            return _ok(cmd, code=0 if self.exists else 1, stderr="" if self.exists else "404 Not Found")
        if cmd[:3] == ["glab", "release", "create"]:
            self.exists = True
            return _ok(cmd)
        assert cmd[:2] == ["glab", "api"], cmd
        endpoint = next(a for a in cmd[2:] if a.startswith("projects/"))
        method = cmd[cmd.index("--method") + 1] if "--method" in cmd else "GET"
        if "/pipelines" in endpoint:
            return _ok(cmd, json.dumps(self.pipelines))
        if "/packages/generic/footnote/" in endpoint:
            name = endpoint.rsplit("/", 1)[1]
            if method == "PUT":
                if name in self.fail_once:
                    self.fail_once.discard(name)
                    return _ok(cmd, code=1, stderr="502 Bad Gateway")
                self.files[name] = Path(cmd[cmd.index("--input") + 1]).read_bytes()
                self.uploads.append(name)
                return _ok(cmd, "{}")
            if name not in self.files:
                return _ok(cmd, code=1, stderr="404 Not Found")
            return _ok(cmd, self.files[name].decode())
        if "/package_files" in endpoint:
            rows = [
                {"id": i, "file_name": n, "file_sha256": hashlib.sha256(b).hexdigest()}
                for i, (n, b) in enumerate(self.files.items())
            ]
            return _ok(cmd, json.dumps(rows if endpoint.endswith("&page=1") else []))
        if "/packages?" in endpoint:
            found = [{"id": 7, "name": "footnote", "version": self.tag[1:]}] if self.files else []
            return _ok(cmd, json.dumps(found))
        if endpoint.endswith("/releases") and method == "POST":
            body = json.loads(Path(cmd[cmd.index("--input") + 1]).read_text(encoding="utf-8"))
            self.exists = True
            self.created_payloads.append(body)
            for link in body.get("assets", {}).get("links", []):
                self.links[link["name"]] = {
                    "name": link["name"],
                    "url": link["url"],
                    "direct_asset_url": f"{release_local.GITLAB_PROJECT_URL}/-/releases/{self.tag}/downloads"
                    + link["direct_asset_path"],
                }
            return _ok(cmd, json.dumps({"tag_name": body.get("tag_name")}))
        if endpoint.endswith("/assets/links"):
            fields = dict(cmd[i + 1].split("=", 1) for i, a in enumerate(cmd) if a == "-f")
            self.links[fields["name"]] = {
                "name": fields["name"],
                "url": fields["url"],
                "direct_asset_url": f"{release_local.GITLAB_PROJECT_URL}/-/releases/{self.tag}/downloads"
                + fields["direct_asset_path"],
            }
            return _ok(cmd, "{}")
        if endpoint.endswith(f"/releases/{self.tag}"):
            if not self.exists:
                return _ok(cmd, code=1, stderr="404 Not Found")
            return _ok(cmd, json.dumps({"assets": {"links": list(self.links.values())}}))
        raise AssertionError(f"unexpected cmd: {cmd}")


class TestReleaseProvenance(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)

    def put(self, rel: str, data: bytes = b"x") -> Path:
        path = self.tmp / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return path

    def test_prebuilt_dlls_need_their_pinned_sha256(self) -> None:
        lad = self.tmp / "lad"
        self.put("lad/footnote/plugins/pdfium/pdfium.dll", b"pdf")
        self.put("lad/footnote/plugins/onnxruntime/onnxruntime.dll", b"tampered")
        pins = {"pdfium.dll": hashlib.sha256(b"pdf").hexdigest(), "onnxruntime.dll": hashlib.sha256(b"ort").hexdigest()}
        out = self.tmp / "out"
        with mock.patch.object(release_local, "PREBUILT_PLUGIN_PINS", pins):
            with self.assertRaisesRegex(release_local.ReleaseError, "onnxruntime.dll"):
                release_local.collect_local_plugin_dlls(out, local_app_data=lad, prebuilt_only=True)
            self.assertFalse((out / "onnxruntime.dll").exists())
            with self.assertRaisesRegex(release_local.ReleaseError, "missing"):
                release_local.require_prebuilt_plugins(out, allow_missing=False)
            release_local.require_prebuilt_plugins(out, allow_missing=True)
            (out / "pdfium.dll").write_bytes(b"swapped")
            with self.assertRaisesRegex(release_local.ReleaseError, "pdfium.dll"):
                release_local.require_prebuilt_plugins(out, allow_missing=True)

    def _build(self, **kwargs):
        def fake_runner(cmd, **kw):
            if "lang-cpp" in " ".join(cmd):
                self.put("shared/release/footnote_lang_cpp.dll", b"fresh")
            elif cmd[:3] == ["cargo", "build", "--locked"]:
                self.put("shared/release/footnote.exe")
            return _ok(cmd)

        root = self.tmp / "repo"
        self.put("repo/crates/lang-cpp/Cargo.toml")
        self.put("repo/crates/lang-cpp/target/release/footnote_lang_cpp.dll", b"stale")
        with mock.patch.dict("os.environ", {"CARGO_TARGET_DIR": str(self.tmp / "shared")}), \
             mock.patch.object(release_local, "find_inno_setup", return_value=None):
            return release_local.build_artifacts(
                root, "0.43.0", self.tmp / "out", dry_run=False, runner=fake_runner,
                which_fn=lambda n: "llvm-objdump" if n == "llvm-objdump" else None, **kwargs
            )

    def test_lang_cpp_comes_from_the_effective_cargo_target_dir(self) -> None:
        self._build(allow_no_installer=True)
        self.assertEqual((self.tmp / "out" / "footnote-lang-cpp-x86_64-pc-windows-msvc.dll").read_bytes(), b"fresh")

    def test_missing_iscc_fails_closed_without_the_opt_out(self) -> None:
        with self.assertRaisesRegex(release_local.ReleaseError, "--no-installer"):
            self._build()

    def test_cargo_builds_retry_once_without_sccache(self) -> None:
        wrappers: list[str | None] = []

        def fake_runner(cmd, **kwargs):
            wrappers.append(kwargs["env"].get("RUSTC_WRAPPER"))
            if len(wrappers) == 1:
                return _ok(cmd, code=1, stderr="sccache: error: failed to execute compile")
            return _ok(cmd)

        release_local._cargo(["cargo", "build"], root=self.tmp, env={"RUSTC_WRAPPER": "sccache"}, runner=fake_runner)
        self.assertEqual(wrappers, ["sccache", ""])

    def test_build_manifest_binds_version_commit_and_hashes(self) -> None:
        out = self.tmp / "out"
        self.put("out/a.zip", b"a")
        release_local.write_build_manifest(out, "0.43.0", "abc")
        release_local.verify_build_manifest(out, "0.43.0", "abc")
        for version, commit, needle in (("0.44.0", "abc", "version"), ("0.43.0", "def", "commit")):
            with self.assertRaisesRegex(release_local.ReleaseError, needle):
                release_local.verify_build_manifest(out, version, commit)
        extra = self.put("out/unlisted.dll")
        with self.assertRaisesRegex(release_local.ReleaseError, "unlisted.dll"):
            release_local.verify_build_manifest(out, "0.43.0", "abc")
        extra.unlink()
        (out / "a.zip").write_bytes(b"tampered")
        with self.assertRaisesRegex(release_local.ReleaseError, "a.zip"):
            release_local.verify_build_manifest(out, "0.43.0", "abc")

    def _main(self, *extra: str, build=None):
        key = self.put("key.hex")
        with mock.patch.object(release_local, "workspace_version", return_value="0.43.0"), \
             mock.patch.object(release_local, "check_release_tools"), \
             mock.patch.object(release_local, "validate_preconditions"), \
             mock.patch.object(release_local, "extract_changelog_notes", return_value="notes\n"), \
             mock.patch.object(release_local, "head_commit", return_value="abc"), \
             mock.patch.object(release_local, "require_prebuilt_plugins"), \
             mock.patch.object(release_local, "collect_local_plugin_dlls"), \
             mock.patch.object(release_local, "build_artifacts", side_effect=build) as built, \
             mock.patch.object(release_local, "package_and_sign", return_value=[]):
            rc = release_local.main([
                "--version", "0.43.0", "--key-file", str(key), "--out-dir", str(self.tmp / "out"),
                "--skip-publish", *extra,
            ])
        return rc, built.call_count

    def test_skip_build_needs_a_manifest_and_resume_reuses_it(self) -> None:
        def build(root, version, out, **kwargs):
            out.mkdir(parents=True, exist_ok=True)
            (out / "a.zip").write_bytes(b"a")

        self.put("out/a.zip", b"a")
        self.assertEqual(self._main("--skip-build", build=build), (1, 0))
        self.assertEqual(self._main("--resume", build=build), (0, 1))
        self.assertEqual(self._main("--resume", build=build), (0, 0))
        self.assertEqual(self._main("--skip-build", build=build), (0, 0))
        (self.tmp / "out" / "a.zip").write_bytes(b"changed")
        self.assertEqual(self._main("--resume", build=build), (0, 1))

    def test_flow_resume_passes_resume_to_the_build(self) -> None:
        common = self.tmp / ".git"
        cp = flow.checkpoint_path("release-0.43.0", common_dir=common)
        flow.save_checkpoint(cp, {"completed": ["preflight", "bump_and_changelog", "release_mr", "tag"]})
        calls: list[list[str]] = []

        def runner(cmd, **kwargs):
            calls.append(list(cmd))
            out = "main" if cmd[:3] == ["git", "branch", "--show-current"] else ""
            if cmd[:2] == ["git", "rev-parse"]:
                out = "abc"
            return _ok(cmd, out)

        args = flow.build_parser().parse_args(["release", "0.43.0", "--resume", "--no-linux"])
        with mock.patch.object(flow, "git_common_dir", return_value=common):
            self.assertEqual(flow.cmd_release(args, root=self.tmp, runner=runner, head_fn=lambda _: True), 0)
        build = next(c for c in calls if len(c) > 1 and c[1].endswith("release_local.py"))
        self.assertIn("--resume", build)
        self.assertIn("--no-linux", build)

    def test_gitlab_publish_uploads_to_the_generic_package_and_compares_digests(self) -> None:
        tag = "v0.43.0"
        gl = FakeGitLab(tag)
        gl.files = {"same.zip": b"same", "stale.zip": b"old"}
        gl.fail_once = {"new.zip"}
        assets = [self.put("same.zip", b"same"), self.put("stale.zip", b"fresh"), self.put("new.zip", b"new")]
        notes = self.put("notes.md")
        release_local._publish_gitlab_release(self.tmp, tag, assets, notes, runner=gl, sleep_fn=lambda _: None)
        self.assertEqual(sorted(gl.uploads), ["new.zip", "stale.zip"])
        base = "https://gitlab.com/api/v4/projects/89605021/packages/generic/footnote/0.43.0"
        self.assertEqual({n: l["url"] for n, l in gl.links.items()}, {a.name: f"{base}/{a.name}" for a in assets})
        # The bridge accepts exactly these links.
        published = {n: hashlib.sha256(b).hexdigest() for n, b in gl.files.items()}
        with mock.patch.object(bridge, "download") as download:
            bridge.fetch_gitlab_files({"assets": {"links": list(gl.links.values())}}, self.tmp / "dl", base, published)
        self.assertEqual(download.call_count, 3)

    def test_only_one_publisher_may_claim_a_tag(self) -> None:
        tag = "v0.43.0"
        gl = FakeGitLab(tag)
        gl.pipelines = [{"id": 5, "status": "running"}]
        with self.assertRaisesRegex(release_local.ReleaseError, "pipeline"):
            release_local.claim_publisher(self.tmp, tag, runner=gl)
        gl.pipelines = [{"id": 5, "status": "failed"}]
        release_local.claim_publisher(self.tmp, tag, runner=gl)
        release_local.claim_publisher(self.tmp, tag, runner=gl)
        self.assertEqual(gl.uploads, ["publisher.txt"])
        self.assertEqual(gl.files["publisher.txt"].strip(), b"local")
        gl.files["publisher.txt"] = b"ci\n"
        with self.assertRaisesRegex(release_local.ReleaseError, "publisher"):
            release_local.claim_publisher(self.tmp, tag, runner=gl)

    def test_ci_publish_claims_the_same_marker(self) -> None:
        ci = (ROOT / ".gitlab-ci.yml").read_text(encoding="utf-8")
        self.assertIn('"${PKG}/publisher.txt"', ci)
        self.assertLess(ci.index('"${PKG}/publisher.txt"'), ci.index('--upload-file "$f" "${PKG}/${name}"'))

    def test_gitlab_failed_upload_leaves_no_release_create_call(self) -> None:
        tag = "v0.43.0"
        gl = FakeGitLab(tag)
        recorded: list[list[str]] = []
        good = self.put("good.zip", b"good")
        bad = self.put("bad.zip", b"bad")
        notes = self.put("notes.md", b"notes\n")

        def runner(cmd, **kwargs):
            recorded.append(list(cmd))
            if cmd[:2] == ["glab", "api"] and "PUT" in cmd and any(a.endswith("/bad.zip") for a in cmd):
                return _ok(cmd, code=1, stderr="500 Internal Server Error")
            return gl(cmd)

        with self.assertRaisesRegex(release_local.ReleaseError, "failed uploading bad.zip"):
            release_local._publish_gitlab_release(
                self.tmp, tag, [good, bad], notes, runner=runner, sleep_fn=lambda _: None, max_attempts=2
            )
        self.assertFalse(gl.exists)
        self.assertEqual(gl.created_payloads, [])
        self.assertFalse(
            any(c[:2] == ["glab", "api"] and "POST" in c and any(a.endswith("/releases") for a in c) for c in recorded)
        )

    def test_gitlab_release_create_carries_every_asset_link(self) -> None:
        tag = "v0.43.0"
        gl = FakeGitLab(tag)
        exe = self.put("Footnote-Setup-0.43.0-x64.exe", b"exe")
        sha = self.put("Footnote-Setup-0.43.0-x64.exe.sha256", b"sha")
        sig = self.put("Footnote-Setup-0.43.0-x64.exe.sig", b"sig")
        notes = self.put("notes.md", b"release notes\n")
        release_local._publish_gitlab_release(
            self.tmp, tag, [exe, sha, sig], notes, runner=gl, sleep_fn=lambda _: None
        )
        self.assertTrue(gl.exists)
        self.assertEqual(len(gl.created_payloads), 1)
        payload = gl.created_payloads[0]
        self.assertEqual(payload["tag_name"], tag)
        self.assertEqual(payload["name"], tag)
        self.assertEqual(payload["description"], "release notes\n")
        links = payload["assets"]["links"]
        self.assertEqual([link["name"] for link in links], [exe.name, sha.name, sig.name])
        self.assertEqual([link["link_type"] for link in links], ["package", "other", "other"])
        base = f"{release_local.GENERIC_PACKAGE_URL}/0.43.0"
        for link in links:
            self.assertEqual(link["url"], f"{base}/{link['name']}")
            self.assertEqual(link["direct_asset_path"], f"/{link['name']}")

    def test_package_and_sign_resume_reuses_valid_v2_signatures(self) -> None:
        out = self.put("out/Footnote-Setup-0.43.0-x64.exe", b"exe-bytes").parent
        exe = out / "Footnote-Setup-0.43.0-x64.exe"
        v2_sig_bytes = b"footnote-sig-v2\nkey_id=00\nasset=Footnote-Setup-0.43.0-x64.exe\nversion=0.43.0\ntimestamp=1\nsha256=00\nsig=00\n"
        exe_sig = out / f"{exe.name}.sig"
        exe_sig.write_bytes(v2_sig_bytes)
        key = self.put("key.hex", b"placeholder")
        signed_files: list[str] = []

        def runner(cmd, **kwargs):
            if "--verify" in cmd:
                return _ok(cmd)
            if "--key-file" in cmd:
                for i, arg in enumerate(cmd):
                    if arg == "--file":
                        target = Path(cmd[i + 1])
                        signed_files.append(target.name)
                        target.with_name(target.name + ".sig").write_bytes(b"footnote-sig-v2\nnew\n")
                return _ok(cmd)
            raise AssertionError(f"unexpected cmd: {cmd}")

        # 1. With an already-valid v2 sig, resume does not re-sign it and leaves bytes identical.
        assets = release_local.package_and_sign(
            ROOT, "0.43.0", out, key, dry_run=False, resume=True, runner=runner
        )
        self.assertEqual(signed_files, [])
        self.assertEqual(exe_sig.read_bytes(), v2_sig_bytes)
        self.assertIn(exe_sig, assets)

        # 2. If the sig is v1 (not v2), resume re-signs it.
        exe_sig.write_bytes(b"footnote-sig-v1\nkey_id=00\n")
        release_local.package_and_sign(
            ROOT, "0.43.0", out, key, dry_run=False, resume=True, runner=runner
        )
        self.assertEqual(signed_files, [exe.name])
        self.assertEqual(exe_sig.read_bytes(), b"footnote-sig-v2\nnew\n")

    def test_gitlab_refuses_overwriting_different_binary_on_public_release(self) -> None:
        tag = "v0.43.0"
        gl = FakeGitLab(tag)
        gl.exists = True
        gl.files = {"app.exe": b"original-binary", "app.exe.sig": b"old-sig"}
        exe = self.put("app.exe", b"tampered-binary")
        sig = self.put("app.exe.sig", b"new-sig")
        notes = self.put("notes.md", b"notes\n")

        with self.assertRaisesRegex(release_local.ReleaseError, "refusing to overwrite already-published asset app.exe"):
            release_local._publish_gitlab_release(self.tmp, tag, [exe, sig], notes, runner=gl, sleep_fn=lambda _: None)
        self.assertEqual(gl.uploads, [])
        self.assertEqual(gl.files["app.exe"], b"original-binary")

        # Updating only a .sig file on an existing release is still allowed.
        same_exe = self.put("same/app.exe", b"original-binary")
        release_local._publish_gitlab_release(self.tmp, tag, [same_exe, sig], notes, runner=gl, sleep_fn=lambda _: None)
        self.assertEqual(gl.uploads, ["app.exe.sig"])
        self.assertEqual(gl.files["app.exe.sig"], b"new-sig")

    def test_gitlab_release_lookup_error_fails_closed_before_upload(self) -> None:
        tag = "v0.43.0"
        gl = FakeGitLab(tag)
        gl.exists = True
        gl.files = {"app.exe": b"original-binary"}
        exe = self.put("app.exe", b"tampered-binary")
        notes = self.put("notes.md", b"notes\n")

        def runner(cmd, **kwargs):
            if cmd[:2] == ["glab", "api"] and any(a.endswith(f"/releases/{tag}") for a in cmd):
                return _ok(cmd, code=1, stderr="502 Bad Gateway")
            return gl(cmd)

        with self.assertRaisesRegex(release_local.ReleaseError, "502 Bad Gateway"):
            release_local._publish_gitlab_release(self.tmp, tag, [exe], notes, runner=runner, sleep_fn=lambda _: None)
        self.assertEqual(gl.uploads, [])
        self.assertEqual(gl.files["app.exe"], b"original-binary")

    def test_github_publish_refuses_a_digest_mismatch_after_upload(self) -> None:
        asset = self.put("a.bin", b"content")

        def runner(cmd, **kwargs):
            if cmd[:3] == ["gh", "release", "view"]:
                payload = {"assets": [{"name": "a.bin", "state": "uploaded", "size": 7, "digest": "sha256:bad"}]}
                return _ok(cmd, json.dumps(payload))
            return _ok(cmd)

        with self.assertRaisesRegex(release_local.ReleaseError, "digest"):
            release_local._publish_github_release(self.tmp, "v1", [asset], asset, runner=runner)

    def test_github_publish_fails_on_non_not_found_view_error(self) -> None:
        asset = self.put("a.bin", b"content")

        def runner(cmd, **kwargs):
            if cmd[:3] == ["gh", "release", "view"]:
                return _ok(cmd, code=1, stderr="HTTP 500: internal server error")
            raise AssertionError(f"unexpected cmd: {cmd}")

        with self.assertRaisesRegex(release_local.ReleaseError, "failed to inspect"):
            release_local._publish_github_release(self.tmp, "v1", [asset], asset, runner=runner)

    def test_github_publish_rejects_arbitrary_404_substring_and_accepts_explicit_not_found(self) -> None:
        asset = self.put("a.bin", b"content")
        asset_digest = "sha256:" + release_local.file_sha256(asset)

        for err in (
            "failed connecting to repo-404: timeout",
            "HTTP 500: error after 404ms",
            "https://github.com/org/repo/issues/404: 502 Bad Gateway",
        ):
            with self.subTest(err=err):
                def bad_runner(cmd, _err=err, **kwargs):
                    if cmd[:3] == ["gh", "release", "view"]:
                        return _ok(cmd, code=1, stderr=_err)
                    raise AssertionError(f"unexpected cmd: {cmd}")

                with self.assertRaisesRegex(release_local.ReleaseError, "failed to inspect"):
                    release_local._publish_github_release(self.tmp, "v1", [asset], asset, runner=bad_runner)

        for err in (
            "release not found",
            "gh: Not Found (HTTP 404)",
            '{"message":"Not Found","status":"404"}',
            '{"message":"Not Found","status": 404}',
        ):
            with self.subTest(not_found=err):
                created = False

                def ok_runner(cmd, _err=err, **kwargs):
                    nonlocal created
                    if cmd[:3] == ["gh", "release", "view"]:
                        if "assets,isDraft" in cmd:
                            return _ok(cmd, code=1, stderr=_err)
                        payload = {"assets": [{"name": "a.bin", "state": "uploaded", "size": len(b"content"), "digest": asset_digest}]}
                        return _ok(cmd, json.dumps(payload))
                    if cmd[:3] == ["gh", "release", "create"]:
                        created = True
                    return _ok(cmd)

                release_local._publish_github_release(self.tmp, "v1", [asset], asset, runner=ok_runner)
                self.assertTrue(created)

    def test_github_publish_partial_upload_retries_only_missing_assets(self) -> None:
        a = self.put("a.bin", b"alpha")
        b = self.put("b.bin", b"beta")
        digests = {
            "a.bin": "sha256:" + release_local.file_sha256(a),
            "b.bin": "sha256:" + release_local.file_sha256(b),
        }
        remote_assets: dict[str, dict] = {}
        upload_batches: list[list[str]] = []
        sleeps: list[float] = []

        def runner(cmd, **kwargs):
            if cmd[:3] == ["gh", "release", "view"]:
                return _ok(cmd, json.dumps({"isDraft": False, "assets": list(remote_assets.values())}))
            if cmd[:3] == ["gh", "release", "upload"]:
                self.assertNotIn("--clobber", cmd)
                files = [Path(arg).name for arg in cmd[cmd.index(release_local.GITHUB_REPO) + 1:]]
                upload_batches.append(files)
                if len(upload_batches) == 1:
                    # First asset lands; second fails partway through the batch.
                    remote_assets["a.bin"] = {"name": "a.bin", "state": "uploaded", "size": len(b"alpha"), "digest": digests["a.bin"]}
                    return _ok(cmd, code=1, stderr="connection reset")
                for name in files:
                    data = b"alpha" if name == "a.bin" else b"beta"
                    remote_assets[name] = {"name": name, "state": "uploaded", "size": len(data), "digest": digests[name]}
                return _ok(cmd)
            raise AssertionError(f"unexpected cmd: {cmd}")

        release_local._publish_github_release(
            self.tmp, "v1", [a, b], a, runner=runner, sleep_fn=sleeps.append, batch_size=2, max_attempts=3
        )
        self.assertEqual(upload_batches, [["a.bin", "b.bin"], ["b.bin"]])
        self.assertEqual(sleeps, [2])

        # If the asset that appeared during the failed upload has a bad digest, refuse immediately.
        bad_remote: dict[str, dict] = {}
        bad_uploads = 0

        def bad_runner(cmd, **kwargs):
            nonlocal bad_uploads
            if cmd[:3] == ["gh", "release", "view"]:
                return _ok(cmd, json.dumps({"isDraft": False, "assets": list(bad_remote.values())}))
            if cmd[:3] == ["gh", "release", "upload"]:
                bad_uploads += 1
                bad_remote["a.bin"] = {"name": "a.bin", "state": "uploaded", "size": len(b"alpha"), "digest": "sha256:bad"}
                return _ok(cmd, code=1, stderr="connection reset")
            raise AssertionError(f"unexpected cmd: {cmd}")

        with self.assertRaisesRegex(release_local.ReleaseError, "invalid state/size/digest"):
            release_local._publish_github_release(
                self.tmp, "v1", [a, b], a, runner=bad_runner, sleep_fn=lambda _: None, batch_size=2, max_attempts=3
            )
        self.assertEqual(bad_uploads, 1)

    def test_github_publish_partial_sig_replacement_retries_only_outstanding_sigs(self) -> None:
        a = self.put("a.sig", b"new-alpha-sig")
        b = self.put("b.sig", b"new-beta-sig")
        digests = {
            "a.sig": "sha256:" + release_local.file_sha256(a),
            "b.sig": "sha256:" + release_local.file_sha256(b),
        }
        remote_assets: dict[str, dict] = {
            "a.sig": {"name": "a.sig", "state": "uploaded", "size": 3, "digest": "sha256:old-a"},
            "b.sig": {"name": "b.sig", "state": "uploaded", "size": 3, "digest": "sha256:old-b"},
        }
        upload_batches: list[tuple[bool, list[str]]] = []
        sleeps: list[float] = []

        def runner(cmd, **kwargs):
            if cmd[:3] == ["gh", "release", "view"]:
                return _ok(cmd, json.dumps({"isDraft": False, "assets": list(remote_assets.values())}))
            if cmd[:3] == ["gh", "release", "upload"]:
                has_clobber = "--clobber" in cmd
                start = cmd.index("--clobber") + 1 if has_clobber else cmd.index(release_local.GITHUB_REPO) + 1
                files = [Path(arg).name for arg in cmd[start:]]
                upload_batches.append((has_clobber, files))
                if len(upload_batches) == 1:
                    # First replacement lands; second fails still holding the old digest.
                    remote_assets["a.sig"] = {
                        "name": "a.sig",
                        "state": "uploaded",
                        "size": len(b"new-alpha-sig"),
                        "digest": digests["a.sig"],
                    }
                    return _ok(cmd, code=1, stderr="connection reset")
                for name in files:
                    data = b"new-alpha-sig" if name == "a.sig" else b"new-beta-sig"
                    remote_assets[name] = {"name": name, "state": "uploaded", "size": len(data), "digest": digests[name]}
                return _ok(cmd)
            raise AssertionError(f"unexpected cmd: {cmd}")

        release_local._publish_github_release(
            self.tmp, "v1", [a, b], a, runner=runner, sleep_fn=sleeps.append, batch_size=2, max_attempts=3
        )
        self.assertEqual(upload_batches, [(True, ["a.sig", "b.sig"]), (True, ["b.sig"])])
        self.assertEqual(sleeps, [2])

        # Non-uploaded state or mismatched size must not be skipped as completed.
        partial_remote: dict[str, dict] = {
            "a.sig": {"name": "a.sig", "state": "uploaded", "size": 3, "digest": "sha256:old-a"},
            "b.sig": {"name": "b.sig", "state": "uploaded", "size": 3, "digest": "sha256:old-b"},
        }
        partial_batches: list[tuple[bool, list[str]]] = []

        def incomplete_runner(cmd, **kwargs):
            if cmd[:3] == ["gh", "release", "view"]:
                return _ok(cmd, json.dumps({"isDraft": False, "assets": list(partial_remote.values())}))
            if cmd[:3] == ["gh", "release", "upload"]:
                has_clobber = "--clobber" in cmd
                start = cmd.index("--clobber") + 1 if has_clobber else cmd.index(release_local.GITHUB_REPO) + 1
                files = [Path(arg).name for arg in cmd[start:]]
                partial_batches.append((has_clobber, files))
                if len(partial_batches) == 1:
                    partial_remote["a.sig"] = {
                        "name": "a.sig",
                        "state": "starter",
                        "size": len(b"new-alpha-sig"),
                        "digest": digests["a.sig"],
                    }
                    partial_remote["b.sig"] = {
                        "name": "b.sig",
                        "state": "uploaded",
                        "size": 1,
                        "digest": digests["b.sig"],
                    }
                    return _ok(cmd, code=1, stderr="connection reset")
                for name in files:
                    data = b"new-alpha-sig" if name == "a.sig" else b"new-beta-sig"
                    partial_remote[name] = {"name": name, "state": "uploaded", "size": len(data), "digest": digests[name]}
                return _ok(cmd)
            raise AssertionError(f"unexpected cmd: {cmd}")

        release_local._publish_github_release(
            self.tmp, "v1", [a, b], a, runner=incomplete_runner, sleep_fn=lambda _: None, batch_size=2, max_attempts=3
        )
        self.assertEqual(partial_batches, [(True, ["a.sig", "b.sig"]), (True, ["a.sig", "b.sig"])])

    def test_github_publish_refuses_overwrite_on_published_non_sig_and_missing_digest(self) -> None:
        asset = self.put("a.bin", b"content")
        sig = self.put("a.bin.sig", b"sig")

        def runner_mismatch(cmd, **kwargs):
            if cmd[:3] == ["gh", "release", "view"]:
                payload = {
                    "isDraft": False,
                    "assets": [{"name": "a.bin", "state": "uploaded", "size": 1, "digest": "sha256:bad"}],
                }
                return _ok(cmd, json.dumps(payload))
            raise AssertionError(f"unexpected cmd: {cmd}")

        with self.assertRaisesRegex(release_local.ReleaseError, "refusing to overwrite"):
            release_local._publish_github_release(self.tmp, "v1", [asset], asset, runner=runner_mismatch)

        def runner_missing_digest(cmd, **kwargs):
            if cmd[:3] == ["gh", "release", "view"]:
                payload = {
                    "isDraft": False,
                    "assets": [{"name": "a.bin", "state": "uploaded", "size": len(b"content"), "digest": ""}],
                }
                return _ok(cmd, json.dumps(payload))
            raise AssertionError(f"unexpected cmd: {cmd}")

        with self.assertRaisesRegex(release_local.ReleaseError, "missing or mismatched digest"):
            release_local._publish_github_release(self.tmp, "v1", [asset], asset, runner=runner_missing_digest)

        cmds: list[list[str]] = []
        sig_digest = "sha256:" + release_local.file_sha256(sig)

        def runner_new_asset_no_clobber(cmd, **kwargs):
            cmds.append(list(cmd))
            if cmd[:3] == ["gh", "release", "view"]:
                payload = {
                    "isDraft": False,
                    "assets": (
                        []
                        if "assets,isDraft" in cmd
                        else [{"name": "a.bin.sig", "state": "uploaded", "size": 3, "digest": sig_digest}]
                    ),
                }
                return _ok(cmd, json.dumps(payload))
            return _ok(cmd)

        release_local._publish_github_release(self.tmp, "v1", [sig], sig, runner=runner_new_asset_no_clobber)
        upload_cmds = [c for c in cmds if c[:3] == ["gh", "release", "upload"]]
        self.assertEqual(len(upload_cmds), 1)
        self.assertNotIn("--clobber", upload_cmds[0])

    def _dist_runner(self, installer_url: str):
        dist_dir = self.tmp / "target" / "distrib"
        linux_dir = self.tmp / "target" / "distrib-linux"
        calls: list[list[str]] = []

        def runner(cmd, **kwargs):
            calls.append(list(cmd))
            if cmd[0] == "wsl":
                (linux_dir / "footnote-x86_64-unknown-linux-gnu.tar.xz").write_bytes(b"linux")
            elif "--artifacts=local" in cmd:
                for stale in dist_dir.glob("*.tar.xz"):  # a build may clear the folder it writes to
                    stale.unlink()
                (dist_dir / "footnote-x86_64-pc-windows-msvc.zip").write_bytes(b"dist-zip")
            elif "--artifacts=global" in cmd:
                for name in ("footnote-installer.sh", "footnote-installer.ps1"):
                    (dist_dir / name).write_text(f'url="{installer_url}"', encoding="utf-8")
                (dist_dir / "sha256.sum").write_bytes(b"dist sums")
            return _ok(cmd, "{}")

        return runner, calls

    def test_dist_builds_linux_archive_and_installers(self) -> None:
        good = "https://gitlab.com/api/v4/projects/89605021/packages/generic/footnote/0.43.0"
        runner, calls = self._dist_runner(good)
        out = self.tmp / "out"
        out.mkdir()
        (out / "footnote-x86_64-pc-windows-msvc.zip").write_bytes(b"hand made")
        built = release_local.build_dist_artifacts(
            self.tmp, "0.43.0", out, target_dir=self.tmp / "target", runner=runner
        )
        self.assertEqual(
            sorted(p.name for p in built),
            [
                "dist-manifest.json",
                "footnote-installer.ps1",
                "footnote-installer.sh",
                "footnote-x86_64-pc-windows-msvc.zip",
                "footnote-x86_64-unknown-linux-gnu.tar.xz",
            ],
        )
        self.assertEqual((out / "footnote-x86_64-pc-windows-msvc.zip").read_bytes(), b"dist-zip")
        self.assertTrue(any("dist_gitlab_hosting.py" in str(c) for c in calls))
        self.assertIn("2.39", next(c for c in calls if c[0] == "wsl")[-1])
        runner, _ = self._dist_runner("https://github.com/elsewhere")
        with self.assertRaisesRegex(release_local.ReleaseError, "generic package"):
            release_local.build_dist_artifacts(
                self.tmp, "0.43.0", out, target_dir=self.tmp / "target", runner=runner
            )

    def test_dist_stages_hosting_manifest_in_workspace_target_when_target_dir_differs(self) -> None:
        good = "https://gitlab.com/api/v4/projects/89605021/packages/generic/footnote/0.43.0"
        ws_dist = self.tmp / "target" / "distrib"
        short_target = self.tmp / "short-target"
        linux_dir = short_target / "distrib-linux"
        out = self.tmp / "out"
        out.mkdir()

        def runner(cmd, **kwargs):
            if "dist_gitlab_hosting.py" in str(cmd):
                idx = cmd.index("--dist-dir")
                d = Path(cmd[idx + 1])
                d.mkdir(parents=True, exist_ok=True)
                (d / "gitlab-hosting-dist-manifest.json").write_text("{}", encoding="utf-8")
            elif cmd[0] == "wsl":
                self.assertTrue((ws_dist / "gitlab-hosting-dist-manifest.json").is_file())
                (linux_dir / "footnote-x86_64-unknown-linux-gnu.tar.xz").write_bytes(b"linux")
            elif cmd[0] == "dist":
                self.assertTrue((ws_dist / "gitlab-hosting-dist-manifest.json").is_file())
                if "--artifacts=local" in cmd:
                    (ws_dist / "footnote-x86_64-pc-windows-msvc.zip").write_bytes(b"dist-zip")
                elif "--artifacts=global" in cmd:
                    for name in ("footnote-installer.sh", "footnote-installer.ps1"):
                        (ws_dist / name).write_text(f'url="{good}"', encoding="utf-8")
                    (ws_dist / "sha256.sum").write_bytes(b"dist sums")
            return _ok(cmd, "{}")

        built = release_local.build_dist_artifacts(
            self.tmp, "0.43.0", out, target_dir=short_target, runner=runner
        )
        self.assertEqual(
            sorted(p.name for p in built),
            [
                "dist-manifest.json",
                "footnote-installer.ps1",
                "footnote-installer.sh",
                "footnote-x86_64-pc-windows-msvc.zip",
                "footnote-x86_64-unknown-linux-gnu.tar.xz",
            ],
        )
        self.assertFalse(ws_dist.exists())

    def test_release_tools_fail_closed_unless_opted_out(self) -> None:
        all_tools = {"openssl", "cargo", "llvm-objdump", "npm", "dist", "wsl", "glab", "gh"}

        def which_except(*missing: str):
            present = all_tools - set(missing)
            return lambda name: name if name in present else None

        ok = subprocess.CompletedProcess(args=["ok"], returncode=0, stdout="", stderr="")
        with mock.patch.object(release_local, "find_inno_setup", return_value=None):
            with self.assertRaisesRegex(release_local.ReleaseError, "--no-installer"):
                release_local.check_release_tools(
                    no_installer=False, no_linux=True, no_plugins=True, which_fn=which_except(), runner=lambda *a, **kw: ok
                )
            with self.assertRaisesRegex(release_local.ReleaseError, "--no-linux"):
                release_local.check_release_tools(
                    no_installer=True, no_linux=False, no_plugins=True, which_fn=which_except("dist"), runner=lambda *a, **kw: ok
                )
            for tool in ("openssl", "cargo", "glab", "gh"):
                with self.assertRaisesRegex(release_local.ReleaseError, tool):
                    release_local.check_release_tools(
                        no_installer=True, no_linux=True, no_plugins=True, which_fn=which_except(tool), runner=lambda *a, **kw: ok
                    )
            with mock.patch.object(release_local, "_find_llvm_objdump", return_value=None):
                with self.assertRaisesRegex(release_local.ReleaseError, "llvm-objdump"):
                    release_local.check_release_tools(
                        no_installer=True, no_linux=True, no_plugins=True, which_fn=which_except(), runner=lambda *a, **kw: ok
                    )
            # Disabled steps skip their tools.
            release_local.check_release_tools(
                no_installer=True,
                no_linux=True,
                no_plugins=True,
                skip_build=True,
                skip_publish=True,
                which_fn=lambda name: "openssl" if name == "openssl" else None,
                runner=lambda *a, **kw: ok,
            )
            release_local.check_release_tools(
                no_installer=True, no_linux=True, no_plugins=True, which_fn=which_except(), runner=lambda *a, **kw: ok
            )

    def test_release_version_mismatch_fails_before_build(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            key_file = Path(tmp) / "key.hex"
            key_file.write_text("00" * 32, encoding="ascii")
            with mock.patch.object(release_local, "workspace_version", return_value="0.40.0"), \
                 mock.patch.object(release_local, "build_artifacts") as m_build:
                rc = release_local.main(["--version", "0.41.0", "--key-file", str(key_file), "--out-dir", tmp, "--dry-run"])
            self.assertEqual(rc, 1)
            m_build.assert_not_called()

    def test_verify_release_tag_checks_local_and_remote(self) -> None:
        head = "a" * 40
        other = "b" * 40
        tag_obj = "c" * 40

        def make_runner(*, local_rc: int = 0, local_sha: str = head, remote_stdout: str = f"{head}\trefs/tags/v0.40.0\n"):
            def runner(cmd, **kwargs):
                if cmd[:2] == ["git", "rev-parse"] and cmd[-1] == "HEAD":
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout=head + "\n", stderr="")
                if cmd[:3] == ["git", "rev-parse", "--verify"]:
                    return subprocess.CompletedProcess(args=cmd, returncode=local_rc, stdout=local_sha + "\n", stderr="")
                if cmd[:3] == ["git", "ls-remote", "origin"]:
                    return subprocess.CompletedProcess(args=cmd, returncode=0, stdout=remote_stdout, stderr="")
                raise AssertionError(cmd)

            return runner

        release_local.verify_release_tag(ROOT, "0.40.0", runner=make_runner())
        # Annotated remote tag uses peeled ^{} commit SHA.
        release_local.verify_release_tag(
            ROOT, "0.40.0", runner=make_runner(remote_stdout=f"{tag_obj}\trefs/tags/v0.40.0\n{head}\trefs/tags/v0.40.0^{{}}\n")
        )
        with self.assertRaisesRegex(release_local.ReleaseError, "local tag v0.40.0 does not exist"):
            release_local.verify_release_tag(ROOT, "0.40.0", runner=make_runner(local_rc=128, local_sha=""))
        with self.assertRaisesRegex(release_local.ReleaseError, "local tag v0.40.0"):
            release_local.verify_release_tag(ROOT, "0.40.0", runner=make_runner(local_sha=other))
        with self.assertRaisesRegex(release_local.ReleaseError, "remote tag v0.40.0 does not exist"):
            release_local.verify_release_tag(ROOT, "0.40.0", runner=make_runner(remote_stdout=""))
        with self.assertRaisesRegex(release_local.ReleaseError, "remote tag v0.40.0"):
            release_local.verify_release_tag(ROOT, "0.40.0", runner=make_runner(remote_stdout=f"{other}\trefs/tags/v0.40.0\n"))

    def test_main_skips_tag_check_for_skip_publish_and_dry_run_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            key_file = Path(tmp) / "key.hex"
            key_file.write_text("00" * 32, encoding="ascii")
            base = ["--version", "0.40.0", "--key-file", str(key_file), "--out-dir", tmp, "--no-plugins"]
            with mock.patch.object(release_local, "workspace_version", return_value="0.40.0"), \
                 mock.patch.object(release_local, "extract_changelog_notes", return_value="notes\n"), \
                 mock.patch.object(release_local, "validate_preconditions"), \
                 mock.patch.object(release_local, "check_release_tools") as m_tools, \
                 mock.patch.object(release_local, "verify_release_tag") as m_tag, \
                 mock.patch.object(release_local, "build_artifacts", return_value=[]), \
                 mock.patch.object(release_local, "package_and_sign", return_value=[]), \
                 mock.patch.object(release_local, "publish_release"):
                self.assertEqual(release_local.main([*base, "--skip-publish"]), 0)
                m_tag.assert_not_called()
                m_tools.assert_called_once()
                m_tools.reset_mock()
                self.assertEqual(release_local.main([*base, "--dry-run"]), 0)
                m_tag.assert_not_called()
                self.assertEqual(release_local.main(base), 0)
                m_tag.assert_called_once_with(release_local.ROOT, "0.40.0")
                m_tools.assert_called_once()

    def test_linux_release_is_the_default(self) -> None:
        self.assertFalse(release_local.parse_args([]).no_linux)


@unittest.skipUnless(ghjob.tools_available(), "needs sh and jq")
class TestGithubRetryDigest(unittest.TestCase):
    def test_a_retried_job_replaces_an_asset_whose_digest_differs(self) -> None:
        stale = {**ghjob.asset(70, ghjob.SETUP), "digest": "sha256:" + "0" * 64}
        proc, final = ghjob.GithubReleaseJob.run_job(self, [ghjob.draft(7, [stale]), ghjob.old_release()])
        steps = ghjob.GithubReleaseJob.steps(final)
        self.assertIn("DELETE /releases/assets/70", steps, proc.stdout + proc.stderr)
        self.assertIn("POST /releases/7/assets?name=" + ghjob.SETUP, steps)


class TestPostReleaseHook(unittest.TestCase):
    def test_post_release_hook_passes_version_env_and_skips_in_dry_run(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            hook = Path(td) / "hook.py"
            hook.write_text("#!/usr/bin/env python3\n", encoding="utf-8")
            seen: list[tuple[list[str], dict[str, str]]] = []

            def fake_run(cmd, env=None, check=False):
                seen.append((list(cmd), dict(env or {})))
                return subprocess.CompletedProcess(cmd, 0)

            release_local.run_post_release_hook(hook, "0.49.0", Path(td), dry_run=True, runner=fake_run)
            self.assertEqual(seen, [])

            release_local.run_post_release_hook(hook, "0.49.0", Path(td), dry_run=False, runner=fake_run)
            self.assertEqual(len(seen), 1)
            cmd, env = seen[0]
            self.assertEqual(cmd, [sys.executable, str(hook.resolve())])
            self.assertEqual(env["FOOTNOTE_RELEASE_VERSION"], "0.49.0")
            self.assertEqual(env["FOOTNOTE_RELEASE_TAG"], "v0.49.0")
            self.assertEqual(env["FOOTNOTE_RELEASE_OUT_DIR"], td)

    def test_post_release_hook_fails_when_missing_or_nonzero(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            with self.assertRaises(release_local.ReleaseError):
                release_local.run_post_release_hook(Path(td) / "missing.py", "0.49.0", Path(td))
            hook = Path(td) / "fail.py"
            hook.write_text("#!/usr/bin/env python3\n", encoding="utf-8")
            with self.assertRaises(release_local.ReleaseError):
                release_local.run_post_release_hook(
                    hook,
                    "0.49.0",
                    Path(td),
                    runner=lambda cmd, env=None, check=False: subprocess.CompletedProcess(cmd, 2),
                )


if __name__ == "__main__":

    unittest.main()
