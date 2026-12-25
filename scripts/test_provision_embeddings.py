"""Every provisioning recipe pins its artifacts (#173): `python scripts/test_provision_embeddings.py`."""
import contextlib
import email.message
import hashlib
import importlib.util
import io
import os
import re
import tempfile
import unittest
import urllib.error
import urllib.request
import urllib.response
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
                mock.patch.object(pe._HTTPS_OPENER, "open") as fetch:
            with self.assertRaises(SystemExit):
                pe.provision("x")
            fetch.assert_not_called()
            self.assertEqual(list(Path(tmp).rglob("*")), [])

    def _provision_with_download(self, tmp, payload):
        recipe = {**pe.CANDIDATES["minilm"]}

        def fetch(url, timeout=None):
            return io.BytesIO(payload)
        return (
            mock.patch.object(pe, "ROOT", Path(tmp)),
            mock.patch.dict(pe.CANDIDATES, {"x": recipe}),
            mock.patch.object(pe._HTTPS_OPENER, "open", side_effect=fetch),
        )

    def test_wrong_digest_never_reaches_the_live_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, candidates, fetch = self._provision_with_download(tmp, b"not the pinned bytes")
            live = []
            real_replace = os.replace

            def spy(src, dst):
                live.append(Path(dst).name)
                return real_replace(src, dst)
            with root, candidates, fetch, mock.patch.object(pe.os, "replace", spy):
                with self.assertRaises(SystemExit):
                    pe.provision("x")
            self.assertEqual(live, [])
            self.assertEqual([p for p in Path(tmp).rglob("*") if p.is_file()], [])

    def test_matching_digest_is_moved_to_the_live_path(self):
        payload = b"pinned bytes"
        digest = hashlib.sha256(payload).hexdigest()
        with tempfile.TemporaryDirectory() as tmp:
            recipe = {**pe.CANDIDATES["minilm"], "sha256": {"model.onnx": digest, "tokenizer.json": digest}}
            with mock.patch.object(pe, "ROOT", Path(tmp)), \
                    mock.patch.dict(pe.CANDIDATES, {"x": recipe}), \
                    mock.patch.object(pe._HTTPS_OPENER, "open", side_effect=lambda u, timeout=None: io.BytesIO(payload)), \
                    mock.patch("builtins.print"):
                pe.provision("x")
            folder = Path(tmp) / "artifacts/models/x"
            self.assertEqual((folder / "model.onnx").read_bytes(), payload)
            self.assertTrue((folder / "manifest.json").is_file())
            self.assertFalse(list(folder.glob("*.partial")))
            self.assertFalse(list(folder.glob("*.tmp")))

    def test_oversized_download_is_rejected_and_cleaned_up(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, candidates, fetch = self._provision_with_download(tmp, b"x" * 32)
            with root, candidates, fetch, \
                    mock.patch.object(pe, "CHUNK_BYTES", 8), \
                    mock.patch.dict(pe.MAX_ARTIFACT_BYTES, {"tokenizer.json": 16, "model.onnx": 16}):
                with self.assertRaisesRegex(SystemExit, "exceeded cap"):
                    pe.provision("x")
            self.assertEqual([p for p in Path(tmp).rglob("*") if p.is_file()], [])

    def test_https_to_http_redirect_is_refused(self):
        for target in ("http://evil.example/tokenizer.json", "ftp://evil.example/tokenizer.json"):
            with self.subTest(target=target), tempfile.TemporaryDirectory() as tmp:
                def fake_https_open(_self, req):
                    headers = email.message.Message()
                    headers["Location"] = target
                    resp = urllib.response.addinfourl(io.BytesIO(b""), headers, req.full_url, code=302)
                    resp.msg = "Found"
                    return resp

                with mock.patch.object(pe, "ROOT", Path(tmp)), \
                        mock.patch.dict(pe.CANDIDATES, {"x": {**pe.CANDIDATES["minilm"]}}), \
                        mock.patch.object(urllib.request.HTTPSHandler, "https_open", fake_https_open):
                    with self.assertRaisesRegex(urllib.error.URLError, "refusing non-HTTPS redirect"):
                        pe.provision("x")
                self.assertEqual([p for p in Path(tmp).rglob("*") if p.is_file()], [])

    def test_mid_stream_error_cleans_up_partial_file(self):
        class FailingStream:
            def __init__(self):
                self.calls = 0

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

            def read(self, _size=-1):
                self.calls += 1
                if self.calls == 1:
                    return b"first-chunk"
                raise OSError("connection reset mid-stream")

        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(pe, "ROOT", Path(tmp)), \
                mock.patch.dict(pe.CANDIDATES, {"x": {**pe.CANDIDATES["minilm"]}}), \
                mock.patch.object(pe._HTTPS_OPENER, "open", side_effect=lambda u, timeout=None: FailingStream()):
            with self.assertRaisesRegex(OSError, "connection reset"):
                pe.provision("x")
            self.assertEqual([p for p in Path(tmp).rglob("*") if p.is_file()], [])

    def test_symlink_paths_are_refused(self):
        payload = b"pinned bytes"
        digest = hashlib.sha256(payload).hexdigest()
        recipe = {**pe.CANDIDATES["minilm"], "sha256": {"model.onnx": digest, "tokenizer.json": digest}}
        for case in ("destination", "artifact", "manifest"):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                dest = root / "artifacts/models/x"
                outside = root / "outside"
                if case == "destination":
                    outside.mkdir(parents=True)
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    target = dest
                    link_target = outside
                elif case == "artifact":
                    outside.write_bytes(b"outside")
                    dest.mkdir(parents=True, exist_ok=True)
                    target = dest / "tokenizer.json"
                    link_target = outside
                else:
                    outside.write_text("{}", encoding="utf-8")
                    dest.mkdir(parents=True, exist_ok=True)
                    target = dest / "manifest.json"
                    link_target = outside

                real_symlink = True
                try:
                    os.symlink(link_target, target, target_is_directory=(case == "destination"))
                except OSError:
                    real_symlink = False

                real_is_symlink = Path.is_symlink

                def fake_is_symlink(p):
                    return p == target or real_is_symlink(p)

                symlink_patch = contextlib.nullcontext() if real_symlink else mock.patch.object(Path, "is_symlink", fake_is_symlink)
                with mock.patch.object(pe, "ROOT", root), \
                        mock.patch.dict(pe.CANDIDATES, {"x": recipe}), \
                        mock.patch.object(pe._HTTPS_OPENER, "open", side_effect=lambda u, timeout=None: io.BytesIO(payload)), \
                        symlink_patch:
                    with self.assertRaisesRegex(SystemExit, "refusing symlink"):
                        pe.provision("x")
                self.assertFalse(list(dest.glob("*.partial")) if dest.exists() and not dest.is_symlink() else [])
                self.assertFalse(list(dest.glob("*.tmp")) if dest.exists() and not dest.is_symlink() else [])


if __name__ == "__main__":
    unittest.main()
