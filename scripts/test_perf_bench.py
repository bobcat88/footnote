"""Tests for the pure parts of `scripts/perf_bench.py`: `python scripts/test_perf_bench.py`."""
import unittest

import perf_bench as pb


def result(median, p95, n=5):
    return {"runs": [median] * n, "median": median, "p95": p95, "min": median, "max": p95}


class StatsTests(unittest.TestCase):
    def test_median_odd_even_and_unsorted(self):
        self.assertEqual(pb.median([3, 1, 2]), 2)
        self.assertEqual(pb.median([4, 1, 3, 2]), 2.5)
        self.assertEqual(pb.median([7]), 7)

    def test_percentile_nearest_rank(self):
        xs = list(range(1, 21))
        self.assertEqual(pb.percentile(xs, 95), 19)
        self.assertEqual(pb.percentile([5, 1, 3], 95), 5)
        self.assertEqual(pb.percentile([9], 95), 9)
        self.assertEqual(pb.percentile(xs, 50), 10)

    def test_empty_samples_raise(self):
        with self.assertRaises(ValueError):
            pb.median([])
        with self.assertRaises(ValueError):
            pb.percentile([], 95)

    def test_summarize(self):
        s = pb.summarize([0.3, 0.1, 0.2])
        self.assertEqual((s["median"], s["min"], s["max"], s["p95"]), (0.2, 0.1, 0.3, 0.3))
        self.assertEqual(s["runs"], [0.3, 0.1, 0.2])

    def test_pct_change(self):
        self.assertAlmostEqual(pb.pct_change(1.0, 0.5), -50.0)
        self.assertAlmostEqual(pb.pct_change(2.0, 3.0), 50.0)
        self.assertIsNone(pb.pct_change(0, 1))


class TableTests(unittest.TestCase):
    def test_format_table_lists_each_op_in_ms(self):
        out = pb.format_table({"pack": result(0.0305, 0.04)})
        self.assertIn("pack", out)
        self.assertIn("30.5", out)
        self.assertIn("40.0", out)

    def test_compare_table_shows_change_and_skips_unshared_ops(self):
        a = {"ops": {"pack": result(0.100, 0.120), "find": result(0.05, 0.06), "only-a": result(1, 1)}}
        b = {"ops": {"pack": result(0.050, 0.060), "find": result(0.055, 0.06), "only-b": result(1, 1)}}
        out = pb.compare_table(a, b)
        pack = next(line for line in out.splitlines() if line.startswith("pack"))
        self.assertIn("-50.0%", pack)
        find = next(line for line in out.splitlines() if line.startswith("find"))
        self.assertIn("+10.0%", find)
        self.assertIn("not in both files: only-a, only-b", out)
        self.assertNotIn("only-a ", out.split("not in both")[0])


class SandboxTests(unittest.TestCase):
    def test_env_pins_state_and_drops_inherited_footnote_vars(self):
        import os
        import tempfile
        from pathlib import Path

        os.environ["FOOTNOTE_MODELS_DIR"] = "C:/real/models"
        try:
            with tempfile.TemporaryDirectory() as tmp:
                sb = pb.Sandbox("footnote", Path(tmp), Path(tmp))
                state = sb.fresh_state()
                env = sb.env(state)
        finally:
            del os.environ["FOOTNOTE_MODELS_DIR"]
        self.assertEqual(env["FOOTNOTE_STATE_DIR"], str(state))
        self.assertNotIn("FOOTNOTE_MODELS_DIR", env)
        self.assertEqual(env["FOOTNOTE_NO_LIVE_FETCH"], "1")


if __name__ == "__main__":
    unittest.main()
