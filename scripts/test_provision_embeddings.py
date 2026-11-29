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


if __name__ == "__main__":
    unittest.main()
