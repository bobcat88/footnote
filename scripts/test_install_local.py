#!/usr/bin/env python3
"""Unit tests for scripts/install_local.py."""

from __future__ import annotations

import datetime as dt
import io
import json
import os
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
                builds_llama=True,
                platform="win32",
                llvm_bin=llvm_bin,
            )
            self.assertEqual(env["RUSTC_WRAPPER"], "sccache")
            self.assertEqual(env["CMAKE_BUILD_PARALLEL_LEVEL"], "1")
            self.assertEqual(env["MSBUILDDISABLENODEREUSE"], "1")
            self.assertEqual(env["LIBCLANG_PATH"], str(llvm_bin))

    def _build_with(self, *results: tuple[int, str]) -> tuple[int, list[dict[str, str]]]:
        pending = list(results)
        envs: list[dict[str, str]] = []

        def runner(cmd, env, cwd=None, check=False) -> subprocess.CompletedProcess[str]:
            envs.append(env)
            code, output = pending.pop(0)
            return subprocess.CompletedProcess(cmd, code, output, "")

        with redirect_stdout(io.StringIO()):
            code = install_local.cargo_retry(["cargo", "build"], {"RUSTC_WRAPPER": "sccache"}, runner=runner)
        return code, envs

    def test_a_normal_build_keeps_rustc_wrapper(self) -> None:
        code, envs = self._build_with((0, "Finished"))
        self.assertEqual(code, 0)
        self.assertEqual(envs, [{"RUSTC_WRAPPER": "sccache"}])

    def test_an_sccache_failure_retries_once_without_the_wrapper(self) -> None:
        failures = ("Filename too long. (os error 206)", "sccache: error: failed to execute compile")
        for output in failures:
            for retry_code in (0, 101):
                with self.subTest(output=output, retry_code=retry_code):
                    code, envs = self._build_with((101, output), (retry_code, output))
                    self.assertEqual(code, retry_code)
                    self.assertEqual(envs, [{"RUSTC_WRAPPER": "sccache"}, {"RUSTC_WRAPPER": ""}])

    def test_other_build_failures_are_not_retried(self) -> None:
        code, envs = self._build_with((101, "error[E0308]: mismatched types"))
        self.assertEqual(code, 101)
        self.assertEqual(envs, [{"RUSTC_WRAPPER": "sccache"}])

    def test_run_teed_echoes_and_captures_both_streams(self) -> None:
        script = "import sys; print('out', flush=True); print('sccache: error: x', file=sys.stderr); sys.exit(3)"
        buf = io.StringIO()
        with redirect_stdout(buf):
            res = install_local.run_teed([sys.executable, "-c", script], env=dict(os.environ))
        self.assertEqual(res.returncode, 3)
        for text in (res.stdout, buf.getvalue()):
            self.assertIn("out", text)
            self.assertIn("sccache: error: x", text)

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
            rotated = install_dir / "footnote.exe.replaced-20261202063000"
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

    def test_detect_from_the_gguf_loader_marker(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "footnote.exe"
            exe.write_bytes(b"MZ...footnote_gguf...")
            self.assertEqual(install_local.detect_required_features(Path(tmp), platform="win32"), "gpu-module")

    def test_llama_dlls_left_by_old_installers_are_set_aside(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            for n in ("llama.dll", "ggml.dll", "ggml-base.dll", "llama-common.dll", "ggml-cpu-haswell.dll", "vcomp140.dll"):
                (d / n).write_bytes(b"dll")
            stale = install_local.stale_llama_dlls(d)
            self.assertEqual(sorted(p.name for p in stale), sorted(
                ["llama.dll", "ggml.dll", "ggml-base.dll", "llama-common.dll", "ggml-cpu-haswell.dll"]))
            moved = install_local.set_aside(stale, now=dt.datetime(2026, 12, 9, 12, 0, 0))
            self.assertTrue(all(p.name.endswith(".replaced-20261209120000") for p in moved))
            self.assertTrue((d / "vcomp140.dll").is_file(), "the VC++ runtime stays")
            self.assertEqual(install_local.stale_llama_dlls(d), [])

    def test_a_local_runtime_build_is_placed_with_a_receipt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            target = root / "target"
            out = target / "release" / "build" / "llama-cpp-sys-2" / "abc" / "out"
            (out / "bin").mkdir(parents=True)
            (out / "backends").mkdir()
            (target / "release" / "footnote_gguf.dll").write_bytes(b"runtime")
            for n in ("ggml-base.dll", "ggml.dll", "llama.dll", "llama-common.dll"):
                (out / "bin" / n).write_bytes(n.encode())
            for v in ("x64", "haswell"):
                (out / "backends" / f"ggml-cpu-{v}.dll").write_bytes(v.encode())
            built = install_local.runtime_build_files(target, platform="win32")
            self.assertNotIn("llama-common.dll", built)
            self.assertEqual(len(built), 6)
            files = ["footnote_gguf.dll", "ggml-base.dll", "ggml.dll", "llama.dll", "ggml-cpu-haswell.dll"]
            offer = {"needs_consent": True, "plugin": {"id": "gguf-runtime", "name": "GGUF runtime (llama.cpp)",
                     "platform": "windows-x64", "version": "0.17.0", "abi_version": 1, "files": files}}
            state = root / "state"
            stray = state / "plugins" / "gguf-runtime" / "ggml-cpu-x64.dll"
            stray.parent.mkdir(parents=True)
            stray.write_bytes(b"old")
            stray_upper = state / "plugins" / "gguf-runtime" / "ggml-cpu-evil.DLL"
            stray_upper.write_bytes(b"evil")
            receipt_path = install_local.place_gguf_runtime(offer, built, state, now=1)
            receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
            self.assertFalse(stray.exists(), "a library the receipt does not list is removed")
            self.assertFalse(stray_upper.exists(), "an uppercase stray DLL is also removed")
            self.assertEqual(receipt["id"], "gguf-runtime")
            self.assertEqual(receipt["sha256"], install_local.file_sha256(state / "plugins" / "gguf-runtime" / files[0]))
            self.assertEqual([f["name"] for f in receipt["files"]], files[1:])
            self.assertIsNone(receipt["signature_key_id"])
            # Every field of the engine's receipt (src/plugins/receipt.rs), so it reads it.
            plugins = (Path(__file__).resolve().parent.parent / "src" / "plugins" / "receipt.rs").read_text(encoding="utf-8")
            import re
            body = re.search(r"pub struct Receipt \{(.*?)\n\}", plugins, re.S)
            self.assertEqual(set(re.findall(r"pub (\w+):", body.group(1))), set(receipt))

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

    def test_runtime_target_dir_defaults_beside_manifest(self) -> None:
        self.assertEqual(install_local.runtime_target_dir({}), Path("crates") / "gguf-runtime" / "target")
        custom = Path(tempfile.gettempdir()).resolve() / "x"
        self.assertEqual(install_local.runtime_target_dir({"CARGO_TARGET_DIR": str(custom)}), custom)

    def test_launcher_dry_run_and_command_planning(self) -> None:
        self.assertEqual(
            install_local.build_launcher_cmd(),
            ["npx", "tauri", "build", "--no-bundle"],
        )
        with tempfile.TemporaryDirectory() as tmp:
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = install_local.main(["--install-dir", tmp, "--launcher", "--dry-run"])
            self.assertEqual(rc, 0)
            plan = json.loads(buf.getvalue())
            self.assertTrue(plan["launcher"])
            self.assertEqual(plan["launcher_cmd"], ["npx", "tauri", "build", "--no-bundle"])
            self.assertEqual(plan["launcher_cwd"], str(Path("apps") / "launcher"))
            self.assertEqual(
                plan["launcher_target_exe"],
                str(Path(tmp) / install_local.launcher_exe_name()),
            )

    def test_launcher_built_exe_resolution_respects_cargo_target_dir(self) -> None:
        self.assertEqual(
            install_local.launcher_built_exe({}, platform="win32"),
            Path("apps") / "launcher" / "src-tauri" / "target" / "release" / "footnote-launcher.exe",
        )
        custom = Path(tempfile.gettempdir()).resolve() / "x"
        self.assertEqual(
            install_local.launcher_built_exe({"CARGO_TARGET_DIR": str(custom)}, platform="win32"),
            custom / "release" / "footnote-launcher.exe",
        )

    def test_launcher_exe_name_follows_the_platform(self) -> None:
        self.assertEqual(install_local.launcher_exe_name("win32"), "footnote-launcher.exe")
        for platform in ("linux", "darwin"):
            self.assertEqual(install_local.launcher_exe_name(platform), "footnote-launcher")
            self.assertEqual(install_local.launcher_built_exe({}, platform=platform).name, "footnote-launcher")

    def test_install_launcher_binary_rotates_existing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            built = root / "target" / "release" / "footnote-launcher.exe"
            built.parent.mkdir(parents=True)
            built.write_bytes(b"new-launcher")

            install_dir = root / "install"
            install_dir.mkdir()
            old = install_dir / "footnote-launcher.exe"
            old.write_bytes(b"old-launcher")

            now = dt.datetime(2026, 12, 16, 9, 0, 0)
            dest = install_local.install_binary(built, install_dir, now=now)
            self.assertEqual(dest.read_bytes(), b"new-launcher")
            rotated = install_dir / "footnote-launcher.exe.replaced-20261216090000"
            self.assertTrue(rotated.is_file())
            self.assertEqual(rotated.read_bytes(), b"old-launcher")

    def test_install_binary_rolls_back_when_copy_fails(self) -> None:
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            built = root / "footnote.exe"
            built.write_bytes(b"new-bin")
            install_dir = root / "install"
            install_dir.mkdir()
            dest = install_dir / "footnote.exe"
            dest.write_bytes(b"old-bin")

            with mock.patch.object(install_local.shutil, "copy2", side_effect=OSError("disk full")):
                with self.assertRaises(OSError):
                    install_local.install_binary(built, install_dir, now=dt.datetime(2026, 12, 17, 10, 0, 0))
            self.assertTrue(dest.is_file(), "existing binary must be restored on copy2 failure")
            self.assertEqual(dest.read_bytes(), b"old-bin")

    def test_install_binary_partial_write_leaves_the_old_binary(self) -> None:
        from unittest import mock

        def partial_copy(_src, dst):
            Path(dst).write_bytes(b"ne")
            raise OSError("disk full")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            built = root / "footnote.exe"
            built.write_bytes(b"new-bin")
            install_dir = root / "install"
            install_dir.mkdir()
            dest = install_dir / "footnote.exe"
            for had_old in (False, True):
                if had_old:
                    dest.write_bytes(b"old-bin")
                with self.subTest(had_old=had_old), mock.patch.object(install_local.shutil, "copy2", new=partial_copy):
                    with self.assertRaises(OSError):
                        install_local.install_binary(built, install_dir)
                    expected = ["footnote.exe"] if had_old else []
                    self.assertEqual([p.name for p in install_dir.iterdir()], expected)
            self.assertEqual(dest.read_bytes(), b"old-bin")

    def test_install_binary_restores_the_old_binary_when_the_move_fails(self) -> None:
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            built = root / "footnote.exe"
            built.write_bytes(b"new-bin")
            install_dir = root / "install"
            install_dir.mkdir()
            (install_dir / "footnote.exe").write_bytes(b"old-bin")
            with mock.patch.object(install_local, "_replace_file_resilient", side_effect=RuntimeError("locked")):
                with self.assertRaises(RuntimeError):
                    install_local.install_binary(built, install_dir)
            self.assertEqual([p.name for p in install_dir.iterdir()], ["footnote.exe"])
            self.assertEqual((install_dir / "footnote.exe").read_bytes(), b"old-bin")

    def test_install_binary_refuses_a_symlinked_destination(self) -> None:
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            built = root / "footnote.exe"
            built.write_bytes(b"new-bin")
            install_dir = root / "install"
            install_dir.mkdir()
            dest = install_dir / "footnote.exe"
            dest.write_bytes(b"old-bin")
            # Patched so the refusal is tested even where creating a symlink needs a privilege.
            with mock.patch.object(Path, "is_symlink", new=lambda self_p: self_p == dest):
                with self.assertRaisesRegex(RuntimeError, "symlinked"):
                    install_local.install_binary(built, install_dir)
            self.assertEqual([p.name for p in install_dir.iterdir()], ["footnote.exe"])
            self.assertEqual(dest.read_bytes(), b"old-bin")

    def _linux_runtime_build(self, root: Path) -> tuple[Path, Path]:
        out = root / "target" / "release" / "build" / "llama-cpp-sys-2" / "abc" / "out"
        (out / "lib").mkdir(parents=True)
        (out / "backends").mkdir()
        (root / "target" / "release" / "libfootnote_gguf.so").write_bytes(b"runtime")
        return root / "target", out / "lib"

    def test_linux_runtime_libraries_resolve_cmake_symlinks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            target, lib = self._linux_runtime_build(Path(tmp).resolve())
            for stem in ("ggml-base", "ggml", "llama"):
                real = lib / f"lib{stem}.so.0.1"
                real.write_bytes(stem.encode())
                try:
                    (lib / f"lib{stem}.so").symlink_to(real.name)
                except OSError:
                    self.skipTest("symlink privilege unavailable")
            built = install_local.runtime_build_files(target, platform="linux")
            self.assertEqual(built["libllama.so"], lib / "libllama.so.0.1")
            self.assertFalse(any(p.is_symlink() for p in built.values()))

    def test_linux_runtime_library_outside_the_build_is_refused(self) -> None:
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            target, lib = self._linux_runtime_build(root)
            for stem in ("ggml-base", "ggml", "llama"):
                (lib / f"lib{stem}.so").write_bytes(stem.encode())
            outside = root / "evil.so"
            outside.write_bytes(b"evil")
            real_resolve = Path.resolve

            def resolve(self_p: Path, strict: bool = False) -> Path:
                if self_p.name == "libllama.so":
                    return outside
                return real_resolve(self_p, strict=strict)

            # Stands in for a symlink that leaves the build folder, without needing the privilege to make one.
            with mock.patch.object(Path, "resolve", new=resolve):
                with self.assertRaisesRegex(RuntimeError, "outside the build folder"):
                    install_local.runtime_build_files(target, platform="linux")

    def test_set_aside_avoids_same_second_collision(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            now = dt.datetime(2026, 12, 17, 10, 0, 0)
            (d / "llama.dll.replaced-20261217100000").write_bytes(b"first")
            dll = d / "llama.dll"
            dll.write_bytes(b"second")
            moved = install_local.set_aside([dll], now=now)
            self.assertEqual(len(moved), 1)
            self.assertEqual(moved[0].name, "llama.dll.replaced-20261217100000-001")
            self.assertEqual((d / "llama.dll.replaced-20261217100000").read_bytes(), b"first")
            self.assertEqual(moved[0].read_bytes(), b"second")

    def test_has_binary_markers_streams_without_read_bytes(self) -> None:
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "footnote.exe"
            # Put marker across a 1 MiB chunk boundary to verify overlap handling too.
            exe.write_bytes(b"A" * ((1 << 20) - 5) + b"footnote_gguf" + b"B" * 100)
            with mock.patch.object(Path, "read_bytes", side_effect=AssertionError("must not read whole file")):
                self.assertTrue(install_local._has_binary_markers(exe))

    def test_install_gguf_runtime_without_llama_does_not_crash(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            exe = root / "footnote.exe"
            exe.write_bytes(b"exe")
            target = root / "target"
            calls = []

            def fake_run(cmd, **kwargs):
                calls.append(cmd)
                if cmd[0] == "cargo":
                    return subprocess.CompletedProcess(cmd, 0, "", "")
                return subprocess.CompletedProcess(cmd, 0, json.dumps({"note": "built without llama"}), "")

            res = install_local.install_gguf_runtime(exe, target, {}, runner=fake_run)
            self.assertIsNone(res)

    def test_place_gguf_runtime_rejects_symlinks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            real = root / "real.dll"
            real.write_bytes(b"dll")
            sym = root / "footnote_gguf.dll"
            try:
                sym.symlink_to(real)
            except OSError:
                self.skipTest("symlink privilege unavailable")
            offer = {
                "plugin": {
                    "id": "gguf-runtime",
                    "name": "GGUF runtime",
                    "platform": "windows-x64",
                    "version": "0.17.0",
                    "abi_version": 1,
                    "files": ["footnote_gguf.dll"],
                }
            }
            with self.assertRaises(RuntimeError):
                install_local.place_gguf_runtime(offer, {"footnote_gguf.dll": sym}, root / "state", now=1)

    def test_place_gguf_runtime_retries_transient_permission_error(self) -> None:
        import os
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "footnote_gguf.dll"
            src.write_bytes(b"new-dll")
            offer = {
                "plugin": {
                    "id": "gguf-runtime",
                    "name": "GGUF runtime",
                    "platform": "windows-x64",
                    "version": "0.30.0",
                    "abi_version": 1,
                    "files": ["footnote_gguf.dll"],
                }
            }
            real_replace = os.replace
            calls = 0
            sleeps: list[float] = []

            def flaky_replace(a, b):
                nonlocal calls
                calls += 1
                if calls <= 2:
                    raise PermissionError(5, "Access is denied")
                return real_replace(a, b)

            with mock.patch.object(install_local.os, "replace", side_effect=flaky_replace):
                receipt_path = install_local.place_gguf_runtime(
                    offer, {"footnote_gguf.dll": src}, root / "state", now=100, sleep_fn=sleeps.append
                )

            dest = root / "state" / "plugins" / "gguf-runtime"
            self.assertTrue(receipt_path.is_file())
            self.assertEqual((dest / "footnote_gguf.dll").read_bytes(), b"new-dll")
            self.assertEqual(sleeps, [0.2, 0.4])
            self.assertEqual(list(dest.glob(".*.tmp")), [])
            self.assertEqual(list(dest.glob(".*.replaced-*")), [])

    def test_place_gguf_runtime_rotates_locked_dll_aside_and_cleans_up_next_run(self) -> None:
        import os
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "footnote_gguf.dll"
            src.write_bytes(b"new-dll")
            state = root / "state"
            dest = state / "plugins" / "gguf-runtime"
            dest.mkdir(parents=True)
            target = dest / "footnote_gguf.dll"
            target.write_bytes(b"old-dll")
            offer = {
                "plugin": {
                    "id": "gguf-runtime",
                    "name": "GGUF runtime",
                    "platform": "windows-x64",
                    "version": "0.30.0",
                    "abi_version": 1,
                    "files": ["footnote_gguf.dll"],
                }
            }
            real_replace = os.replace
            real_unlink = Path.unlink
            sleeps: list[float] = []

            def replace_if_absent(a, b):
                if Path(b) == target and Path(b).exists():
                    raise PermissionError(5, "locked")
                return real_replace(a, b)

            def unlink_fail_backup(self_p: Path, missing_ok: bool = False):
                if ".replaced-" in self_p.name:
                    raise PermissionError(5, "still mapped")
                return real_unlink(self_p, missing_ok=missing_ok)

            with mock.patch.object(install_local.os, "replace", side_effect=replace_if_absent):
                with mock.patch.object(Path, "unlink", new=unlink_fail_backup):
                    install_local.place_gguf_runtime(
                        offer, {"footnote_gguf.dll": src}, state, now=200, sleep_fn=sleeps.append
                    )

            self.assertEqual(target.read_bytes(), b"new-dll")
            backups = list(dest.glob(".*.replaced-*"))
            self.assertEqual(len(backups), 1)
            backup_name = backups[0].name.lower()
            self.assertNotIn(".dll", backup_name)
            self.assertNotIn(".so", backup_name)
            self.assertEqual(backups[0].read_bytes(), b"old-dll")

            # Second run succeeds cleanly and removes the unlocked backup.
            install_local.place_gguf_runtime(
                offer, {"footnote_gguf.dll": src}, state, now=201, sleep_fn=lambda _: None
            )
            self.assertEqual(list(dest.glob(".*.replaced-*")), [])

    def test_place_gguf_runtime_restores_backup_if_replace_still_fails(self) -> None:
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "footnote_gguf.dll"
            src.write_bytes(b"new-dll")
            state = root / "state"
            dest = state / "plugins" / "gguf-runtime"
            dest.mkdir(parents=True)
            target = dest / "footnote_gguf.dll"
            target.write_bytes(b"old-dll")
            offer = {
                "plugin": {
                    "id": "gguf-runtime",
                    "name": "GGUF runtime",
                    "platform": "windows-x64",
                    "version": "0.30.0",
                    "abi_version": 1,
                    "files": ["footnote_gguf.dll"],
                }
            }

            with mock.patch.object(install_local.os, "replace", side_effect=PermissionError(5, "denied")):
                with self.assertRaises(RuntimeError) as ctx:
                    install_local.place_gguf_runtime(
                        offer, {"footnote_gguf.dll": src}, state, now=300, sleep_fn=lambda _: None
                    )
            self.assertIn("stop any running Footnote", str(ctx.exception))
            self.assertTrue(target.is_file())
            self.assertEqual(target.read_bytes(), b"old-dll")
            self.assertEqual(list(dest.glob(".*.replaced-*")), [])
            self.assertEqual(list(dest.glob(".*.tmp")), [])

    def test_should_install_gguf_runtime_auto_detects_and_honors_flags(self) -> None:
        import os
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "state"
            self.assertFalse(install_local.should_install_gguf_runtime(False, False, state))
            self.assertTrue(install_local.should_install_gguf_runtime(True, False, state))
            self.assertFalse(install_local.should_install_gguf_runtime(True, True, state))

            receipt = state / "plugins" / "gguf-runtime" / "installed.json"
            receipt.parent.mkdir(parents=True)
            receipt.write_text("{}", encoding="utf-8")
            self.assertTrue(install_local.should_install_gguf_runtime(False, False, state))
            self.assertFalse(install_local.should_install_gguf_runtime(False, True, state))

            install_dir = Path(tmp) / "install"
            with mock.patch.dict(os.environ, {"FOOTNOTE_STATE_DIR": str(state)}):
                buf = io.StringIO()
                with redirect_stdout(buf):
                    rc = install_local.main(["--install-dir", str(install_dir), "--dry-run"])
                self.assertEqual(rc, 0)
                self.assertTrue(json.loads(buf.getvalue())["gguf_runtime"])

                buf2 = io.StringIO()
                with redirect_stdout(buf2):
                    rc2 = install_local.main(
                        ["--install-dir", str(install_dir), "--no-gguf-runtime", "--dry-run"]
                    )
                self.assertEqual(rc2, 0)
                self.assertFalse(json.loads(buf2.getvalue())["gguf_runtime"])

    def test_backup_stamp_is_utc_in_the_format_of_the_engine(self) -> None:
        local = dt.datetime(2026, 12, 26, 1, 30, 5, tzinfo=dt.timezone(dt.timedelta(hours=2)))
        with tempfile.TemporaryDirectory() as tmp:
            f = Path(tmp) / "llama.dll"
            f.write_bytes(b"x")
            moved = install_local.set_aside([f], now=local)
            self.assertEqual(moved[0].name, "llama.dll.replaced-20261225233005")

    def test_install_binary_keeps_only_the_newest_replaced_copy_per_name(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            built = root / "footnote.exe"
            built.write_bytes(b"new")
            d = root / "install"
            d.mkdir()
            (d / "footnote.exe").write_bytes(b"old")
            (d / "footnote.exe.replaced-20260101-000000").write_bytes(b"legacy")
            (d / "footnote.exe.replaced-20260102000000").write_bytes(b"older")
            (d / "footnote-launcher.exe.replaced-20260101000000").write_bytes(b"other binary")
            install_local.install_binary(built, d, now=dt.datetime(2026, 12, 26, 10, 0, 0))
            self.assertEqual(
                sorted(p.name for p in d.glob("*.replaced-*")),
                ["footnote-launcher.exe.replaced-20260101000000", "footnote.exe.replaced-20261226100000"],
            )

    def test_prune_ignores_a_copy_still_in_use(self) -> None:
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            (d / "footnote.exe.replaced-20260101000000").write_bytes(b"in use")
            (d / "footnote.exe.replaced-20260102000000").write_bytes(b"newest")
            with mock.patch.object(Path, "unlink", side_effect=PermissionError(5, "in use")):
                install_local.prune_replaced(d / "footnote.exe")
            self.assertEqual(len(list(d.glob("*.replaced-*"))), 2)

    def test_install_launcher_restarts_a_running_tray_by_its_exact_path(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            built = root / "footnote-launcher.exe"
            built.write_bytes(b"new")
            d = root / "install"
            for running in (True, False):
                seen: list[tuple[str, str]] = []
                spawned: list[list[str]] = []

                def runner(cmd, **kwargs):
                    seen.append((cmd[-1], kwargs["env"]["FOOTNOTE_LAUNCHER_PATH"]))
                    return subprocess.CompletedProcess(cmd, 0, "stopped\n" if running else "", "")

                dest = install_local.install_launcher(
                    built, d, platform="win32", runner=runner, spawn=lambda cmd, **kw: spawned.append(cmd)
                )
                self.assertEqual(seen[0][1], str(dest.resolve()))
                self.assertIn("$_.Path -eq $env:FOOTNOTE_LAUNCHER_PATH", seen[0][0])
                self.assertEqual(spawned, [[str(dest), "--tray"]] if running else [])

            unnormalized = root / "sub" / ".." / "install"
            seen_norm: list[str] = []

            def runner_norm(cmd, **kwargs):
                seen_norm.append(kwargs["env"]["FOOTNOTE_LAUNCHER_PATH"])
                return subprocess.CompletedProcess(cmd, 0, "", "")

            dest_norm = install_local.install_launcher(
                built, unnormalized, platform="win32", runner=runner_norm, spawn=lambda *_a, **_kw: None
            )
            self.assertEqual(seen_norm, [str(dest_norm.resolve())])
            self.assertNotIn("..", seen_norm[0])

    def _vulkan_receipt(self, state: Path, *, signed: bool = True, sha: str | None = None) -> str:
        (state / "gpu").mkdir(parents=True, exist_ok=True)
        (state / "gpu" / "ggml-vulkan.dll").write_bytes(b"vulkan")
        real = install_local.file_sha256(state / "gpu" / "ggml-vulkan.dll")
        receipt = state / "plugins" / "gpu-vulkan" / "installed.json"
        receipt.parent.mkdir(parents=True, exist_ok=True)
        receipt.write_text(json.dumps({
            "id": "gpu-vulkan", "sha256": sha or real,
            "signature_key_id": "1e95948987e88ef7" if signed else None,
        }), encoding="utf-8")
        return real

    def test_vulkan_pin_needs_a_signed_receipt_that_matches_the_dll(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp)
            self.assertIsNone(install_local.verified_gpu_pin(state))
            real = self._vulkan_receipt(state)
            self.assertEqual(install_local.verified_gpu_pin(state), real)
            self._vulkan_receipt(state, signed=False)
            self.assertIsNone(install_local.verified_gpu_pin(state))
            self._vulkan_receipt(state, sha="0" * 64)
            self.assertIsNone(install_local.verified_gpu_pin(state))

    def test_gpu_module_build_gets_the_verified_vulkan_pin(self) -> None:
        import os
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "state"
            real = self._vulkan_receipt(state)
            key = "FOOTNOTE_PLUGIN_PINNED_SHA256_GPU_VULKAN"
            for features, expected in (("gpu-module", real), ("", None)):
                buf = io.StringIO()
                with mock.patch.dict(os.environ, {"FOOTNOTE_STATE_DIR": str(state)}), redirect_stdout(buf):
                    os.environ.pop(key, None)
                    install_local.main(["--install-dir", tmp, "--features", features, "--dry-run"])
                self.assertEqual(json.loads(buf.getvalue())["env"].get(key), expected)


if __name__ == "__main__":
    unittest.main()
