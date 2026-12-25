#!/usr/bin/env python3
"""Unit tests for scripts/release_local.py and the hosted CI backup."""

from __future__ import annotations

import json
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
        gitlab_attached: list[str] = []
        github_attached: list[str] = []
        tag = "v0.18.0"

        def fake_runner(cmd, **kwargs):
            recorded.append(list(cmd))
            if cmd[:3] == ["glab", "release", "view"]:
                return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="404")
            if cmd[:3] == ["glab", "release", "upload"]:
                gitlab_attached.append(Path(cmd[4]).name)
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")
            if cmd[:2] == ["glab", "api"]:
                links = [
                    {
                        "name": name,
                        "direct_asset_url": f"{release_local.GITLAB_PROJECT_URL}/-/releases/{tag}/downloads/{name}",
                    }
                    for name in gitlab_attached
                ]
                return subprocess.CompletedProcess(
                    args=cmd, returncode=0, stdout=json.dumps({"assets": {"links": links}}), stderr=""
                )
            if cmd[:3] == ["gh", "release", "view"]:
                if not github_attached:
                    return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="not found")
                return subprocess.CompletedProcess(
                    args=cmd,
                    returncode=0,
                    stdout=json.dumps({"assets": [{"name": name} for name in github_attached]}),
                    stderr="",
                )
            if cmd[:3] == ["gh", "release", "upload"]:
                github_attached.extend(Path(p).name for p in cmd[cmd.index("--clobber") + 1 :])
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")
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
        self.assertGreaterEqual(len(recorded), 1)
        # shutil.which keeps the PATHEXT case on Windows (bash.EXE) when Git is not under Program Files.
        self.assertTrue(recorded[0][0].lower().endswith(("bash", "bash.exe")))
        self.assertEqual(recorded[0][1:3], ["scripts/publish_wiki.sh", "v0.18.0"])
        self.assertNotIn("\\", recorded[0][1])
        create_cmds = [c for c in recorded if c[:3] == ["glab", "release", "create"]]
        self.assertEqual(len(create_cmds), 1)
        self.assertEqual(create_cmds[0][:6], ["glab", "release", "create", tag, "--name", tag])
        self.assertEqual(len(create_cmds[0]), 8)
        upload_cmds = [c for c in recorded if c[:3] == ["glab", "release", "upload"]]
        self.assertEqual([Path(c[4]).name for c in upload_cmds], ["footnote.zip"])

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
            with mock.patch.object(release_local.os, "name", "nt"):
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
            with mock.patch.object(release_local.os, "name", "posix"):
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
                with mock.patch.object(release_local.os, "name", "nt"):
                    with mock.patch.object(release_local, "_gguf_target_dir", return_value=short_target):
                        with mock.patch.dict("os.environ", {"CARGO_TARGET_DIR": ""}, clear=False), \
                 mock.patch.object(release_local, "find_inno_setup", return_value=None):
                            built = release_local.build_artifacts(
                                root,
                                "0.28.7",
                                out_dir,
                                dry_run=False,
                                runner=fake_runner,
                                which_fn=lambda _: None,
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
        attached = ["a.zip"]
        b_attempts = 0
        sleeps: list[float] = []
        seen: list[list[str]] = []

        def links_json() -> str:
            return json.dumps(
                {
                    "assets": {
                        "links": [
                            {
                                "name": name,
                                "direct_asset_url": f"{release_local.GITLAB_PROJECT_URL}/-/releases/{tag}/downloads/{name}",
                            }
                            for name in attached
                        ]
                    }
                }
            )

        def fake_runner(cmd, **kwargs):
            nonlocal b_attempts
            seen.append(list(cmd))
            if cmd[:3] == ["glab", "release", "view"]:
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="{}", stderr="")
            if cmd[:2] == ["glab", "api"]:
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout=links_json(), stderr="")
            if cmd[:3] == ["glab", "release", "upload"]:
                name = Path(cmd[4]).name
                self.assertEqual(name, "b.sig", "already-attached a.zip must be skipped")
                b_attempts += 1
                if b_attempts == 1:
                    return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="502 Bad Gateway")
                attached.append(name)
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")
            raise AssertionError(f"unexpected cmd: {cmd}")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            notes = root / "notes.md"
            notes.write_text("notes\n", encoding="utf-8")
            a = root / "a.zip"
            b = root / "b.sig"
            a.write_bytes(b"a")
            b.write_bytes(b"b")
            release_local._publish_gitlab_release(
                root, tag, [a, b], notes, runner=fake_runner, sleep_fn=sleeps.append
            )

        self.assertFalse(any(c[:3] == ["glab", "release", "create"] for c in seen))
        self.assertEqual(b_attempts, 2)
        self.assertEqual(sleeps, [2])

    def test_publish_gitlab_confirms_already_attached_after_upload_error(self) -> None:
        tag = "v0.30.0"
        attached: list[str] = []
        upload_calls = 0
        sleeps: list[float] = []

        def fake_runner(cmd, **kwargs):
            nonlocal upload_calls
            if cmd[:3] == ["glab", "release", "view"]:
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="{}", stderr="")
            if cmd[:2] == ["glab", "api"]:
                links = [
                    {
                        "name": name,
                        "direct_asset_url": f"{release_local.GITLAB_PROJECT_URL}/-/releases/{tag}/downloads/{name}",
                    }
                    for name in attached
                ]
                return subprocess.CompletedProcess(
                    args=cmd, returncode=0, stdout=json.dumps({"assets": {"links": links}}), stderr=""
                )
            if cmd[:3] == ["glab", "release", "upload"]:
                upload_calls += 1
                attached.append(Path(cmd[4]).name)
                return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="connection reset")
            raise AssertionError(f"unexpected cmd: {cmd}")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            notes = root / "notes.md"
            notes.write_text("notes\n", encoding="utf-8")
            a = root / "a.zip"
            a.write_bytes(b"a")
            release_local._publish_gitlab_release(
                root, tag, [a], notes, runner=fake_runner, sleep_fn=sleeps.append
            )

        self.assertEqual(upload_calls, 1)
        self.assertEqual(sleeps, [])

    def test_publish_gitlab_rejects_bad_direct_asset_url(self) -> None:
        tag = "v0.30.0"

        def fake_runner(cmd, **kwargs):
            if cmd[:3] == ["glab", "release", "view"]:
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="{}", stderr="")
            if cmd[:2] == ["glab", "api"]:
                payload = {
                    "assets": {
                        "links": [
                            {
                                "name": "a.zip",
                                "direct_asset_url": "https://gitlab.com/wrong/url/a.zip",
                            }
                        ]
                    }
                }
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout=json.dumps(payload), stderr="")
            raise AssertionError(f"unexpected cmd: {cmd}")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            notes = root / "notes.md"
            notes.write_text("notes\n", encoding="utf-8")
            a = root / "a.zip"
            a.write_bytes(b"a")
            with self.assertRaises(release_local.ReleaseError) as ctx:
                release_local._publish_gitlab_release(root, tag, [a], notes, runner=fake_runner, sleep_fn=lambda _: None)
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
                    return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="not found")
                return subprocess.CompletedProcess(
                    args=cmd,
                    returncode=0,
                    stdout=json.dumps({"assets": [{"name": n} for n in sorted(attached)], "isDraft": is_draft}),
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
                    payload = existing if "assets,isDraft" in cmd else [{"name": a.name} for a in assets]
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
                 mock.patch.object(release_local.os, "name", "nt"), \
                 mock.patch.object(release_local, "_gguf_target_dir", return_value=short_target), \
                 mock.patch.object(release_local, "find_inno_setup", return_value=None):
                release_local.build_artifacts(
                    root,
                    "0.32.0",
                    out_dir,
                    dry_run=False,
                    runner=fake_runner,
                    which_fn=lambda name: r"C:\bin\ninja.exe" if name in ("ninja", "ninja.exe") else None,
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
                        root, "0.32.0", out_dir, dry_run=False, allow_missing_plugins=False, runner=fake_runner, which_fn=lambda _: None
                    )
                built = release_local.build_artifacts(
                    root, "0.32.0", out_dir, dry_run=False, allow_missing_plugins=True, runner=fake_runner, which_fn=lambda _: None
                )
            self.assertTrue(any(p.name.endswith(".zip") for p in built))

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

    def test_publish_gitlab_parallel_uploads_and_retries(self) -> None:
        import threading

        tag = "v0.32.0"
        lock = threading.Lock()
        attached: set[str] = set()
        retried: set[str] = set()

        def fake_runner(cmd, **kwargs):
            if cmd[:3] == ["glab", "release", "view"]:
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="{}", stderr="")
            if cmd[:2] == ["glab", "api"]:
                with lock:
                    links = [
                        {
                            "name": name,
                            "direct_asset_url": f"{release_local.GITLAB_PROJECT_URL}/-/releases/{tag}/downloads/{name}",
                        }
                        for name in sorted(attached)
                    ]
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout=json.dumps({"assets": {"links": links}}), stderr="")
            if cmd[:3] == ["glab", "release", "upload"]:
                name = Path(cmd[4]).name
                with lock:
                    if name == "a2.bin" and name not in retried:
                        retried.add(name)
                        return subprocess.CompletedProcess(args=cmd, returncode=1, stdout="", stderr="503")
                    attached.add(name)
                return subprocess.CompletedProcess(args=cmd, returncode=0, stdout="", stderr="")
            raise AssertionError(f"unexpected cmd: {cmd}")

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
                root, tag, assets, notes, runner=fake_runner, sleep_fn=lambda _: None, max_workers=4
            )
        self.assertEqual(len(attached), 6)
        self.assertEqual(retried, {"a2.bin"})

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
                    dry_run=False,
                    runner=fake_runner,
                    which_fn=lambda _: None,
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
                    dry_run=False,
                    allow_missing_plugins=True,
                    runner=fake_runner,
                    which_fn=lambda _: None,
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
                    dry_run=False,
                    runner=fake_runner,
                    which_fn=lambda _: None,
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
                 mock.patch.object(release_local, "validate_preconditions"), \
                 mock.patch.object(release_local, "extract_changelog_notes", return_value="notes\n"), \
                 mock.patch.object(release_local, "build_artifacts", return_value=[]) as m_build, \
                 mock.patch.object(release_local, "package_and_sign", return_value=[]):
                rc_fresh = release_local.main(base_args)
                self.assertEqual(rc_fresh, 0)
                m_build.assert_called_once()
                self.assertFalse((out_dir / "ggml-vulkan.dll").exists())
                self.assertFalse((out_dir / "ggml-cpu-stale.dll").exists())

                rc_skip = release_local.main([*base_args, "--skip-build"])
                self.assertEqual(rc_skip, 0)
                m_build.assert_called_once()
                self.assertTrue((out_dir / "ggml-vulkan.dll").is_file())
                self.assertTrue((out_dir / "ggml-cpu-stale.dll").is_file())

            out_dir_no_plugins = Path(tmp) / "out-no-plugins"
            with mock.patch.dict("os.environ", {"LOCALAPPDATA": str(lad)}, clear=False), \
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
                self.assertEqual(rc_no_plugins, 0)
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
            with mock.patch.dict("os.environ", {"LOCALAPPDATA": str(lad)}, clear=False), \
                 mock.patch.object(release_local, "validate_preconditions"), \
                 mock.patch.object(release_local, "extract_changelog_notes", return_value="notes\n"), \
                 mock.patch.object(release_local, "build_artifacts", side_effect=fake_build), \
                 mock.patch.object(release_local, "collect_local_plugin_dlls", side_effect=spy_collect), \
                 mock.patch.object(release_local, "package_and_sign", side_effect=fake_package):
                rc = release_local.main(base_args)
                self.assertEqual(rc, 0)
            self.assertEqual(call_order, ["build_artifacts", "collect_local_plugin_dlls", "package_and_sign"])

            out_no_plugins = Path(tmp) / "out-no-plugins"
            with mock.patch.dict("os.environ", {"LOCALAPPDATA": str(lad)}, clear=False), \
                 mock.patch.object(release_local, "validate_preconditions"), \
                 mock.patch.object(release_local, "extract_changelog_notes", return_value="notes\n"), \
                 mock.patch.object(release_local, "build_artifacts", return_value=[]), \
                 mock.patch.object(release_local, "collect_local_plugin_dlls") as m_collect, \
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

            produced = release_local.build_linux_plugins(
                root,
                out,
                which_fn=lambda name: r"C:\Windows\System32\wsl.exe" if name in ("wsl", "wsl.exe") else None,
                runner=fake_runner,
            )
            self.assertEqual(len(calls), 1)
            self.assertEqual(calls[0][:4], ["wsl", "-e", "bash", "-lc"])
            self.assertIn("libllama-common", calls[0][4])
            self.assertEqual(
                sorted(p.name for p in produced),
                [
                    "footnote-lang-cpp-x86_64-unknown-linux-gnu.so",
                    "libfootnote_gguf.so",
                    "libggml-cpu-x64.so",
                ],
            )

            with self.assertRaises(release_local.ReleaseError):
                release_local.build_linux_plugins(root, out, which_fn=lambda _: None, runner=fake_runner)


if __name__ == "__main__":
    unittest.main()
