"""Tests for the plugin release files (#388): plugins_manifest.py, and the release key the pipeline checks signatures with
being the key the engine pins."""

from __future__ import annotations

import hashlib
import json
import re
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import plugins_manifest  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent


class ReleaseKeyTest(unittest.TestCase):
    def test_ci_release_key_is_the_first_pinned_key(self) -> None:
        ci = (ROOT / ".gitlab-ci.yml").read_text(encoding="utf-8")
        signing = (ROOT / "src" / "signing.rs").read_text(encoding="utf-8")
        ci_keys = set(re.findall(r"RELEASE_PUBLIC_KEY:\s*([0-9a-f]{64})\b", ci))
        pinned = re.search(r"PINNED_RELEASE_KEYS:[^=]*=\s*&\[\s*\"([0-9a-f]{64})\"", signing)
        self.assertTrue(ci_keys, "no RELEASE_PUBLIC_KEY in .gitlab-ci.yml")
        self.assertIsNotNone(pinned, "no PINNED_RELEASE_KEYS in src/signing.rs")
        self.assertEqual(ci_keys, {pinned.group(1)})


PIN_VAR = "FOOTNOTE_PLUGIN_PINNED_SHA256_GPU_VULKAN"


def installer_windows_script() -> str:
    """The text of the installer:windows job, up to the next top-level key."""
    ci = (ROOT / ".gitlab-ci.yml").read_text(encoding="utf-8")
    match = re.search(r"^installer:windows:\n(.*?)(?=^\S)", ci, re.M | re.S)
    if match is None:
        raise AssertionError("no installer:windows job in .gitlab-ci.yml")
    return match.group(1)


class PinnedGpuHashTest(unittest.TestCase):
    """The Windows release engine pins the SHA-256 of the ggml-vulkan.dll built beside it (#388)."""

    def setUp(self) -> None:
        self.job = installer_windows_script()

    def index(self, needle: str, start: int = 0) -> int:
        i = self.job.find(needle, start)
        self.assertNotEqual(i, -1, f"{needle!r} not found in installer:windows")
        return i

    def test_the_engine_reads_the_variable_ci_sets(self) -> None:
        for path in (ROOT / "src" / "plugins.rs", ROOT / "crates" / "search" / "src" / "device.rs"):
            self.assertIn(f'option_env!("{PIN_VAR}")', path.read_text(encoding="utf-8"), path)

    def test_the_hash_is_pinned_then_the_engine_rebuilt(self) -> None:
        sha = self.index("$gsha = (Get-FileHash $gpuModule -Algorithm SHA256).Hash.ToLower()")
        check = self.index("$gsha -notmatch '^[0-9a-f]{64}$'", sha)
        pin = self.index(f"$env:{PIN_VAR} = $gsha", check)
        build = self.index("cargo build --release --locked --features vulkan", pin)
        exit_check = self.index("if ($LASTEXITCODE) { exit $LASTEXITCODE }", build)
        unset = self.index(f"Remove-Item Env:\\{PIN_VAR}", exit_check)
        self.assertLess(self.index("$gpuModule = (Resolve-Path gpu\\ggml-vulkan.dll).Path"), sha)
        self.assertLess(self.index('"$gsha  ggml-vulkan.dll" | Set-Content'), pin)
        # llama.cpp is not rebuilt with another generator: CMAKE_GENERATOR stays until the pinned build is done.
        self.assertGreater(self.index("Remove-Item Env:\\CMAKE_GENERATOR"), unset)

    def test_the_built_engine_says_it_carries_the_pin(self) -> None:
        unset = self.index(f"Remove-Item Env:\\{PIN_VAR}")
        offer = self.index("& $engine plugins install gpu-vulkan 2>&1", unset)
        self.assertNotIn("--yes", self.job[offer : self.job.index("\n", offer)])
        self.index("$offer -notmatch 'SHA-256 pinned in this engine'", offer)

    def test_the_probe_installs_the_module_as_the_engine_expects(self) -> None:
        copy = self.index('Copy-Item $gpuModule, "$gpuModule.sha256" probe\\state\\gpu\\')
        receipt = self.index("probe\\state\\plugins\\gpu-vulkan\\installed.json", copy)
        verify = self.index("& probe\\footnote.exe plugins verify gpu-vulkan", receipt)
        self.index("& probe\\footnote.exe models list", verify)
        self.index("ggml_backend_init", verify)

    def test_the_probe_receipt_has_every_receipt_field(self) -> None:
        plugins = (ROOT / "src" / "plugins.rs").read_text(encoding="utf-8")
        body = re.search(r"pub struct Receipt \{(.*?)\n\}", plugins, re.S)
        self.assertIsNotNone(body, "no Receipt in src/plugins.rs")
        fields = set(re.findall(r"pub (\w+):", body.group(1)))
        start = self.index("[ordered]@{")
        block = self.job[start : self.index("ConvertTo-Json", start)]
        self.assertEqual(set(re.findall(r"(\w+) = ", block)), fields)
        for value in ("id = 'gpu-vulkan'", "name = 'Vulkan GPU acceleration'", "platform = 'windows-x64'",
                      "version = $engineVersion", "abi_version = 1", "sha256 = $gsha", "signature_key_id = $null"):
            self.assertIn(value, block)

    def test_ci_yaml_parses(self) -> None:
        try:
            import yaml
        except ImportError:
            self.skipTest("PyYAML is not installed")
        jobs = yaml.safe_load((ROOT / ".gitlab-ci.yml").read_text(encoding="utf-8"))
        self.assertIn("installer:windows", jobs)


class ManifestTest(unittest.TestCase):
    def test_entries_come_from_the_built_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dll = Path(tmp) / "ggml-vulkan.dll"
            dll.write_bytes(b"built module")
            out = Path(tmp) / "plugins-manifest.json"
            code = plugins_manifest.main(
                ["--version", "v0.18.0", "--out", str(out), "--plugin", f"gpu-vulkan:windows-x64:{dll}"]
            )
            self.assertEqual(code, 0)
            data = json.loads(out.read_text(encoding="utf-8"))
        self.assertEqual(data["version"], "0.18.0")
        self.assertEqual(
            data["plugins"],
            [
                {
                    "id": "gpu-vulkan",
                    "platform": "windows-x64",
                    "asset": "ggml-vulkan.dll",
                    "version": "0.18.0",
                    "abi_version": 1,
                    "size": len(b"built module"),
                    "sha256": hashlib.sha256(b"built module").hexdigest(),
                }
            ],
        )

    def test_bad_entries_are_refused(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ok = Path(tmp) / "a.dll"
            ok.write_bytes(b"x")
            for spec in ["gpu-vulkan", f"GPU:windows-x64:{ok}", f"x:win/x64:{ok}", f"x:windows-x64:{tmp}/missing.dll"]:
                with self.assertRaises(ValueError, msg=spec):
                    plugins_manifest.manifest("1.0.0", [spec])
            with self.assertRaises(ValueError):
                plugins_manifest.manifest("1.0 0", [f"x:windows-x64:{ok}"])


if __name__ == "__main__":
    unittest.main()
