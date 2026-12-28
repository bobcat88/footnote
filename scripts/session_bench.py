"""Session-level retrieval on LoCoMo and LongMemEval-S through the compiled CLI (`footnote search --batch -`).

    python scripts/session_bench.py prepare locomo dev --exe target/release/footnote.exe
    python scripts/session_bench.py embed   locomo dev --exe ... --model <dir> [--model <dir>]
    python scripts/session_bench.py run     locomo dev --exe ... --model <dir> [--model <dir>] --out bench/.cache/sessions/base.json [--set key=value]
    python scripts/session_bench.py anatomy bench/.cache/sessions/base.json
    python scripts/session_bench.py compare bench/.cache/sessions/base.json bench/.cache/sessions/candidate.json

One Markdown file per session, one database per LoCoMo conversation or LongMemEval question, `per_source = 1`, `limit = 20`.
Splits are the frozen ones of #1065 (`fn-lex:`), not `fetch.is_dev`. The state folder and embedding cache live under `bench/.cache`,
never in the user's own state. `run` makes two passes and records whether the rankings are identical.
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
import random
import re
import shutil
import statistics
import subprocess
import sys
import threading
import time
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

BENCH = Path(__file__).resolve().parent.parent / "bench"
sys.path.insert(0, str(BENCH))
import fetch  # noqa: E402
import metrics  # noqa: E402

PROTOCOL = "session-v1"
REPLY_TIMEOUT_S = 120.0
WORK = BENCH / ".cache" / "sessions"
LME_DEV_SHA256 = "2107de4653c6ec84be8c661f9cc921b888a52c95cd2c9a3ff97e2f5aa3247dfe"
LOCOMO_DEV = {"conv-44", "conv-30", "conv-41"}
LIMIT = 20
QUERY_BYTES = 512


def split_key(item: str) -> str:
    return hashlib.sha256(f"fn-lex:{item}".encode()).hexdigest()


def lme_dev_ids(questions: list[dict]) -> set[str]:
    """Stratified by question type: the first `ceil(30%)` of each type by `split_key`. Fails hard when the frozen set changes."""
    by_type: dict[str, list[str]] = defaultdict(list)
    for q in questions:
        by_type[q["question_type"]].append(q["question_id"])
    dev = {i for ids in by_type.values() for i in sorted(ids, key=split_key)[: math.ceil(0.3 * len(ids))]}
    digest = hashlib.sha256(" ".join(sorted(dev)).encode()).hexdigest()
    if digest != LME_DEV_SHA256:
        raise SystemExit(f"LongMemEval-S dev split {digest} is not the frozen {LME_DEV_SHA256}")
    return dev


def load_units(dataset: str, split: str) -> list[dict]:
    """Units of `{id, sessions: [(sid, markdown)], queries: [{id, text, kind, gold}]}`: one searchable database each."""
    if dataset == "locomo":
        return [locomo_unit(s) for s in fetch.load_locomo() if (s["sample_id"] in LOCOMO_DEV) == (split == "dev")]
    questions = fetch.load_longmemeval()
    dev = lme_dev_ids(questions)
    return [lme_unit(q) for q in questions if (q["question_id"] in dev) == (split == "dev")]


LOCOMO_KINDS = {1: "multi-hop", 2: "temporal", 3: "open-domain", 4: "single-hop", 5: "adversarial"}


def locomo_unit(sample: dict) -> dict:
    conv = sample["conversation"]
    sessions = []
    for key in conv:
        if (m := re.fullmatch(r"session_(\d+)", key)) and conv[key]:
            turns = "\n".join(f"{t['speaker']}: {t['text']}" for t in conv[key])
            sessions.append((f"D{m[1]}", f"# Session {key}\nDate: {conv[f'{key}_date_time']}\n\n{turns}\n"))
    known = {sid for sid, _ in sessions}
    queries = []
    for i, qa in enumerate(sample["qa"]):
        gold = {f"D{n}" for e in qa.get("evidence") or [] for n in re.findall(r"D:?(\d+):\d+", e)} & known
        if gold:
            queries.append({"id": f"{sample['sample_id']}#{i}", "text": qa["question"],
                            "kind": LOCOMO_KINDS[qa["category"]], "gold": sorted(gold)})
    return {"id": sample["sample_id"], "sessions": sessions, "queries": queries}


def lme_unit(q: dict) -> dict:
    sessions = []  # a list: a few haystacks hold the same session id twice, on two dates
    for sid, date, turns in zip(q["haystack_session_ids"], q["haystack_dates"], q["haystack_sessions"], strict=True):
        body = "\n".join(f"{t['role']}: {t['content']}" for t in turns)
        sessions.append((sid, f"# Conversation\nSession: {sid}\nDate: {date}\n\n{body}\n"))
    return {"id": q["question_id"], "sessions": sessions,
            "queries": [{"id": q["question_id"], "text": q["question"], "kind": q["question_type"],
                         "gold": sorted(set(q["answer_session_ids"]))}]}


def unit_dir(dataset: str, unit: dict) -> Path:
    return WORK / dataset / unit["id"]


def file_names(unit: dict) -> dict[str, str]:
    """File name to session id. Names are positions: they are unique and give the ranker no hint."""
    return {f"{i:03}.md": sid for i, (sid, _) in enumerate(unit["sessions"])}


def env() -> dict[str, str]:
    state = WORK / "state"
    state.mkdir(parents=True, exist_ok=True)
    return {**os.environ, "FOOTNOTE_STATE_DIR": str(state), "FOOTNOTE_EMBED_CACHE_MAX_ENTRIES": "2000000",
            "FOOTNOTE_EMBED_CACHE_MAX_BYTES": str(8 << 30)}


def cli(exe: str, *args: str) -> str:
    done = subprocess.run([exe, *args], env=env(), capture_output=True, encoding="utf-8")
    if done.returncode:
        raise SystemExit(f"{' '.join(args)[:200]} failed: {(done.stderr or done.stdout)[-1500:]}")
    return done.stdout


def unit_stamp(exe: str, unit: dict) -> str:
    h = hashlib.sha256()
    for name, (_, text) in zip(file_names(unit), unit["sessions"], strict=True):
        h.update(f"{name}\0{text}\0".encode("utf-8"))
    return json.dumps({"exe_sha256": fetch.sha256_file(Path(exe)), "sessions_sha256": h.hexdigest()}, sort_keys=True)


def read_indexer_exe_sha256(marker: Path) -> str | None:
    if not marker.exists():
        return None
    try:
        data = json.loads(marker.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return data.get("exe_sha256") if isinstance(data, dict) else None


def prepare_unit(exe: str, dataset: str, unit: dict) -> int:
    folder = unit_dir(dataset, unit)
    docs, db, done = folder / "docs", folder / "s.db", folder / ".indexed"
    stamp = unit_stamp(exe, unit)
    if not (done.exists() and done.read_text(encoding="utf-8") == stamp):
        shutil.rmtree(docs, ignore_errors=True)
        for stale in folder.glob("s.db*"):
            stale.unlink()
        if done.exists():
            done.unlink()
        docs.mkdir(parents=True, exist_ok=True)
        for name, (_, text) in zip(file_names(unit), unit["sessions"], strict=True):
            (docs / name).write_text(text, encoding="utf-8", newline="\n")
        cli(exe, "--db", str(db), "index", str(docs))
        done.write_text(stamp, encoding="utf-8")
    return json.loads(cli(exe, "--db", str(db), "stats"))["chunks"]


def prepare(args: argparse.Namespace) -> None:
    units = load_units(args.dataset, args.split)
    with ThreadPoolExecutor(4) as pool:  # one single-threaded engine process each
        chunks = sum(pool.map(lambda u: prepare_unit(args.exe, args.dataset, u), units))
    print(f"{args.dataset} {args.split}: {len(units)} databases, {chunks} chunks")


def embed(args: argparse.Namespace) -> None:
    """Embed one pooled database first (one model load), then fill every unit's database from the embedding cache."""
    units = load_units(args.dataset, args.split)
    models = [a for m in args.model for a in ("--model", m)]
    pool_db = WORK / f"{args.dataset}-{args.split}-{'+'.join(Path(m).name for m in args.model)}.db"
    if not pool_db.exists():
        for unit in units:
            cli(args.exe, "--db", str(pool_db), "index", str(unit_dir(args.dataset, unit) / "docs"))
    started = time.time()
    cli(args.exe, "--db", str(pool_db), "rebuild-embeddings", *models)
    print(f"pooled {time.time() - started:.0f}s", flush=True)
    for unit in units:
        cli(args.exe, "--db", str(unit_dir(args.dataset, unit) / "s.db"), "rebuild-embeddings", *models)
    print(f"{len(units)} databases {time.time() - started:.0f}s")


