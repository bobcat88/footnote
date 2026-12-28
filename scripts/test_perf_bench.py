"""Tests for the pure parts of `scripts/perf_bench.py`: `python scripts/test_perf_bench.py`."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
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


class CompareFailClosedTests(unittest.TestCase):
    def test_missing_or_zero_compared_ops_fail_without_opt_in_flags(self):
        ops = {"pack": result(0.1, 0.1), "find": result(0.1, 0.1)}
        self.assertEqual(pb.evaluate_compare_gates({"ops": ops}, {"ops": ops}), [])
        self.assertEqual(pb.evaluate_compare_gates({"ops": {"pack": ops["pack"]}}, {"ops": ops}), [])
        missing = pb.evaluate_compare_gates({"ops": ops}, {"ops": {"pack": ops["pack"]}})
        self.assertEqual(missing, ["B is missing expected op(s): find"])
        for a, b in (({}, {}), ({}, ops), (ops, {})):
            with self.subTest(a=list(a), b=list(b)):
                self.assertIn("compared 0 ops", " ".join(pb.evaluate_compare_gates({"ops": a}, {"ops": b})))


class SandboxTests(unittest.TestCase):
    def test_env_pins_state_and_drops_inherited_footnote_vars(self):
        import os
        import tempfile
        from pathlib import Path

        override_vars = {
            "FOOTNOTE_MODELS_DIR": "C:/real/models",
            "FOOTNOTE_PLUGINS_DIR": "C:/real/plugins",
            "FOOTNOTE_RUNTIME_DIR": "C:/real/runtime",
        }
        previous = {k: os.environ.get(k) for k in override_vars}
        os.environ.update(override_vars)
        try:
            with tempfile.TemporaryDirectory() as tmp:
                sb = pb.Sandbox("footnote", Path(tmp), Path(tmp))
                state = sb.fresh_state()
                env = sb.env(state)
        finally:
            for k, old in previous.items():
                if old is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = old
        self.assertEqual(env["FOOTNOTE_STATE_DIR"], str(state))
        for k in override_vars:
            self.assertNotIn(k, env)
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

            # Opt-in --fail-on-parity exits non-zero on mismatch.
            buf3 = io.StringIO()
            with redirect_stdout(buf3):
                rc3 = pb.main(["compare", str(a_path), str(b_path), "--fail-on-parity"])
            self.assertEqual(rc3, 1)

            # Opt-in --max-regression-pct exits non-zero on latency regression, zero when within threshold.
            b_slow = {**result(0.250, 0.280), "result_keys": a_res["result_keys"]}
            b_path.write_text(json.dumps({"meta": base_meta, "ops": {"find": b_slow}}), encoding="utf-8")
            with redirect_stdout(io.StringIO()):
                self.assertEqual(pb.main(["compare", str(a_path), str(b_path)]), 0)
                self.assertEqual(pb.main(["compare", str(a_path), str(b_path), "--max-regression-pct", "15"]), 1)
                self.assertEqual(
                    pb.main(["compare", str(a_path), str(b_path), "--max-regression-pct", "30", "--fail-on-parity"]),
                    0,
                )

    def test_extract_memory_hook_and_mcp_result_keys(self):
        import json

        recall_json = json.dumps({
            "kind": "memory_recall",
            "memories": [
                {"id": 4, "kind": "fact", "scope": "global", "text": "C:/secret/path"},
                {"id": 9, "kind": "fix", "scope": "proj", "text": "/tmp/foo"},
            ],
        })
        self.assertEqual(
            pb.extract_memory_recall_result_keys(recall_json),
            ["memory:fact:global:4", "memory:fix:proj:9"],
        )

        hook_json = json.dumps({
            "hookSpecificOutput": {
                "hookEventName": "UserPromptSubmit",
                "additionalContext": "Possibly relevant:\n- [id 4 · fact · 2026-11-01] sqlite\n- [id 9 · fix] wal",
            }
        })
        self.assertEqual(
            pb.extract_hook_prompt_result_keys(hook_json),
            ["hook:event:UserPromptSubmit", "hook:memory:4", "hook:memory:9"],
        )
        self.assertEqual(pb.extract_hook_prompt_result_keys(""), [])

        mcp_stats = "\n".join([
            json.dumps({"jsonrpc": "2.0", "id": 1, "result": {"serverInfo": {"name": "footnote", "version": "0.35.0"}}}),
            json.dumps({"jsonrpc": "2.0", "id": 2, "result": {"content": [{"type": "text", "text": json.dumps({"db": "C:/Users/x/mem.db", "sources": 12, "chunks": 12})}]}}),
        ])
        self.assertEqual(
            pb.extract_mcp_result_keys(mcp_stats),
            ["mcp:init:footnote", "mcp:stat:chunks=12", "mcp:stat:sources=12"],
        )

        mcp_recall = "\n".join([
            json.dumps({"jsonrpc": "2.0", "id": 1, "result": {"serverInfo": {"name": "footnote"}}}),
            json.dumps({"jsonrpc": "2.0", "id": 2, "result": {"content": [{"type": "text", "text": recall_json}]}}),
        ])
        self.assertEqual(
            pb.extract_mcp_result_keys(mcp_recall),
            ["mcp:init:footnote", "memory:fact:global:4", "memory:fix:proj:9"],
        )

    def test_real_ops_inventory_and_profile_cli_validation(self):
        for expected in ("memory-remember", "memory-pack", "memory-anchored", "mcp-recall", "code-index", "memory-remember-embed"):
            self.assertIn(expected, pb.REAL_OPS)
        self.assertNotIn("code-index", pb.REAL_DEFAULT_OPS)
        rc = pb.main(["--profile", "real", "--only", "not-a-valid-op", "--binary", "footnote"])
        self.assertEqual(rc, 2)

    def test_select_real_models_picks_shipped_pair_and_skips_if_missing(self):
        available = [Path("models/bekko-a25m"), Path("models/bekko-a8m"), Path("models/gte-small")]
        logs: list[str] = []
        picked = pb.select_real_models(available, log=logs.append)
        self.assertEqual([p.name for p in picked], ["bekko-a8m", "gte-small"])
        self.assertEqual(logs, [])

        for missing_set in (
            [Path("models/bekko-a25m"), Path("models/bekko-a8m")],
            [Path("models/bekko-a25m"), Path("models/gte-small")],
            [],
        ):
            with self.subTest(available=[p.name for p in missing_set]):
                logs = []
                self.assertEqual(pb.select_real_models(missing_set, log=logs.append), [])
                self.assertEqual(len(logs), 1)
                self.assertIn("running without embeddings", logs[0])

    def test_compare_refuses_unlike_profile_embeddings_and_models_unless_overridden(self):
        import io
        import json
        import tempfile
        from contextlib import redirect_stderr, redirect_stdout

        def make_doc(profile="real", embeddings_enabled=True, models_used=None):
            meta = {
                "version": "footnote 0.35.0",
                "binary": "footnote.exe",
                "binary_commit": "abcdef1234",
                "corpus_commit": pb.CORPUS_COMMIT,
                "timestamp": "2026-12-02T00:00:00+00:00",
                "profile": profile,
                "real_profile": {
                    "embeddings_enabled": embeddings_enabled,
                    "models_used": ["bekko-a8m", "gte-small"] if models_used is None else models_used,
                },
            }
            return {"meta": meta, "ops": {"find": result(0.100, 0.110)}}

        cases = (
            ("profile", make_doc(profile="small", embeddings_enabled=False, models_used=[])),
            ("embeddings_enabled", make_doc(embeddings_enabled=False)),
            ("models_used", make_doc(models_used=["bekko-a25m", "gte-small"])),
        )
        with tempfile.TemporaryDirectory() as tmp:
            a_path = Path(tmp) / "a.json"
            b_path = Path(tmp) / "b.json"
            a_path.write_text(json.dumps(make_doc()), encoding="utf-8")
            for field, b_doc in cases:
                with self.subTest(field=field):
                    b_path.write_text(json.dumps(b_doc), encoding="utf-8")
                    err = io.StringIO()
                    with redirect_stdout(io.StringIO()), redirect_stderr(err):
                        rc = pb.main(["compare", str(a_path), str(b_path)])
                    self.assertEqual(rc, 1)
                    self.assertIn(field, err.getvalue())
                    self.assertIn("--allow-mismatch", err.getvalue())

                    with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                        rc_ok = pb.main(["compare", str(a_path), str(b_path), "--allow-mismatch"])
                    self.assertEqual(rc_ok, 0)


if __name__ == "__main__":
    unittest.main()
