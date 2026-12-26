"""Tests for `scripts/scale_receipt_diff.py`: `python -m unittest scripts/test_scale_receipt_diff.py`."""
import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import scale_receipt_diff as srd


def make_cell(
    scale=1000,
    mode="plaintext",
    *,
    cold_p95=5.0,
    warm_p95=2.0,
    write1_p95=100.0,
    batch_p95=120.0,
    peak_rss=35.0,
    mrr10=0.5489,
    recall5=0.741,
    scope_leak=0.0,
    superseded_leak=0.0,
    error_count=0,
):
    return {
        "scale": scale,
        "mode": mode,
        "cold_recall": {"p95_ms": cold_p95},
        "warm_recall": {"p95_ms": warm_p95},
        "single_write": {"write_latency": {"p95_ms": write1_p95}},
        "batch_write": {"write_latency": {"p95_ms": batch_p95}},
        "concurrent": {"error_or_busy_count": error_count},
        "heldout_quality": {
            "mrr@10": mrr10,
            "recall@5": recall5,
            "scope_leak_rate": scope_leak,
            "superseded_leak_rate": superseded_leak,
        },
        "memory": {
            "after_seed": {"peak_rss_mib": peak_rss - 5.0},
            "after_concurrent": {"peak_rss_mib": peak_rss},
        },
    }


class ScaleReceiptDiffTests(unittest.TestCase):
    def test_identical_receipts_pass(self):
        before = {"schema_version": 1, "cells": [make_cell(1000, "plaintext"), make_cell(1000, "encrypted")]}
        after = {"schema_version": 1, "cells": [make_cell(1000, "plaintext"), make_cell(1000, "encrypted")]}
        report = srd.diff_receipts(before, after, max_latency_pct=10.0, max_rss_pct=10.0)
        self.assertTrue(report["passed"])
        self.assertEqual(report["regressions"], [])
        self.assertEqual(len(report["cells"]), 2)
        text = srd.format_report(report)
        self.assertIn("PASS:", text)

    def test_single_cell_receipt_supported(self):
        before = make_cell(5000, "plaintext", warm_p95=10.0)
        after = make_cell(5000, "plaintext", warm_p95=10.5)
        report = srd.diff_receipts(before, after, max_latency_pct=10.0, max_rss_pct=10.0)
        self.assertTrue(report["passed"])
        self.assertEqual(report["cells"][0]["cell"], "5000:plaintext")

    def test_flags_scope_and_superseded_leaks(self):
        before = {"cells": [make_cell(1000, "plaintext")]}
        after = {"cells": [make_cell(1000, "plaintext", scope_leak=0.01, superseded_leak=0.02)]}
        report = srd.diff_receipts(before, after)
        self.assertFalse(report["passed"])
        metrics = {r["metric"] for r in report["regressions"]}
        self.assertEqual(metrics, {"scope_leak_rate", "superseded_leak_rate"})

    def test_flags_quality_drops(self):
        before = {"cells": [make_cell(1000, "plaintext", mrr10=0.55, recall5=0.75)]}
        after = {"cells": [make_cell(1000, "plaintext", mrr10=0.54, recall5=0.73)]}
        report = srd.diff_receipts(before, after, max_quality_drop=0.0)
        self.assertFalse(report["passed"])
        metrics = {r["metric"] for r in report["regressions"]}
        self.assertEqual(metrics, {"mrr@10", "recall@5"})

        # Within configured tolerance passes.
        tolerant = srd.diff_receipts(before, after, max_quality_drop=0.025)
        self.assertTrue(tolerant["passed"])

    def test_flags_latency_and_rss_regressions_above_threshold(self):
        before = {"cells": [make_cell(1000, "plaintext", cold_p95=10.0, warm_p95=4.0, write1_p95=50.0, batch_p95=100.0, peak_rss=40.0)]}
        after = {"cells": [make_cell(1000, "plaintext", cold_p95=12.5, warm_p95=4.2, write1_p95=60.0, batch_p95=105.0, peak_rss=50.0)]}
        report = srd.diff_receipts(before, after, max_latency_pct=15.0, max_rss_pct=10.0)
        self.assertFalse(report["passed"])
        metrics = {r["metric"] for r in report["regressions"]}
        self.assertEqual(metrics, {"cold_recall.p95_ms", "single_write.p95_ms", "peak_rss_mib"})

    def test_cli_exit_codes_and_json_output(self):
        with tempfile.TemporaryDirectory() as td:
            p_before = Path(td) / "before.json"
            p_after_ok = Path(td) / "after_ok.json"
            p_after_bad = Path(td) / "after_bad.json"
            p_before.write_text(json.dumps({"cells": [make_cell()]}), encoding="utf-8")
            p_after_ok.write_text(json.dumps({"cells": [make_cell(warm_p95=2.1)]}), encoding="utf-8")
            p_after_bad.write_text(json.dumps({"cells": [make_cell(warm_p95=3.0)]}), encoding="utf-8")

            buf = io.StringIO()
            with redirect_stdout(buf):
                rc_ok = srd.main([str(p_before), str(p_after_ok), "--max-regression-pct", "10"])
            self.assertEqual(rc_ok, 0)
            self.assertIn("PASS:", buf.getvalue())

            buf_bad = io.StringIO()
            with redirect_stdout(buf_bad):
                rc_bad = srd.main([str(p_before), str(p_after_bad), "--max-regression-pct", "10", "--json"])
            self.assertEqual(rc_bad, 1)
            parsed = json.loads(buf_bad.getvalue())
            self.assertFalse(parsed["passed"])
            self.assertEqual(parsed["regressions"][0]["metric"], "warm_recall.p95_ms")

    def test_empty_or_incomparable_receipts_fail_closed(self):
        cell = make_cell(1000, "plaintext")
        bare = {"scale": 1000, "mode": "plaintext"}
        for name, before, after in (
            ("empty", {"cells": []}, {"cells": []}),
            ("disjoint", {"cells": [cell]}, {"cells": [make_cell(5000, "plaintext")]}),
            ("no metrics", {"cells": [bare]}, {"cells": [bare]}),
        ):
            with self.subTest(name):
                report = srd.diff_receipts(before, after)
                self.assertFalse(report["passed"])
                self.assertEqual([r["kind"] for r in report["regressions"]], ["no_data"])
                self.assertNotIn("PASS:", srd.format_report(report))

    def test_real_checked_in_receipts_diff_cleanly(self):
        repo = Path(__file__).resolve().parent.parent
        baseline = repo / "docs" / "benchmarks" / "memory-scale-baseline.json"
        if baseline.is_file():
            data = json.loads(baseline.read_text(encoding="utf-8"))
            report = srd.diff_receipts(data, data)
            self.assertTrue(report["passed"], report["regressions"])
            self.assertGreaterEqual(len(report["cells"]), 2)


if __name__ == "__main__":
    unittest.main()
