"""Paired bootstrap comparison of two reportable runs on the same dataset and split.

    python bench/compare.py scifact shipped-lexical shipped-hybrid                  # latest receipts by engine id
    python bench/compare.py alloprof receipts/<a>.rankings.json.gz receipts/<b>.rankings.json.gz --split heldout

Reports mean nDCG@10 for each system, the paired difference and a 95 percent bootstrap interval (10,000 resamples of queries, fixed seed).
The interval excludes zero only when the gain is consistent across queries, which is the standard the decision rules require.
"""
from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import random
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import fetch  # noqa: E402
import metrics  # noqa: E402


def receipts_dir(split: str = "test") -> Path:
    return HERE / "receipts" if split == "test" else HERE / "receipts" / split


def resolve_rankings(spec: str, dataset: str, split: str = "test") -> Path:
    path = Path(spec)
    if path.exists():
        return path
    folder = receipts_dir(split)
    suffix = "" if split == "test" else f"-{split}"
    matches = sorted(folder.glob(f"*-{dataset}-{spec}{suffix}.rankings.json.gz"))
    if not matches:
        raise SystemExit(f"no receipt for {dataset}/{spec} (split={split}) in {folder}")
    return matches[-1]


def receipt_path_for(rankings_path: Path) -> Path:
    text = str(rankings_path)
    if text.endswith(".rankings.json.gz"):
        return Path(text[: -len(".rankings.json.gz")] + ".json")
    return rankings_path.with_suffix(".json")


def load_rankings_file(path: Path) -> dict[str, list[str]]:
    with gzip.open(path, "rt", encoding="utf-8") as f:
        return json.load(f)


def load_rankings(spec: str, dataset: str, split: str = "test") -> dict[str, list[str]]:
    return load_rankings_file(resolve_rankings(spec, dataset, split))


def load_receipt(rankings_path: Path) -> dict | None:
    if not rankings_path.name.endswith(".rankings.json.gz"):
        return None
    rpath = receipt_path_for(rankings_path)
    if not rpath.exists():
        return None
    return json.loads(rpath.read_text(encoding="utf-8"))


