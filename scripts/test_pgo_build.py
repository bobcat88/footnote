#!/usr/bin/env python3
"""Unit tests for scripts/pgo_build.py: no build, no benchmark."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pgo_build  # noqa: E402


def ops(median: float, keys: list[str] | None = None, stable: bool = True) -> dict:
    op: dict = {"median_s": median}
    if keys is not None:
        op.update(result_keys=keys, keys_stable=stable)
    return {"find": op}


class TestPgoBuild(unittest.TestCase):
    def test_parses_tool_versions(self) -> None:
        self.assertEqual(
            pgo_build.parse_rustc_verbose("rustc 1.100.1\nhost: x86_64-pc-windows-msvc\nLLVM version: 23.1.5\n"),
            ("x86_64-pc-windows-msvc", "23.1.5"),
        )
        with self.assertRaises(pgo_build.PgoError):
            pgo_build.parse_rustc_verbose("rustc 1.100.1\n")
        self.assertEqual(pgo_build.parse_profdata_version("  LLVM version 23.1.5-rust-1.100.1-stable\n"), "23.1.5")
        self.assertIsNone(pgo_build.parse_profdata_version("nothing"))

    def test_profdata_of_another_llvm_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tool = Path(tmp) / "llvm-profdata"
            tool.touch()
            reply = subprocess.CompletedProcess([], 0, "LLVM version 23.1.7\n", "")
            with mock.patch.object(pgo_build, "_run", return_value=reply):
                with self.assertRaisesRegex(pgo_build.PgoError, "23.1.7"):
                    pgo_build.find_profdata(str(tool), "host", "23.1.5")
                self.assertEqual(pgo_build.find_profdata(str(tool), "host", "23.1.7"), tool.resolve())

    def test_missing_component_is_added_with_rustup(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tool = Path(tmp) / "lib" / "rustlib" / "host" / "bin" / f"llvm-profdata{pgo_build.EXE}"

            def fake(cmd, **_kw):
                if cmd[:2] == ["rustc", "--print"]:
                    return subprocess.CompletedProcess(cmd, 0, tmp + "\n", "")
                if cmd[0] == "rustup":
                    self.assertEqual(cmd, ["rustup", "component", "add", "llvm-tools"])
                    tool.parent.mkdir(parents=True)
                    tool.touch()
                    return subprocess.CompletedProcess(cmd, 0, "", "")
                return subprocess.CompletedProcess(cmd, 0, "LLVM version 23.1.5\n", "")

            with mock.patch.object(pgo_build, "_run", side_effect=fake):
                with mock.patch.object(pgo_build.shutil, "which", return_value=None):
                    with self.assertRaisesRegex(pgo_build.PgoError, "--llvm-profdata"):
                        pgo_build.find_profdata(None, "host", "23.1.5")
                with mock.patch.object(pgo_build.shutil, "which", return_value="rustup"):
                    self.assertEqual(pgo_build.find_profdata(None, "host", "23.1.5"), tool.resolve())

    def test_variant_env_changes_only_lto_and_profile_flag(self) -> None:
        self.assertEqual(pgo_build.variant_env("thin", {}), {"CARGO_PROFILE_DIST_LTO": "thin", "RUSTC_WRAPPER": ""})
        self.assertEqual(pgo_build.variant_env("fat", {})["CARGO_PROFILE_DIST_LTO"], "fat")
        env = pgo_build.variant_env("pgo", {"RUSTFLAGS": "-Cdebuginfo=0"}, rustflag="-Cprofile-use=C:/a b/p.profdata")
        self.assertEqual(env["CARGO_ENCODED_RUSTFLAGS"], "-Cdebuginfo=0\x1f-Cprofile-use=C:/a b/p.profdata")
        self.assertEqual(env["CARGO_PROFILE_DIST_LTO"], "thin")

    def test_target_cpu_is_refused(self) -> None:
        for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"):
            with self.assertRaisesRegex(pgo_build.PgoError, "target-cpu"):
                pgo_build.variant_env("thin", {key: "-Ctarget-cpu=x86-64-v3"})

    def test_rollback_switch(self) -> None:
        self.assertFalse(pgo_build.pgo_enabled({"FOOTNOTE_RELEASE_PGO": "0"}))
        self.assertTrue(pgo_build.pgo_enabled({}))
        self.assertTrue(pgo_build.pgo_enabled({"FOOTNOTE_RELEASE_PGO": "1"}))

    def test_merge_rounds_pools_samples_and_flags_unstable_keys(self) -> None:
        a = {"ops": {"find": {"runs": [1.0, 3.0], "result_keys": ["x"]}, "pack": {"runs": [1.0]}}}
        b = {"ops": {"find": {"runs": [2.0], "result_keys": ["y"]}, "pack": {"runs": [3.0]}}}
        merged = pgo_build.merge_rounds([a, b])
        self.assertEqual(merged["find"]["median_s"], 2.0)
        self.assertEqual(merged["find"]["samples"], 3)
        self.assertFalse(merged["find"]["keys_stable"])
        self.assertNotIn("result_keys", merged["pack"])
        self.assertTrue(pgo_build.merge_rounds([a, a])["find"]["keys_stable"])

    def test_geomean_speedup(self) -> None:
        base = {"a": {"median_s": 2.0}, "b": {"median_s": 1.0}}
        cand = {"a": {"median_s": 1.0}, "b": {"median_s": 2.0}}
        self.assertAlmostEqual(pgo_build.geomean_speedup_pct(base, cand), 0.0)
        self.assertAlmostEqual(pgo_build.geomean_speedup_pct({"a": base["a"]}, {"a": cand["a"]}), 100.0)
        self.assertIsNone(pgo_build.geomean_speedup_pct(base, {}))

    def test_keys_identical(self) -> None:
        self.assertTrue(pgo_build.keys_identical(ops(1, ["a", "b"]), ops(1, ["a", "b"])))
        self.assertFalse(pgo_build.keys_identical(ops(1, ["a", "b"]), ops(1, ["b", "a"])))
        self.assertFalse(pgo_build.keys_identical(ops(1, ["a"]), ops(1, ["a"], stable=False)))
        self.assertIsNone(pgo_build.keys_identical(ops(1, []), ops(1, [])), "empty results prove nothing")
        silent = {"hook": {"median_s": 1, "result_keys": [], "keys_stable": True}}
        noisy = {"hook": {"median_s": 1, "result_keys": ["x"], "keys_stable": True}}
        self.assertTrue(pgo_build.keys_identical({**ops(1, ["a"]), **silent}, {**ops(1, ["a"]), **silent}))
        self.assertFalse(pgo_build.keys_identical({**ops(1, ["a"]), **silent}, {**ops(1, ["a"]), **noisy}))
        self.assertIsNone(pgo_build.keys_identical(ops(1), ops(1)))

    def test_promotion_needs_all_four_gates(self) -> None:
        self.assertTrue(pgo_build.promotion_gates(8.0, 5.0, 15.0, True)["promote"])
        for args in (
            (7.9, 5.0, 15.0, True), (8.0, 5.1, 15.0, True), (8.0, 5.0, 15.1, True), (8.0, 5.0, 15.0, False),
            (None, 5.0, 15.0, True), (8.0, None, 15.0, True), (8.0, 5.0, None, True), (8.0, 5.0, 15.0, None),
        ):
            self.assertFalse(pgo_build.promotion_gates(*args)["promote"], args)

    def test_scorecard_without_the_real_profile_does_not_promote(self) -> None:
        builds = {
            "thin": {"size_bytes": 100, "build_seconds": 60.0},
            "pgo": {"size_bytes": 103, "build_seconds": 180.0},
        }
        fast = {"thin": ops(2.0, ["k"]), "pgo": ops(1.0, ["k"])}
        card = pgo_build.scorecard(builds, {"small": fast})
        self.assertAlmostEqual(card["variants"]["pgo"]["size_pct"], 3.0)
        self.assertAlmostEqual(card["variants"]["pgo"]["extra_minutes"], 2.0)
        self.assertFalse(card["promotion"]["promote"])
        self.assertTrue(pgo_build.scorecard(builds, {"real": fast})["promotion"]["promote"])

    def test_rollback_switch_builds_without_pgo(self) -> None:
        built: list[str] = []

        def fake_build(name, *_a):
            built.append(name)
            return {"exe": "x", "size_bytes": 1, "build_seconds": 1.0}

        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "r.json"
            with (
                mock.patch.dict(pgo_build.os.environ, {"FOOTNOTE_RELEASE_PGO": "0"}),
                mock.patch.object(pgo_build, "build_variant", side_effect=fake_build),
                mock.patch.object(pgo_build, "measure", return_value={}),
                mock.patch.object(pgo_build, "find_profdata") as find,
                mock.patch.object(
                    pgo_build, "_run",
                    return_value=subprocess.CompletedProcess([], 0, "host: h\nLLVM version: 1.2.3\n", ""),
                ),
                mock.patch("builtins.print"),
            ):
                self.assertEqual(pgo_build.main(["--work-dir", tmp, "--out", str(out)]), 0)
            find.assert_not_called()
            self.assertEqual(built, ["thin", "fat"])
            self.assertNotIn("promotion", json.loads(out.read_text(encoding="utf-8")))


if __name__ == "__main__":
    unittest.main()
