#!/usr/bin/env python3
"""Unit tests for scripts/session_bench.py (no dataset, no engine)."""
from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import session_bench as sessions  # noqa: E402


class SessionsTests(unittest.TestCase):
    def test_locomo_unit_renders_named_dialogue_and_parses_every_evidence_form(self) -> None:
        turn = {"speaker": "Ana", "dia_id": "D1:1", "text": "Hi"}
        unit = sessions.locomo_unit({"sample_id": "conv-1", "conversation": {
            "speaker_a": "Ana", "session_1": [turn], "session_1_date_time": "1 May", "session_2": [turn],
            "session_2_date_time": "2 May", "session_3": []}, "qa": [
            {"question": "a", "category": 1, "evidence": ["D1:1; D2:4", "D"]},
            {"question": "b", "category": 5, "evidence": []},
            {"question": "c", "category": 2, "evidence": ["D:2:26", "D9:1"]}]})
        self.assertEqual(unit["sessions"][0], ("D1", "# Session session_1\nDate: 1 May\n\nAna: Hi\n"))
        self.assertEqual([q["gold"] for q in unit["queries"]], [["D1", "D2"], ["D2"]])

    def test_per_query_counts_a_session_once_and_needs_every_gold_for_all(self) -> None:
        ranking = [{"sid": s} for s in ("a", "a", "x", "b")]
        got = sessions.per_query(ranking, ["a", "b", "c"])
        self.assertEqual((got["hit@1"], got["all@5"], got["ev@5"]), (1.0, 0.0, 2 / 3))

    def test_paired_bootstrap_is_seeded_and_brackets_the_delta(self) -> None:
        diffs = [1.0] * 60 + [-1.0] * 35 + [0.0] * 905
        got = sessions.paired(diffs, 7)
        self.assertEqual(got, sessions.paired(diffs, 7))
        self.assertEqual((got["wins"], got["losses"], got["delta"]), (60, 35, 0.025))
        self.assertTrue(0 < got["ci"][0] < 0.025 < got["ci"][1] < 0.05, got)
        self.assertEqual(sessions.paired([0.0] * 5, 7)["ci"], [0.0, 0.0])

    def test_paired_handles_empty_slice(self) -> None:
        self.assertEqual(sessions.paired([], 7), {"delta": 0.0, "ci": [0.0, 0.0], "wins": 0, "losses": 0, "n": 0})

    def test_unit_stamp_changes_when_exe_or_sessions_change(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            exe = Path(tmp) / "footnote.exe"
            exe.write_bytes(b"v1")
            unit_a = {"id": "u1", "sessions": [("D1", "hello\n")], "queries": []}
            unit_b = {"id": "u1", "sessions": [("D1", "world\n")], "queries": []}
            s1 = sessions.unit_stamp(str(exe), unit_a)
            self.assertEqual(s1, sessions.unit_stamp(str(exe), unit_a))
            self.assertNotEqual(s1, sessions.unit_stamp(str(exe), unit_b))
            exe.write_bytes(b"v2")
            self.assertNotEqual(s1, sessions.unit_stamp(str(exe), unit_a))

    def test_write_exclusive_refuses_to_overwrite_existing_receipt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "receipt.json"
            sessions.write_exclusive(out, '{"ok": true}')
            self.assertEqual(out.read_text(encoding="utf-8"), '{"ok": true}')
            with self.assertRaises(SystemExit):
                sessions.write_exclusive(out, '{"ok": false}')
            self.assertEqual(out.read_text(encoding="utf-8"), '{"ok": true}')

    def _make_receipt(self, **overrides):
        rankings = {"q1": [{"sid": "D1", "id": "chunk-1"}]}
        receipt = {
            "protocol": sessions.PROTOCOL,
            "dataset": "locomo",
            "split": "dev",
            "dataset_pin": "pin-123",
            "two_pass_identical": True,
            "rankings_sha256": sessions.digest(rankings),
            "queries": {"q1": {"id": "q1", "kind": "single-hop", "gold": ["D1"]}},
            "rankings": rankings,
        }
        receipt.update(overrides)
        return receipt

    def test_compare_skips_empty_slice_and_refuses_overwrite(self) -> None:
        import argparse
        import json

        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp) / "a.json"
            cand = Path(tmp) / "b.json"
            out = Path(tmp) / "cmp.json"
            receipt = self._make_receipt()
            base.write_text(json.dumps(receipt), encoding="utf-8")
            cand.write_text(json.dumps(receipt), encoding="utf-8")
            args = argparse.Namespace(base=str(base), candidate=str(cand), seed=7, out=str(out))
            sessions.compare(args)
            data = json.loads(out.read_text(encoding="utf-8"))
            self.assertIn("ALL/hit@1", data)
            self.assertIn("one-gold/hit@1", data)
            self.assertFalse(any(k.startswith("multi-gold/") for k in data))
            with self.assertRaises(SystemExit):
                sessions.compare(args)

    def test_compare_refuses_mismatched_metadata_and_invalid_receipts(self) -> None:
        import argparse
        import json

        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp) / "a.json"
            cand = Path(tmp) / "b.json"
            valid = self._make_receipt()
            args = argparse.Namespace(base=str(base), candidate=str(cand), seed=7, out=None)

            for field, other in (
                ("protocol", "session-v0"),
                ("dataset", "longmemeval_s"),
                ("split", "heldout"),
                ("dataset_pin", "pin-other"),
            ):
                with self.subTest(mismatch=field):
                    base.write_text(json.dumps(valid), encoding="utf-8")
                    cand.write_text(json.dumps(self._make_receipt(**{field: other})), encoding="utf-8")
                    with self.assertRaises(SystemExit) as ctx:
                        sessions.compare(args)
                    self.assertIn(field, str(ctx.exception))

            for label, bad_field in (("base", "a"), ("candidate", "b")):
                for field, bad_val in (
                    ("two_pass_identical", False),
                    ("two_pass_identical", None),
                    ("rankings_sha256", "0" * 64),
                    ("rankings_sha256", None),
                ):
                    with self.subTest(label=label, field=field, bad_val=bad_val):
                        a_rec = self._make_receipt(**{field: bad_val}) if bad_field == "a" else valid
                        b_rec = self._make_receipt(**{field: bad_val}) if bad_field == "b" else valid
                        base.write_text(json.dumps(a_rec), encoding="utf-8")
                        cand.write_text(json.dumps(b_rec), encoding="utf-8")
                        with self.assertRaises(SystemExit) as ctx:
                            sessions.compare(args)
                        self.assertIn(field, str(ctx.exception))

    def test_readline_with_timeout_kills_stalled_child(self) -> None:
        import subprocess

        proc = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(10)"],
            stdout=subprocess.PIPE,
            stdin=subprocess.PIPE,
            encoding="utf-8",
        )
        try:
            with self.assertRaises(SystemExit):
                sessions._readline_with_timeout(proc, 0.2)
            self.assertIsNotNone(proc.poll())
        finally:
            if proc.stdin:
                proc.stdin.close()
            if proc.stdout:
                proc.stdout.close()


if __name__ == "__main__":
    unittest.main()
