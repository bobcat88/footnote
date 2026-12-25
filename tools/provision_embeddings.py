"""Explicit provisioning only: fetch immutable PUBLIC model artifacts, never documents.

    python tools/provision_embeddings.py                  provision every recipe below
    python tools/provision_embeddings.py bekko-a8m gte-small

Each artifact is pinned to a Hugging Face commit. Every recipe must pin `sha256` (provisioning refuses one that does not) and is verified against the pinned hashes (the same ones the
benchmark lock holds: bench/models.lock.json) and refused on a mismatch; the manifest written beside the files is what the Rust core
and the embedding helper check before every use.
"""
import hashlib
import json
import os
import re
import sys
import tempfile
from pathlib import Path
import urllib.error
import urllib.parse
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
CHUNK_BYTES = 1024 * 1024
MAX_ARTIFACT_BYTES = {
    "tokenizer.json": 64 * 1024 * 1024,
    "model.onnx": 512 * 1024 * 1024,
}
CANDIDATES = {
    # Default pair (benchmark protocol v1, see BENCHMARKS.md): a multilingual model and an English one, blended 50/50.
    "bekko-a8m": {
        "repo": "hotchpotch/bekko-embedding-v1-a8m", "revision": "c721113d59a1d91b447450324f51c4b3332c924a",
        "onnx": "onnx/model.onnx", "query_prefix": "", "passage_prefix": "", "max_length": 512, "pad_token": "<pad>",
        "quantization": "none (fp32)",
        "sha256": {"model.onnx": "96d8cc6199e96357b21b2fb12f6d7ffd2d4abc7b182fe94b5468fbd6dc819af7",
                   "tokenizer.json": "8bd47075711f75a143d1b78e01a41cc65c1c591b00d3cfeffc23db07adce1392"},
    },
    "gte-small": {
        "repo": "Xenova/gte-small", "revision": "5927d1727bb12db490052a1b33265ad78058de08",
        "onnx": "onnx/model_quantized.onnx", "query_prefix": "", "passage_prefix": "", "max_length": 512, "pad_token": "[PAD]",
        "quantization": "onnx-dynamic-int8",
        "sha256": {"model.onnx": "18dec105109b6004369799ca4761fb8fb413c64172c02147bcfac186b5c5f6cb",
                   "tokenizer.json": "da0e79933b9ed51798a3ae27893d3c5fa4a201126cef75586296df9b4d2c62a0"},
    },
    # Earlier models, kept for the existing tests and for comparison.
    "e5-small": {
        "repo": "Xenova/multilingual-e5-small", "revision": "761b726dd34fb83930e26aab4e9ac3899aa1fa78",
        "onnx": "onnx/model_quantized.onnx", "query_prefix": "query: ", "passage_prefix": "passage: ", "max_length": 512,
        "pad_token": "<pad>", "quantization": "onnx-dynamic-int8",
        "sha256": {"model.onnx": "f80102d3f2a1229f387d3c81909990d8945513e347b0eab049f7de3c6f98c193",
                   "tokenizer.json": "0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39"},
    },
    "minilm": {
        "repo": "Xenova/paraphrase-multilingual-MiniLM-L12-v2", "revision": "2c4055b12046f11709e9df2c122e59ffbdc2f900",
        "onnx": "onnx/model_quantized.onnx", "query_prefix": "", "passage_prefix": "", "max_length": 128, "pad_token": "<pad>",
        "quantization": "onnx-dynamic-int8",
        "sha256": {"model.onnx": "66fc00f5f29afcaff34092e1bdd20008ca3918265a82fb9695a551e510cc4ebc",
                   "tokenizer.json": "b60b6b43406a48bf3638526314f3d232d97058bc93472ff2de930d43686fa441"},
    },
}


class _HttpsOnlyRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        resolved = urllib.parse.urljoin(req.full_url, newurl)
        scheme = urllib.parse.urlsplit(resolved).scheme.lower()
        if scheme != "https":
            raise urllib.error.URLError(f"refusing non-HTTPS redirect to {scheme or 'unknown'}://")
        return super().redirect_request(req, fp, code, msg, headers, resolved)


def _build_https_opener():
    opener = urllib.request.OpenerDirector()
    for handler in (
        urllib.request.ProxyHandler(),
        urllib.request.HTTPSHandler(),
        _HttpsOnlyRedirectHandler(),
        urllib.request.HTTPErrorProcessor(),
        urllib.request.HTTPDefaultErrorHandler(),
        urllib.request.UnknownHandler(),
    ):
        opener.add_handler(handler)
    return opener


_HTTPS_OPENER = _build_https_opener()


