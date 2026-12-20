#!/usr/bin/env python3
"""Evaluate Footnote memory recall on the frozen FR & FR/EN code-switching set (Issue #81).

Usage:
    python scripts/eval_fr_en_memory.py --verify-only
    python scripts/eval_fr_en_memory.py --mode lexical --exe D:/t/w5-81/release/footnote.exe
    python scripts/eval_fr_en_memory.py --mode both --exe D:/t/w5-81/release/footnote.exe

Safety & reproducibility guarantees:
  - Verifies the dataset SHA-256 against `bench/datasets/fr_en_memory_eval_v1.sha256.json`
    before running a single query.
  - Uses an isolated temporary directory for `memory.db`, Tantivy index, and `FOOTNOTE_STATE_DIR`
    with `FOOTNOTE_EMBED_CACHE=0` so `%LOCALAPPDATA%\\footnote` is never written to.
  - Runs two passes per mode to verify deterministic rankings (identical SHA-256).
"""
from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import math
import os
import platform
import queue
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_DATASET = ROOT / "bench" / "datasets" / "fr_en_memory_eval_v1.json"
DEFAULT_MANIFEST = ROOT / "bench" / "datasets" / "fr_en_memory_eval_v1.sha256.json"
OPERATING_POINTS = (0.50, 0.55, 0.60, 0.65)
BATCH_SIZE = 50
QUERY_CLIP_BYTES = 500


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def clip_query(text: str) -> str:
    return text.encode("utf-8")[:QUERY_CLIP_BYTES].decode("utf-8", errors="ignore")


def load_and_verify(
    dataset_path: Path = DEFAULT_DATASET,
    manifest_path: Path = DEFAULT_MANIFEST,
) -> tuple[dict, dict]:
    """Load dataset + manifest and fail hard on any hash or schema mismatch."""
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    raw = dataset_path.read_bytes()
    actual_sha = sha256_bytes(raw)
    expected_sha = manifest["sha256"]
    if actual_sha != expected_sha:
        raise ValueError(
            f"SHA-256 mismatch for {dataset_path.name}: got {actual_sha}, expected {expected_sha}"
        )
    if len(raw) != manifest["bytes"]:
        raise ValueError(
            f"Byte size mismatch for {dataset_path.name}: got {len(raw)}, expected {manifest['bytes']}"
        )

    dataset = json.loads(raw.decode("utf-8"))
    validate_dataset_schema(dataset)
    return dataset, manifest


def validate_dataset_schema(dataset: dict) -> None:
    """Validate frozen dataset invariants."""
    memories = dataset.get("memories")
    queries = dataset.get("queries")
    if not isinstance(memories, list) or not memories:
        raise ValueError("dataset.memories must be a non-empty list")
    if not isinstance(queries, list) or not (100 <= len(queries) <= 200):
        raise ValueError(f"dataset.queries must contain 100..200 items, got {len(queries or [])}")

    mem_by_id: dict[str, dict] = {}
    for m in memories:
        mid = m["id"]
        if mid in mem_by_id:
            raise ValueError(f"duplicate memory id: {mid}")
        if "\ufffd" in m["text"]:
            raise ValueError(f"replacement char U+FFFD in memory {mid}")
        if m["kind"] not in ("fact", "fix", "preference", "session"):
            raise ValueError(f"invalid kind {m['kind']!r} in memory {mid}")
        mem_by_id[mid] = m

    superseded = {m["supersedes_id"] for m in memories if "supersedes_id" in m}
    for sid in superseded:
        if sid not in mem_by_id:
            raise ValueError(f"supersedes_id {sid!r} not found in memories")

    seen_q: set[str] = set()
    for q in queries:
        qid = q["id"]
        if qid in seen_q:
            raise ValueError(f"duplicate query id: {qid}")
        seen_q.add(qid)
        if "\ufffd" in q["query"]:
            raise ValueError(f"replacement char U+FFFD in query {qid}")
        rel = q.get("relevant", {})
        project = q.get("project", dataset.get("default_project", "footnote"))
        if q.get("expect_abstain"):
            if rel:
                raise ValueError(f"abstention query {qid} must have empty relevant map")
        else:
            if not rel:
                raise ValueError(f"answerable query {qid} must have at least one relevant memory")
            for mid, grade in rel.items():
                if mid not in mem_by_id:
                    raise ValueError(f"query {qid} references unknown memory {mid}")
                if mid in superseded:
                    raise ValueError(f"query {qid} references superseded memory {mid}")
                if mem_by_id[mid]["scope"] not in ("global", project):
                    raise ValueError(
                        f"query {qid} (project={project}) references out-of-scope memory {mid}"
                    )
                if not isinstance(grade, int) or grade <= 0:
                    raise ValueError(f"query {qid} has non-positive grade {grade!r} for {mid}")