def clip(text: str) -> str:
    return text.encode()[:QUERY_BYTES].decode(errors="ignore")


def write_exclusive(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        with path.open("x", encoding="utf-8") as f:
            f.write(text)
    except FileExistsError:
        raise SystemExit(f"{path} exists; receipts are immutable")


def _git_info(*args: str) -> str:
    repo = BENCH.parent
    return subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True).stdout.strip()


def _machine_info() -> dict:
    return {
        "os": platform.platform(),
        "machine": platform.machine(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
    }


def _model_artifacts(model_dirs: list[str]) -> list[dict]:
    out = []
    for raw in model_dirs:
        p = Path(raw).resolve()
        files: dict[str, str] = {}
        if p.is_file():
            files[p.name] = fetch.sha256_file(p)
        elif p.is_dir():
            for item in sorted(p.rglob("*")):
                if item.is_symlink() or not item.is_file():
                    continue
                files[item.relative_to(p).as_posix()] = fetch.sha256_file(item)
        out.append({"name": Path(raw).name, "files": files})
    return out


def _readline_with_timeout(proc: subprocess.Popen[str], timeout_s: float) -> str:
    q: queue.Queue[str | BaseException] = queue.Queue(maxsize=1)

    def reader() -> None:
        try:
            assert proc.stdout is not None
            q.put(proc.stdout.readline())
        except BaseException as exc:
            q.put(exc)
            raise

    t = threading.Thread(target=reader, daemon=True)
    t.start()
    try:
        item = q.get(timeout=timeout_s)
    except queue.Empty:
        proc.kill()
        proc.wait()
        raise SystemExit(f"engine reply timed out after {timeout_s:.0f}s")
    if isinstance(item, BaseException):
        raise item
    return item


def one_pass(args: argparse.Namespace, units: list[dict], *, timeout_s: float = REPLY_TIMEOUT_S) -> tuple[dict[str, list[dict]], list[float]]:
    """Sequential requests to one resident batch process. Latency is the round trip of one line, after 50 untimed requests."""
    extra = dict(pair.split("=", 1) for pair in args.set)
    extra = {k: json.loads(v) for k, v in extra.items()}
    models = [str(Path(m).resolve()) for m in args.model]
    names = {u["id"]: file_names(u) for u in units}
    requests = [(u["id"], q, {"db": str(unit_dir(args.dataset, u) / "s.db"), "query": clip(q["text"]), "limit": LIMIT,
                              "per_source": 1, "mode": "hybrid" if models else "lexical",
                              **({"model": models, "strict_hybrid": True} if models else {}), **extra})
                for u in units for q in u["queries"]]
    proc = subprocess.Popen([args.exe, "search", "--batch", "-"], env=env(), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            encoding="utf-8")
    out: dict[str, list[dict]] = {}
    times = []
    try:
        for timed, batch in ((False, requests[:50]), (True, requests)):
            for uid, q, request in batch:
                t0 = time.perf_counter()
                assert proc.stdin is not None
                proc.stdin.write(json.dumps(request) + "\n")
                proc.stdin.flush()
                raw = _readline_with_timeout(proc, timeout_s)
                if not raw:
                    raise SystemExit(f"{q['id']}: engine exited before replying (code {proc.poll()})")
                reply = json.loads(raw)
                if timed:
                    times.append((time.perf_counter() - t0) * 1000)
                if "error" in reply or reply.get("lexical_fallback"):
                    raise SystemExit(f"{q['id']}: {reply.get('error', 'lexical fallback')}")
                out[q["id"]] = [{"sid": names[uid][Path(h["path"]).name], "id": h["id"], "score": h.get("fusion_score")}
                                for h in reply["results"]]
    finally:
        if proc.stdin and not proc.stdin.closed:
            proc.stdin.close()
        try:
            proc.wait(timeout=60)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    return out, times


def digest(rankings: dict[str, list[dict]]) -> str:
    return hashlib.sha256(json.dumps({q: [h["id"] for h in r] for q, r in sorted(rankings.items())}).encode()).hexdigest()


def run(args: argparse.Namespace) -> None:
    out_path = Path(args.out)
    if out_path.exists():
        raise SystemExit(f"{out_path} exists; receipts are immutable")
    units = load_units(args.dataset, args.split)
    first, times = one_pass(args, units)
    second, again = one_pass(args, units)
    times += again
    queries = {q["id"]: {"id": q["id"], "kind": q["kind"], "gold": q["gold"]} for u in units for q in u["queries"]}
    indexer_hashes = sorted({h for u in units if (h := read_indexer_exe_sha256(unit_dir(args.dataset, u) / ".indexed"))})
    pin_name = "locomo10" if args.dataset == "locomo" else "longmemeval_s"
    receipt = {
        "protocol": PROTOCOL,
        "timestamp_utc": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
        "dataset": args.dataset,
        "dataset_pin": fetch.dataset_pin(pin_name),
        "split": args.split,
        "n": len(queries),
        "models": [Path(m).name for m in args.model],
        "model_artifacts": _model_artifacts(args.model),
        "set": args.set,
        "exe_sha256": fetch.sha256_file(Path(args.exe)),
        "indexer_exe_sha256": indexer_hashes[0] if len(indexer_hashes) == 1 else indexer_hashes,
        "code": {
            "commit": _git_info("rev-parse", "HEAD"),
            "dirty": bool(_git_info("status", "--porcelain", "--", "src", "crates", "bench", "scripts")),
            "script_sha256": fetch.sha256_file(Path(__file__).resolve()),
            "metrics_sha256": fetch.sha256_file(BENCH / "metrics.py"),
            "fetch_sha256": fetch.sha256_file(BENCH / "fetch.py"),
        },
        "machine": _machine_info(),
        "rankings_sha256": digest(first),
        "two_pass_identical": digest(first) == digest(second),
        "latency_ms": {"p50": round(statistics.median(times), 3), "p95": round(sorted(times)[int(0.95 * len(times))], 3)},
        "metrics": summary(first, queries),
        "queries": queries,
        "rankings": first,
    }
    write_exclusive(out_path, json.dumps(receipt, ensure_ascii=False))
    print(json.dumps({k: receipt[k] for k in ("n", "models", "set", "two_pass_identical", "latency_ms", "metrics")}, indent=1))


def per_query(ranking: list[dict], gold: list[str]) -> dict[str, float]:
    order = metrics.dedupe([h["sid"] for h in ranking])
    qrels = dict.fromkeys(gold, 1)
    out = {f"hit@{k}": metrics.recall_any_all_at_k(order, qrels, k)[0] for k in (1, 5, 20)}
    out |= {f"all@{k}": metrics.recall_any_all_at_k(order, qrels, k)[1] for k in (5, 10, 20)}
    return out | {"ev@5": metrics.recall_at_k(order, qrels, 5), "ev@20": metrics.recall_at_k(order, qrels, 20),
                  "mrr@10": metrics.mrr_at_k(order, qrels, 10)}


def summary(rankings: dict[str, list[dict]], queries: dict[str, dict]) -> dict[str, float]:
    rows = [per_query(rankings[q], queries[q]["gold"]) for q in queries]
    return {k: round(statistics.fmean(r[k] for r in rows), 6) for k in rows[0]}


def anatomy(args: argparse.Namespace) -> None:
    """Split every `All@5` miss: all gold sessions in the top 20 (ranking miss) or not (pool miss), and what an oracle could gain."""
    receipt = json.loads(Path(args.receipt).read_text(encoding="utf-8"))
    n = receipt["n"]
    kinds: dict[str, Counter] = defaultdict(Counter)
    for qid, q in receipt["queries"].items():
        got = per_query(receipt["rankings"][qid], q["gold"])
        order = metrics.dedupe([h["sid"] for h in receipt["rankings"][qid]])
        missing = [g for g in q["gold"] if g not in order[:5]]
        for row in (kinds["ALL"], kinds[q["kind"]], kinds["multi-gold" if len(q["gold"]) > 1 else "one-gold"]):
            row["n"] += 1
            row["over5"] += len(q["gold"]) > 5  # All@5 cannot reach 1 here
            if not missing:
                continue
            row["miss"] += 1
            row["ranking"] += got["all@20"] == 1
            row["pool"] += got["all@20"] == 0
            row["pool_bridged"] += got["all@20"] == 0 and got["hit@5"] == 1  # a gold seed is there to hop from
            row["gold_missing_sessions"] += len(missing)
            row["gold_in_6_20"] += sum(g in order for g in missing)
    print(f"{receipt['dataset']} {receipt['split']} {'+'.join(receipt['models']) or 'lexical'} n={n}")
    cols = ("n", "miss", "ranking", "pool", "pool_bridged", "over5", "gold_missing_sessions", "gold_in_6_20")
    print("| slice | " + " | ".join(cols) + " | All@5 | rank oracle | rank+pool oracle |\n|" + "---|" * (len(cols) + 4))
    for kind, row in kinds.items():
        base = 1 - row["miss"] / row["n"]
        print(f"| {kind} | " + " | ".join(str(row[c]) for c in cols) + f" | {base:.4f} | {base + row['ranking'] / row['n']:.4f} "
              f"| {1 - row['over5'] / row['n']:.4f} |")


def _validate_receipt(label: str, receipt: dict) -> None:
    if receipt.get("two_pass_identical") is not True:
        raise SystemExit(
            f"{label} receipt is not deterministic (two_pass_identical={receipt.get('two_pass_identical')!r})"
        )
    computed = digest(receipt["rankings"])
    recorded = receipt.get("rankings_sha256")
    if recorded != computed:
        raise SystemExit(
            f"{label} receipt rankings_sha256 mismatch (recorded={recorded!r}, computed={computed!r})"
        )


def compare(args: argparse.Namespace) -> None:
    a, b = (json.loads(Path(p).read_text(encoding="utf-8")) for p in (args.base, args.candidate))
    for field in ("protocol", "dataset", "split", "dataset_pin"):
        if a.get(field) != b.get(field):
            raise SystemExit(f"the two receipts differ in {field}: {a.get(field)!r} vs {b.get(field)!r}")
    _validate_receipt("base", a)
    _validate_receipt("candidate", b)
    if a["queries"] != b["queries"]:
        raise SystemExit("the two receipts do not cover the same queries")
    slices = {"ALL": list(a["queries"]), "one-gold": [q for q, v in a["queries"].items() if len(v["gold"]) == 1],
              "multi-gold": [q for q, v in a["queries"].items() if len(v["gold"]) > 1]}
    out = {}
    for name, ids in slices.items():
        if not ids:
            continue
        pa, pb = ([per_query(r["rankings"][q], r["queries"][q]["gold"]) for q in ids] for r in (a, b))
        for metric in pa[0]:
            out[f"{name}/{metric}"] = paired([y[metric] - x[metric] for x, y in zip(pa, pb, strict=True)], args.seed)
    for key, r in out.items():
        print(f"{key:20} {r['delta']:+.6f} [{r['ci'][0]:+.6f}, {r['ci'][1]:+.6f}] {r['wins']}W/{r['losses']}L")
    if args.out:
        write_exclusive(Path(args.out), json.dumps(out, indent=1))


def binomial(rng: random.Random, n: int, p: float) -> int:
    """Successes in `n` trials, by skipping from one success to the next (`random.binomialvariate` needs Python 3.12)."""
    if p >= 1:
        return n
    count, i, scale = 0, 0, math.log1p(-p)
    while (i := i + 1 + int(math.log1p(-rng.random()) / scale)) <= n:
        count += 1
    return count


def paired(diffs: list[float], seed: int, resamples: int = 10_000) -> dict:
    """Percentile bootstrap over queries. A resample draws `n` queries; how many of them moved is binomial, and only those are
    drawn one by one. Same distribution as drawing all `n`, about 10 times faster."""
    if not diffs:
        return {"delta": 0.0, "ci": [0.0, 0.0], "wins": 0, "losses": 0, "n": 0}
    rng = random.Random(seed)
    n, moved = len(diffs), [d for d in diffs if d]
    means = [0.0] * resamples
    if moved:
        means = sorted(sum(rng.choices(moved, k=binomial(rng, n, len(moved) / n))) / n for _ in range(resamples))
    return {"delta": sum(diffs) / n, "ci": [means[int(0.025 * resamples)], means[int(0.975 * resamples)]],
            "wins": sum(d > 0 for d in diffs), "losses": sum(d < 0 for d in diffs), "n": n}


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(required=True)
    for name, fn in (("prepare", prepare), ("embed", embed), ("run", run)):
        p = sub.add_parser(name)
        p.set_defaults(fn=fn)
        p.add_argument("dataset", choices=["locomo", "longmemeval_s"])
        p.add_argument("split", choices=["dev", "heldout"])
        p.add_argument("--exe", required=True)
        p.add_argument("--model", action="append", default=[])
        if name == "run":
            p.add_argument("--out", required=True)
            p.add_argument("--set", action="append", default=[], help="extra JSON request field as key=json_value (for example per_source=2)")
    p = sub.add_parser("anatomy")
    p.set_defaults(fn=anatomy)
    p.add_argument("receipt")
    p = sub.add_parser("compare")
    p.set_defaults(fn=compare)
    p.add_argument("base")
    p.add_argument("candidate")
    p.add_argument("--seed", type=int, default=1108)
    p.add_argument("--out")
    args = ap.parse_args()
    if "exe" in args:
        args.exe = str(Path(args.exe).resolve())  # Windows does not start a relative path with forward slashes
    args.fn(args)


if __name__ == "__main__":
    main()
