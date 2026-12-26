#!/usr/bin/env python3
"""Diff two `memory-scale-*.json` receipts and gate leaks, quality, p95 latency, and RSS (#984).

Standard library only. Supports both combined multi-cell receipts (`cells: [...]`) and
single-cell receipts (`FOOTNOTE_SCALE_ONLY`).

Examples:
    python scripts/scale_receipt_diff.py docs/benchmarks/memory-scale-baseline.json after.json
    python scripts/scale_receipt_diff.py before.json after.json --max-latency-pct 15 --max-rss-pct 10
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any

LATENCY_METRICS: tuple[tuple[str, tuple[str, ...]], ...] = (
    ("cold_recall.p95_ms", ("cold_recall", "p95_ms")),
    ("warm_recall.p95_ms", ("warm_recall", "p95_ms")),
    ("single_write.p95_ms", ("single_write", "write_latency", "p95_ms")),
    ("batch_write.p95_ms", ("batch_write", "write_latency", "p95_ms")),
)

QUALITY_METRICS: tuple[str, ...] = ("mrr@10", "recall@5")
LEAK_METRICS: tuple[str, ...] = ("scope_leak_rate", "superseded_leak_rate")


def _nested_float(obj: dict[str, Any], path: tuple[str, ...]) -> float | None:
    cur: Any = obj
    for key in path:
        if not isinstance(cur, dict) or key not in cur:
            return None
        cur = cur[key]
    if isinstance(cur, (int, float)) and not isinstance(cur, bool):
        return float(cur)
    return None


def extract_peak_rss_mib(cell: dict[str, Any]) -> float | None:
    """Return peak RSS MiB for a scale cell, preferring `after_concurrent` then max across stages."""
    mem = cell.get("memory")
    if not isinstance(mem, dict):
        return None
    direct = _nested_float(mem, ("after_concurrent", "peak_rss_mib"))
    if direct is not None:
        return direct
    vals: list[float] = []
    for stage in mem.values():
        if isinstance(stage, dict):
            v = stage.get("peak_rss_mib")
            if isinstance(v, (int, float)) and not isinstance(v, bool):
                vals.append(float(v))
    return max(vals) if vals else None


def load_cells(payload: dict[str, Any]) -> dict[tuple[int, str], dict[str, Any]]:
    """Normalize a combined or single-cell scale receipt into `(scale, mode) -> cell`."""
    raw_cells: list[dict[str, Any]]
    if isinstance(payload.get("cells"), list):
        raw_cells = [c for c in payload["cells"] if isinstance(c, dict)]
    elif "scale" in payload and "mode" in payload:
        raw_cells = [payload]
    else:
        raise ValueError("receipt must contain a `cells` list or single-cell `scale`/`mode` fields")

    out: dict[tuple[int, str], dict[str, Any]] = {}
    for cell in raw_cells:
        scale = cell.get("scale")
        mode = cell.get("mode")
        if not isinstance(scale, int) or isinstance(scale, bool) or not isinstance(mode, str):
            raise ValueError(f"invalid cell key: scale={scale!r}, mode={mode!r}")
        key = (scale, mode)
        if key in out:
            raise ValueError(f"duplicate cell ({scale}, {mode}) in receipt")
        out[key] = cell
    return out


def pct_change(before: float, after: float) -> float | None:
    if before <= 0.0:
        return None
    return (after - before) / before * 100.0


def diff_receipts(
    before: dict[str, Any],
    after: dict[str, Any],
    *,
    max_latency_pct: float = 15.0,
    max_rss_pct: float = 15.0,
    max_quality_drop: float = 0.0,
) -> dict[str, Any]:
    """Compare two scale receipts and return structured deltas plus any gate regressions."""
    before_cells = load_cells(before)
    after_cells = load_cells(after)

    only_before = [f"{s}:{m}" for s, m in sorted(set(before_cells) - set(after_cells))]
    only_after = [f"{s}:{m}" for s, m in sorted(set(after_cells) - set(before_cells))]

    regressions: list[dict[str, Any]] = []
    cell_reports: list[dict[str, Any]] = []

    # Check leaks on EVERY cell in `after`, even if unmatched in `before`.
    for (scale, mode), acell in sorted(after_cells.items()):
        cell_id = f"{scale}:{mode}"
        aq = acell.get("heldout_quality")
        if isinstance(aq, dict):
            for metric in LEAK_METRICS:
                val = _nested_float(aq, (metric,))
                if val is not None and val > 0.0:
                    regressions.append({
                        "cell": cell_id,
                        "kind": "leak",
                        "metric": metric,
                        "after": val,
                        "threshold": 0.0,
                        "message": f"{cell_id}: {metric}={val:.4f} > 0",
                    })
        err_count = _nested_float(acell, ("concurrent", "error_or_busy_count"))
        if err_count is not None and err_count > 0.0:
            regressions.append({
                "cell": cell_id,
                "kind": "concurrency_error",
                "metric": "concurrent.error_or_busy_count",
                "after": err_count,
                "threshold": 0.0,
                "message": f"{cell_id}: concurrent.error_or_busy_count={int(err_count)} > 0",
            })

    shared_keys = sorted(set(before_cells) & set(after_cells))
    for scale, mode in shared_keys:
        cell_id = f"{scale}:{mode}"
        bcell = before_cells[(scale, mode)]
        acell = after_cells[(scale, mode)]
        bq = bcell.get("heldout_quality") or {}
        aq = acell.get("heldout_quality") or {}

        quality_deltas: dict[str, dict[str, float | None]] = {}
        for metric in QUALITY_METRICS:
            bv = _nested_float(bq, (metric,))
            av = _nested_float(aq, (metric,))
            delta = (av - bv) if (bv is not None and av is not None) else None
            quality_deltas[metric] = {"before": bv, "after": av, "delta": delta}
            if bv is not None and av is not None and (bv - av) > max_quality_drop + 1e-12:
                regressions.append({
                    "cell": cell_id,
                    "kind": "quality",
                    "metric": metric,
                    "before": bv,
                    "after": av,
                    "delta": round(av - bv, 6),
                    "threshold": max_quality_drop,
                    "message": (
                        f"{cell_id}: {metric} dropped {bv:.4f} -> {av:.4f} "
                        f"(delta {av - bv:+.4f}, allowed drop <= {max_quality_drop:.4f})"
                    ),
                })

        latency_deltas: dict[str, dict[str, float | None]] = {}
        for label, path in LATENCY_METRICS:
            bv = _nested_float(bcell, path)
            av = _nested_float(acell, path)
            pct = pct_change(bv, av) if (bv is not None and av is not None) else None
            latency_deltas[label] = {
                "before": bv,
                "after": av,
                "pct": round(pct, 2) if pct is not None else None,
            }
            if pct is not None and pct > max_latency_pct:
                regressions.append({
                    "cell": cell_id,
                    "kind": "latency",
                    "metric": label,
                    "before": bv,
                    "after": av,
                    "pct": round(pct, 2),
                    "threshold": max_latency_pct,
                    "message": (
                        f"{cell_id}: {label} regressed {bv:.3f} -> {av:.3f} ms "
                        f"({pct:+.1f}% > +{max_latency_pct:.1f}%)"
                    ),
                })

        brss = extract_peak_rss_mib(bcell)
        arss = extract_peak_rss_mib(acell)
        rss_pct = pct_change(brss, arss) if (brss is not None and arss is not None) else None
        rss_delta = {
            "before": brss,
            "after": arss,
            "pct": round(rss_pct, 2) if rss_pct is not None else None,
        }
        if rss_pct is not None and rss_pct > max_rss_pct:
            regressions.append({
                "cell": cell_id,
                "kind": "rss",
                "metric": "peak_rss_mib",
                "before": brss,
                "after": arss,
                "pct": round(rss_pct, 2),
                "threshold": max_rss_pct,
                "message": (
                    f"{cell_id}: peak_rss_mib regressed {brss:.2f} -> {arss:.2f} MiB "
                    f"({rss_pct:+.1f}% > +{max_rss_pct:.1f}%)"
                ),
            })

        cell_reports.append({
            "cell": cell_id,
            "scale": scale,
            "mode": mode,
            "quality": quality_deltas,
            "latency": latency_deltas,
            "rss": rss_delta,
        })

    # Fail closed: a comparison that measured nothing is not a pass.
    if not any(
        d["pct" if "pct" in d else "delta"] is not None
        for c in cell_reports
        for d in (*c["quality"].values(), *c["latency"].values(), c["rss"])
    ):
        regressions.append({
            "cell": "*",
            "kind": "no_data",
            "metric": "cells",
            "message": "no comparable metric: the receipts share no cell with a metric present on both sides",
        })

    return {
        "thresholds": {
            "max_latency_pct": max_latency_pct,
            "max_rss_pct": max_rss_pct,
            "max_quality_drop": max_quality_drop,
        },
        "cells": cell_reports,
        "only_in_before": only_before,
        "only_in_after": only_after,
        "regressions": regressions,
        "passed": len(regressions) == 0,
    }


def _fmt_pct(pct: float | None) -> str:
    return "n/a" if pct is None else f"{pct:+.1f}%"


def _fmt_delta(delta: float | None) -> str:
    return "n/a" if delta is None else f"{delta:+.4f}"


def format_report(report: dict[str, Any]) -> str:
    headers = (
        "cell",
        "cold p95",
        "warm p95",
        "write1 p95",
        "batch p95",
        "peak RSS",
        "mrr@10",
        "recall@5",
    )
    rows: list[tuple[str, ...]] = [headers]
    for c in report["cells"]:
        lat = c["latency"]
        q = c["quality"]
        rows.append((
            c["cell"],
            _fmt_pct(lat["cold_recall.p95_ms"]["pct"]),
            _fmt_pct(lat["warm_recall.p95_ms"]["pct"]),
            _fmt_pct(lat["single_write.p95_ms"]["pct"]),
            _fmt_pct(lat["batch_write.p95_ms"]["pct"]),
            _fmt_pct(c["rss"]["pct"]),
            _fmt_delta(q["mrr@10"]["delta"]),
            _fmt_delta(q["recall@5"]["delta"]),
        ))
    widths = [max(len(r[i]) for r in rows) for i in range(len(headers))]
    lines: list[str] = []
    for idx, row in enumerate(rows):
        lines.append(
            "  ".join(
                col.ljust(widths[0]) if i == 0 else col.rjust(widths[i])
                for i, col in enumerate(row)
            )
        )
        if idx == 0:
            lines.append("  ".join("-" * w for w in widths))
    if report["only_in_before"]:
        lines.append("only in before: " + ", ".join(report["only_in_before"]))
    if report["only_in_after"]:
        lines.append("only in after: " + ", ".join(report["only_in_after"]))
    if report["regressions"]:
        lines.append("")
        lines.append(f"REGRESSIONS ({len(report['regressions'])}):")
        for reg in report["regressions"]:
            lines.append(f"  - {reg['message']}")
    else:
        lines.append("")
        lines.append("PASS: no leaks, quality drops, or p95/RSS regressions above threshold.")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description="Compare two memory-scale-*.json receipts and fail on leaks, quality drops, or p95/RSS regressions."
    )
    ap.add_argument("before", help="baseline receipt JSON path")
    ap.add_argument("after", help="candidate receipt JSON path")
    ap.add_argument(
        "--max-regression-pct",
        type=float,
        default=15.0,
        help="default max allowed p95 latency and peak RSS increase in percent (default: 15.0)",
    )
    ap.add_argument(
        "--max-latency-pct",
        type=float,
        default=None,
        help="max allowed p95 recall/write latency increase in percent (defaults to --max-regression-pct)",
    )
    ap.add_argument(
        "--max-rss-pct",
        type=float,
        default=None,
        help="max allowed peak RSS increase in percent (defaults to --max-regression-pct)",
    )
    ap.add_argument(
        "--max-quality-drop",
        type=float,
        default=0.0,
        help="max allowed drop in mrr@10 or recall@5 (default: 0.0)",
    )
    ap.add_argument("--json", action="store_true", help="emit machine-readable JSON report")
    args = ap.parse_args(argv)

    max_latency_pct = args.max_regression_pct if args.max_latency_pct is None else args.max_latency_pct
    max_rss_pct = args.max_regression_pct if args.max_rss_pct is None else args.max_rss_pct
    if max_latency_pct < 0 or max_rss_pct < 0 or args.max_quality_drop < 0:
        print("thresholds must be non-negative", file=sys.stderr)
        return 2

    try:
        before_data = json.loads(Path(args.before).read_text(encoding="utf-8"))
        after_data = json.loads(Path(args.after).read_text(encoding="utf-8"))
        report = diff_receipts(
            before_data,
            after_data,
            max_latency_pct=max_latency_pct,
            max_rss_pct=max_rss_pct,
            max_quality_drop=args.max_quality_drop,
        )
    except (OSError, json.JSONDecodeError, ValueError) as err:
        print(f"error: {err}", file=sys.stderr)
        return 2

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(format_report(report))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
