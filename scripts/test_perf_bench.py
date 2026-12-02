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

    def test_env_drop_and_extra(self):
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as tmp:
            sb = pb.Sandbox("footnote", Path(tmp), Path(tmp))
            state = sb.fresh_state()
            env = sb.env(state, extra={"FOOTNOTE_FIND_TIMING": "1"}, drop=("FOOTNOTE_HOOK_OFF",))
        self.assertNotIn("FOOTNOTE_HOOK_OFF", env)
        self.assertEqual(env["FOOTNOTE_FIND_TIMING"], "1")


class RealProfileTests(unittest.TestCase):
    def test_extract_find_result_keys_strips_paths_and_preserves_order(self):
        import json

        payload = json.dumps({
            "query": "daemon",
            "products": [
                {"product": "memory", "results": [{"id": 12, "title": "Daemon"}]},
                {"product": "library", "results": [
                    {"id": 5, "source": "C:/Users/alice/tmp/corpus-01/latest.db"},
                    {"id": 9, "source": "/tmp/bench/corpus-02/latest.db"},
                ]},
            ],
        })
        self.assertEqual(
            pb.extract_find_result_keys(payload),
            ["memory::12", "library:latest.db:5", "library:latest.db:9"],
        )
        self.assertEqual(pb.extract_find_result_keys("not json"), [])

    def test_compare_reports_parity_match_and_mismatch(self):
        import io
        import json
        import tempfile
        from contextlib import redirect_stdout
        from pathlib import Path

        base_meta = {
            "version": "footnote 0.14.0",
            "binary": "footnote.exe",
            "binary_commit": "abcdef1234",
            "corpus_commit": pb.CORPUS_COMMIT,
            "timestamp": "2026-12-02T00:00:00+00:00",
            "profile": "real",
        }
        with tempfile.TemporaryDirectory() as tmp:
            a_path = Path(tmp) / "a.json"
            b_path = Path(tmp) / "b.json"
            a_res = {**result(0.200, 0.220), "result_keys": ["library:latest.db:1", "memory::2"]}
            b_res = {**result(0.080, 0.090), "result_keys": ["library:latest.db:1", "memory::2"]}
            a_path.write_text(json.dumps({"meta": base_meta, "ops": {"find": a_res}}), encoding="utf-8")
            b_path.write_text(json.dumps({"meta": base_meta, "ops": {"find": b_res}}), encoding="utf-8")
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = pb.main(["compare", str(a_path), str(b_path)])
            self.assertEqual(rc, 0)
            self.assertIn("parity [find]: MATCH (2 results)", buf.getvalue())
            self.assertIn("-60.0%", buf.getvalue())

            b_res["result_keys"] = ["library:latest.db:99"]
            b_path.write_text(json.dumps({"meta": base_meta, "ops": {"find": b_res}}), encoding="utf-8")
            buf2 = io.StringIO()
            with redirect_stdout(buf2):
                rc2 = pb.main(["compare", str(a_path), str(b_path)])
            self.assertEqual(rc2, 0)
            self.assertIn("parity [find]: MISMATCH", buf2.getvalue())

    def test_profile_cli_validation(self):
        rc = pb.main(["--profile", "real", "--only", "code-index", "--binary", "footnote"])
        self.assertEqual(rc, 2)


if __name__ == "__main__":
    unittest.main()
