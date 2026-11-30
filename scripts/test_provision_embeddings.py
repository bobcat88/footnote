"""Every provisioning recipe pins its artifacts (#173): `python scripts/test_provision_embeddings.py`."""
import importlib.util
import re
import tempfile
import unittest
from pathlib import Path
from unittest import mock

TOOL = Path(__file__).resolve().parents[1] / "tools" / "provision_embeddings.py"
spec = importlib.util.spec_from_file_location("provision_embeddings", TOOL)
pe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pe)
HEX64 = re.compile(r"[0-9a-f]{64}")


class Pins(unittest.TestCase):
    def test_every_recipe_pins_model_and_tokenizer(self):
        for name, r in pe.CANDIDATES.items():
            for local in ("model.onnx", "tokenizer.json"):
                self.assertTrue(HEX64.fullmatch(r["sha256"].get(local, "")), f"{name}/{local} is not pinned to a 64-hex sha256")

    def test_pins_match_the_rust_catalogue(self):
        rust = (TOOL.parents[1] / "src" / "models.rs").read_text(encoding="utf-8")
        for name, r in pe.CANDIDATES.items():
            for local, digest in r["sha256"].items():
                self.assertIn(digest, rust, f"{name}/{local} differs from src/models.rs")

    def test_unpinned_recipe_is_refused_before_anything_is_written(self):
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(pe, "ROOT", Path(tmp)), \
                mock.patch.dict(pe.CANDIDATES, {"x": {**pe.CANDIDATES["minilm"], "sha256": {}}}), \
                mock.patch.object(pe.urllib.request, "urlretrieve") as fetch:
            with self.assertRaises(SystemExit):
                pe.provision("x")
            fetch.assert_not_called()
            self.assertEqual(list(Path(tmp).rglob("*")), [])

    def _provision_with_download(self, tmp, payload):
        recipe = {**pe.CANDIDATES["minilm"]}

        def fetch(url, target):
            Path(target).write_bytes(payload)
        return mock.patch.object(pe, "ROOT", Path(tmp)), mock.patch.dict(pe.CANDIDATES, {"x": recipe}),             mock.patch.object(pe.urllib.request, "urlretrieve", side_effect=fetch)

    def test_wrong_digest_never_reaches_the_live_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, candidates, fetch = self._provision_with_download(tmp, b"not the pinned bytes")
            live = []
            real_replace = Path.replace

            def spy(self, target):
                live.append(Path(target).name)
                return real_replace(self, target)
            with root, candidates, fetch, mock.patch.object(Path, "replace", spy):
                with self.assertRaises(SystemExit):
                    pe.provision("x")
            self.assertEqual(live, [])
            self.assertEqual([p for p in Path(tmp).rglob("*") if p.is_file()], [])

    def test_matching_digest_is_moved_to_the_live_path(self):
        import hashlib
        payload = b"pinned bytes"
        digest = hashlib.sha256(payload).hexdigest()
        with tempfile.TemporaryDirectory() as tmp:
            recipe = {**pe.CANDIDATES["minilm"], "sha256": {"model.onnx": digest, "tokenizer.json": digest}}
            with mock.patch.object(pe, "ROOT", Path(tmp)), mock.patch.dict(pe.CANDIDATES, {"x": recipe}),                     mock.patch.object(pe.urllib.request, "urlretrieve", side_effect=lambda u, t: Path(t).write_bytes(payload)),                     mock.patch("builtins.print"):
                pe.provision("x")
            folder = Path(tmp) / "artifacts/models/x"
            self.assertEqual((folder / "model.onnx").read_bytes(), payload)
            self.assertFalse(list(folder.glob("*.partial")))


if __name__ == "__main__":
    unittest.main()
