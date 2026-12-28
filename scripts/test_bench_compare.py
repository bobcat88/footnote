"""Unit tests for bench/compare.py, bench/run.py, and bench/fetch.py fixes (#1235)."""
from __future__ import annotations

import contextlib
import gzip
import io
import json
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "bench"))

import compare  # noqa: E402
import fetch  # noqa: E402
import run as bench_run  # noqa: E402


def write_run(
    folder: Path,
    stem: str,
    rankings: dict[str, list[str]],
    *,
    dataset: str = "scifact",
    split: str = "test",
    pin: dict | None = None,
    partial: bool = False,
    harness_sha256: str = "aaa111222333",
    checked: bool = True,
    identical: bool = True,
    rankings_sha256: str | None = None,
) -> Path:
    folder.mkdir(parents=True, exist_ok=True)
    rk_path = folder / f"{stem}.rankings.json.gz"
    with gzip.open(rk_path, "wt", encoding="utf-8") as f:
        json.dump({q: rankings[q] for q in sorted(rankings)}, f, ensure_ascii=False, separators=(",", ":"))
    receipt = {
        "protocol": "v1",
        "partial": partial,
        "dataset": {"id": dataset, "split": split, "pin": pin if pin is not None else {"sha256": "deadbeef"}},
        "code": {"harness_sha256": harness_sha256},
        "determinism": {
            "checked": checked,
            "queries_checked": len(rankings),
            "identical_rankings": identical,
            "rankings_sha256": compare.sha256_rankings(rankings) if rankings_sha256 is None else rankings_sha256,
        },
    }
    (folder / f"{stem}.json").write_text(json.dumps(receipt), encoding="utf-8")
    return rk_path


