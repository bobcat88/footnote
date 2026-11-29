"""Explicit provisioning only: fetch immutable PUBLIC model artifacts, never documents.

    python tools/provision_embeddings.py                  provision every recipe below
    python tools/provision_embeddings.py bekko-a8m gte-small

Each artifact is pinned to a Hugging Face commit and a SHA-256 (the same pins as the engine's recipes in src/models.rs, checked by
scripts/test_provision_embeddings.py). A recipe without a pin for every file is refused, and a download that does not match its
pin is removed before it reaches its final name; the manifest written beside the files is what the Rust core and the embedding
helper check before every use.
"""
import hashlib
import json
import re
import sys
from pathlib import Path
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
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
SHA256_HEX = re.compile(r"[0-9a-f]{64}")


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as f:
        while block := f.read(1 << 20):
            digest.update(block)
    return digest.hexdigest()


def provision(name):
    r = CANDIDATES[name]
    files = [("tokenizer.json", "tokenizer.json"), (r["onnx"], "model.onnx")]
    # Fail closed: a recipe without a pin for every file is refused before anything is fetched.
    pins = {local: r["sha256"].get(local) or "" for _, local in files}
    for local, pinned in pins.items():
        if not SHA256_HEX.fullmatch(pinned):
            raise SystemExit(f"{name}/{local}: no pinned sha256 in the recipe; refusing an unverified download")
    destination = ROOT / "artifacts/models" / name
    destination.mkdir(parents=True, exist_ok=True)
    artifacts = {}
    for remote, local in files:
        path = destination / local
        url = f"https://huggingface.co/{r['repo']}/resolve/{r['revision']}/{remote}"
        # A download is checked at its .partial name, so an unverified file never sits at the final path.
        candidate = path if path.exists() else path.with_suffix(".partial")
        if candidate != path:
            urllib.request.urlretrieve(url, candidate)
        digest = sha256_file(candidate)
        if digest != pins[local]:
            candidate.unlink()
            raise SystemExit(f"{name}/{local}: sha256 {digest} does not match the pinned {pins[local]}; file removed")
        if candidate != path:
            candidate.replace(path)
        artifacts[local] = {"sha256": digest, "bytes": path.stat().st_size, "url": url}
    manifest = {"repository": r["repo"], "revision": r["revision"], "files": artifacts, "pooling": "attention-mask-mean-l2",
                "query_prefix": r["query_prefix"], "passage_prefix": r["passage_prefix"], "max_length": r["max_length"],
                "pad_token": r["pad_token"], "dimension": 384, "quantization": r["quantization"]}
    (destination / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"name": name, "path": destination.as_posix(), "manifest": manifest}))


if __name__ == "__main__":
    for name in sys.argv[1:] or CANDIDATES:
        provision(name)