def _open_https(url, timeout=120):
    if urllib.parse.urlsplit(url).scheme.lower() != "https":
        raise urllib.error.URLError(f"refusing non-HTTPS URL: {url}")
    return _HTTPS_OPENER.open(url, timeout=timeout)


def _reject_symlink(target, label):
    if target.is_symlink():
        raise SystemExit(f"{label}: refusing symlink {target}")


def _sha256(path):
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def _download_to_temp(url, destination, max_bytes, label):
    with _open_https(url, timeout=120) as resp:
        headers = getattr(resp, "headers", None)
        if headers is not None:
            raw_len = headers.get("Content-Length")
            if raw_len is not None:
                try:
                    announced = int(raw_len)
                except ValueError:
                    announced = None
                if announced is not None and announced > max_bytes:
                    raise SystemExit(
                        f"{label}: announced Content-Length {announced} exceeds cap of {max_bytes} bytes"
                    )
        fd, tmp_name = tempfile.mkstemp(prefix=".download-", suffix=".partial", dir=destination)
        tmp_path = Path(tmp_name)
        hasher = hashlib.sha256()
        total = 0
        try:
            with os.fdopen(fd, "wb") as out:
                fd = None
                while True:
                    chunk = resp.read(CHUNK_BYTES)
                    if not chunk:
                        break
                    total += len(chunk)
                    if total > max_bytes:
                        raise SystemExit(f"{label}: download exceeded cap of {max_bytes} bytes")
                    hasher.update(chunk)
                    out.write(chunk)
            return tmp_path, hasher.hexdigest(), total
        except BaseException:
            if fd is not None:
                os.close(fd)
            tmp_path.unlink(missing_ok=True)
            raise


def _write_atomic_text(destination, target, text, label):
    _reject_symlink(target, label)
    fd, tmp_name = tempfile.mkstemp(prefix=".manifest-", suffix=".tmp", dir=destination)
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as out:
            fd = None
            out.write(text)
        _reject_symlink(target, label)
        os.replace(tmp_path, target)
    except BaseException:
        if fd is not None:
            os.close(fd)
        tmp_path.unlink(missing_ok=True)
        raise


def provision(name):
    r = CANDIDATES[name]
    for local in ("model.onnx", "tokenizer.json"):  # fail closed: never write an unverified digest into the manifest
        if not re.fullmatch(r"[0-9a-f]{64}", r["sha256"].get(local, "")):
            raise SystemExit(f"{name}/{local}: no pinned sha256 in CANDIDATES; refusing to provision unverified files")
    destination = ROOT / "artifacts/models" / name
    for part in (ROOT / "artifacts", ROOT / "artifacts/models", destination):
        _reject_symlink(part, name)
    destination.mkdir(parents=True, exist_ok=True)
    _reject_symlink(destination, name)
    artifacts = {}
    for remote, local in [("tokenizer.json", "tokenizer.json"), (r["onnx"], "model.onnx")]:
        path = destination / local
        _reject_symlink(path, f"{name}/{local}")
        url = f"https://huggingface.co/{r['repo']}/resolve/{r['revision']}/{remote}"
        pinned = r["sha256"].get(local)
        max_bytes = MAX_ARTIFACT_BYTES[local]
        if not path.exists():
            tmp_path, digest, size = _download_to_temp(url, destination, max_bytes, f"{name}/{local}")
            try:
                if pinned and digest != pinned:  # verify before the file can reach the live path
                    raise SystemExit(f"{name}/{local}: sha256 {digest} does not match the pinned {pinned}; file removed")
                _reject_symlink(path, f"{name}/{local}")
                os.replace(tmp_path, path)
            except BaseException:
                tmp_path.unlink(missing_ok=True)
                raise
        else:
            digest = _sha256(path)
            if pinned and digest != pinned:
                path.unlink()
                raise SystemExit(f"{name}/{local}: sha256 {digest} does not match the pinned {pinned}; file removed")
            size = path.stat().st_size
        artifacts[local] = {"sha256": digest, "bytes": size, "url": url}
    manifest = {"repository": r["repo"], "revision": r["revision"], "files": artifacts, "pooling": "attention-mask-mean-l2",
                "query_prefix": r["query_prefix"], "passage_prefix": r["passage_prefix"], "max_length": r["max_length"],
                "pad_token": r["pad_token"], "dimension": 384, "quantization": r["quantization"]}
    _write_atomic_text(
        destination,
        destination / "manifest.json",
        json.dumps(manifest, indent=2) + "\n",
        f"{name}/manifest.json",
    )
    print(json.dumps({"name": name, "path": destination.as_posix(), "manifest": manifest}))


if __name__ == "__main__":
    for name in sys.argv[1:] or CANDIDATES:
        provision(name)