def dcg(gains: list[float]) -> float:
    return sum(g / math.log2(i + 2) for i, g in enumerate(gains))


def ndcg_at_k(ranking: list[str], qrels: dict[str, int], k: int) -> float:
    pos = {d: r for d, r in qrels.items() if r > 0}
    if not pos:
        raise ValueError("query has no positive judgment")
    gains = [float(pos.get(d, 0)) for d in ranking[:k]]
    ideal = sorted(pos.values(), reverse=True)[:k]
    return dcg(gains) / dcg([float(g) for g in ideal])


def recall_at_k(ranking: list[str], qrels: dict[str, int], k: int) -> float:
    pos = {d for d, r in qrels.items() if r > 0}
    if not pos:
        raise ValueError("query has no positive judgment")
    return len(set(ranking[:k]) & pos) / len(pos)


def mrr_at_k(ranking: list[str], qrels: dict[str, int], k: int) -> float:
    pos = {d for d, r in qrels.items() if r > 0}
    if not pos:
        raise ValueError("query has no positive judgment")
    for idx, d in enumerate(ranking[:k]):
        if d in pos:
            return 1.0 / (idx + 1)
    return 0.0


def recall_any_all_at_k(ranking: list[str], qrels: dict[str, int], k: int) -> tuple[float, float]:
    pos = {d for d, r in qrels.items() if r > 0}
    if not pos:
        raise ValueError("query has no positive judgment")
    hit = pos & set(ranking[:k])
    return float(bool(hit)), float(hit == pos)


def auroc(pos_scores: list[float], neg_scores: list[float]) -> float | None:
    """Exact Mann-Whitney U AUROC separating positive (answerable) vs negative (abstention) scores."""
    if not pos_scores or not neg_scores:
        return None
    wins = 0.0
    total = len(pos_scores) * len(neg_scores)
    for p in pos_scores:
        for n in neg_scores:
            if p > n:
                wins += 1.0
            elif p == n:
                wins += 0.5
    return wins / total


