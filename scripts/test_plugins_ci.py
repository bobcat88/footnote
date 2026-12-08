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
