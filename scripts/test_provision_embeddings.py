"""Tests for `tools/provision_embeddings.py` (#261): `python scripts/test_provision_embeddings.py`. No network."""
import contextlib
import hashlib
import io
import json
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tools"))

import provision_embeddings as pe  # noqa: E402

HEX64 = re.compile(r"[0-9a-f]{64}")


def rust_recipes():
    """name -> (repo, revision, file, sha256 pairs) for every recipe in src/models.rs."""
    text = (ROOT / "src/models.rs").read_text(encoding="utf-8")
    start = text.index("const RECIPES: &[Recipe] = &[")
    out = {}
    for block in text[start:text.index("\n];", start)].split("Recipe {")[1:]:
        field = lambda key: re.search(rf'\b{key}: "([^"]*)"', block).group(1)
        pins = dict(re.findall(r'\(\s*"([^"]+)",\s*"([0-9a-f]{64})",?\s*\)', block))
        out[field("name")] = (field("repo"), field("revision"), field("file"), pins)
    return out


class PinTests(unittest.TestCase):
    def test_every_recipe_pins_both_artifacts(self):
        for name, recipe in pe.CANDIDATES.items():
            for local in ("model.onnx", "tokenizer.json"):
                with self.subTest(recipe=name, file=local):
                    self.assertRegex(recipe["sha256"].get(local, ""), HEX64)

    def test_pins_match_the_engine_recipes(self):
        rust = rust_recipes()
        for name, recipe in pe.CANDIDATES.items():
            with self.subTest(recipe=name):
                self.assertIn(name, rust, "every provisioned model is one the engine knows")
                repo, revision, file, pins = rust[name]
                self.assertEqual((recipe["repo"], recipe["revision"], recipe["onnx"]), (repo, revision, file))
                self.assertEqual(recipe["sha256"], pins)


class ProvisionTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        patcher = mock.patch.object(pe, "ROOT", self.root)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.dest = self.root / "artifacts/models/toy"

    def recipe(self, sha256):
        return {"repo": "x/toy", "revision": "0" * 40, "onnx": "onnx/model.onnx", "query_prefix": "", "passage_prefix": "",
                "max_length": 8, "pad_token": "<pad>", "quantization": "none", "sha256": sha256}

    def run_provision(self, sha256, download):
        with mock.patch.dict(pe.CANDIDATES, {"toy": self.recipe(sha256)}), \
                mock.patch.object(pe.urllib.request, "urlretrieve", side_effect=download) as fetch, \
                contextlib.redirect_stdout(io.StringIO()):
            pe.provision("toy")
        return fetch

    def test_missing_pin_refused_before_any_download(self):
        fetch = mock.Mock(side_effect=AssertionError("must not download an unpinned artifact"))
        for pins in ({}, {"model.onnx": "a" * 64}, {"model.onnx": "a" * 64, "tokenizer.json": ""}):
            with self.subTest(pins=pins), self.assertRaises(SystemExit) as refused:
                self.run_provision(pins, fetch)
            self.assertIn("no pinned sha256", str(refused.exception))
        fetch.assert_not_called()
        self.assertFalse(any(self.dest.iterdir()) if self.dest.exists() else False)

    def test_mismatch_never_lands_at_the_final_path(self):
        def download(url, partial):
            Path(partial).write_bytes(b"tampered")
        real_hash = pe.sha256_file
        hashed = []

        def hash_before_publication(path):
            hashed.append(Path(path).name)
            self.assertFalse((self.dest / "tokenizer.json").exists(), "a download is hashed before it takes its final name")
            return real_hash(path)
        with mock.patch.object(pe, "sha256_file", side_effect=hash_before_publication), \
                self.assertRaises(SystemExit) as refused:
            self.run_provision({"model.onnx": "a" * 64, "tokenizer.json": "b" * 64}, download)
        self.assertIn("does not match the pinned", str(refused.exception))
        self.assertEqual(hashed, ["tokenizer.partial"])
        self.assertEqual(list(self.dest.iterdir()), [], "neither the file nor its .partial is left behind")

    def test_tampered_existing_file_is_removed_not_trusted(self):
        self.dest.mkdir(parents=True)
        (self.dest / "tokenizer.json").write_bytes(b"tampered")
        fetch = mock.Mock(side_effect=AssertionError("an existing file is checked, not fetched again"))
        with self.assertRaises(SystemExit):
            self.run_provision({"model.onnx": "a" * 64, "tokenizer.json": "b" * 64}, fetch)
        self.assertEqual(list(self.dest.iterdir()), [])

    def test_verified_artifacts_are_placed_and_recorded(self):
        body = {"tokenizer.json": b"tok", "model.onnx": b"onnx"}

        def download(url, partial):
            Path(partial).write_bytes(body["tokenizer.json" if url.endswith("tokenizer.json") else "model.onnx"])
        pins = {local: hashlib.sha256(data).hexdigest() for local, data in body.items()}
        self.run_provision(pins, download)
        manifest = json.loads((self.dest / "manifest.json").read_text(encoding="utf-8"))
        self.assertEqual({k: v["sha256"] for k, v in manifest["files"].items()}, pins)
        self.assertEqual(sorted(p.name for p in self.dest.iterdir()), ["manifest.json", "model.onnx", "tokenizer.json"])


if __name__ == "__main__":
    unittest.main()