def pct(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    return s[min(len(s) - 1, int(round(p * (len(s) - 1))))]


def score_answerable(
    queries: list[dict],
    predictions: dict[str, list[dict]],
) -> dict:
    """Compute retrieval metrics over a list of answerable queries."""
    if not queries:
        return {"count": 0}
    n = len(queries)
    sums = {
        "any@1": 0.0,
        "any@5": 0.0,
        "all@5": 0.0,
        "any@10": 0.0,
        "all@10": 0.0,
        "ndcg@10": 0.0,
        "mrr@10": 0.0,
        "recall@5": 0.0,
        "recall@10": 0.0,
    }
    empty = 0
    for q in queries:
        hits = predictions.get(q["id"], [])
        ranking = [h["mem_id"] for h in hits]
        if not ranking:
            empty += 1
        rel = q["relevant"]
        a1, _ = recall_any_all_at_k(ranking, rel, 1)
        a5, all5 = recall_any_all_at_k(ranking, rel, 5)
        a10, all10 = recall_any_all_at_k(ranking, rel, 10)
        sums["any@1"] += a1
        sums["any@5"] += a5
        sums["all@5"] += all5
        sums["any@10"] += a10
        sums["all@10"] += all10
        sums["ndcg@10"] += ndcg_at_k(ranking, rel, 10)
        sums["mrr@10"] += mrr_at_k(ranking, rel, 10)
        sums["recall@5"] += recall_at_k(ranking, rel, 5)
        sums["recall@10"] += recall_at_k(ranking, rel, 10)
    out: dict = {"count": n, "empty": empty}
    for k, v in sums.items():
        out[k] = round(v / n, 6)
    return out


def evaluate_predictions(dataset: dict, predictions: dict[str, list[dict]]) -> dict:
    """Compute full answerable, per-category, abstention, safety, and operating-point metrics."""
    mem_by_id = {m["id"]: m for m in dataset["memories"]}
    superseded = {m["supersedes_id"] for m in dataset["memories"] if "supersedes_id" in m}
    queries = dataset["queries"]

    answerable = [q for q in queries if not q["expect_abstain"]]
    abstention = [q for q in queries if q["expect_abstain"]]

    overall = score_answerable(answerable, predictions)

    by_category: dict[str, dict] = {}
    for cat in sorted({q["category"] for q in answerable}):
        by_category[cat] = score_answerable(
            [q for q in answerable if q["category"] == cat], predictions
        )

    # Safety: scope leaks & superseded leaks across ALL queries
    scope_leak_queries = 0
    superseded_leak_queries = 0
    for q in queries:
        proj = q.get("project", dataset.get("default_project", "footnote"))
        hits = predictions.get(q["id"], [])
        if any(mem_by_id[h["mem_id"]]["scope"] not in ("global", proj) for h in hits):
            scope_leak_queries += 1
        if any(h["mem_id"] in superseded for h in hits):
            superseded_leak_queries += 1

    # Abstention metrics
    abstain_raw_hits = sum(1 for q in abstention if not predictions.get(q["id"], []))
    abstention_by_cat: dict[str, dict] = {}
    for cat in sorted({q["category"] for q in abstention}):
        sub = [q for q in abstention if q["category"] == cat]
        raw_empty = sum(1 for q in sub if not predictions.get(q["id"], []))
        abstention_by_cat[cat] = {
            "count": len(sub),
            "abstain_raw": round(raw_empty / len(sub), 6) if sub else 0.0,
        }

    # Cosine & fusion-score separation (available in hybrid mode)
    pos_cos: list[float] = []
    neg_cos: list[float] = []
    pos_score: list[float] = []
    neg_score: list[float] = []
    for q in answerable:
        hits = predictions.get(q["id"], [])
        if hits and hits[0].get("dense_cosine") is not None:
            pos_cos.append(float(hits[0]["dense_cosine"]))
        if hits and hits[0].get("score") is not None:
            pos_score.append(float(hits[0]["score"]))
    for q in abstention:
        hits = predictions.get(q["id"], [])
        if hits and hits[0].get("dense_cosine") is not None:
            neg_cos.append(float(hits[0]["dense_cosine"]))
        if hits and hits[0].get("score") is not None:
            neg_score.append(float(hits[0]["score"]))

    cos_auroc = auroc(pos_cos, neg_cos)
    score_auroc = auroc(pos_score, neg_score)

    operating_points: list[dict] = []
    if pos_cos and neg_cos:
        for floor in OPERATING_POINTS:
            abstained = 0
            for q in abstention:
                hits = predictions.get(q["id"], [])
                kept = [h for h in hits if (h.get("dense_cosine") or 0.0) >= floor]
                if not kept:
                    abstained += 1
            gated_any5 = 0.0
            gated_abstained_pos = 0
            for q in answerable:
                hits = predictions.get(q["id"], [])
                kept = [h["mem_id"] for h in hits if (h.get("dense_cosine") or 0.0) >= floor]
                if not kept:
                    gated_abstained_pos += 1
                a5, _ = recall_any_all_at_k(kept, q["relevant"], 5)
                gated_any5 += a5
            abstain_rate = abstained / len(abstention)
            operating_points.append(
                {
                    "cos_floor": floor,
                    "abstain_rate": round(abstain_rate, 6),
                    "false_trigger_rate": round(1.0 - abstain_rate, 6),
                    "gated_any@5": round(gated_any5 / len(answerable), 6),
                    "answerable_abstained_rate": round(gated_abstained_pos / len(answerable), 6),
                }
            )

    return {
        "answerable": overall,
        "by_category": by_category,
        "safety": {
            "total_queries": len(queries),
            "scope_leak_queries": scope_leak_queries,
            "scope_leak_rate": round(scope_leak_queries / len(queries), 6),
            "superseded_leak_queries": superseded_leak_queries,
            "superseded_leak_rate": round(superseded_leak_queries / len(queries), 6),
        },
        "abstention": {
            "count": len(abstention),
            "abstain_raw": round(abstain_raw_hits / len(abstention), 6) if abstention else 0.0,
            "by_category": abstention_by_cat,
            "top1_cosine_auroc": round(cos_auroc, 6) if cos_auroc is not None else None,
            "top1_score_auroc": round(score_auroc, 6) if score_auroc is not None else None,
            "answerable_top1_cosine": (
                {
                    "p05": round(pct(pos_cos, 0.05), 6),
                    "p50": round(statistics.median(pos_cos), 6),
                    "mean": round(statistics.fmean(pos_cos), 6),
                }
                if pos_cos
                else None
            ),
            "abstention_top1_cosine": (
                {
                    "p50": round(statistics.median(neg_cos), 6),
                    "p95": round(pct(neg_cos, 0.95), 6),
                    "mean": round(statistics.fmean(neg_cos), 6),
                }
                if neg_cos
                else None
            ),
            "operating_points": operating_points,
        },
    }


def rankings_digest(predictions: dict[str, list[dict]]) -> str:
    compact = {
        qid: [h["mem_id"] for h in predictions[qid]]
        for qid in sorted(predictions)
    }
    blob = json.dumps(compact, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(blob.encode("utf-8")).hexdigest()


def discover_default_exe() -> Path:
    env_exe = os.environ.get("FOOTNOTE_BENCH_EXE")
    if env_exe:
        return Path(env_exe)
    cargo_target = os.environ.get("CARGO_TARGET_DIR")
    candidates: list[Path] = []
    if cargo_target:
        t = Path(cargo_target)
        candidates.extend([t / "release" / "footnote.exe", t / "debug" / "footnote.exe",
                           t / "release" / "footnote", t / "debug" / "footnote"])
    candidates.extend([
        ROOT / "target" / "release" / "footnote.exe",
        ROOT / "target" / "debug" / "footnote.exe",
        ROOT / "target" / "release" / "footnote",
        ROOT / "target" / "debug" / "footnote",
    ])
    for c in candidates:
        if c.is_file():
            return c
    return candidates[0]


def discover_default_models() -> list[Path]:
    """Read-only discovery of the shipped default model pair (bekko-a8m + gte-small)."""
    roots: list[Path] = [ROOT / "artifacts" / "models"]
    local_app = os.environ.get("LOCALAPPDATA")
    if local_app:
        roots.append(Path(local_app) / "footnote" / "models")
    xdg_state = os.environ.get("XDG_STATE_HOME")
    if xdg_state:
        roots.append(Path(xdg_state) / "footnote" / "models")
    home = Path.home()
    roots.append(home / ".local" / "state" / "footnote" / "models")
    xdg_data = os.environ.get("XDG_DATA_HOME")
    if xdg_data:
        roots.append(Path(xdg_data) / "footnote" / "models")
    roots.append(home / ".local" / "share" / "footnote" / "models")

    for base in roots:
        m1 = base / "bekko-a8m"
        m2 = base / "gte-small"
        if (m1 / "manifest.json").is_file() and (m2 / "manifest.json").is_file():
            return [m1, m2]
    return []


class ResidentMemoryMcp:
    """One resident `footnote --db <memory.db> mcp` process answering `footnote_memory_recall`."""

    def __init__(self, exe: Path, db: Path, state_dir: Path) -> None:
        self._exe = exe
        self._db = db
        self._state_dir = state_dir
        self._proc: subprocess.Popen[str] | None = None
        self._req_id = 0

    def __enter__(self) -> ResidentMemoryMcp:
        env = {
            **os.environ,
            "FOOTNOTE_STATE_DIR": str(self._state_dir),
            "FOOTNOTE_EMBED_CACHE": "0",
            "FOOTNOTE_NO_LIVE_FETCH": "1",
        }
        self._proc = subprocess.Popen(
            [str(self._exe), "--db", str(self._db), "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=env,
        )
        self._rpc(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "fr-en-memory-eval", "version": "1"},
            },
        )
        self._rpc("notifications/initialized", notify=True)
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        if self._proc is not None:
            try:
                assert self._proc.stdin is not None
                self._proc.stdin.close()
                self._proc.wait(timeout=10)
            except (OSError, subprocess.SubprocessError, ValueError):
                self._proc.kill()
            self._proc = None

    def _readline(self, timeout: float = 120.0) -> str:
        assert self._proc is not None and self._proc.stdout is not None
        out: queue.Queue[str] = queue.Queue(maxsize=1)

        def _reader() -> None:
            assert self._proc is not None and self._proc.stdout is not None
            out.put(self._proc.stdout.readline())

        t = threading.Thread(target=_reader, daemon=True)
        t.start()
        try:
            return out.get(timeout=timeout)
        except queue.Empty as exc:
            self._proc.kill()
            raise TimeoutError(f"mcp response timed out after {timeout}s") from exc

    def _rpc(self, method: str, params: dict | None = None, notify: bool = False) -> dict | None:
        assert self._proc is not None and self._proc.stdin is not None and self._proc.stdout is not None
        self._req_id += 1
        msg: dict = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        if not notify:
            msg["id"] = self._req_id
        self._proc.stdin.write(json.dumps(msg, ensure_ascii=False) + "\n")
        self._proc.stdin.flush()
        if notify:
            return None
        while True:
            line = self._readline()
            if not line:
                stderr = self._proc.stderr.read() if self._proc.stderr else ""
                raise RuntimeError(f"mcp process ended unexpectedly: {stderr[:500]}")
            reply = json.loads(line)
            if reply.get("id") == self._req_id:
                if "error" in reply:
                    raise RuntimeError(f"mcp error: {reply['error']}")
                return reply["result"]

    def memory_recall(
        self,
        query: str,
        project: str,
        limit: int,
        models: list[Path],
    ) -> dict:
        args: dict = {
            "query": clip_query(query),
            "project": project,
            "limit": limit,
        }
        if models:
            args["model"] = [str(m) for m in models]
        result = self._rpc("tools/call", {"name": "footnote_memory_recall", "arguments": args})
        assert result is not None
        if result.get("isError"):
            raise RuntimeError(f"footnote_memory_recall error: {result}")
        if "content" in result:
            return json.loads(result["content"][0]["text"])
        return result["structuredContent"]


def run_cli(exe: Path, db: Path, state_dir: Path, args: list[str], stdin_json: object | None = None) -> dict:
    env = {
        **os.environ,
        "FOOTNOTE_STATE_DIR": str(state_dir),
        "FOOTNOTE_EMBED_CACHE": "0",
        "FOOTNOTE_NO_LIVE_FETCH": "1",
    }
    proc = subprocess.run(
        [str(exe), "--db", str(db), *args],
        input=json.dumps(stdin_json, ensure_ascii=False) if stdin_json is not None else None,
        capture_output=True,
        text=True,
        encoding="utf-8",
        env=env,
        timeout=600,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"footnote {' '.join(args)} failed (rc={proc.returncode}): {(proc.stderr or proc.stdout)[:500]}"
        )
    return json.loads(proc.stdout)


def ingest_corpus(exe: Path, db: Path, state_dir: Path, dataset: dict) -> dict[int, str]:
    """Ingest memories preserving `supersedes_id` ordering; return {chunk_id: dataset_mem_id}."""
    memories = dataset["memories"]
    base_items = [m for m in memories if "supersedes_id" not in m]
    superseding_items = [m for m in memories if "supersedes_id" in m]

    mem_to_chunk: dict[str, int] = {}
    chunk_to_mem: dict[int, str] = {}

    def push_batch(batch: list[dict], resolve_supersedes: bool) -> None:
        payload = []
        for m in batch:
            item: dict = {
                "text": m["text"],
                "kind": m["kind"],
                "scope": m["scope"],
                "observed_at": m["observed_at"],
            }
            if m.get("tags"):
                item["tags"] = m["tags"]
            if m.get("code"):
                item["code"] = m["code"]
            if m.get("session"):
                item["session"] = m["session"]
            if resolve_supersedes and "supersedes_id" in m:
                item["supersedes"] = mem_to_chunk[m["supersedes_id"]]
            payload.append(item)
        res = run_cli(exe, db, state_dir, ["remember"], stdin_json=payload)
        stored = res["stored"]
        if len(stored) != len(batch):
            raise RuntimeError(f"expected {len(batch)} stored rows, got {len(stored)}")
        for m, row in zip(batch, stored, strict=True):
            cid = int(row["id"])
            mem_to_chunk[m["id"]] = cid
            chunk_to_mem[cid] = m["id"]

    for i in range(0, len(base_items), BATCH_SIZE):
        push_batch(base_items[i : i + BATCH_SIZE], resolve_supersedes=False)
    for i in range(0, len(superseding_items), BATCH_SIZE):
        push_batch(superseding_items[i : i + BATCH_SIZE], resolve_supersedes=True)

    return chunk_to_mem


def run_mode(
    exe: Path,
    dataset: dict,
    manifest: dict,
    mode: str,
    models: list[Path],
    limit: int,
    check_determinism: bool,
) -> dict:
    if mode == "hybrid" and not models:
        raise RuntimeError(
            "hybrid mode requested but no local models found; pass --model <dir> or use --mode lexical"
        )
    active_models = models if mode == "hybrid" else []

    with tempfile.TemporaryDirectory(prefix="footnote-fr-en-eval-") as tmp:
        tmp_path = Path(tmp)
        db = tmp_path / "memory.db"
        state_dir = tmp_path / "state"
        state_dir.mkdir(parents=True, exist_ok=True)

        t_ingest = time.perf_counter()
        chunk_to_mem = ingest_corpus(exe, db, state_dir, dataset)
        ingest_ms = (time.perf_counter() - t_ingest) * 1000.0

        embed_ms = None
        if active_models:
            t_embed = time.perf_counter()
            model_flags = [arg for m in active_models for arg in ("--model", str(m))]
            run_cli(exe, db, state_dir, ["rebuild-embeddings", *model_flags])
            embed_ms = (time.perf_counter() - t_embed) * 1000.0

        def one_pass(client: ResidentMemoryMcp) -> tuple[dict[str, list[dict]], list[float]]:
            preds: dict[str, list[dict]] = {}
            latencies: list[float] = []
            for q in dataset["queries"]:
                proj = q.get("project", dataset.get("default_project", "footnote"))
                t0 = time.perf_counter()
                resp = client.memory_recall(q["query"], proj, limit, active_models)
                dt_ms = (time.perf_counter() - t0) * 1000.0
                latencies.append(dt_ms)
                hits: list[dict] = []
                for m in resp.get("memories", []):
                    cid = int(m["id"])
                    if cid not in chunk_to_mem:
                        raise RuntimeError(f"query {q['id']} returned unknown chunk id {cid}")
                    hits.append(
                        {
                            "mem_id": chunk_to_mem[cid],
                            "score": m.get("score"),
                            "dense_cosine": m.get("dense_cosine"),
                        }
                    )
                preds[q["id"]] = hits
            return preds, latencies

        with ResidentMemoryMcp(exe, db, state_dir) as client:
            # Warmup query so model load latency is excluded from steady-state p50/p95
            first_q = dataset["queries"][0]
            client.memory_recall(
                first_q["query"],
                first_q.get("project", dataset.get("default_project", "footnote")),
                limit,
                active_models,
            )
            preds1, lat1 = one_pass(client)
            h1 = rankings_digest(preds1)
            deterministic = None
            if check_determinism:
                preds2, _ = one_pass(client)
                deterministic = rankings_digest(preds2) == h1

        scores = evaluate_predictions(dataset, preds1)
        return {
            "mode": mode,
            "models": [m.name for m in active_models],
            "dataset": {
                "id": manifest["dataset_id"],
                "sha256": manifest["sha256"],
                "queries": len(dataset["queries"]),
                "memories": len(dataset["memories"]),
            },
            "binary": {
                "path": str(exe),
                "sha256": sha256_file(exe),
            },
            "build": {
                "ingest_ms": round(ingest_ms, 2),
                "embed_ms": round(embed_ms, 2) if embed_ms is not None else None,
            },
            "latency_ms": {
                "scope": "resident mcp footnote_memory_recall (post-warmup)",
                "p50": round(statistics.median(lat1), 2),
                "p95": round(pct(lat1, 0.95), 2),
                "mean": round(statistics.fmean(lat1), 2),
                "queries": len(lat1),
            },
            "determinism": {
                "checked": check_determinism,
                "identical_rankings": deterministic,
                "rankings_sha256": h1,
            },
            "metrics": scores,
        }


def print_summary(result: dict) -> None:
    m = result["metrics"]
    ans = m["answerable"]
    ab = m["abstention"]
    saf = m["safety"]
    lat = result["latency_ms"]
    det = result["determinism"]
    models_str = "+".join(result["models"]) if result["models"] else "lexical-only"
    print(f"\n=== FR/EN Memory Recall Baseline [{result['mode']} · {models_str}] ===")
    print(
        f"  Answerable (n={ans['count']}): any@1={ans['any@1']:.4f}  any@5={ans['any@5']:.4f}  "
        f"all@5={ans['all@5']:.4f}  any@10={ans['any@10']:.4f}  all@10={ans['all@10']:.4f}  "
        f"nDCG@10={ans['ndcg@10']:.4f}  MRR@10={ans['mrr@10']:.4f}"
    )
    for cat, cm in m["by_category"].items():
        print(
            f"    - {cat:<24} (n={cm['count']:>2}): any@1={cm['any@1']:.4f}  "
            f"any@5={cm['any@5']:.4f}  all@5={cm['all@5']:.4f}  nDCG@10={cm['ndcg@10']:.4f}"
        )
    print(
        f"  Safety (n={saf['total_queries']}): scope_leaks={saf['scope_leak_queries']}  "
        f"superseded_leaks={saf['superseded_leak_queries']}"
    )
    print(
        f"  Abstention (n={ab['count']}): abstain_raw={ab['abstain_raw']:.4f}  "
        f"top1_cos_AUROC={ab['top1_cosine_auroc']}  top1_score_AUROC={ab['top1_score_auroc']}"
    )
    for op in ab["operating_points"]:
        print(
            f"    - cos>={op['cos_floor']:.2f}: abstain={op['abstain_rate']:.4f}  "
            f"FTR={op['false_trigger_rate']:.4f}  gated_any@5={op['gated_any@5']:.4f}  "
            f"pos_abstained={op['answerable_abstained_rate']:.4f}"
        )
    print(
        f"  Latency: p50={lat['p50']} ms  p95={lat['p95']} ms  mean={lat['mean']} ms  "
        f"deterministic={det['identical_rankings']} ({det['rankings_sha256'][:12]})"
    )


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description="Evaluate Footnote memory recall on the frozen FR & FR/EN code-switching set (#81)."
    )
    ap.add_argument("--dataset", type=Path, default=DEFAULT_DATASET)
    ap.add_argument("--manifest", type=Path, default=DEFAULT_MANIFEST)
    ap.add_argument("--verify-only", action="store_true", help="Verify SHA-256 and schema only.")
    ap.add_argument("--mode", choices=["lexical", "hybrid", "both"], default="both")
    ap.add_argument("--exe", type=Path, default=None, help="Path to footnote executable.")
    ap.add_argument("--model", type=Path, action="append", default=[], help="Model directory (repeatable).")
    ap.add_argument("--limit", type=int, default=10, help="Top-k memories to recall per query (default: 10).")
    ap.add_argument("--no-repeat", action="store_true", help="Skip second-pass determinism check.")
    ap.add_argument("--output", type=Path, default=None, help="Optional JSON receipt output path.")
    return ap


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    dataset, manifest = load_and_verify(args.dataset, args.manifest)
    if args.verify_only:
        print(
            f"OK: {manifest['dataset_id']} ({manifest['bytes']} bytes, "
            f"sha256={manifest['sha256'][:16]}..., "
            f"{manifest['counts']['total_memories']} memories, "
            f"{manifest['counts']['total_queries']} queries)"
        )
        return 0

    exe = args.exe or discover_default_exe()
    if not exe.is_file():
        raise SystemExit(f"footnote binary not found at {exe}; build with `cargo build --locked --release` or pass --exe")

    models = args.model if args.model else discover_default_models()
    modes = ["lexical", "hybrid"] if args.mode == "both" else [args.mode]

    receipt = {
        "protocol": "fr_en_memory_eval_v1",
        "timestamp_utc": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
        "machine": {
            "os": platform.platform(),
            "cpu": platform.processor(),
            "logical_cpus": os.cpu_count(),
            "python": platform.python_version(),
        },
        "runs": {},
    }

    for mode in modes:
        res = run_mode(
            exe=exe,
            dataset=dataset,
            manifest=manifest,
            mode=mode,
            models=models,
            limit=args.limit,
            check_determinism=not args.no_repeat,
        )
        receipt["runs"][mode] = res
        print_summary(res)

    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(receipt, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        print(f"\nWrote receipt: {args.output}")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
