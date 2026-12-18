"""Offline CPU ONNX embeddings. Two entry points, one recipe.

    embed.py MODEL_DIR REQUEST.json        one request from a bounded local file, one JSON answer on stdout (legacy, one process per call)
    embed.py --serve MODEL_DIR             resident worker: verifies the model once, then answers one JSON line per JSON line on stdin

The worker exists because loading the model costs about a second and encoding one query costs a few milliseconds. The hash check and
the recipe check happen before the first answer; a request never selects a different model, a path or a recipe.
"""
import hashlib
import json
import os
import sys
from pathlib import Path

import numpy as np
import onnxruntime as ort
from tokenizers import Tokenizer

MAX_BATCH = 256
MAX_TEXT_BYTES = 64000


def too_long(text):
    """True when the UTF-8 encoding exceeds MAX_TEXT_BYTES. A str of n chars encodes to at most 4n bytes, so short texts skip the encode."""
    return len(text) * 4 > MAX_TEXT_BYTES and len(text.encode()) > MAX_TEXT_BYTES


class Embedder:
    def __init__(self, model_path):
        model = Path(model_path)
        manifest_path = model / "manifest.json"
        if model.is_symlink() or manifest_path.is_symlink():
            raise ValueError("model folder or manifest is a symlink")
        manifest_bytes = manifest_path.read_bytes()
        m = json.loads(manifest_bytes)
        if m["pooling"] != "attention-mask-mean-l2" or not 1 <= m["max_length"] <= 512 or m["dimension"] != 384:
            raise ValueError("unsupported embedding recipe")
        for name in ["model.onnx", "tokenizer.json"]:
            path = model / name
            if path.is_symlink():
                raise ValueError("model artifact hash mismatch: " + name)
            with path.open("rb") as f:
                digest = hashlib.file_digest(f, "sha256").hexdigest()
            if digest != m["files"][name]["sha256"]:
                raise ValueError("model artifact hash mismatch: " + name)
        self.m = m
        self.model_sha256 = hashlib.sha256(manifest_bytes).hexdigest()
        self.tokenizer = Tokenizer.from_file(str(model / "tokenizer.json"))
        self.tokenizer.enable_truncation(max_length=m["max_length"])
        pad_token = m.get("pad_token", "<pad>")
        pad_id = self.tokenizer.token_to_id(pad_token)
        if pad_id is None:
            raise ValueError("pad token not in vocabulary: " + pad_token)
        self.tokenizer.enable_padding(pad_id=pad_id, pad_token=pad_token)
        self.session = self._session(model, 2)  # queries: one short text, two threads keep latency low and steady
        # Documents: same graph, batches and order, more threads (half the logical CPUs; all of them was slower). Vectors are
        # identical to the two-thread session; 2.2x (gte-small) and 2.9x (bekko-a8m) faster.
        self.bulk = self._session(model, max(2, (os.cpu_count() or 4) // 2))
        self.input_names = tuple(i.name for i in self.session.get_inputs())  # same graph for both sessions

    @staticmethod
    def _session(model, threads):
        options = ort.SessionOptions()
        options.intra_op_num_threads = threads
        options.inter_op_num_threads = 1
        return ort.InferenceSession(str(model / "model.onnx"), sess_options=options, providers=["CPUExecutionProvider"])

    def encode(self, request):
        if not isinstance(request, dict):
            raise ValueError("request must be a JSON object")
        texts, kind = request["texts"], request["kind"]
        if not isinstance(texts, list):
            raise ValueError("texts must be a list")
        if kind not in ("query", "passage"):
            raise ValueError("kind must be query or passage")
        if not 1 <= len(texts) <= 10000 or any(not isinstance(t, str) or too_long(t) for t in texts):
            raise ValueError("embedding input bound exceeded")
        m = self.m
        prefix = m["query_prefix"] if kind == "query" else m["passage_prefix"]
        result = []
        truncated = 0
        for start in range(0, len(texts), 8):
            tokens = self.tokenizer.encode_batch([prefix + t for t in texts[start:start + 8]])
            ids = np.asarray([t.ids for t in tokens], dtype=np.int64)
            mask = np.asarray([t.attention_mask for t in tokens], dtype=np.int64)
            truncated += int((mask.sum(axis=1) >= m["max_length"]).sum())
            inputs = {"input_ids": ids, "attention_mask": mask}
            if "token_type_ids" in self.input_names:
                inputs["token_type_ids"] = np.zeros_like(ids)
            session = self.bulk if kind == "passage" else self.session
            output = session.run(None, {name: inputs[name] for name in self.input_names})[0]
            vectors = (output * mask[:, :, None]).sum(axis=1) / mask.sum(axis=1)[:, None]
            vectors /= np.maximum(np.linalg.norm(vectors, axis=1, keepdims=True), 1e-12)
            if vectors.shape[1] != m["dimension"] or not np.isfinite(vectors).all():
                raise ValueError("invalid embedding output")
            result.extend(vectors.tolist())
        return {"vectors": result, "model_sha256": self.model_sha256, "truncated_at_limit": truncated,
                "runtime": {"onnxruntime": ort.__version__, "numpy": np.__version__}}


def serve(model_path):
    embedder = Embedder(model_path)
    print(json.dumps({"ready": True, "model_sha256": embedder.model_sha256}), flush=True)
    while True:
        line = sys.stdin.readline(64_000_001)
        if not line:
            break
        try:
            if len(line) > 64_000_000:
                while not line.endswith("\n"):
                    chunk = sys.stdin.readline(65536)
                    if not chunk:
                        break
                    line = chunk
                raise ValueError("request exceeds 64 MB")
            request = json.loads(line)
            if not isinstance(request, dict) or not isinstance(request.get("texts"), list):
                raise ValueError("request must contain a texts list")
            if len(request["texts"]) > MAX_BATCH:
                raise ValueError(f"at most {MAX_BATCH} texts per request in serve mode")
            answer = embedder.encode(request)
        except Exception as error:  # one bad request must not end the worker
            answer = {"error": str(error)}
        print(json.dumps(answer), flush=True)


if __name__ == "__main__":
    try:
        if sys.argv[1] == "--serve":
            serve(sys.argv[2])
        else:
            request_path = Path(sys.argv[2])
            if request_path.is_symlink():
                raise ValueError("request file is a symlink")
            if request_path.stat().st_size > 64000000:
                raise ValueError("request exceeds 64 MB")
            print(json.dumps(Embedder(sys.argv[1]).encode(json.loads(request_path.read_text(encoding="utf-8")))))
    except Exception as error:
        print(json.dumps({"error": str(error)}))
        sys.exit(1)