def sha256_rankings(rankings: dict[str, list[str]]) -> str:
    blob = json.dumps({q: rankings[q] for q in sorted(rankings)}, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(blob.encode()).hexdigest()


def validate_receipt(
    label: str,
    rankings_path: Path,
    receipt: dict | None,
    rankings: dict[str, list[str]],
    dataset: str,
    split: str,
    expected_pin: dict | None = None,
    required_qids: set[str] | None = None,
) -> None:
    if receipt is not None:
        if receipt.get("partial"):
            raise SystemExit(f"{label} ({rankings_path}): refusing partial receipt {receipt_path_for(rankings_path).name}")
        rec_ds = receipt.get("dataset", {})
        if rec_ds.get("id") and rec_ds["id"] != dataset:
            raise SystemExit(f"{label} ({rankings_path}): receipt dataset {rec_ds['id']!r} != {dataset!r}")
        if rec_ds.get("split") and rec_ds["split"] != split:
            raise SystemExit(f"{label} ({rankings_path}): receipt split {rec_ds['split']!r} != {split!r}")
        if expected_pin is not None and rec_ds.get("pin") != expected_pin:
            raise SystemExit(f"{label} ({rankings_path}): dataset.pin mismatch against current lock for {dataset}")
        expected_hash = receipt.get("determinism", {}).get("rankings_sha256")
        if expected_hash:
            actual_hash = sha256_rankings(rankings)
            if actual_hash != expected_hash:
                raise SystemExit(f"{label} ({rankings_path}): rankings_sha256 mismatch ({actual_hash} != {expected_hash})")
    if required_qids is not None:
        missing = required_qids - set(rankings)
        if missing:
            raise SystemExit(
                f"{label} ({rankings_path}): missing {len(missing)}/{len(required_qids)} "
                f"{dataset}/{split} queries (e.g. {sorted(missing)[:3]})"
            )


def harness_mismatch_warning(receipt_a: dict | None, receipt_b: dict | None) -> str | None:
    if not receipt_a or not receipt_b:
        return None
    ha = receipt_a.get("code", {}).get("harness_sha256")
    hb = receipt_b.get("code", {}).get("harness_sha256")
    if ha and hb and ha != hb:
        return f"harness_sha256 mismatch ({ha[:12]} vs {hb[:12]}); receipts were produced by different harness versions"
    return None


def per_query(rankings: dict, qrels: dict) -> dict[str, float]:
    return {q: metrics.ndcg_at_k(metrics.dedupe(rankings.get(q, [])), qrels[q], 10)
            for q in qrels if any(v > 0 for v in qrels[q].values())}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("dataset")
    ap.add_argument("a")
    ap.add_argument("b")
    ap.add_argument("--split", default="test")
    ap.add_argument("--resamples", type=int, default=10000)
    args = ap.parse_args()
    _, _, qrels = fetch.load(args.dataset, args.split)
    expected_pin = fetch.dataset_pin(args.dataset)
    required_qids = {q for q in qrels if any(v > 0 for v in qrels[q].values())}
    if not required_qids:
        raise SystemExit(f"no judged queries for {args.dataset}/{args.split}")

    path_a = resolve_rankings(args.a, args.dataset, args.split)
    path_b = resolve_rankings(args.b, args.dataset, args.split)
    ra, rb = load_rankings_file(path_a), load_rankings_file(path_b)
    rec_a, rec_b = load_receipt(path_a), load_receipt(path_b)

    validate_receipt("A", path_a, rec_a, ra, args.dataset, args.split, expected_pin, required_qids)
    validate_receipt("B", path_b, rec_b, rb, args.dataset, args.split, expected_pin, required_qids)

    pa, pb = per_query(ra, qrels), per_query(rb, qrels)
    qs = sorted(set(pa) & set(pb))
    if not qs:
        raise SystemExit(f"no overlapping judged queries for {args.dataset}/{args.split}")
    diffs = [pb[q] - pa[q] for q in qs]
    rng = random.Random(20261111)
    means = sorted(sum(rng.choices(diffs, k=len(diffs))) / len(diffs) for _ in range(args.resamples))
    lo, hi = means[int(0.025 * args.resamples)], means[int(0.975 * args.resamples)]
    mean_a, mean_b = sum(pa[q] for q in qs) / len(qs), sum(pb[q] for q in qs) / len(qs)
    verdict = "B better" if lo > 0 else "A better" if hi < 0 else "no consistent difference"
    print(
        f"{args.dataset} ({args.split}), {len(qs)} queries\n"
        f"  A = {args.a} ({path_a}): nDCG@10 {mean_a:.4f}\n"
        f"  B = {args.b} ({path_b}): nDCG@10 {mean_b:.4f}\n"
        f"  B - A = {mean_b - mean_a:+.4f}  95% CI [{lo:+.4f}, {hi:+.4f}]  -> {verdict}"
    )
    hw = harness_mismatch_warning(rec_a, rec_b)
    if hw:
        print(f"  WARNING: {hw}")
    for label, path in (("A", path_a), ("B", path_b)):
        problem = unreproducible(path)
        if problem:
            print(f"  WARNING {label}: {problem}; this interval cannot support a reproducible-superiority claim")
    return 0


def unreproducible(spec: str | Path) -> str | None:
    """Why the receipt next to a rankings file fails its determinism check, or None if it passed or has no receipt."""
    path = Path(spec)
    receipt = receipt_path_for(path)
    if not path.name.endswith(".rankings.json.gz") or not receipt.exists():
        return None
    det = json.loads(receipt.read_text(encoding="utf-8")).get("determinism", {})
    if not det.get("checked"):
        return f"{receipt.name} has no determinism check"
    if not det.get("identical_rankings"):
        return f"{receipt.name} is not reproducible (rankings not identical when {det.get('queries_checked', '?')} queries were repeated)"
    return None


if __name__ == "__main__":
    raise SystemExit(main())
