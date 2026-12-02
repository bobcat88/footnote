#!/usr/bin/env python3
"""Unit tests for scripts/install_local.py."""

from __future__ import annotations

import datetime as dt
import io
import json
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import install_local  # noqa: E402


class TestInstallLocal(unittest.TestCase):
    def test_detect_from_dlls(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            install_dir = Path(tmp)
            self.assertEqual(
                install_local.detect_required_features(install_dir, platform="win32"),
                "",
            )
            (install_dir / "llama.dll").write_bytes(b"dll")
            self.assertEqual(
                install_local.detect_required_features(install_dir, platform="win32"),
                "gpu-module",
            )

        with tempfile.TemporaryDirectory() as tmp:
            install_dir = Path(tmp)
            (install_dir / "ggml-vulkan.dll").write_bytes(b"dll")
            self.assertEqual(
                install_local.detect_required_features(install_dir, platform="win32"),
                "gpu-module",
            )

    def test_detect_from_binary_markers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            install_dir = Path(tmp)
            exe = install_dir / "footnote.exe"
            exe.write_bytes(b"MZ...ggml-vulkan.dll...")
            self.assertEqual(
                install_local.detect_required_features(install_dir, platform="win32"),
                "gpu-module",
            )

    def test_explicit_and_no_gpu_module_overrides(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            install_dir = Path(tmp)
            (install_dir / "llama.dll").write_bytes(b"dll")
            self.assertEqual(
                install_local.detect_required_features(
                    install_dir, explicit_features="memory,code", platform="win32"
                ),
                "memory,code",
            )
            self.assertEqual(
                install_local.detect_required_features(
                    install_dir, no_gpu_module=True, platform="win32"
                ),
                "",
            )

    def test_build_env_windows_gpu_module(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            llvm_bin = Path(tmp) / "LLVM" / "bin"
            llvm_bin.mkdir(parents=True)
            env = install_local.build_env(
                {"PATH": "C:\\Windows", "RUSTC_WRAPPER": "sccache"},
                use_gpu_module=True,
                platform="win32",
                llvm_bin=llvm_bin,
            )
            self.assertEqual(env["RUSTC_WRAPPER"], "")
            self.assertEqual(env["CMAKE_BUILD_PARALLEL_LEVEL"], "1")
            self.assertEqual(env["MSBUILDDISABLENODEREUSE"], "1")
            self.assertEqual(env["LIBCLANG_PATH"], str(llvm_bin))

    def test_install_binary_rotates_existing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            built = root / "target" / "footnote.exe"
            built.parent.mkdir(parents=True)
            built.write_bytes(b"new-binary")

            install_dir = root / "install"
            install_dir.mkdir()
            old = install_dir / "footnote.exe"
            old.write_bytes(b"old-binary")

            now = dt.datetime(2026, 12, 2, 6, 30, 0)
            dest = install_local.install_binary(built, install_dir, now=now)
            self.assertEqual(dest.read_bytes(), b"new-binary")
            rotated = install_dir / "footnote.exe.replaced-20261202-063000"
            self.assertTrue(rotated.is_file())
            self.assertEqual(rotated.read_bytes(), b"old-binary")

    def test_verify_installed_checks_gpu_module_status(self) -> None:
        def make_runner(payload: dict) -> object:
            def runner(*_args, **_kwargs) -> subprocess.CompletedProcess[str]:
                return subprocess.CompletedProcess(
                    args=["footnote.exe", "status"],
                    returncode=0,
                    stdout=json.dumps(payload),
                    stderr="",
                )

            return runner

        exe = Path("footnote.exe")
        with self.assertRaises(RuntimeError):
            install_local.verify_installed(
                exe,
                expect_gpu_module=True,
                runner=make_runner(
                    {"models": {"llama": False}, "embedding_device": {"gpu_module_built": True}}
                ),
            )
        with self.assertRaises(RuntimeError):
            install_local.verify_installed(
                exe,
                expect_gpu_module=True,
                runner=make_runner(
                    {"models": {"llama": True}, "embedding_device": {"gpu_module_built": False}}
                ),
            )
        result = install_local.verify_installed(
            exe,
            expect_gpu_module=True,
            runner=make_runner(
                {"models": {"llama": True}, "embedding_device": {"gpu_module_built": True}}
            ),
        )
        self.assertTrue(result["models"]["llama"])

    def test_dry_run_cli_smoke(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = install_local.main(["--install-dir", tmp, "--dry-run"])
            self.assertEqual(rc, 0)
            plan = json.loads(buf.getvalue())
            self.assertEqual(plan["install_dir"], tmp)
            self.assertIn("cargo_cmd", plan)
            self.assertIn("expect_gpu_module", plan)


if __name__ == "__main__":
    unittest.main()