class CompareTests(unittest.TestCase):
    def test_split_resolution_uses_split_folder_and_skips_partial(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            rk_test = write_run(base / "receipts", "20261201T000000Z-scifact-eng", {"q1": ["d1"]}, split="test")
            write_run(base / "receipts", "20261202T000000Z-scifact-eng-partial", {"q1": ["d1"]}, split="test", partial=True)
            rk_dev = write_run(base / "receipts" / "dev", "20261201T000000Z-scifact-eng-dev", {"q1": ["d1"]}, split="dev")
            rk_held = write_run(base / "receipts" / "heldout", "20261201T000000Z-scifact-eng-heldout", {"q1": ["d1"]}, split="heldout")
            with mock.patch.object(compare, "HERE", base):
                self.assertEqual(compare.resolve_rankings("eng", "scifact", "test"), rk_test)
                self.assertEqual(compare.resolve_rankings("eng", "scifact", "dev"), rk_dev)
                self.assertEqual(compare.resolve_rankings("eng", "scifact", "heldout"), rk_held)
                with self.assertRaises(SystemExit):
                    compare.resolve_rankings("missing", "scifact", "dev")

    def test_main_resolves_once_prints_path_and_fires_determinism_and_harness_warnings(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            pin = {"sha256": "abc"}
            qrels = {"q1": {"d1": 1}, "q2": {"d2": 1}}
            r_a = {"q1": ["d1"], "q2": ["d2"]}
            r_b = {"q1": ["d1"], "q2": ["d3"]}
            rk_a = write_run(base / "receipts" / "dev", "20261201T000000Z-scifact-eng-a-dev", r_a, split="dev", pin=pin, harness_sha256="111111111111aaaa", identical=False)
            rk_b = write_run(base / "receipts" / "dev", "20261201T000000Z-scifact-eng-b-dev", r_b, split="dev", pin=pin, harness_sha256="222222222222bbbb", checked=False)
            buf = io.StringIO()
            with (
                mock.patch.object(compare, "HERE", base),
                mock.patch.object(fetch, "load", return_value=({}, {}, qrels)),
                mock.patch.object(fetch, "dataset_pin", return_value=pin),
                mock.patch.object(sys, "argv", ["compare.py", "scifact", "eng-a", "eng-b", "--split", "dev", "--resamples", "50"]),
                contextlib.redirect_stdout(buf),
            ):
                rc = compare.main()
            self.assertEqual(rc, 0)
            out = buf.getvalue()
            self.assertIn(str(rk_a), out)
            self.assertIn(str(rk_b), out)
            self.assertIn("WARNING A:", out)
            self.assertIn("not reproducible", out)
            self.assertIn("WARNING B:", out)
            self.assertIn("no determinism check", out)
            self.assertIn("harness_sha256 mismatch", out)

    def test_refuses_partial_missing_pin_and_rankings_hash_mismatch(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            pin = {"sha256": "abc"}
            qrels_q = {"q1", "q2"}
            full_r = {"q1": ["d1"], "q2": ["d2"]}

            rk_partial = write_run(base, "partial", full_r, pin=pin, partial=True)
            with self.assertRaisesRegex(SystemExit, "partial"):
                compare.validate_receipt("A", rk_partial, compare.load_receipt(rk_partial), full_r, "scifact", "test", pin, qrels_q)

            rk_missing = write_run(base, "missing", {"q1": ["d1"]}, pin=pin)
            with self.assertRaisesRegex(SystemExit, "missing 1/2"):
                compare.validate_receipt("A", rk_missing, compare.load_receipt(rk_missing), {"q1": ["d1"]}, "scifact", "test", pin, qrels_q)

            rk_pin = write_run(base, "badpin", full_r, pin={"sha256": "other"})
            with self.assertRaisesRegex(SystemExit, "dataset.pin mismatch"):
                compare.validate_receipt("A", rk_pin, compare.load_receipt(rk_pin), full_r, "scifact", "test", pin, qrels_q)

            rk_hash = write_run(base, "badhash", full_r, pin=pin, rankings_sha256="0" * 64)
            with self.assertRaisesRegex(SystemExit, "rankings_sha256 mismatch"):
                compare.validate_receipt("A", rk_hash, compare.load_receipt(rk_hash), full_r, "scifact", "test", pin, qrels_q)

    def test_beir_dev_with_test_receipt_fails_instead_of_scoring_zero_tie(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            pin = {"sha256": "abc"}
            test_r = {"test_q1": ["d1"]}
            dev_qrels = {"dev_q1": {"d2": 1}}
            rk_a = write_run(base, "a", test_r, dataset="scifact", split="test", pin=pin)
            rk_b = write_run(base, "b", test_r, dataset="scifact", split="test", pin=pin)
            with (
                mock.patch.object(fetch, "load", return_value=({}, {}, dev_qrels)),
                mock.patch.object(fetch, "dataset_pin", return_value=pin),
                mock.patch.object(sys, "argv", ["compare.py", "scifact", str(rk_a), str(rk_b), "--split", "dev"]),
            ):
                with self.assertRaises(SystemExit) as ctx:
                    compare.main()
            self.assertIn("split", str(ctx.exception))


class RunTests(unittest.TestCase):
    def test_dirty_paths_include_rust_workspace_files(self):
        for expected in ("src", "crates", "Cargo.toml", "Cargo.lock", "bench"):
            self.assertIn(expected, bench_run.DIRTY_PATHS)

    def test_lab_and_ext_engines_fail_with_actionable_error(self):
        for name in ("lab:bm25", "ext:qdrant-bm25"):
            with self.assertRaises(SystemExit) as ctx:
                bench_run.get_engine(name)
            self.assertIn("not included", str(ctx.exception))
            self.assertIn("product engine", str(ctx.exception))


class FetchTests(unittest.TestCase):
    def test_longmemeval_message_points_to_session_bench(self):
        with self.assertRaises(SystemExit) as ctx:
            fetch._load_flat("longmemeval_s")
        self.assertIn("scripts/session_bench.py", str(ctx.exception))
        self.assertNotIn("run_lme.py", str(ctx.exception))

    def test_inline_convert_parquet_writes_expected_beir_files(self):
        tables = {
            "corpus": [{"_id": "d1", "title": None, "text": "bonjour"}],
            "queries": [{"_id": "q1", "text": "salut"}],
            "qrels": [{"query-id": "q1", "corpus-id": "d1", "score": 1}],
        }

        class FakeTable:
            def __init__(self, rows):
                self._rows = rows

            def to_pylist(self):
                return self._rows

        fake_pq = types.SimpleNamespace(read_table=lambda p: FakeTable(tables[p.parent.name]))
        fake_pyarrow = types.ModuleType("pyarrow")
        fake_pyarrow.parquet = fake_pq

        with tempfile.TemporaryDirectory() as tmp:
            src, out = Path(tmp) / "src", Path(tmp) / "out"
            for sub in ("corpus", "queries", "qrels"):
                (src / sub).mkdir(parents=True)
                (src / sub / "test-00000-of-00001.parquet").write_bytes(b"")
            with mock.patch.dict(sys.modules, {"pyarrow": fake_pyarrow, "pyarrow.parquet": fake_pq}):
                counts = fetch.convert_parquet(src, out)
            self.assertEqual(counts, {"corpus": 1, "queries": 1, "qrels": 1})
            self.assertEqual((out / "corpus.jsonl").read_bytes(), b'{"_id": "d1", "title": "", "text": "bonjour"}\n')
            self.assertEqual((out / "queries.jsonl").read_bytes(), b'{"_id": "q1", "text": "salut"}\n')
            self.assertEqual((out / "qrels.tsv").read_bytes(), b"q1\td1\t1\n")


if __name__ == "__main__":
    unittest.main()
