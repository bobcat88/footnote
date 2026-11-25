#!/usr/bin/env python3
"""Refresh or verify the bundled LiteLLM pricing snapshot (`src/litellm_bundled.json`).

    python scripts/sync_prices.py                 fetch LiteLLM upstream and update src/litellm_bundled.json
    python scripts/sync_prices.py --input FILE    build src/litellm_bundled.json from a local JSON file
    python scripts/sync_prices.py --check         validate src/litellm_bundled.json offline (CI / release)
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import re
import sys
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_OUT = ROOT / "src" / "litellm_bundled.json"
LITELLM_URL = "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json"
RATE_KEYS = ("input", "write_5m", "write_1h", "read", "output")
FAMILY_TOKENS = ("claude", "anthropic", "gpt", "o1", "o3", "o4", "codex", "openai", "gemini", "deepseek", "grok", "xai")
REQUIRED_FAMILIES = ("claude", "gpt", "gemini", "deepseek")
DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")


def is_coding_family(name: str) -> bool:
    """Keep coding-agent model families so the embedded snapshot stays compact."""
    lower = name.lower()
    return any(tok in lower for tok in FAMILY_TOKENS)


def _finite_nonneg(value: object) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    f = float(value)
    return f if math.isfinite(f) and f >= 0.0 else None


def normalize_entry(raw_entry: object) -> dict[str, float] | None:
    """Convert one LiteLLM model object (per-token USD) into Footnote per-1M rates."""
    if not isinstance(raw_entry, dict):
        return None
    inp = _finite_nonneg(raw_entry.get("input_cost_per_token"))
    out = _finite_nonneg(raw_entry.get("output_cost_per_token"))
    if inp is None or out is None:
        return None
    read = _finite_nonneg(raw_entry.get("cache_read_input_token_cost"))
    write_5m = _finite_nonneg(raw_entry.get("cache_creation_input_token_cost"))
    write_1h = _finite_nonneg(raw_entry.get("cache_creation_input_token_cost_above_1hr"))
    read_val = inp if read is None else read
    w5_val = inp if write_5m is None else write_5m
    w1_val = w5_val if write_1h is None else write_1h
    return {
        "input": round(inp * 1e6, 6),
        "write_5m": round(w5_val * 1e6, 6),
        "write_1h": round(w1_val * 1e6, 6),
        "read": round(read_val * 1e6, 6),
        "output": round(out * 1e6, 6),
    }


def build_snapshot(raw: dict[str, object], synced_at: str | None = None) -> dict[str, object]:
    """Normalize an upstream LiteLLM dict into the sorted bundled JSON snapshot."""
    date_str = synced_at or dt.date.today().isoformat()
    if not DATE_RE.fullmatch(date_str):
        raise ValueError(f"invalid synced_at date: {date_str!r}")
    dt.date.fromisoformat(date_str)
    models: dict[str, dict[str, float]] = {}
    for key, val in raw.items():
        if not isinstance(key, str) or not key.strip() or not is_coding_family(key):
            continue
        rates = normalize_entry(val)
        if rates is not None:
            models[key.lower()] = rates
    sorted_models = {k: models[k] for k in sorted(models)}
    return {"synced_at": date_str, "models": sorted_models}


def validate_snapshot(data: object) -> list[str]:
    """Return a list of schema/content errors for a bundled snapshot, or []."""
    errors: list[str] = []
    if not isinstance(data, dict):
        return ["snapshot root must be a JSON object"]
    synced_at = data.get("synced_at")
    if not isinstance(synced_at, str) or not DATE_RE.fullmatch(synced_at):
        errors.append(f"invalid synced_at: {synced_at!r}")
    else:
        try:
            dt.date.fromisoformat(synced_at)
        except ValueError as exc:
            errors.append(f"invalid calendar date {synced_at!r}: {exc}")
    models = data.get("models")
    if not isinstance(models, dict) or not models:
        errors.append("models must be a non-empty JSON object")
        return errors
    keys = list(models.keys())
    if keys != sorted(keys):
        errors.append("models keys must be sorted lexicographically")
    seen_families: set[str] = set()
    for key, entry in models.items():
        if not isinstance(key, str) or not key or key != key.lower():
            errors.append(f"model key must be non-empty lowercase string: {key!r}")
            continue
        for fam in REQUIRED_FAMILIES:
            if fam in key:
                seen_families.add(fam)
        if not isinstance(entry, dict):
            errors.append(f"{key}: entry must be an object")
            continue
        for rk in RATE_KEYS:
            if _finite_nonneg(entry.get(rk)) is None:
                errors.append(f"{key}.{rk}: invalid rate {entry.get(rk)!r}")
    missing = [f for f in REQUIRED_FAMILIES if f not in seen_families]
    if missing:
        errors.append(f"missing required model families: {', '.join(missing)}")
    return errors


def fetch_upstream(url: str = LITELLM_URL, timeout: float = 20.0) -> dict[str, object]:
    req = urllib.request.Request(url, headers={"User-Agent": "footnote-sync-prices"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    if not isinstance(data, dict):
        raise ValueError("upstream LiteLLM JSON must be an object")
    return data


def sync_prices(
    *,
    input_path: Path | None = None,
    output_path: Path = DEFAULT_OUT,
    synced_at: str | None = None,
) -> dict[str, object]:
    raw = json.loads(input_path.read_text(encoding="utf-8")) if input_path else fetch_upstream()
    snapshot = build_snapshot(raw, synced_at=synced_at)
    errors = validate_snapshot(snapshot)
    if errors:
        raise ValueError("; ".join(errors))
    output_path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(snapshot, separators=(",", ":"), sort_keys=True) + "\n"
    output_path.write_text(text, encoding="utf-8", newline="")
    return snapshot


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Refresh or validate src/litellm_bundled.json")
    parser.add_argument("--input", type=Path, help="Read local upstream LiteLLM JSON instead of fetching")
    parser.add_argument("--output", type=Path, default=DEFAULT_OUT, help="Destination snapshot path")
    parser.add_argument("--date", help="Override YYYY-MM-DD synced_at stamp")
    parser.add_argument("--check", action="store_true", help="Validate output snapshot offline without network")
    args = parser.parse_args(argv)

    if args.check:
        if not args.output.is_file():
            print(f"missing bundled price file: {args.output}", file=sys.stderr)
            return 1
        data = json.loads(args.output.read_text(encoding="utf-8"))
        errors = validate_snapshot(data)
        if errors:
            for err in errors:
                print(err, file=sys.stderr)
            return 1
        print(f"{args.output.relative_to(ROOT) if args.output.is_relative_to(ROOT) else args.output}: ok ({len(data['models'])} models, synced_at {data['synced_at']})")
        return 0

    snapshot = sync_prices(input_path=args.input, output_path=args.output, synced_at=args.date)
    size_kb = args.output.stat().st_size / 1024
    print(f"wrote {args.output}: {len(snapshot['models'])} models (synced_at {snapshot['synced_at']}, {size_kb:.1f} KB)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
